//! Deep owner for ACP runtime discovery, capability caching, slash-command/skill caching,
//! probe throttling, and disk cache persistence.
//!
//! Encapsulates all per-`AppServer` ACP discovery state behind [`AcpDiscoveryCache`] (zero
//! process-global mutable statics) so [`crate::acp_runtime::AcpRuntime`] focuses strictly on
//! live session lifecycle, turn ownership, and event streaming.

use super::*;
use crate::acp_runtime::{map_profile_backend, normalize_backend_kind};
use canban_acp::{
    AcpAgentCapabilities, AcpBackendKind, AcpEvent, AcpInitializeParams, AcpLaunchConfig,
};
use canban_bots::{BotCommandInfo, ChatThread};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

const COMMANDS_REFRESH_TTL_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Default)]
struct CommandsCacheState {
    bot_commands: BTreeMap<String, Vec<BotCommandInfo>>,
    runtime_commands: BTreeMap<String, Vec<BotCommandInfo>>,
    workspace_commands: BTreeMap<(String, String), Vec<BotCommandInfo>>,
    runtime_last_probed_ms: BTreeMap<String, u64>,
}

/// Outcome returned by [`AcpDiscoveryCache::record_session_commands`] so callers know whether
/// to persist the runtime disk cache and which change notification scope to emit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RecordedCommandsOutcome {
    pub(crate) updated_bot: bool,
    pub(crate) updated_runtime: bool,
}

/// Instance-scoped ACP capability, command/skill, and probe-throttle cache owned by
/// [`crate::acp_runtime::AcpRuntime`].
///
/// Groups the four in-memory command/throttle maps under a single mutex for atomic snapshots
/// and updates while keeping disk I/O strictly outside in-memory map locks.
pub(crate) struct AcpDiscoveryCache {
    capabilities: Mutex<BTreeMap<String, AcpAgentCapabilities>>,
    capabilities_persist_lock: Mutex<()>,
    commands: Mutex<CommandsCacheState>,
    runtime_cache_loaded: AtomicBool,
    capabilities_cache_loaded: AtomicBool,
}

impl Default for AcpDiscoveryCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpDiscoveryCache {
    pub(crate) fn new() -> Self {
        Self {
            capabilities: Mutex::new(BTreeMap::new()),
            capabilities_persist_lock: Mutex::new(()),
            commands: Mutex::new(CommandsCacheState::default()),
            runtime_cache_loaded: AtomicBool::new(false),
            capabilities_cache_loaded: AtomicBool::new(false),
        }
    }

    pub(crate) fn cached_capabilities(&self, backend: &str) -> Option<AcpAgentCapabilities> {
        self.capabilities.lock().unwrap().get(backend).cloned()
    }

    pub(crate) fn all_cached_capabilities(&self) -> BTreeMap<String, AcpAgentCapabilities> {
        self.capabilities.lock().unwrap().clone()
    }

    /// Updates cached capabilities for `backend`, preserving previously discovered models,
    /// modes, and matching reasoning effort when a `session/load` handshake omits them.
    /// Returns `true` if the stored entry changed.
    pub(crate) fn update_capabilities(
        &self,
        backend: &str,
        mut caps: AcpAgentCapabilities,
    ) -> bool {
        let mut map = self.capabilities.lock().unwrap();
        if let Some(prev) = map.get(backend) {
            if caps.models.is_empty() && !prev.models.is_empty() {
                caps.models = prev.models.clone();
                let preserve_prev_effort = caps.current_model_id.is_none()
                    || caps
                        .current_model_id
                        .as_deref()
                        .zip(prev.current_model_id.as_deref())
                        .is_some_and(|(cur, old)| cur.trim().eq_ignore_ascii_case(old.trim()));
                if caps.current_model_id.is_none() {
                    caps.current_model_id = prev.current_model_id.clone();
                }
                if caps.current_effort.is_none() && preserve_prev_effort {
                    caps.current_effort = prev.current_effort.clone();
                }
            }
            if caps.modes.is_empty() && !prev.modes.is_empty() {
                caps.modes = prev.modes.clone();
                if caps.current_mode_id.is_none() {
                    caps.current_mode_id = prev.current_mode_id.clone();
                }
            }
            if prev == &caps {
                return false;
            }
        }
        map.insert(backend.to_owned(), caps);
        true
    }

    fn capabilities_cache_path(home: &Path) -> PathBuf {
        home.join("acp_capabilities_cache.json")
    }

