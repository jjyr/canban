use anyhow::{Context, Result, bail, ensure};
use canban_storage::{Db, Store};
use canban_types::*;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
#[cfg(test)]
use std::io::BufRead;
use std::{
    io::{BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

/// Increment when desktop clients need operations unavailable in older services.
pub const API_VERSION: u32 = canban_updater::DESKTOP_API;
pub use canban_context::FsDurability;
pub use canban_exec::{CommandRunner, CommandSpec, ExecOutput, SystemRunner};
pub use canban_storage::{StorageFaultInjector, StorageFaultKind};
pub use canban_transport::auth;
pub use delivery_gates::GateGuard;
pub use env::ResolvedEnv;
mod autopilot;
pub mod instance;
mod updates;
mod web;
pub mod web_push;
pub use agents::parse_codex_cached_models_json;
pub use channels::{
    ChannelTransportCredentials, ChannelTransportFactory, ProductionChannelTransportFactory,
};
pub use state::PushEvent;
pub use web::{WebGatewayController, load_cloudflare_tunnel_token_from_home};
pub use web_push::{
    UreqWebPushTransport, WebPushDeliveryStats, WebPushHttpRequest, WebPushSendOutcome,
    WebPushTransport,
};

/// Controls how Workflow `uses: script` steps execute inside [`AppServer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScriptExecutionMode {
    /// Production default: Herdr PTY (`pump_scripts_herdr`) when observer is running with
    /// `SystemRunner`, otherwise synchronous in-process (`pump_scripts_inline`).
    #[default]
    Auto,
    /// Always run script steps inline via `exec_runner` (`pump_scripts_inline`).
    Inline,
    /// Always run script steps through Herdr PTY terminals (`pump_scripts_herdr`).
    Herdr,
}

/// Injectable runtime environment for [`AppServer`] (defaults to real wall clock,
/// real Herdr/GitHub backends, real OS subprocess/filesystem durability/watchers,
/// and `spawn_blocking` workers; customized in DST).
#[derive(Clone)]
pub struct ServerRuntimeEnv {
    pub clock: Arc<dyn canban_types::Clock>,
    pub id_gen: Arc<dyn canban_types::IdGen>,
    pub herdr_backend: Option<Arc<dyn canban_pty::PtyBackend>>,
    pub github_transport: Option<Arc<dyn canban_github::HttpTransport>>,
    pub inline_workers: bool,
    pub exec_runner: Arc<dyn canban_exec::CommandRunner>,
    pub fs_durability: canban_context::FsDurability,
    pub sqlite_synchronous_off: bool,
    pub disable_os_watchers: bool,
    pub tailscale_verifier: Option<Arc<dyn canban_transport::TailscalePeerVerifier>>,
    pub desktop_api_override: Option<u32>,
    pub script_execution_mode: ScriptExecutionMode,
    pub storage_faults: Option<Arc<canban_storage::StorageFaultInjector>>,
    pub failpoints: Option<Arc<canban_types::Failpoints>>,
    pub noise_rng: Option<Arc<dyn canban_transport::NoiseRngFactory>>,
    pub acp_transport: Option<Arc<dyn canban_acp::AgentTransport>>,
    pub channel_transport_factory: Option<Arc<dyn channels::ChannelTransportFactory>>,
    pub swarm_observation_source: Option<Arc<dyn canban_runtimes::SwarmObservationSource>>,
}

impl Default for ServerRuntimeEnv {
    fn default() -> Self {
        Self {
            clock: canban_types::system_clock(),
            id_gen: canban_types::system_id_gen(),
            herdr_backend: None,
            github_transport: None,
            inline_workers: false,
            exec_runner: canban_exec::system_runner(),
            fs_durability: canban_context::FsDurability::Full,
            sqlite_synchronous_off: false,
            disable_os_watchers: false,
            tailscale_verifier: None,
            desktop_api_override: None,
            script_execution_mode: ScriptExecutionMode::Auto,
            storage_faults: None,
            failpoints: None,
            noise_rng: None,
            acp_transport: None,
            channel_transport_factory: None,
            swarm_observation_source: None,
        }
    }
}

/// Marker error wrapping any failure that occurs after Herdr has already spawned a PTY
/// (`terminal.run` succeeded) and before its launch receipt was committed to SQLite.
/// Callers must transition the affected session/run to `"unknown"` rather than `"failed"`
/// so no duplicate PTY is auto-launched and orphan cleanup remains reachable.
#[derive(Debug)]
pub(crate) struct LaunchReceiptUncertain(pub(crate) anyhow::Error);

impl std::fmt::Display for LaunchReceiptUncertain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for LaunchReceiptUncertain {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Pluggable TCP discovery probe hook for simulation testing.
pub type TcpProbeOverride = Arc<dyn Fn(&str) -> Result<u64> + Send + Sync>;

/// Pluggable hook invoked during merge-batch test execution for simulation testing.
pub type BatchTestsHook = Arc<dyn Fn(&str, &Path) + Send + Sync>;

/// Pluggable cross-host RPC forwarder for `canban_remote_call` in deterministic simulation.
pub type PeerForwarder =
    Arc<dyn Fn(&canban_types::SavedHost, &str, Value, &str) -> Result<Value> + Send + Sync>;

pub struct AppServer {
    _development: Option<instance::Registration>,
    updates_disabled: bool,
    _service_lock: std::fs::File,
    self_weak: OnceLock<std::sync::Weak<Self>>,
    platform: server_state::RuntimePlatform,
    sim: server_state::SimHooks,
    github_state: server_state::GithubSyncState,
    revisions: state::RevisionBus,
    transport: server_state::TransportAuthState,
    gates: delivery_gates::DeliveryGates,
    workers: server_state::WorkerCoordination,
    context_sync: server_state::ContextSyncState,
    channels: server_state::ChannelSubsystem,
    model_probes: server_state::ModelProbeState,
    started_at: u64,
    last_cardless_prune_at: AtomicU64,
    utilities: utilities::Utilities,
    pub home: PathBuf,
    store: Mutex<Store>,
    config: RwLock<Config>,
    cli: PathBuf,
    terminal_contexts: Mutex<Vec<TerminalContext>>,
    last_terminal_size: Mutex<Option<canban_pty::TerminalSize>>,
    presence: presence::PresenceTracker,
    inventory: Mutex<observation::Inventory>,
    acp_runtime: acp_runtime::AcpRuntime,
    in_flight_control_ops: Arc<Mutex<std::collections::BTreeMap<String, String>>>,
    swarm_observation_source: Mutex<Arc<dyn canban_runtimes::SwarmObservationSource>>,
    mcp_registry: Arc<mcp::McpSessionRegistry>,
    mcp_dispatcher: Arc<canban_mcp::McpDispatcher>,
    pub(crate) review_runner: review_runner::ReviewRunnerState,
    #[cfg(test)]
    pub(crate) runtime_worker_ticks: AtomicU64,
    #[cfg(test)]
    pub(crate) delivery_worker_passes: AtomicU64,
}
// A concurrently spawned child can briefly inherit the open file description
// before exec closes it. Closing just our descriptor would leave its flock held.
// Ownership ends with the last AppServer, independently of inherited descriptors.
impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self._service_lock.unlock();
    }
}
pub struct Running {
    server: Arc<AppServer>,
    runtime: Option<tokio::runtime::Runtime>,
    socket_path: PathBuf,
    mcp_socket_path: PathBuf,
    _lock: std::fs::File,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.server.trigger_stop();
        self.server.workers.clear_runtime_handles();
        if let Some(rt) = self.runtime.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                let _ = std::thread::spawn(move || {
                    rt.shutdown_timeout(Duration::from_secs(2));
                })
                .join();
            } else {
                rt.shutdown_timeout(Duration::from_secs(2));
            }
        }
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_file(&self.mcp_socket_path);
        let _ = self.server.finish_agent_work();
        let _ = self.server._service_lock.unlock();
    }
}
/// Guard for an [`AppServer`] running inside an external Tokio runtime (used by DST).
pub struct SimRunning {
    server: Arc<AppServer>,
    _lock: std::fs::File,
    abrupt_crash: Arc<AtomicBool>,
}
impl SimRunning {
    /// Controls whether dropping this guard simulates an abrupt crash (skipping
    /// graceful `finish_agent_work()` teardown while still releasing runtime
    /// handles and the local service lock so the host can restart cleanly).
    pub fn set_abrupt_crash(&self, abrupt: bool) {
        self.abrupt_crash.store(abrupt, Ordering::SeqCst);
    }

    /// Returns a shared flag controlling abrupt-crash behavior on drop.
    pub fn abrupt_crash_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.abrupt_crash)
    }

    /// Marks this guard for abrupt crash and drops it immediately.
    pub fn crash(self) {
        self.set_abrupt_crash(true);
        drop(self);
    }
}
impl Drop for SimRunning {
    fn drop(&mut self) {
        self.server.trigger_stop();
        self.server.workers.clear_runtime_handles();
        if !self.abrupt_crash.load(Ordering::SeqCst) {
            let _ = self.server.finish_agent_work();
        }
        let _ = self.server._service_lock.unlock();
    }
}
pub(crate) struct GithubActionGateGuard<'a> {
    gate: &'a (Mutex<bool>, std::sync::Condvar),
}
impl Drop for GithubActionGateGuard<'_> {
    fn drop(&mut self) {
        let mut busy = self.gate.0.lock().unwrap();
        *busy = false;
        self.gate.1.notify_one();
    }
}

pub(crate) struct MergingCard<'a> {
    server: &'a AppServer,
    card_id: String,
}
impl Drop for MergingCard<'_> {
    fn drop(&mut self) {
        if self.server.gates.remove_merging(&self.card_id) {
            self.server.emit("review", Some(self.card_id.clone()));
        }
    }
}
pub(crate) struct MergingCards<'a> {
    server: &'a AppServer,
    card_ids: Vec<String>,
}
impl Drop for MergingCards<'_> {
    fn drop(&mut self) {
        if self.server.gates.remove_merging_many(&self.card_ids) {
            self.server.emit("review", None);
        }
    }
}
fn strp<'a>(p: &'a Value, key: &str) -> Result<&'a str> {
    p.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("Missing string field: {key}"))
}
fn strings(p: &Value, key: &str) -> Vec<String> {
    p[key]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
fn revise(c: &Card, p: &Value) -> Result<()> {
    canban_kanban::check_revision(
        c,
        p["revision"]
            .as_u64()
            .context("Expected card revision is required")?,
    )
}
pub(crate) struct CardEvent<'a> {
    pub kind: &'a str,
    pub actor: &'a str,
    pub message: &'a str,
    pub terminal_id: Option<&'a str>,
    pub data: Value,
}

fn log(db: Db<'_>, c: &Card, event: CardEvent<'_>, now_ms: u64) -> Result<()> {
    let mut data = event.data;
    if let Some(tid) = event.terminal_id
        && let Some(obj) = data.as_object_mut()
    {
        obj.entry("terminal_id".to_owned())
            .or_insert_with(|| json!(tid));
    }
    db.append(canban_timeline::event_at(
        &c.project_id,
        &c.id,
        event.kind,
        event.actor,
        event.message,
        data,
        now_ms,
    ))?;
    Ok(())
}
fn attention(db: Db<'_>, card: &mut Card, message: &str, now_ms: u64) -> Result<()> {
    card.attention = Some(message.into());
    if card.human_gate.is_none() {
        card.human_gate = Some(HumanGate {
            reason: message.into(),
            terminal_id: None,
            next_stage: None,
        });
    }
    db.save(&canban_notifications::attention_at(
        &card.project_id,
        &card.id,
        message,
        now_ms,
    ))?;
    Ok(())
}
pub(crate) fn parse_card_number(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return (n > 0).then_some(n);
    }
    let s = v.as_str()?.trim();
    let s = s.strip_prefix('#').unwrap_or(s).trim();
    let n = s.parse::<u64>().ok()?;
    (n > 0).then_some(n)
}
fn path_within(root: &str, target: &str) -> bool {
    if root.is_empty() || target.is_empty() {
        return false;
    }
    let r = std::fs::canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
    let t = std::fs::canonicalize(target).unwrap_or_else(|_| PathBuf::from(target));
    t.starts_with(&r)
}
pub(crate) fn resolve_workflow_scope(db: Db<'_>, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("global") || is_global_project_id(trimmed) {
        return Ok(GLOBAL_PROJECT_ID.into());
    }
    resolve_project_id(db, trimmed)
}

pub(crate) fn resolve_card_project_id(db: Db<'_>, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if is_global_project_id(trimmed) {
        return Ok(GLOBAL_PROJECT_ID.to_owned());
    }
    resolve_project_id(db, trimmed)
}

pub(crate) fn load_card_project(db: Db<'_>, home: &Path, project_id: &str) -> Result<Project> {
    if is_global_project_id(project_id) {
        Ok(crate::scripts::global_workflow_project(home))
    } else {
        db.get(project_id)
    }
}

pub(crate) fn resolve_project_id(db: Db<'_>, raw: &str) -> Result<String> {
    let raw = raw.trim();
    ensure!(!raw.is_empty(), "Missing project_id");
    if db.get::<Project>(raw).is_ok() {
        return Ok(raw.to_owned());
    }
    let migrated: Option<String> = db
        .conn
        .query_row(
            "SELECT new_id FROM id_migrations WHERE kind='project' AND old_id=?1",
            [raw],
            |r| r.get(0),
        )
        .optional()
        .unwrap_or(None);
    if let Some(new_id) = migrated
        && db.get::<Project>(&new_id).is_ok()
    {
        return Ok(new_id);
    }
    let projects = db.list::<Project>()?;
    if raw.len() >= 4 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        let needle = raw.to_ascii_lowercase();
        let prefix_matches: Vec<_> = projects
            .iter()
            .filter(|p| p.id.to_ascii_lowercase().starts_with(&needle))
            .collect();
        if prefix_matches.len() == 1 {
            return Ok(prefix_matches[0].id.clone());
        }
        if prefix_matches.len() > 1 {
            bail!("Ambiguous project prefix: {raw}");
        }
    }
    let name_matches: Vec<_> = projects
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(raw))
        .collect();
    if name_matches.len() == 1 {
        return Ok(name_matches[0].id.clone());
    }
    if name_matches.len() > 1 {
        bail!("Ambiguous project name: {raw}");
    }
    bail!("Project not found: {raw}")
}