    pub(crate) fn load_capabilities_once(&self, home: &Path) {
        if self.capabilities_cache_loaded.swap(true, Ordering::Relaxed) {
            return;
        }
        let path = Self::capabilities_cache_path(home);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(map) = serde_json::from_str::<BTreeMap<String, AcpAgentCapabilities>>(&raw) else {
            return;
        };
        for (k, v) in map {
            self.update_capabilities(&k, v);
        }
    }

    pub(crate) fn persist_capabilities(&self, home: &Path, durability: FsDurability) {
        let _persist_guard = self.capabilities_persist_lock.lock().unwrap();
        let snapshot = self.all_cached_capabilities();
        if snapshot.is_empty() {
            return;
        }
        let path = Self::capabilities_cache_path(home);
        if let Ok(bytes) = serde_json::to_vec(&snapshot) {
            let _ = canban_context::atomic_with_durability(&path, &bytes, durability);
        }
    }

    pub(crate) fn clear_probe_throttle(&self) {
        self.commands.lock().unwrap().runtime_last_probed_ms.clear();
    }

    pub(crate) fn mark_runtime_probed(&self, backend: &str, now_ms: u64) {
        self.commands
            .lock()
            .unwrap()
            .runtime_last_probed_ms
            .insert(backend.to_owned(), now_ms);
    }

    /// Atomically checks whether `backend` is due for a background probe under `ttl_ms`
    /// and stamps `now_ms` to claim the slot.
    pub(crate) fn try_claim_background_probe(
        &self,
        backend: &str,
        now_ms: u64,
        ttl_ms: u64,
    ) -> bool {
        let mut state = self.commands.lock().unwrap();
        if let Some(&last_ms) = state.runtime_last_probed_ms.get(backend)
            && now_ms.saturating_sub(last_ms) < ttl_ms
        {
            return false;
        }
        state
            .runtime_last_probed_ms
            .insert(backend.to_owned(), now_ms);
        true
    }

    pub(crate) fn runtime_commands(&self, raw_agent: &str) -> (Vec<BotCommandInfo>, &'static str) {
        let Some(norm_agent) = normalize_runtime_agent_key(raw_agent) else {
            return (Vec::new(), "empty");
        };
        if let Some(cmds) = self
            .commands
            .lock()
            .unwrap()
            .runtime_commands
            .get(&norm_agent)
            .cloned()
        {
            return (cmds, "runtime_cache");
        }
        (Vec::new(), "empty")
    }

    pub(crate) fn bot_or_runtime_commands(
        &self,
        resolved_bot_id: &str,
        acp_agent: &str,
    ) -> (Vec<BotCommandInfo>, &'static str) {
        let state = self.commands.lock().unwrap();
        if let Some(cmds) = state.bot_commands.get(resolved_bot_id).cloned() {
            return (cmds, "session");
        }
        if let Some(norm_agent) = normalize_runtime_agent_key(acp_agent)
            && let Some(cmds) = state.runtime_commands.get(&norm_agent).cloned()
        {
            return (cmds, "runtime_cache");
        }
        (Vec::new(), "empty")
    }

    pub(crate) fn workspace_or_runtime_commands(
        &self,
        raw_agent: &str,
        workspace_cwd: &str,
    ) -> (Vec<BotCommandInfo>, &'static str) {
        let Some(norm_agent) = normalize_runtime_agent_key(raw_agent) else {
            return (Vec::new(), "empty");
        };
        let ws_key = normalize_workspace_cwd_key(workspace_cwd);
        let state = self.commands.lock().unwrap();
        if let Some(cmds) = state
            .workspace_commands
            .get(&(norm_agent.clone(), ws_key))
            .cloned()
        {
            return (cmds, "session");
        }
        if let Some(cmds) = state.runtime_commands.get(&norm_agent).cloned() {
            return (cmds, "runtime_cache");
        }
        (Vec::new(), "empty")
    }

    fn runtime_commands_cache_path(home: &Path) -> PathBuf {
        home.join("acp_commands_cache.json")
    }