pub(crate) fn resolve_card(db: Db<'_>, p: &Value) -> Result<Card> {
    if let Some(raw_id) = p["card_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match db.get::<Card>(raw_id) {
            Ok(card) => return Ok(card),
            Err(err) if canban_storage::is_not_found(&err) => {}
            Err(err) => return Err(err),
        }
        let migrated: Option<String> = match db
            .conn
            .query_row(
                "SELECT new_id FROM id_migrations WHERE kind='card' AND old_id=?1",
                [raw_id],
                |r| r.get(0),
            )
            .optional()
        {
            Ok(migrated) => migrated,
            Err(rusqlite::Error::SqliteFailure(_, Some(msg)))
                if msg.contains("no such table: id_migrations") =>
            {
                None
            }
            Err(err) => return Err(err.into()),
        };
        if let Some(new_id) = migrated {
            match db.get::<Card>(&new_id) {
                Ok(card) => return Ok(card),
                Err(err) if canban_storage::is_not_found(&err) => {}
                Err(err) => return Err(err),
            }
        }
        if raw_id.len() >= 4 && raw_id.chars().all(|c| c.is_ascii_hexdigit()) {
            let needle = raw_id.to_ascii_lowercase();
            let prefix_matches: Vec<_> = db
                .list::<Card>()?
                .into_iter()
                .filter(|c| {
                    c.removed_at.is_none() && c.id.to_ascii_lowercase().starts_with(&needle)
                })
                .collect();
            if prefix_matches.len() == 1 {
                return Ok(prefix_matches.into_iter().next().unwrap());
            }
            if prefix_matches.len() > 1 {
                bail!("Ambiguous card prefix: {raw_id}");
            }
        }
        if parse_card_number(&json!(raw_id)).is_none() {
            bail!("Card not found: {raw_id}");
        }
    }
    let number = parse_card_number(&p["card"])
        .or_else(|| parse_card_number(&p["card_id"]))
        .context("Supply --card <number> (or CANBAN_CARD) or card_id")?;
    let cards = db.list::<Card>()?;
    if let Some(raw_pid) = p["project_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let pid = resolve_card_project_id(db, raw_pid)?;
        return cards
            .into_iter()
            .find(|c| c.project_id == pid && c.number == number && c.removed_at.is_none())
            .with_context(|| format!("Card #{number} not found in Project {pid}"));
    }
    if let Some(cwd) = p["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(c) = cards.iter().find(|c| {
            c.number == number
                && c.removed_at.is_none()
                && c.worktree.as_deref().is_some_and(|wt| path_within(wt, cwd))
        }) {
            return Ok(c.clone());
        }
        if let Some(wt) = db
            .list::<ManagedWorktree>()?
            .into_iter()
            .find(|w| path_within(&w.path, cwd))
            && let Some(c) = cards.iter().find(|c| {
                c.project_id == wt.project_id && c.number == number && c.removed_at.is_none()
            })
        {
            return Ok(c.clone());
        }
        let mut best_proj: Option<(usize, String)> = None;
        for proj in db.list::<Project>()? {
            let dir = proj.directory;
            if path_within(&dir, cwd) {
                let len = dir.len();
                if best_proj.as_ref().is_none_or(|(b, _)| len > *b) {
                    best_proj = Some((len, proj.id));
                }
            }
        }
        if let Some((_, pid)) = best_proj {
            return cards
                .into_iter()
                .find(|c| c.project_id == pid && c.number == number && c.removed_at.is_none())
                .with_context(|| {
                    format!("Card #{number} not found in current repository Project")
                });
        }
    }
    let matches: Vec<Card> = cards
        .into_iter()
        .filter(|c| c.number == number && c.removed_at.is_none())
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap()),
        0 => bail!("Card #{number} not found"),
        _ => bail!(
            "Card #{number} exists in multiple Projects; pass --project <project_id> or run inside the Project directory"
        ),
    }
}
pub(crate) struct RuntimeEnqueue<'a> {
    pub project: &'a Project,
    pub stage: &'a Stage,
    pub trigger: ExecutionTrigger,
    pub profile: RuntimeConfig,
    pub is_explicit: bool,
    pub instruction: Option<String>,
}

fn enqueue(
    card: &mut Card,
    dispatch: canban_workflow_engine::runtime::EnqueueDispatch<'_>,
) -> Result<Option<TerminalEntry>> {
    ensure!(
        card.removed_at.is_none(),
        "Restore the removed Card before scheduling"
    );
    if !dispatch.stage.execute && dispatch.explicit.is_none() {
        return Ok(None);
    }
    let profile = match canban_scheduler::select_for_stage_in_project(
        dispatch.config,
        Some(dispatch.project),
        dispatch.stage.profile.as_deref(),
        dispatch.explicit,
    ) {
        Ok(p) => p,
        Err(e) => {
            attention(dispatch.db, card, &e.to_string(), dispatch.now_ms)?;
            log(
                dispatch.db,
                card,
                crate::CardEvent {
                    kind: "scheduler.blocked",
                    actor: "system",
                    message: &e.to_string(),
                    terminal_id: None,
                    data: json!({}),
                },
                dispatch.now_ms,
            )?;
            return Ok(None);
        }
    };
    enqueue_runtime(
        dispatch.db,
        card,
        RuntimeEnqueue {
            project: dispatch.project,
            stage: dispatch.stage,
            trigger: dispatch.trigger,
            profile,
            is_explicit: dispatch.explicit.is_some(),
            instruction: dispatch.context,
        },
        dispatch.now_ms,
    )
}

pub(crate) fn enqueue_runtime(
    db: Db<'_>,
    card: &mut Card,
    req: RuntimeEnqueue<'_>,
    now_ms: u64,
) -> Result<Option<TerminalEntry>> {
    let RuntimeEnqueue {
        project,
        stage,
        trigger,
        profile,
        is_explicit,
        instruction,
    } = req;
    ensure!(
        card.removed_at.is_none(),
        "Restore the removed Card before scheduling"
    );
    if !stage.execute && !is_explicit {
        return Ok(None);
    }
    let context = crate::sessions::conversation(db, card, &profile, now_ms)?;
    let mut entry: TerminalEntry = db.get(&context.id)?;
    let instruction_str = instruction.unwrap_or_else(|| stage.instruction.clone());
    let on_completed = if is_explicit {
        None
    } else {
        stage.on_completed.clone()
    };
    let require_human_review = !is_explicit && stage.require_human_review;
    let has_live_pty = entry
        .agent
        .as_ref()
        .is_some_and(|a| a.terminal.is_some() && !a.finished());
    let profile_id = profile.id.clone();
    let run_number = if has_live_pty {
        let agent = entry.agent.as_mut().unwrap();
        agent.card_number = card.number;
        agent.pending = Some(QueuedAssignment {
            stage: stage.id.clone(),
            trigger: trigger.clone(),
            profile,
            instruction: instruction_str,
            on_completed,
            require_human_review,
            workflow_run_id: None,
            workflow_step: None,
            queued_at: now_ms,
        });
        agent.number.saturating_add(1)
    } else {
        let number = u32::try_from(db.counter(&format!("card-attempt:{}", card.id))?)?;
        let prior_agent = entry.agent.clone();
        let mut run = canban_scheduler::AgentRunSpec::new(
            &project.id,
            &card.id,
            &stage.id,
            trigger.clone(),
            profile,
            instruction_str,
        )
        .number(number)
        .card_number(card.number)
        .on_completed(on_completed)
        .require_human_review(require_human_review)
        .build_at(now_ms);
        if let Some(prev) = prior_agent
            && is_explicit
            && context.provider_session_id.is_some()
            && prev.provider_session_id == context.provider_session_id
        {
            run.resume_session = true;
            run.workspace = prev.workspace.or_else(|| {
                prev.directory.map(|directory| WorkspaceBinding {
                    directory,
                    path: prev.cwd.clone(),
                    branch: None,
                    base_commit: None,
                    target_branch: None,
                })
            });
            run.cwd = prev.cwd;
            run.provider_session_id = prev.provider_session_id;
        }
        entry.agent = Some(run);
        number
    };
    db.save(&entry)?;
    let queued_label = canban_runtimes::display_name(&profile_id).unwrap_or(&profile_id);
    log(
        db,
        card,
        crate::CardEvent {
            kind: "execution.queued",
            actor: "system",
            message: &format!("Queued {queued_label}"),
            terminal_id: Some(entry.id.as_str()),
            data: json!({"trigger":trigger,"stage":stage.id,"run_number":run_number}),
        },
        now_ms,
    )?;
    Ok(Some(entry))
}
impl AppServer {
    pub fn open(home: PathBuf, cli: PathBuf) -> Result<Arc<Self>> {
        Self::open_with_env(home, cli, ServerRuntimeEnv::default())
    }
    pub fn open_with_env(home: PathBuf, cli: PathBuf, env: ServerRuntimeEnv) -> Result<Arc<Self>> {
        let ServerRuntimeEnv {
            clock,
            id_gen,
            herdr_backend,
            github_transport,
            inline_workers,
            exec_runner,
            fs_durability,
            sqlite_synchronous_off,
            disable_os_watchers,
            tailscale_verifier,
            desktop_api_override,
            script_execution_mode,
            storage_faults,
            failpoints,
            noise_rng,
            acp_transport,
            channel_transport_factory,
            swarm_observation_source,
        } = env;
        let development = if exec_runner.is_system() {
            instance::bundled()?
        } else {
            None
        };
        if let Some(instance) = &development {
            instance.check_home(&home)?;
        }
        let updates_disabled = development.is_some();
        let _startup = canban_updater::handoff::startup_guard(&home)?;
        let startup_progress =
            startup_progress::StartupProgressWriter::new_with_durability_and_clock(
                &home,
                fs_durability,
                clock.clone(),
            );
        startup_progress.set("lock", "LOCK", "Acquiring local service lock…");
        let service_lock = canban_updater::service_lock(&home)?;
        let _ = canban_updater::recover_stale_state(&home);
        startup_progress.set(
            "lock",
            "LOCK",
            format!("service.lock acquired (pid {})", std::process::id()),
        );
        let store_options = canban_storage::StoreOptions {
            synchronous_off: sqlite_synchronous_off,
            fault_injector: storage_faults,
        };
        let mut store =
            Store::open_with_progress_and_options(&home, store_options, |phase, detail| {
                let tag = match phase {
                    "migrate" => "MIGRATE",
                    _ => "STORAGE",
                };
                startup_progress.set(phase, tag, detail);
            })?;
        let identity_path = home.join("server-id");
        let mut identity_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&identity_path)?;
        identity_file.lock()?;
        if identity_file.metadata()?.len() == 0 {
            identity_file.write_all(id_gen.next_token().as_bytes())?;
            if fs_durability == canban_context::FsDurability::Full {
                identity_file.sync_all()?;
            }
        }
        let identity = std::fs::read_to_string(&identity_path)?;
        drop(identity_file);
        ensure!(
            matches!(identity.len(), 8 | 32) && identity.chars().all(|c| c.is_ascii_hexdigit()),
            "Invalid AppServer identity"
        );
        // Existing attention is a real pause after upgrading, not merely a badge.
        store.write(|db| {
            let terminals = db.list::<TerminalEntry>()?;
            for mut card in db.list::<Card>()? {
                if let Some(reason) = card.attention.clone()
                    && card.human_gate.is_none()
                {
                    let terminal_id = terminals
                        .iter()
                        .rev()
                        .find(|t| {
                            t.agent.as_ref().is_some_and(|a| {
                                a.card_id == card.id
                                    && matches!(
                                        a.state.as_str(),
                                        "blocked" | "failed" | "needs_report" | "unknown"
                                    )
                            })
                        })
                        .map(|t| t.id.clone());
                    card.human_gate = Some(HumanGate {
                        reason,
                        terminal_id,
                        next_stage: None,
                    });
                    db.save(&card)?;
                }
            }
            Ok(())
        })?;
        let path = home.join("config/agents.json");
        if !path.exists() {
            canban_context::atomic_with_durability(
                &path,
                &serde_json::to_vec_pretty(&Config::default())?,
                fs_durability,
            )?;
        }
        startup_progress.set(
            "config",
            "CONFIG",
            "Loading agent runtimes and configuration…",
        );
        canban_context::materialize_skill_with_durability(&home, fs_durability)?;
        let (config, migration) = Self::read_config_with_runner(&home, exec_runner.as_ref())?;
        startup_progress.set(
            "workflow",
            "WORKFLOW",
            "Validating project workflows and schedules…",
        );
        for mut project in store.db().list::<Project>()? {
            let mut cleared = false;
            for stage in &mut project.workflow.stages {
                if stage.execute
                    || stage.profile.is_some()
                    || !stage.instruction.is_empty()
                    || stage.on_completed.is_some()
                    || stage.require_human_review
                {
                    stage.execute = false;
                    stage.profile = None;
                    stage.instruction.clear();
                    stage.on_completed = None;
                    stage.require_human_review = false;
                    cleared = true;
                }
            }
            if cleared {
                store.write(|db| db.save(&project))?;
            }
            canban_workflow_engine::validate(&project.workflow)?;
        }
        Self::publish_migration_with_durability(&home, migration, fs_durability, id_gen.as_ref())?;
        let mut project_count = 0usize;
        let startup_now_ms = clock.now_ms();
        store.write(|db| {
            workflow::initialize(db, &config)?;
            let projects = db.list::<Project>()?;
            project_count = projects.len();
            for project in projects {
                authoring::initialize(&home, db, &config, &project, startup_now_ms)?;
            }
            authoring::initialize_global(&home, db, &config, startup_now_ms)?;
            schedules::reconcile_startup(db, startup_now_ms)?;
            bots::ensure_main_bot_in_tx(db, &config, exec_runner.as_ref(), startup_now_ms)?;
            acp_runtime::reconcile_startup_db(db, startup_now_ms)?;
            Ok(())
        })?;
        startup_progress.set(
            "snapshot",
            "SNAPSHOT",
            format!("Decoding durable snapshot ({project_count} projects)…"),
        );
        // Verify that the full durable snapshot decodes cleanly before claiming the home socket,
        // so any incompatible SQL row fails fast at startup rather than after `app.ping`.
        let verified_snapshot = store
            .snapshot()
            .context("Failed to decode durable SQLite snapshot on startup")?;
        startup_progress.set(
            "ready",
            "SNAPSHOT",
            format!(
                "Verified {} projects, {} cards",
                verified_snapshot.projects.len(),
                verified_snapshot.cards.len()
            ),
        );
        let initial_changes = store.db().conn.total_changes();
        let pty_backend_injected = herdr_backend.is_some();
        let pty_backend: Arc<dyn canban_pty::PtyBackend> = herdr_backend.unwrap_or_else(|| {
            canban_pty::LocalPtyBackend::with_clock(format!("local-{identity}"), clock.clone())
        });
        let platform = server_state::RuntimePlatform {
            clock: clock.clone(),
            id_gen: id_gen.clone(),
            pty_backend,
            pty_backend_injected,
            github_transport,
            inline_workers,
            exec_runner: exec_runner.clone(),
            fs_durability,
            disable_os_watchers,
            script_execution_mode,
            failpoints,
        };
        let sim = server_state::SimHooks::new(desktop_api_override);
        let github_state = server_state::GithubSyncState::new(&home, clock.clone());
        let revisions = state::RevisionBus::new(id_gen.next_id(), initial_changes);
        revisions.install_store_commit_hook(&mut store, github_state.revision.clone());
        let transport = server_state::TransportAuthState::open(
            &home,
            identity,
            &platform,
            noise_rng,
            tailscale_verifier,
        )?;

        let utilities = utilities::Utilities::new_with_options(
            &home,
            fs_durability,
            disable_os_watchers,
            clock.clone(),
            exec_runner.clone(),
        );
        let initial_terminal_size = utilities.default_terminal_size();
        utilities.usage.sync_initial_config(&config);
        utilities
            .usage
            .set_on_update(revisions.usage_push_callback());

        let acp_transport: Arc<dyn canban_acp::AgentTransport> = acp_transport
            .unwrap_or_else(|| Arc::new(canban_acp::AcpProcessTransport::new(exec_runner.clone())));
        let acp_runtime = acp_runtime::AcpRuntime::new(acp_transport);
        let swarm_observation_source: Arc<dyn canban_runtimes::SwarmObservationSource> =
            swarm_observation_source.unwrap_or_else(runtime::default_swarm_observation_source);
        let channel_transport_factory: Arc<dyn channels::ChannelTransportFactory> =
            channel_transport_factory
                .unwrap_or_else(|| Arc::new(channels::ProductionChannelTransportFactory));
        let mcp_registry = Arc::new(mcp::McpSessionRegistry::new(clock.clone(), id_gen.clone()));
        let mcp_dispatcher = Arc::new(mcp::build_mcp_dispatcher());