    pub(crate) fn load_runtime_commands_once(&self, home: &Path) {
        if self.runtime_cache_loaded.swap(true, Ordering::Relaxed) {
            return;
        }
        let path = Self::runtime_commands_cache_path(home);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        #[derive(serde::Deserialize)]
        struct DiskCommandsCache {
            runtimes: BTreeMap<String, Vec<BotCommandInfo>>,
            #[serde(default)]
            probed_at_ms: BTreeMap<String, u64>,
        }
        if let Ok(disk) = serde_json::from_str::<DiskCommandsCache>(&raw) {
            let mut state = self.commands.lock().unwrap();
            for (k, v) in disk.runtimes {
                if !v.is_empty() {
                    state.runtime_commands.entry(k).or_insert(v);
                }
            }
            for (k, ts) in disk.probed_at_ms {
                state.runtime_last_probed_ms.entry(k).or_insert(ts);
            }
            return;
        }
        // Backward-compatible load for legacy plain map format.
        let Ok(map) = serde_json::from_str::<BTreeMap<String, Vec<BotCommandInfo>>>(&raw) else {
            return;
        };
        let mut state = self.commands.lock().unwrap();
        for (k, v) in map {
            if !v.is_empty() {
                state.runtime_commands.entry(k).or_insert(v);
            }
        }
    }

    pub(crate) fn persist_runtime_commands(&self, home: &Path) {
        let (runtimes, probed_at_ms) = {
            let state = self.commands.lock().unwrap();
            if state.runtime_commands.is_empty() {
                return;
            }
            (
                state.runtime_commands.clone(),
                state.runtime_last_probed_ms.clone(),
            )
        };
        let payload = json!({
            "runtimes": runtimes,
            "probed_at_ms": probed_at_ms,
        });
        let path = Self::runtime_commands_cache_path(home);
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    pub(crate) fn record_workspace_commands(
        &self,
        backend_kind: AcpBackendKind,
        ws_cwd: &str,
        commands: Vec<BotCommandInfo>,
    ) -> bool {
        let key = (
            backend_kind.as_str().to_owned(),
            normalize_workspace_cwd_key(ws_cwd),
        );
        let mut state = self.commands.lock().unwrap();
        if commands.is_empty() {
            state.workspace_commands.remove(&key).is_some()
        } else {
            let prev_same = state.workspace_commands.get(&key) == Some(&commands);
            state.workspace_commands.insert(key, commands);
            !prev_same
        }
    }

    pub(crate) fn record_session_commands(
        &self,
        canonical_bot: Option<&str>,
        backend_kind: AcpBackendKind,
        commands: Vec<BotCommandInfo>,
        now_ms: u64,
    ) -> RecordedCommandsOutcome {
        let mut state = self.commands.lock().unwrap();
        let mut outcome = RecordedCommandsOutcome::default();
        if let Some(cid) = canonical_bot {
            if commands.is_empty() {
                state.bot_commands.remove(cid);
            } else {
                state.bot_commands.insert(cid.to_owned(), commands.clone());
            }
            outcome.updated_bot = true;
        }
        if !commands.is_empty() {
            let runtime_key = backend_kind.as_str().to_owned();
            state
                .runtime_last_probed_ms
                .insert(runtime_key.clone(), now_ms);
            let changed = state.runtime_commands.get(&runtime_key) != Some(&commands);
            state.runtime_commands.insert(runtime_key, commands);
            outcome.updated_runtime = changed;
        }
        outcome
    }

    pub(crate) fn invalidate_bot_commands(&self, canonical_bot_id: &str) -> bool {
        self.commands
            .lock()
            .unwrap()
            .bot_commands
            .remove(canonical_bot_id)
            .is_some()
    }

    pub(crate) fn clear_session_commands(&self) {
        let mut state = self.commands.lock().unwrap();
        state.bot_commands.clear();
        state.runtime_commands.clear();
        state.workspace_commands.clear();
    }
}

fn normalize_runtime_agent_key(raw_agent: &str) -> Option<String> {
    let trimmed = raw_agent.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        normalize_backend_kind(&trimmed)
            .map(|k| k.as_str().to_owned())
            .unwrap_or(trimmed),
    )
}

fn acp_command_to_bot_command(c: canban_acp::AcpAvailableCommand) -> BotCommandInfo {
    BotCommandInfo {
        name: c.name,
        description: c.description,
        input_hint: c.input_hint,
        kind: c.kind,
        scope: c.scope,
    }
}

fn parse_available_commands_update(update: &Value) -> Option<Vec<BotCommandInfo>> {
    canban_acp::parse_available_commands_update(update)
        .map(|cmds| cmds.into_iter().map(acp_command_to_bot_command).collect())
}

fn normalize_workspace_cwd_key(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.len() <= 1 {
        return trimmed.to_owned();
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        trimmed
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_default()
    } else {
        stripped.to_owned()
    }
}