        let started_at = platform.now_ms();
        let server = Arc::new(Self {
            _development: development
                .as_ref()
                .map(|v| instance::register(v, "server"))
                .transpose()?,
            updates_disabled,
            _service_lock: service_lock,
            self_weak: OnceLock::new(),
            platform,
            sim,
            github_state,
            revisions,
            transport,
            gates: delivery_gates::DeliveryGates::default(),
            workers: server_state::WorkerCoordination::new(),
            context_sync: server_state::ContextSyncState::new(),
            channels: server_state::ChannelSubsystem::new(channel_transport_factory),
            model_probes: server_state::ModelProbeState::new(),
            started_at,
            last_cardless_prune_at: AtomicU64::new(0),
            utilities,
            home,
            store: Mutex::new(store),
            config: RwLock::new(config),
            cli,
            terminal_contexts: Mutex::new(Vec::new()),
            last_terminal_size: Mutex::new(initial_terminal_size),
            presence: Default::default(),
            inventory: Mutex::new(Default::default()),
            acp_runtime,
            in_flight_control_ops: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            swarm_observation_source: Mutex::new(swarm_observation_source),
            mcp_registry,
            mcp_dispatcher,
            review_runner: review_runner::ReviewRunnerState::new(),
            #[cfg(test)]
            runtime_worker_ticks: AtomicU64::new(0),
            #[cfg(test)]
            delivery_worker_passes: AtomicU64::new(0),
        });
        let _ = server.self_weak.set(Arc::downgrade(&server));
        Ok(server)
    }
    fn read_config_with_runner(
        home: &Path,
        runner: &dyn canban_exec::CommandRunner,
    ) -> Result<(Config, Option<Vec<u8>>)> {
        let bytes = std::fs::read(home.join("config/agents.json"))?;
        let mut value: Value = serde_json::from_slice(&bytes)?;
        let changed = canban_runtimes::migrate(&mut value)?;
        let raw: Config = serde_json::from_value(value.clone())?;
        let config = canban_runtimes::resolve_with_runner(raw, home, runner)?;
        Self::validate_config(&config)?;
        Ok((
            config,
            if changed {
                Some(serde_json::to_vec_pretty(&value)?)
            } else {
                None
            },
        ))
    }
    fn publish_migration_with_durability(
        home: &Path,
        bytes: Option<Vec<u8>>,
        durability: canban_context::FsDurability,
        id_gen: &dyn canban_types::IdGen,
    ) -> Result<()> {
        if let Some(bytes) = bytes {
            let path = home.join("config/agents.json");
            let backup = home
                .join("config")
                .join(format!("agents.legacy-{}.json", id_gen.next_id()));
            canban_context::atomic_with_durability(&backup, &std::fs::read(&path)?, durability)?;
            canban_context::atomic_with_durability(&path, &bytes, durability)?;
        }
        Ok(())
    }
    fn validate_config(c: &Config) -> Result<()> {
        ensure!(
            c.relay_endpoint.is_none() && c.relay_token.is_none(),
            "relay_endpoint / relay_token are client transport options; do not configure them on AppServer"
        );
        ensure!(
            c.scheduler.max_agents > 0,
            "max_agents must be greater than zero"
        );
        ensure!(
            c.scheduler.idle_minutes <= 525600,
            "idle_minutes must be at most one year"
        );
        let mut ids = std::collections::HashSet::new();
        for p in &c.runtimes {
            ensure!(
                !p.id.is_empty() && ids.insert(&p.id),
                "Runtime IDs must be nonempty and unique"
            );
            ensure!(!p.command().is_empty(), "Runtime needs a launch command");
        }
        ensure!(
            c.default_agent.is_empty() || ids.contains(&c.default_agent),
            "Default agent is not configured"
        );
        Ok(())
    }
    pub(crate) fn validate_references(&self, config: &Config) -> Result<()> {
        let snapshot = self.snapshot()?;
        for project in &snapshot.projects {
            canban_workflow_engine::validate(&project.workflow)
                .with_context(|| format!("Project {} workflow", project.name))?;
        }
        let (valid_bots, valid_runtimes) = {
            let store = self.store.lock().unwrap();
            crate::sessions::valid_bot_and_runtime_ids(Some(store.db()), config)
        };
        for source in &snapshot.workflow_sources {
            let project = snapshot
                .projects
                .iter()
                .find(|p| p.id == source.project_id)
                .context("Workflow Project missing")?;
            let rev = snapshot
                .workflow_revisions
                .iter()
                .find(|r| r.id == source.revision_id)
                .context("Active Workflow revision missing")?;
            canban_workflow_engine::validate_definition(
                &rev.definition,
                &project
                    .workflow
                    .stages
                    .iter()
                    .map(|s| s.id.clone())
                    .collect::<Vec<_>>(),
                &valid_bots,
                &valid_runtimes,
            )
            .with_context(|| format!("Project '{}' ({})", project.name, source.filename))?;
        }
        Ok(())
    }
    pub fn clock(&self) -> &Arc<dyn canban_types::Clock> {
        &self.platform.clock
    }
    pub fn now_ms(&self) -> u64 {
        self.platform.now_ms()
    }
    pub fn id_gen(&self) -> &Arc<dyn canban_types::IdGen> {
        &self.platform.id_gen
    }
    pub(crate) fn next_id(&self) -> String {
        self.platform.next_id()
    }
    pub(crate) fn next_uuid(&self) -> String {
        self.platform.next_uuid()
    }
    pub fn exec_runner(&self) -> &Arc<dyn canban_exec::CommandRunner> {
        &self.platform.exec_runner
    }
    /// Returns the per-instance failpoints registry injected via [`ServerRuntimeEnv::failpoints`],
    /// or `None` in production.
    pub fn failpoints(&self) -> Option<&Arc<canban_types::Failpoints>> {
        self.platform.failpoints.as_ref()
    }
    /// Evaluates failpoint `name` with zero lock overhead when `self.failpoints` is `None`.
    #[inline]
    pub(crate) fn check_failpoint(&self, name: &str) -> Result<()> {
        self.platform.check_failpoint(name)
    }
    /// Returns the injected [`IdGen`] for deterministic vault key/nonce derivation under
    /// non-system runners (DST), and `None` in production so `OsRng` remains the default.
    pub(crate) fn vault_id_gen(&self) -> Option<&dyn canban_types::IdGen> {
        self.platform.vault_id_gen()
    }
    /// Controls whether dropping the active [`SimRunning`] guard skips graceful
    /// `finish_agent_work()` teardown to simulate an abrupt server crash in DST.
    pub fn set_abrupt_crash(&self, abrupt: bool) {
        self.sim.sim_abrupt_crash.store(abrupt, Ordering::SeqCst);
    }
    pub fn db_changes(&self) -> u64 {
        self.revisions.db_changes()
    }
    pub(crate) fn pty_backend(&self) -> &Arc<dyn canban_pty::PtyBackend> {
        &self.platform.pty_backend
    }
    pub(crate) fn herdr_client(&self) -> canban_pty::Client {
        self.platform.herdr_client(self.config())
    }
    pub(crate) fn herdr_client_with_config(&self, config: Config) -> canban_pty::Client {
        self.platform.herdr_client(config)
    }
    pub(crate) fn herdr_builtin_status(&self) -> Value {
        let core_id = self
            .herdr_client()
            .status()
            .ok()
            .and_then(|v| v["core"]["id"].as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("local-{}", self.transport.identity));
        json!({
            "installed": true,
            "ready": true,
            "builtin": true,
            "version": "builtin-pty",
            "core_id": core_id,
            "core": { "id": core_id },
        })
    }
    pub(crate) fn herdr_check(&self, _p: Value) -> Result<Value> {
        Ok(self.herdr_builtin_status())
    }
    pub(crate) fn herdr_install(&self, _p: Value) -> Result<Value> {
        let mut status = self.herdr_builtin_status();
        status["install"] = json!({
            "phase": "succeeded",
            "builtin": true,
        });
        Ok(status)
    }
    pub fn inline_workers(&self) -> bool {
        self.platform.inline_workers
    }

    pub(crate) async fn run_work<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        Self::run_work_inline(self.platform.inline_workers, f).await
    }

    #[allow(clippy::disallowed_methods)]
    pub(crate) async fn run_work_inline<F, T>(inline_workers: bool, f: F) -> Result<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        if inline_workers {
            let out = f();
            tokio::task::yield_now().await;
            Ok(out)
        } else {
            Ok(tokio::task::spawn_blocking(f).await?)
        }
    }

    pub(crate) fn spawn_work<F, T>(&self, f: F) -> tokio::task::JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        Self::spawn_work_inline(self.platform.inline_workers, f)
    }

    #[allow(clippy::disallowed_methods)]
    pub(crate) fn spawn_work_inline<F, T>(inline_workers: bool, f: F) -> tokio::task::JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        if inline_workers {
            tokio::spawn(async move { f() })
        } else {
            tokio::task::spawn_blocking(f)
        }
    }
    pub fn stopped(&self) -> bool {
        self.workers.stopped()
    }
    pub(crate) fn spawn_bg<F>(&self, fut: F) -> bool
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let handle = self.workers.runtime_handle.lock().unwrap().clone();
        if let Some(handle) = handle {
            handle.spawn(fut);
            true
        } else {
            false
        }
    }
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn spawn_blocking_bg<F>(&self, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let handle = self
            .workers
            .runtime_handle
            .lock()
            .unwrap()
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok());
        if self.platform.inline_workers {
            if let Some(handle) = handle {
                handle.spawn(async move {
                    task();
                    tokio::task::yield_now().await;
                });
            } else {
                task();
            }
            return;
        }
        if let Some(handle) = handle {
            handle.spawn_blocking(task);
        } else {
            std::thread::spawn(task);
        }
    }
    pub fn trigger_github_sync(&self) {
        self.github_state.trigger_sync();
    }
    pub(crate) fn wake_herdr(&self) {
        self.workers.wake_herdr();
    }
    pub(crate) async fn wait_or_stop(
        notify: &tokio::sync::Notify,
        stop: &mut tokio::sync::watch::Receiver<bool>,
        timeout: Option<Duration>,
    ) -> bool {
        if *stop.borrow() {
            return false;
        }
        match timeout {
            Some(d) => {
                tokio::select! {
                    biased;
                    res = stop.changed() => res.is_ok() && !*stop.borrow(),
                    _ = notify.notified() => !*stop.borrow(),
                    _ = tokio::time::sleep(d) => !*stop.borrow(),
                }
            }
            None => {
                tokio::select! {
                    biased;
                    res = stop.changed() => res.is_ok() && !*stop.borrow(),
                    _ = notify.notified() => !*stop.borrow(),
                }
            }
        }
    }
    /// Marks the server as logically stopping (`stopped() == true`) without waking
    /// `wait_stopped()` or cancelling transport tasks, so an in-flight `app.shutdown` RPC
    /// can flush its reply before runtime teardown begins.
    pub(crate) fn begin_stop(&self) {
        self.workers.begin_stop();
    }
    pub(crate) fn trigger_stop(&self) {
        self.transport.stop_tcp_listeners();
        self.workers.trigger_stop();
        self.context_sync.notify.notify_waiters();
        self.github_state.notify_shutdown();
    }
    pub fn wait_stopped(&self) {
        self.workers.wait_stopped();
    }
    pub fn stop_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.workers.stop_receiver()
    }
    pub fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.workers.runtime_handle.lock().unwrap().clone()
    }
    pub fn subscribe_push(&self) -> tokio::sync::broadcast::Receiver<state::PushEvent> {
        self.revisions.subscribe_push()
    }
    pub fn active_tcp_count(&self) -> usize {
        self.transport.active_tcp_connections.load(Ordering::SeqCst)
    }
    pub fn set_disable_app_subscribe(&self, disabled: bool) {
        self.sim.set_disable_app_subscribe(disabled);
    }
    pub fn app_state_call_count(&self) -> u64 {
        self.sim.app_state_call_count()
    }
    pub fn runtime_state_call_count(&self) -> u64 {
        self.sim.runtime_state_call_count()
    }
    pub fn subscribe_rejection_count(&self) -> u64 {
        self.sim.subscribe_rejection_count()
    }
    pub fn set_tcp_probe_override(&self, prober: Option<TcpProbeOverride>) {
        *self.sim.tcp_probe_override.lock().unwrap() = prober;
    }
    pub fn set_on_batch_tests_hook(&self, hook: Option<BatchTestsHook>) {
        *self.sim.on_batch_tests_hook.lock().unwrap() = hook;
    }

    /// Installs an optional deterministic cross-host RPC forwarder used by `canban_remote_call`
    /// in simulation tests instead of opening live network connections.
    pub fn set_peer_forwarder(&self, forwarder: Option<PeerForwarder>) {
        *self.sim.peer_forwarder.lock().unwrap() = forwarder;
    }

    pub(crate) fn peer_forwarder(&self) -> Option<PeerForwarder> {
        self.sim.peer_forwarder.lock().unwrap().clone()
    }
    pub fn endpoint(&self) -> PathBuf {
        self.home.join("app.sock")
    }
    pub fn server_id(&self) -> &str {
        &self.transport.identity
    }
    pub fn server_pubkey(&self) -> String {
        self.transport.server_pubkey()
    }
    pub fn server_pubkey_fingerprint(&self) -> String {
        self.transport.server_pubkey_fingerprint()
    }
    pub fn authorize_device_pubkey(&self, name: &str, pubkey_b64: &str) -> Result<PairedDevice> {
        self.transport
            .device_store
            .authorize_pubkey(name, pubkey_b64)
    }
    pub fn create_pairing_code(&self, ttl_secs: u64) -> Result<(String, u64)> {
        self.transport.pairing_codes.create_code(ttl_secs)
    }
    pub fn revoke_device(&self, device_id: &str) -> Result<bool> {
        self.transport.revoke_device(device_id)
    }
    pub fn paired_devices(&self) -> Vec<PairedDevice> {
        self.transport.paired_devices()
    }
    pub fn set_tailscale_verifier(
        &self,
        verifier: Option<Arc<dyn canban_transport::TailscalePeerVerifier>>,
    ) {
        *self.transport.tailscale_verifier_override.lock().unwrap() = verifier;
    }
    pub fn api_version(&self) -> u32 {
        self.sim.api_version()
    }
    pub fn set_desktop_api_override(&self, api: Option<u32>) {
        self.sim.set_desktop_api_override(api);
    }
    pub(crate) fn effective_build(&self) -> canban_updater::Build {
        let mut build = canban_updater::Build::current();
        build.api = self.api_version();
        build
    }
    pub fn bound_tcp_addrs(&self) -> Vec<String> {
        self.transport.bound_tcp.lock().unwrap().clone()
    }
    pub fn subscribe(&self) -> mpsc::Receiver<AppEvent> {
        self.revisions.subscribe_events()
    }
    fn emit(&self, topic: &'static str, card: Option<String>) {
        self.publish_state_change(topic, card, true);
    }
    fn publish_state_change(&self, topic: &'static str, card: Option<String>, state_changed: bool) {
        if state_changed && topic == "configuration" {
            self.workers.herdr_notify.notify_one();
        }
        let gh_rev = if topic == "github" {
            self.github_state.bump_revision()
        } else {
            self.github_state.revision()
        };
        self.revisions
            .publish_state_change(topic, card, state_changed, gh_rev);
        if state_changed {
            self.workers.wake_runtime();
        }
    }
    pub(crate) fn emit_update(&self) {
        self.revisions
            .send_push(|seq| state::PushEvent::UpdateChanged {
                seq,
                state: self.update_state_payload(),
            });
    }
    pub fn emit_utilities(&self) {
        self.revisions
            .send_push(|seq| state::PushEvent::UtilitiesChanged {
                seq,
                state: self.utilities.state(),
            });
    }
    pub fn emit_usage_for_sim(&self, state: Value) {
        self.revisions
            .send_push(|seq| state::PushEvent::UsageChanged { seq, state });
    }
    /// Revision cursor probe for the sim harness; unlike `app.state` it is not counted in
    /// `app_state_call_count`, so observers cannot consume the production poll budget.
    pub fn state_revision_for_sim(&self) -> Value {
        self.state_cursor()
    }
    pub fn emit_state_push_for_sim(&self, topic: &'static str, bump_revision: bool) {
        if bump_revision {
            self.revisions.bump_state_revision();
        }
        let github_revision = self.github_state.revision();
        self.revisions
            .send_push(|seq| state::PushEvent::StateChanged {
                seq,
                topic,
                card_id: None,
                github_revision,
            });
    }
    pub(crate) fn emit_chat_delta(&self, thread_id: &str, msg: &canban_bots::ChatMessage) {
        if let Ok(message) = serde_json::to_value(msg) {
            let patch = json!({
                "op": "full_message",
                "message": message,
            });
            self.revisions.send_push(|seq| state::PushEvent::ChatDelta {
                seq,
                thread_id: thread_id.to_owned(),
                patch: Some(patch),
                message: None,
            });
        }
    }
    pub(crate) fn emit_chat_delta_patch(
        &self,
        thread_id: &str,
        patch: &canban_bots::ChatDeltaPatch,
    ) {
        if let canban_bots::ChatDeltaPatch::FullMessage { message } = patch {
            self.emit_chat_delta(thread_id, message);
            return;
        }
        if let Ok(patch_val) = serde_json::to_value(patch) {
            self.revisions.send_push(|seq| state::PushEvent::ChatDelta {
                seq,
                thread_id: thread_id.to_owned(),
                patch: Some(patch_val),
                message: None,
            });
        }
    }
    pub fn swarm_observation_source(&self) -> Arc<dyn canban_runtimes::SwarmObservationSource> {
        self.swarm_observation_source.lock().unwrap().clone()
    }
    pub fn set_swarm_observation_source(
        &self,
        source: Arc<dyn canban_runtimes::SwarmObservationSource>,
    ) {
        *self.swarm_observation_source.lock().unwrap() = source;
    }
    pub(crate) fn emit_orchestration_delta(
        &self,
        thread_id: &str,
        swarm_id: Option<String>,
        run_id: Option<String>,
        board_head_seq: Option<u64>,
    ) {
        self.revisions
            .send_push(|seq| state::PushEvent::OrchestrationDelta {
                seq,
                thread_id: thread_id.to_owned(),
                swarm_id,
                run_id,
                board_head_seq,
            });
    }
    pub(crate) fn emit_web_session_revoked(&self, session_id: &str) {
        self.revisions
            .send_push(|seq| state::PushEvent::WebSessionRevoked {
                seq,
                session_id: session_id.to_owned(),
            });
    }
    pub(crate) fn track_merging<'a>(&'a self, card_id: &str) -> MergingCard<'a> {
        let id = card_id.to_owned();
        if self.gates.insert_merging(id.clone()) {
            self.emit("review", Some(id.clone()));
        }
        MergingCard {
            server: self,
            card_id: id,
        }
    }
    pub(crate) fn track_merging_many<'a>(&'a self, card_ids: &[String]) -> MergingCards<'a> {
        if self.gates.insert_merging_many(card_ids) {
            self.emit("review", None);
        }
        MergingCards {
            server: self,
            card_ids: card_ids.to_vec(),
        }
    }
    pub(crate) fn upsert_terminal_context(&self, context: TerminalContext) {
        let mut contexts = self.terminal_contexts.lock().unwrap();
        contexts.retain(|c| c.terminal_id != context.terminal_id);
        contexts.push(context);
        contexts.sort_by(|a, b| a.terminal_id.cmp(&b.terminal_id));
    }

    fn populate_terminal_contexts(&self, snapshot: &mut Snapshot) {
        snapshot.terminal_contexts = self
            .terminal_contexts
            .lock()
            .unwrap()
            .iter()
            .filter(|c| {
                snapshot.terminals.iter().any(|t| {
                    t.id == c.terminal_id
                        && Self::terminal_binding(snapshot, t).is_some_and(|(core, terminal)| {
                            core == c.core_id && terminal == c.terminal
                        })
                })
            })
            .cloned()
            .collect();
    }

    fn terminal_snapshot(&self) -> Result<Snapshot> {
        let mut snapshot = self.store.lock().unwrap().db().terminal_snapshot()?;
        self.populate_terminal_contexts(&mut snapshot);
        Ok(snapshot)
    }

    pub fn runtime_state(&self) -> Result<RuntimeState> {
        let mut snapshot = self.store.lock().unwrap().db().admission_snapshot()?;
        snapshot.merging_cards = self.gates.active_merging_cards(&snapshot.cards);
        self.populate_terminal_contexts(&mut snapshot);
        self.project_observation_freshness(&mut snapshot);
        self.populate_reclaim_status(&mut snapshot);
        let local_active = canban_scheduler::active_count_at(&snapshot, self.now_ms());
        let mut runtime = RuntimeState {
            terminals: snapshot.terminals,
            terminal_contexts: snapshot.terminal_contexts,
            reclaim_status: snapshot.reclaim_status,
            merging_cards: snapshot.merging_cards,
            active_reviews: self.active_review_runs(),
            terminal_hosts: std::collections::BTreeMap::new(),
            host_active_agents: std::collections::BTreeMap::from([(
                "local".to_owned(),
                local_active,
            )]),
        };
        runtime.register_host("local");
        Ok(runtime)
    }

    pub fn events(&self) -> Result<Vec<Event>> {
        self.store.lock().unwrap().db().list::<Event>()
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let (mut snapshot, mut card_events) = {
            let store = self.store.lock().unwrap();
            let snapshot = store.snapshot()?;
            let card_events = store.db().card_events()?;
            (snapshot, card_events)
        };
        snapshot.github_sync = self.github_state.jobs.lock().unwrap().status.clone();
        snapshot.github =
            serde_json::from_value(serde_json::to_value(self.github_state.auth.status())?)?;
        self.project_github(&mut snapshot);
        snapshot.merging_cards = self.gates.active_merging_cards(&snapshot.cards);
        self.populate_terminal_contexts(&mut snapshot);
        self.project_observation_freshness(&mut snapshot);
        self.populate_reclaim_status(&mut snapshot);
        snapshot.default_acp_agent = Some(self.default_acp_agent());

        let present_cards: std::collections::BTreeSet<&str> =
            snapshot.cards.iter().map(|c| c.id.as_str()).collect();
        card_events.retain(|e| present_cards.contains(e.card_id.as_str()));

        // Enrich only unread PR comment/review events so ReminderEventMeta.summary has body text.
        if let Ok(client) = self.github_cached_client() {
            let read_seqs: std::collections::BTreeMap<&str, u64> = snapshot
                .card_reads
                .iter()
                .map(|r| (r.card_id.as_str(), r.sequence))
                .collect();
            let mut unread_pr_indices = Vec::new();
            for (idx, ev) in card_events.iter().enumerate() {
                if matches!(
                    ev.kind.as_str(),
                    "github.pr.commented" | "github.pr.reviewed"
                ) {
                    let read_seq = read_seqs.get(ev.card_id.as_str()).copied().unwrap_or(0);
                    if ev.sequence > read_seq {
                        unread_pr_indices.push(idx);
                    }
                }
            }
            if !unread_pr_indices.is_empty() {
                let mut subset: Vec<Event> = unread_pr_indices
                    .iter()
                    .map(|&i| card_events[i].clone())
                    .collect();
                github::projection::enrich_pr_events(&client, &mut subset);
                for (i, ev) in unread_pr_indices.into_iter().zip(subset) {
                    card_events[i] = ev;
                }
            }
        }

        let mut by_card: std::collections::BTreeMap<&str, Vec<&Event>> =
            std::collections::BTreeMap::new();
        for ev in &card_events {
            by_card.entry(ev.card_id.as_str()).or_default().push(ev);
        }
        for (card_id, evs) in &by_card {
            let last_event_seq = evs.iter().map(|e| e.sequence).max().unwrap_or(0);
            let reply_count = evs.iter().filter(|e| is_narrative_event(e, evs)).count() as u32;
            let last_activity_at = evs
                .iter()
                .filter(|e| !e.kind.ends_with(".discovered"))
                .map(|e| e.data["occurred_at"].as_u64().unwrap_or(e.created_at))
                .max()
                .unwrap_or(0);
            let last_user_activity_at = evs
                .iter()
                .filter(|e| {
                    if e.actor == "github"
                        || e.actor.starts_with("github:")
                        || e.kind.starts_with("github.")
                    {
                        return false;
                    }
                    e.actor == "user"
                        || e.actor.starts_with("agent:")
                        || matches!(
                            e.kind.as_str(),
                            "comment.added"
                                | "comment.replied"
                                | "card.stage_changed"
                                | "execution.started"
                                | "execution.continued"
                                | "execution.reported"
                                | "review.requested"
                                | "review.approved"
                        )
                })
                .map(|e| e.created_at)
                .max()
                .unwrap_or(0);
            snapshot.card_summaries.insert(
                (*card_id).to_owned(),
                CardEventSummary {
                    last_event_seq,
                    reply_count,
                    last_activity_at,
                    last_user_activity_at,
                },
            );
        }
        for t in &mut snapshot.terminals {
            if let Some(a) = &mut t.agent
                && !a.finished()
                && a.started_at.is_none_or(|ts| ts <= 1_000_000_000_000)
                && let Some(evs) = by_card.get(a.card_id.as_str())
                && let Some(ev) = evs.iter().rev().find(|e| {
                    matches!(e.kind.as_str(), "execution.started" | "execution.continued")
                        && e.data["run_number"].as_u64() == Some(u64::from(a.number))
                        && e.created_at > 1_000_000_000_000
                })
            {
                a.started_at = Some(ev.created_at);
            }
        }
        snapshot.reminders =
            canban_notifications::reminders_from_events_at(&snapshot, &card_events, self.now_ms());
        snapshot.sound_event_ids =
            canban_notifications::sound_event_ids_from_events(&snapshot, &card_events);
        Ok(snapshot)
    }
}