fn merge_project_skills(
    base: Vec<BotCommandInfo>,
    discovered: Vec<BotCommandInfo>,
) -> Vec<BotCommandInfo> {
    let mut base_meta: BTreeMap<String, (Option<String>, String)> = BTreeMap::new();
    for cmd in &base {
        let key = cmd.name.to_ascii_lowercase();
        base_meta
            .entry(key)
            .or_insert_with(|| (cmd.input_hint.clone(), cmd.description.clone()));
    }

    let mut seen = BTreeSet::new();
    let mut merged = Vec::with_capacity(discovered.len() + base.len());

    // 1. Project skills discovered from the active backend's recommended skill dirs.
    for mut skill in discovered {
        let key = skill.name.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        if let Some((hint, desc)) = base_meta.get(&key) {
            if skill.input_hint.is_none() {
                skill.input_hint = hint.clone();
            }
            if skill.description.trim().is_empty() && !desc.trim().is_empty() {
                skill.description = desc.clone();
            }
        }
        if skill.kind.is_none() {
            skill.kind = Some("skill".to_owned());
        }
        skill.scope = Some("project".to_owned());
        merged.push(skill);
    }

    // 2. Session-advertised project-scoped items (e.g. Codex `skills/list` repo skills).
    for cmd in &base {
        if cmd.scope.as_deref() != Some("project") {
            continue;
        }
        let key = cmd.name.to_ascii_lowercase();
        if seen.insert(key) {
            merged.push(cmd.clone());
        }
    }

    // 3. Remaining global commands and skills preserving original order.
    for cmd in base {
        let key = cmd.name.to_ascii_lowercase();
        if seen.insert(key) {
            merged.push(cmd);
        }
    }

    merged
}

struct CommandsQuery {
    bot_id: Option<String>,
    acp_agent: String,
    runtime_only: bool,
    workspace_cwd: Option<String>,
}

impl AppServer {
    /// Returns cached ACP capabilities discovered from `initialize` and `session/new` per backend.
    pub fn acp_agent_capabilities(&self) -> BTreeMap<String, AcpAgentCapabilities> {
        if !self.acp_runtime.is_custom_transport() {
            self.acp_runtime
                .discovery
                .load_capabilities_once(&self.home);
        }
        self.acp_runtime.discovery.all_cached_capabilities()
    }

    pub(crate) fn record_acp_capabilities(
        &self,
        backend: &str,
        caps: AcpAgentCapabilities,
    ) -> bool {
        let changed = self
            .acp_runtime
            .discovery
            .update_capabilities(backend, caps);
        if changed {
            if !self.acp_runtime.is_custom_transport() {
                self.acp_runtime
                    .discovery
                    .persist_capabilities(&self.home, self.platform.fs_durability);
            }
            self.emit("acp_runtimes", None);
        }
        changed
    }

    pub(crate) fn clear_runtime_probe_throttle(&self) {
        self.acp_runtime.discovery.clear_probe_throttle();
    }

    pub(crate) fn mark_runtime_probed(&self, backend: &str) {
        self.acp_runtime
            .discovery
            .mark_runtime_probed(backend, self.now_ms());
    }

    /// Actively probes an installed ACP runtime (`initialize` + `session/new`) with bounded
    /// per-phase and total timeouts, recording discovered capabilities and any immediately
    /// buffered slash commands.
    ///
    /// Returns `Ok((capabilities_changed, discovered_models))` or `Err(reason)` so a failing
    /// backend never aborts sibling probes.
    pub(crate) async fn probe_acp_runtime_now(
        &self,
        profile_kind: canban_runtimes::AcpBackendKind,
        program_override: Option<String>,
    ) -> std::result::Result<(bool, bool), String> {
        const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
        const PROBE_INIT_TIMEOUT: Duration = Duration::from_secs(5);
        const PROBE_SESSION_NEW_TIMEOUT: Duration = Duration::from_secs(8);
        const PROBE_TOTAL_TIMEOUT: Duration = Duration::from_secs(12);

        let backend_kind = map_profile_backend(profile_kind);
        let transport = self.acp_runtime.transport();
        let mut launch_cfg = AcpLaunchConfig::new(backend_kind, self.home.clone());
        if let Some(prog) = program_override.filter(|s| !s.trim().is_empty()) {
            launch_cfg.program_override = Some(prog);
        }
        if launch_cfg.uses_pi_rpc() {
            launch_cfg.extra_args.push("--no-session".to_owned());
        }

        let probe_fut = async {
            let sess = tokio::time::timeout(PROBE_CONNECT_TIMEOUT, transport.connect(&launch_cfg))
                .await
                .map_err(|_| format!("Timed out connecting to {}", backend_kind.as_str()))?
                .map_err(|e| format!("{e:#}"))?;
            let init = tokio::time::timeout(
                PROBE_INIT_TIMEOUT,
                sess.initialize(AcpInitializeParams::default()),
            )
            .await
            .map_err(|_| format!("Timed out initializing {}", backend_kind.as_str()))?
            .map_err(|e| format!("{e:#}"))?;
            let created = tokio::time::timeout(
                PROBE_SESSION_NEW_TIMEOUT,
                sess.session_new(launch_cfg.session_new_params()),
            )
            .await
            .map_err(|_| {
                format!(
                    "Timed out starting probe session for {}",
                    backend_kind.as_str()
                )
            })?
            .map_err(|e| format!("{e:#}"))?;
            let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
            let had_models = !caps.models.is_empty();
            let changed = self.record_acp_capabilities(backend_kind.as_str(), caps);
            self.acp_runtime
                .discovery
                .mark_runtime_probed(backend_kind.as_str(), self.now_ms());
            while let Some(ev) = sess.try_next_event() {
                if let AcpEvent::SessionUpdate(upd) = ev
                    && self.maybe_record_available_commands(None, backend_kind, None, &upd.update)
                {
                    break;
                }
            }
            Ok((changed, had_models))
        };

        tokio::time::timeout(PROBE_TOTAL_TIMEOUT, probe_fut)
            .await
            .map_err(|_| format!("Timed out probing {}", backend_kind.as_str()))?
    }

    /// Returns cached slash commands & skills for an ACP runtime backend (`acp_agent`).
    pub fn runtime_available_commands(
        &self,
        raw_agent: &str,
    ) -> (Vec<BotCommandInfo>, &'static str) {
        self.acp_runtime.discovery.runtime_commands(raw_agent)
    }