fn is_pr_narrative_event(event: &Event) -> bool {
    match event.kind.as_str() {
        "github.pr.commented" => true,
        "github.pr.reviewed" => {
            event.data["projected_body"]
                .as_str()
                .is_some_and(|b| !b.trim().is_empty())
                || event.data["has_body"] == true
        }
        _ => false,
    }
}

fn is_echoing_reply(event: &Event, other: &Event) -> bool {
    other.kind == "comment.replied"
        && other.data["terminal_id"] == event.data["terminal_id"]
        && event.data["terminal_id"].as_str().is_some()
        && ((event.data["report_id"].as_str().is_some()
            && other.data["report_id"] == event.data["report_id"])
            || (event.data["path"].as_str().is_some() && other.data["path"] == event.data["path"]))
}

fn is_narrative_event(event: &Event, events: &[&Event]) -> bool {
    let echoed_report = event.kind == "execution.reported"
        && (event.data["comment_replied"] == true
            || events.iter().any(|other| is_echoing_reply(event, other)));
    matches!(
        event.kind.as_str(),
        "comment.created" | "comment.replied" | "github.comment"
    ) || is_pr_narrative_event(event)
        || (event.kind == "execution.reported" && !echoed_report)
}

impl AppServer {
    fn project_observation_freshness(&self, snapshot: &mut Snapshot) {
        let inv = self.inventory.lock().unwrap();
        if inv.error.is_none() && inv.last_at > 0 {
            for t in &mut snapshot.terminals {
                if let Some(a) = &mut t.agent
                    && a.connection_state == "connected"
                    && a.core_id.as_deref() == Some(&inv.core)
                {
                    a.lifecycle.observed_at =
                        Some(a.lifecycle.observed_at.unwrap_or(0).max(inv.last_at));
                }
            }
        }
    }
    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }
    fn lookup_cached_operation(db: Db<'_>, key: &str, fingerprint: &str) -> Result<Option<Value>> {
        let Some((old, result)) = db
            .conn
            .query_row(
                "SELECT fingerprint,result FROM operations WHERE id=?1",
                [key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        ensure!(
            old == fingerprint,
            "request_key_conflict: same key, different payload"
        );
        canban_types::dst_assert_eq!(
            old,
            fingerprint,
            "op-receipt read pair invariant violated for key {key:?}"
        );
        Ok(Some(serde_json::from_str(&result)?))
    }

    fn cached_operation(&self, method: &str, p: &Value) -> Result<Option<Value>> {
        let Some(key) = p["request_key"].as_str() else {
            return Ok(None);
        };
        let fingerprint = canban_context::digest(&serde_json::to_vec(&json!([method, p]))?);
        let store = self.store.lock().unwrap();
        Self::lookup_cached_operation(store.db(), key, &fingerprint)
    }

    fn mutate(
        &self,
        method: &str,
        p: &Value,
        f: impl FnOnce(Db<'_>) -> Result<Value>,
    ) -> Result<Value> {
        let fingerprint = canban_context::digest(&serde_json::to_vec(&json!([method, p]))?);
        let key = p["request_key"].as_str();
        let result = self.store.lock().unwrap().write(|db| {
            if let Some(key) = key
                && let Some(cached) = Self::lookup_cached_operation(db, key, &fingerprint)?
            {
                return Ok(cached);
            }
            events::pump_at_with_prune_state(
                db,
                &self.config(),
                self.now_ms(),
                Some(&self.last_cardless_prune_at),
            )?;
            let result = f(db)?;
            events::pump_at_with_prune_state(
                db,
                &self.config(),
                self.now_ms(),
                Some(&self.last_cardless_prune_at),
            )?;
            if let Some(key) = key {
                let inserted = db.conn.execute(
                    "INSERT INTO operations(id,fingerprint,result) VALUES(?1,?2,?3)",
                    params![key, fingerprint, serde_json::to_string(&result)?],
                )?;
                canban_types::dst_assert!(
                    inserted == 1 && !key.is_empty() && !fingerprint.is_empty(),
                    "op-receipt write pair invariant violated: key={key:?} inserted={inserted}"
                );
            }
            Ok(result)
        })?;
        let _ = self.pump_admissions();
        self.emit("application", p["card_id"].as_str().map(str::to_owned));
        self.request_deliveries();
        self.request_scripts();
        Ok(result)
    }
}

mod acp_discovery;
mod acp_pump;
pub mod acp_runtime;
pub mod agent_state_machine;
mod bots;
mod channels;
mod chat;
mod client;
mod commands;
mod delivery_coordinator;
mod delivery_gates;
mod diagnostics;
mod drafts;
mod env;
mod github;
pub mod hosts;
pub mod mcp;
pub mod network;
pub mod representation;
pub mod startup_progress;
mod state;
pub use client::{AppClient, BackendOlder, ClientEndpoint, ClientPushEvent, ConnectProgress};
mod activity;
mod agents;
mod authoring;
mod configuration;
mod events;
mod merge_batch;
mod project_bundle;
mod projects;
mod workflow;
pub mod workflow_parallel;
mod workflow_trigger;

mod directory;
mod lifecycle;
mod notes;
mod observation;
mod orchestration;
mod overview;
mod presence;
mod reminders;
mod reports;
mod resources;
mod runtime;
mod schedules;
mod scripts;
mod server_state;
mod sessions;
mod shell_integration;
mod snippets;
mod terminals;
mod workspace_files;
mod worktrees;

pub fn default_home() -> Result<PathBuf> {
    if let Some(v) = std::env::var_os("CANBAN_HOME") {
        return Ok(v.into());
    }
    if let Some(instance) = instance::bundled()? {
        return Ok(instance.home);
    }
    Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".canban"))
}
pub fn rpc(endpoint: &Path, method: &str, params: Value) -> Result<Value> {
    let _rpc = canban_profiler::Span::new("rpc.request");
    canban_client::rpc_once(endpoint, method, params)
}

#[cfg(test)]
mod tests;

mod git;
mod review;
pub mod review_runner;

mod utilities;