    /// Returns cached slash commands & skills for `bot_id` and their source:
    /// 1. `"session"` if the bot has a per-bot `available_commands_update` cache entry,
    /// 2. `"runtime_cache"` if another session on the same `acp_agent` populated the runtime cache,
    /// 3. `"empty"` otherwise.
    pub fn bot_available_commands(&self, bot_id: &str) -> (Vec<BotCommandInfo>, &'static str) {
        let canonical = bots::canonical_bot_id(bot_id);
        let (resolved_bot_id, acp_agent) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let bot = db
                .get_bot(canonical)
                .ok()
                .flatten()
                .or_else(|| db.get_bot_by_slug(canonical).ok().flatten());
            match bot {
                Some(b) => {
                    let agent = if !b.acp_agent.trim().is_empty() {
                        b.acp_agent.trim().to_ascii_lowercase()
                    } else {
                        b.profile_id.trim().to_ascii_lowercase()
                    };
                    (b.id, agent)
                }
                None => (canonical.to_owned(), String::new()),
            }
        };
        self.acp_runtime
            .discovery
            .bot_or_runtime_commands(&resolved_bot_id, &acp_agent)
    }

    fn is_project_workspace_cwd(&self, cwd: &str) -> bool {
        let trimmed = cwd.trim();
        if trimmed.is_empty() {
            return false;
        }
        let path = Path::new(trimmed);
        path != self.home && !path.starts_with(self.home.join("bots"))
    }

    fn resolve_card_workspace_cwd(&self, db: Db<'_>, card_id: &str) -> Option<String> {
        let card = db.get::<Card>(card_id).ok()?;
        if let Some(path) = card
            .workspace
            .as_ref()
            .map(|w| w.path.trim())
            .filter(|s| !s.is_empty() && self.is_project_workspace_cwd(s))
        {
            return Some(path.to_owned());
        }
        if let Some(wt) = card
            .worktree
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && self.is_project_workspace_cwd(s))
        {
            return Some(wt.to_owned());
        }
        let project = db.get::<Project>(&card.project_id).ok()?;
        (!project.directory.trim().is_empty() && self.is_project_workspace_cwd(&project.directory))
            .then_some(project.directory)
    }

    fn resolve_merge_batch_workspace_cwd(&self, db: Db<'_>, batch_id: &str) -> Option<String> {
        let batch = db.get::<canban_types::MergeBatch>(batch_id).ok()?;
        if !batch.worktree.trim().is_empty() && self.is_project_workspace_cwd(&batch.worktree) {
            return Some(batch.worktree);
        }
        let project = db.get::<Project>(&batch.project_id).ok()?;
        (!project.directory.trim().is_empty() && self.is_project_workspace_cwd(&project.directory))
            .then_some(project.directory)
    }

    fn resolve_thread_workspace_cwd(&self, db: Db<'_>, thread: &ChatThread) -> Option<String> {
        let merge_batch_id = match &thread.owner {
            canban_bots::ThreadOwner::Resource(r) if r.kind == "merge_batch" => Some(r.id.as_str()),
            _ => thread
                .id
                .strip_prefix("thread:merge_batch:")
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        };
        if let Some(batch_id) = merge_batch_id
            && let Some(dir) = self.resolve_merge_batch_workspace_cwd(db, batch_id)
        {
            return Some(dir);
        }
        let card_id = thread
            .id
            .strip_prefix("thread:card:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(match &thread.owner {
                canban_bots::ThreadOwner::Resource(r) if r.kind == "card" => Some(r.id.as_str()),
                _ => None,
            });
        if let Some(card_id) = card_id
            && let Some(dir) = self.resolve_card_workspace_cwd(db, card_id)
        {
            return Some(dir);
        }
        let is_bot_thread = matches!(thread.owner, canban_bots::ThreadOwner::Bot { .. })
            || thread.id.starts_with("thread:bot:");
        if is_bot_thread {
            return None;
        }
        let scope_id = match &thread.owner {
            canban_bots::ThreadOwner::Resource(r) => r.scope_id.as_deref(),
            canban_bots::ThreadOwner::Bot { .. } => None,
        }
        .or(thread.scope_id.as_deref());
        if let Some(scope_id) = scope_id
            && !is_global_project_id(scope_id)
            && let Ok(project) = db.get::<Project>(scope_id)
            && !project.directory.trim().is_empty()
            && self.is_project_workspace_cwd(&project.directory)
        {
            return Some(project.directory);
        }
        None
    }

    fn resolve_commands_query(
        &self,
        p: &Value,
        default_to_main_bot: bool,
    ) -> Result<CommandsQuery> {
        let cfg = self.config();
        let explicit_agent = p
            .get("acp_agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_thread = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_project = p
            .get("project_id")
            .or_else(|| p.get("scope_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let explicit_cwd = p
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut workspace_cwd = explicit_cwd
            .filter(|c| self.is_project_workspace_cwd(c))
            .map(str::to_owned);
        let mut resolved_thread: Option<ChatThread> = None;

        if workspace_cwd.is_none() || explicit_agent.is_none() {
            let store = self.store.lock().unwrap();
            let db = store.db();
            if let Some(raw_tid) = raw_thread {
                let canonical_tid = bots::canonical_thread_id(raw_tid);
                resolved_thread = db.get_chat_thread(canonical_tid)?;
                if workspace_cwd.is_none() {
                    workspace_cwd = if let Some(ref thread) = resolved_thread {
                        self.resolve_thread_workspace_cwd(db, thread)
                    } else if let Some(card_id) = canonical_tid
                        .strip_prefix("thread:card:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.resolve_card_workspace_cwd(db, card_id)
                    } else if let Some(batch_id) = canonical_tid
                        .strip_prefix("thread:merge_batch:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.resolve_merge_batch_workspace_cwd(db, batch_id)
                    } else {
                        None
                    };
                }
            }
            if workspace_cwd.is_none()
                && let Some(pid) = raw_project
                && !is_global_project_id(pid)
                && let Ok(project) = db.get::<Project>(pid)
                && !project.directory.trim().is_empty()
                && self.is_project_workspace_cwd(&project.directory)
            {
                workspace_cwd = Some(project.directory);
            }
        }

        if let Some(raw_agent) = explicit_agent {
            let agent = crate::bots::normalize_acp_agent_from_input(raw_agent, &cfg)
                .unwrap_or_else(|| raw_agent.to_ascii_lowercase());
            return Ok(CommandsQuery {
                bot_id: None,
                acp_agent: agent,
                runtime_only: true,
                workspace_cwd,
            });
        }

        if raw_thread.is_some() {
            if let Some(thread) = resolved_thread {
                if let Some(agent) = thread
                    .acp_agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Ok(CommandsQuery {
                        bot_id: None,
                        acp_agent: agent.to_owned(),
                        runtime_only: true,
                        workspace_cwd,
                    });
                }
                let thread_bot_id = thread.bot_id.as_deref().or(match &thread.owner {
                    canban_bots::ThreadOwner::Bot { bot_id } => Some(bot_id.as_str()),
                    _ => None,
                });
                if let Some(bid) = thread_bot_id {
                    let cbid = bots::canonical_bot_id(bid);
                    let store = self.store.lock().unwrap();
                    let db = store.db();
                    if let Some(bot) = db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?) {
                        let agent = if !bot.acp_agent.trim().is_empty() {
                            bot.acp_agent
                        } else if !canban_types::is_legacy_role_id(&bot.profile_id)
                            && !bot.profile_id.trim().is_empty()
                        {
                            bot.profile_id
                        } else {
                            self.default_acp_agent()
                        };
                        return Ok(CommandsQuery {
                            bot_id: Some(bot.id),
                            acp_agent: agent,
                            runtime_only: false,
                            workspace_cwd,
                        });
                    }
                }
            }
            let fallback = self.default_acp_agent();
            return Ok(CommandsQuery {
                bot_id: None,
                acp_agent: fallback,
                runtime_only: true,
                workspace_cwd,
            });
        }

        let raw_bot = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(default_to_main_bot.then_some(canban_bots::MAIN_BOT_ID));
        if let Some(raw_id) = raw_bot {
            let canonical = bots::canonical_bot_id(raw_id);
            let store = self.store.lock().unwrap();
            let db = store.db();
            let bot = db
                .get_bot(canonical)?
                .or(db.get_bot_by_slug(canonical)?)
                .with_context(|| format!("Bot not found: {raw_id}"))?;
            let agent = if !bot.acp_agent.trim().is_empty() {
                bot.acp_agent
            } else if !canban_types::is_legacy_role_id(&bot.profile_id)
                && !bot.profile_id.trim().is_empty()
            {
                bot.profile_id
            } else {
                self.default_acp_agent()
            };
            return Ok(CommandsQuery {
                bot_id: Some(bot.id),
                acp_agent: agent,
                runtime_only: false,
                workspace_cwd,
            });
        }

        let fallback = self.default_acp_agent();
        Ok(CommandsQuery {
            bot_id: None,
            acp_agent: fallback,
            runtime_only: true,
            workspace_cwd,
        })
    }

    fn commands_list_inner(&self, p: Value, default_to_main_bot: bool) -> Result<Value> {
        let query = self.resolve_commands_query(&p, default_to_main_bot)?;
        let use_live_cache = !self.acp_runtime.is_custom_transport();
        if use_live_cache {
            self.acp_runtime
                .discovery
                .load_runtime_commands_once(&self.home);
        }
        let (commands, source) = if let Some(ref ws_cwd) = query.workspace_cwd {
            let (base_cmds, base_source) = self
                .acp_runtime
                .discovery
                .workspace_or_runtime_commands(&query.acp_agent, ws_cwd);
            let discovered = normalize_backend_kind(&query.acp_agent)
                .map(|backend| {
                    canban_acp::discover_project_skills(&backend, Path::new(ws_cwd))
                        .into_iter()
                        .map(acp_command_to_bot_command)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let has_discovered = !discovered.is_empty();
            let merged = merge_project_skills(base_cmds, discovered);
            let src = if base_source == "empty" && has_discovered {
                "workspace"
            } else {
                base_source
            };
            (merged, src)
        } else if query.runtime_only {
            self.runtime_available_commands(&query.acp_agent)
        } else if let Some(ref bid) = query.bot_id {
            self.bot_available_commands(bid)
        } else {
            self.runtime_available_commands(&query.acp_agent)
        };
        if use_live_cache {
            // Stale-while-revalidate: return cached commands immediately in 0ms, and refresh
            // in the background if this runtime hasn't been probed recently.
            self.maybe_spawn_background_commands_probe(&query.acp_agent);
        }
        let mut resp = json!({
            "acp_agent": query.acp_agent,
            "source": source,
            "commands": commands,
        });
        if let Some(bid) = query.bot_id {
            resp["bot_id"] = json!(bid);
        }
        Ok(resp)
    }

    pub(super) fn acp_commands_list_rpc(&self, p: Value) -> Result<Value> {
        self.commands_list_inner(p, false)
    }

    pub(super) fn bot_commands_list_rpc(&self, p: Value) -> Result<Value> {
        self.commands_list_inner(p, true)
    }

    pub(crate) fn maybe_spawn_background_commands_probe(&self, raw_agent: &str) {
        let Some(profile_kind) = canban_runtimes::AcpBackendKind::parse(raw_agent) else {
            return;
        };
        let backend_kind = map_profile_backend(profile_kind);
        let now_ms = self.now_ms();
        if !self.acp_runtime.discovery.try_claim_background_probe(
            backend_kind.as_str(),
            now_ms,
            COMMANDS_REFRESH_TTL_MS,
        ) {
            return;
        }
        let Some(handle) = self.workers.runtime_handle.lock().unwrap().clone() else {
            return;
        };
        let Some(server) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        handle.spawn(async move {
            let cwd = server.home.clone();
            let mut launch_cfg = AcpLaunchConfig::new(backend_kind, cwd);
            let empty_env = BTreeMap::new();
            if let Some(found) = canban_runtimes::find_acp_executable_with_runner(
                profile_kind,
                &empty_env,
                server.platform.exec_runner.as_ref(),
            ) {
                launch_cfg.program_override = Some(found.to_string_lossy().into_owned());
            }
            if launch_cfg.uses_pi_rpc() {
                launch_cfg.extra_args.push("--no-session".to_owned());
            }
            let transport = server.acp_runtime.transport();
            let Ok(sess) = transport.connect(&launch_cfg).await else {
                return;
            };
            let init_params = AcpInitializeParams::default();
            let Ok(Ok(init)) =
                tokio::time::timeout(Duration::from_secs(5), sess.initialize(init_params)).await
            else {
                return;
            };
            let Ok(Ok(created)) = tokio::time::timeout(
                Duration::from_secs(8),
                sess.session_new(launch_cfg.session_new_params()),
            )
            .await
            else {
                return;
            };
            let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
            server.record_acp_capabilities(backend_kind.as_str(), caps);
            // Wait briefly for `available_commands_update` (e.g. agy / pi-acp / codex skills/list).
            for _ in 0..8 {
                match tokio::time::timeout(Duration::from_millis(400), sess.next_event()).await {
                    Ok(Some(AcpEvent::SessionUpdate(upd))) => {
                        if server.maybe_record_available_commands(
                            None,
                            backend_kind,
                            None,
                            &upd.update,
                        ) {
                            break;
                        }
                    }
                    Ok(Some(_)) => continue,
                    _ => break,
                }
            }
        });
    }

    pub(crate) fn maybe_record_available_commands(
        &self,
        bot_id: Option<&str>,
        backend_kind: AcpBackendKind,
        workspace_cwd: Option<&str>,
        update: &Value,
    ) -> bool {
        let Some(commands) = parse_available_commands_update(update) else {
            return false;
        };
        if let Some(ws_cwd) = workspace_cwd.filter(|c| self.is_project_workspace_cwd(c)) {
            let changed = self.acp_runtime.discovery.record_workspace_commands(
                backend_kind,
                ws_cwd,
                commands,
            );
            if changed {
                self.emit("bot_commands", None);
            }
            return true;
        }
        let canonical_bot = bot_id.map(|b| bots::canonical_bot_id(b).to_owned());
        // Do not let an in-flight invalidated turn from an old runtime re-poison `bot_commands`
        // after `bot.update` switched the bot to a different `acp_agent`.
        let matched_bot = canonical_bot.as_deref().filter(|cid| {
            let store = self.store.lock().unwrap();
            store
                .db()
                .get_bot(cid)
                .ok()
                .flatten()
                .map(|b| {
                    b.acp_agent
                        .trim()
                        .eq_ignore_ascii_case(backend_kind.as_str())
                })
                .unwrap_or(true)
        });
        let outcome = self.acp_runtime.discovery.record_session_commands(
            matched_bot,
            backend_kind,
            commands,
            self.now_ms(),
        );
        if outcome.updated_runtime {
            if !self.acp_runtime.is_custom_transport() {
                self.acp_runtime
                    .discovery
                    .persist_runtime_commands(&self.home);
            }
            // Wildcard notify so any other Bot sharing this ACP runtime picks up the fresh list.
            self.emit("bot_commands", None);
        } else if outcome.updated_bot || canonical_bot.is_none() {
            self.emit("bot_commands", canonical_bot);
        }
        true
    }
}
