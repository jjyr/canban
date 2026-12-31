//! Swarm-Testing Randomized Chaos DST + Deterministic Shrinker (`chaos::shrink`):
//! - 6 focused deterministic Swarm Sub-Profiles (`ChaosSubProfile`: `DeliveryAndStorage`,
//!   `WorkflowAndSchedule`, `AuthMultiClientBlackhole`, `SessionsMentionReclaimClock`,
//!   `BundleGitHubPartition`, `FullMix`) selected deterministically from `seed` and preserved
//!   verbatim by `chaos::shrink`.
//! - Decomposed by domain ownership across:
//!   - [`profile`]: typed [`ChaosProfile`] (`TopologyMode`, `DurabilityMode`, `FaultFlags`,
//!     `FeatureFlags`), materialized [`ChaosStep`]/[`ChaosOp`] generator, and generic shrinker.
//!   - [`faults`]: [`FaultState`] with explicit [`AuthSessionState`] & [`ArchiveProjectState`]
//!     state machines, stream/storage/herdr/network/clock faults, dual-write failpoints & bundles.
//!   - [`workflow_delivery`]: [`WorkflowDeliveryState`], worktree delivery batches, review/PR,
//!     GitHub sync/polling, cron schedules, and interactive agent sessions.
//!   - [`web_client`]: full-stack [`ChaosWebClient`] (`WebClientEngine`) participant.

mod faults;
mod profile;
mod web_client;
mod workflow_delivery;

pub use profile::{
    ChaosFault, ChaosFeature, ChaosOp, ChaosProfile, ChaosStep, ChaosSubProfile, DurabilityMode,
    FaultFlags, FeatureFlags, GreyFaultKind, ShrinkReport, TopologyMode, WebChaosOp,
    error_class_fingerprint, generate_ops, profile_name, shrink_ops,
};

use self::{
    faults::FaultState, profile::EditorInteraction, web_client::ChaosWebClient,
    workflow_delivery::WorkflowDeliveryState,
};
use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{FsDurability, PRIMARY_CLIENT, SimWorld, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, bail, ensure};
use canban_types::{EnvEntryMeta, SyncAction, SyncItemState, unqualified_entity_id};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

pub(super) const SECONDARY_CLIENT: &str = "ui-client-2";
pub(super) const RPC_READ_TIMEOUT_MS: u64 =
    canban_transport::DEFAULT_RPC_READ_TIMEOUT.as_millis() as u64;
pub(super) const GH_REPO: &str = "acme/canban-sim";
pub(super) const WEB_CHAOS_THEMES: [&str; 6] = [
    "canban",
    "dracula",
    "nord",
    "gruvbox",
    "tokyo-night",
    "one-dark",
];

/// Operation domain used to scope expected domain precondition/race errors in Chaos DST.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChaosOpDomain {
    Card,
    Comment,
    Terminal,
    Workflow,
    DeliveryWorktree,
    ReviewPr,
    GitHubSync,
    Schedule,
    AgentSession,
    Draft,
    Subscription,
    ProjectBundle,
    PromptSnippet,
    Autopilot,
    EnvAndMisc,
    AuthAndWeb,
    StreamProbe,
    StorageProbe,
}

/// Active operational fault conditions that plausibly explain operational errors for a call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ChaosActiveFaults {
    pub(super) transport: bool,
    pub(super) auth: bool,
    pub(super) storage: bool,
    pub(super) failpoint: bool,
    pub(super) herdr: bool,
    pub(super) github: bool,
}

impl ChaosActiveFaults {
    pub(super) const fn transport() -> Self {
        Self {
            transport: true,
            auth: false,
            storage: false,
            failpoint: false,
            herdr: false,
            github: false,
        }
    }

    pub(super) const fn auth() -> Self {
        Self {
            transport: false,
            auth: true,
            storage: false,
            failpoint: false,
            herdr: false,
            github: false,
        }
    }

    pub(super) const fn storage() -> Self {
        Self {
            transport: false,
            auth: false,
            storage: true,
            failpoint: false,
            herdr: false,
            github: false,
        }
    }

    pub(super) const fn failpoint() -> Self {
        Self {
            transport: false,
            auth: false,
            storage: false,
            failpoint: true,
            herdr: false,
            github: false,
        }
    }

    pub(super) const fn herdr() -> Self {
        Self {
            transport: false,
            auth: false,
            storage: false,
            failpoint: false,
            herdr: true,
            github: false,
        }
    }

    pub(super) const fn github() -> Self {
        Self {
            transport: false,
            auth: false,
            storage: false,
            failpoint: false,
            herdr: false,
            github: true,
        }
    }

    pub(super) const fn union(self, other: Self) -> Self {
        Self {
            transport: self.transport || other.transport,
            auth: self.auth || other.auth,
            storage: self.storage || other.storage,
            failpoint: self.failpoint || other.failpoint,
            herdr: self.herdr || other.herdr,
            github: self.github || other.github,
        }
    }
}

/// Structured classification result for an accepted Chaos DST error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChaosErrClass {
    OperationalTransport,
    OperationalAuth,
    OperationalStorage,
    OperationalFailpoint,
    OperationalHerdr,
    OperationalGitHub,
    DomainPrecondition,
}

impl ChaosErrClass {
    pub(super) const fn coverage_key(self) -> &'static str {
        match self {
            Self::OperationalTransport => "chaos.err_classified.transport",
            Self::OperationalAuth => "chaos.err_classified.auth",
            Self::OperationalStorage => "chaos.err_classified.storage",
            Self::OperationalFailpoint => "chaos.err_classified.failpoint",
            Self::OperationalHerdr => "chaos.err_classified.herdr",
            Self::OperationalGitHub => "chaos.err_classified.github",
            Self::DomainPrecondition => "chaos.err_classified.domain",
        }
    }
}

/// Context for classifying a Chaos DST error against active faults and op-specific domain rules.
#[derive(Clone, Copy, Debug)]
pub(super) struct ChaosErrContext<'a> {
    pub(super) op: &'a str,
    pub(super) domain: ChaosOpDomain,
    pub(super) faults: ChaosActiveFaults,
}

/// Target and fault-tolerance specification for a single [`ChaosRunner::check_chaos_err`] call.
#[derive(Clone, Copy, Debug)]
pub(super) struct ChaosErrCheck<'a> {
    pub(super) op: &'a str,
    pub(super) domain: ChaosOpDomain,
    pub(super) client_id: Option<&'a str>,
    pub(super) target_host: Option<&'a str>,
    pub(super) extra: ChaosActiveFaults,
}

fn contains_any(msg: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| msg.contains(needle))
}

fn matches_failpoint_err(msg: &str) -> bool {
    contains_any(
        msg,
        &[
            "failpoint",
            "outbox.mid_write_truncate",
            "herdr.after_terminal_run_before_db_commit",
            "herdr.after_send_before_db_commit",
            "github.after_pr_write_before_db_commit",
            "git.after_push_before_batch_finalize",
        ],
    )
}

fn matches_storage_err(msg: &str) -> bool {
    contains_any(
        msg,
        &[
            "sqlite_busy",
            "database is locked",
            "sqlite_ioerr",
            "disk i/o error",
        ],
    )
}

fn matches_auth_err(msg: &str) -> bool {
    contains_any(
        msg,
        &[
            "auth_failed",
            "revoked",
            "unauthorized",
            "re-authentication",
            "401",
        ],
    )
}

fn matches_github_err(msg: &str) -> bool {
    contains_any(
        msg,
        &[
            "simulated github",
            "github http 403",
            "github http 409",
            "github http 422",
            "github http 429",
            "github http 500",
            "github http 503",
            "http 403",
            "http 409",
            "http 422",
            "http 429",
            "http 500",
            "http 503",
            "rate limit",
            "github api rate limit",
        ],
    )
}

fn matches_herdr_err(msg: &str) -> bool {
    contains_any(
        msg,
        &[
            "simulated herdr",
            "herdr core is offline",
            "herdr core went offline",
            "herdr core is unavailable",
            "original herdr core is unavailable",
            "herdr terminal.get:",
            "herdr terminal.read:",
            "herdr terminal.send:",
            "herdr terminal.kill:",
            "herdr terminal.run:",
            "herdr is offline",
            "herdr offline",
            "herdr unavailable",
            "terminal has no core binding",
            "terminal has no runtime binding",
            "terminal has no card agent run",
            "agent has no terminal",
            "caller terminal",
            "caller runtime",
            "caller directory",
            "simulated_pty_lost",
            "terminal finished",
            "not live",
            "no live",
            "live terminal",
        ],
    )
}

fn matches_transport_err(msg: &str) -> bool {
    contains_any(
        msg,
        &[
            "remote host is offline",
            "is currently unavailable (",
            "appserver unavailable;",
            "(connecting",
            "(reconnecting",
            "network partition",
            "host disconnected",
            "not connected to",
            "connection refused",
            "connection reset",
            "connection closed",
            "connection aborted",
            "connection lost",
            "timed out connecting to",
            "ms virtual time",
            "timed out sending rpc request to",
            "timed out waiting for rpc reply to",
            "timed out waiting for multiplexed rpc reply to",
            "broken pipe",
            "reset by peer",
            "unexpected eof",
            "early eof",
            "unreachable",
            "not reachable",
            "transport closed",
            "connection is closed",
            "closed multiplexed rpc stream",
            "requires a connection to the remote host",
            "stream closed",
            "channel closed",
            "socket closed",
            "peer closed",
            "yamux",
            "cursor_stale",
        ],
    )
}

fn matches_domain_err(domain: ChaosOpDomain, msg: &str) -> bool {
    match domain {
        ChaosOpDomain::Card => contains_any(
            msg,
            &[
                "revision",
                "stale",
                "conflict",
                "archived or removed",
                "is archived",
                "restore the card before",
                "restore the task before",
                "resolved cards do not",
                "resolved cards cannot",
                "cannot be reopened",
                "drop target changed",
                "placed before itself",
                "unknown card",
                "card not found",
                "unknown project",
                "project not found",
                "already archived",
                "already resolved",
                "not resolved",
            ],
        ),
        ChaosOpDomain::Comment => contains_any(
            msg,
            &[
                "revision",
                "stale",
                "conflict",
                "archived or removed",
                "is archived",
                "restore the card before",
                "restore the task before",
                "unknown card",
                "card not found",
                "unknown project",
                "project not found",
                "already replied",
                "end the previous agent",
                "already has an active",
            ],
        ),
        ChaosOpDomain::Terminal => contains_any(
            msg,
            &[
                "unknown terminal",
                "terminal not found",
                "unknown project",
                "project not found",
                "project is archived",
                "already ended",
                "already stopped",
                "already closed",
                "terminal finished",
            ],
        ),
        ChaosOpDomain::Workflow => contains_any(
            msg,
            &[
                "unknown workflow",
                "resolved cards do not",
                "resolved tasks do not need a new review",
                "cannot run workflow on a resolved card",
                "cannot run workflow while card is waiting",
                "cannot run workflow on an archived",
                "card already has an active workflow",
                "workflow source",
                "unknown card",
                "card not found",
                "unknown terminal",
                "terminal not found",
                "unknown project",
                "project not found",
                "already active",
                "already has an active",
                "already running",
                "already completed",
                "already stopped",
                "already ended",
                "not active",
                "not waiting",
                "workflow run is not",
                "revision",
                "stale",
                "conflict",
                "archived or removed",
                "is archived",
                "restore the card before",
                "restore the task before",
                "resolve the existing human decision",
                "human review must be approved",
                "resolve the existing pr delivery",
                "end the previous agent",
                "terminal finished",
                "not a manual",
                "no manual workflow",
                "manual workflow",
                "queued workflow",
                "cannot trigger",
                "thread not found",
                "not project-scoped",
                "project is archived",
            ],
        ),
        ChaosOpDomain::DeliveryWorktree => contains_any(
            msg,
            &[
                "batch is not",
                "batch test command",
                "already completed",
                "already merged",
                "already exists",
                "no worktree",
                "worktree not found",
                "unknown worktree",
                "worktree already exists",
                "worktree is dirty",
                "cherry-pick",
                "unresolved",
                "merge conflict",
                "nothing to merge",
                "no commits",
                "unknown project",
                "project not found",
            ],
        ),
        ChaosOpDomain::ReviewPr => contains_any(
            msg,
            &[
                "review_already_running",
                "review_concurrency_limit",
                "review_blocked_task_active",
                "review is stale",
                "merge unavailable",
                "no commits",
                "nothing to merge",
                "no worktree",
                "worktree not found",
                "has no branch",
                "not linked",
                "already merged",
                "already exists",
                "already has an active",
                "already running",
                "resolve the existing human decision",
                "human review must be approved",
                "resolve the existing pr delivery",
                "archived or removed",
                "is archived",
                "restore the card before",
                "restore the task before",
                "resolved tasks do not need a new review",
                "revision",
                "stale",
                "conflict",
                "unknown card",
                "card not found",
                "pull request already exists",
                "no pull request",
                "pull request is not",
                "pull request is already",
                "not mergeable",
                "live terminal",
                "end the previous agent",
            ],
        ),
        ChaosOpDomain::GitHubSync => contains_any(
            msg,
            &[
                "unknown project",
                "project not found",
                "project is archived",
                "not linked",
                "paused",
                "already syncing",
            ],
        ),
        ChaosOpDomain::Schedule => contains_any(
            msg,
            &[
                "schedule is disabled",
                "unknown schedule",
                "schedule not found",
                "unknown workflow",
                "unknown project",
                "project not found",
                "already running",
                "already active",
            ],
        ),
        ChaosOpDomain::AgentSession => contains_any(
            msg,
            &[
                "already active",
                "already has an active",
                "already running",
                "already adopted",
                "end the previous agent",
                "provider conversation changed",
                "archived or removed",
                "is archived",
                "restore the card before",
                "restore the task before",
                "unknown card",
                "card not found",
            ],
        ),
        ChaosOpDomain::Draft => contains_any(
            msg,
            &[
                "draft_conflict",
                "revision",
                "stale",
                "conflict",
                "unknown project",
                "project not found",
            ],
        ),
        ChaosOpDomain::Subscription => contains_any(
            msg,
            &[
                "only failed deliveries can be retried",
                "only pending",
                "not retryable",
                "unknown subscription",
                "subscription not found",
                "delivery not found",
                "unknown card",
                "card not found",
                "archived or removed",
                "already acked",
            ],
        ),
        ChaosOpDomain::ProjectBundle => contains_any(
            msg,
            &[
                "already exists",
                "already archived",
                "not archived",
                "project is archived",
                "unknown project",
                "project not found",
                "duplicate",
            ],
        ),
        ChaosOpDomain::PromptSnippet => contains_any(
            msg,
            &[
                "not found",
                "unknown project",
                "project not found",
                "revision",
                "conflict",
                "stale",
                "snippet limit",
                "project_id is required",
                "archived",
            ],
        ),
        ChaosOpDomain::Autopilot => contains_any(
            msg,
            &[
                "not configured",
                "unknown project",
                "project not found",
                "revision",
                "conflict",
                "stale",
                "archived",
                "already",
            ],
        ),
        ChaosOpDomain::EnvAndMisc => contains_any(msg, &["unknown project", "project not found"]),
        ChaosOpDomain::AuthAndWeb => contains_any(
            msg,
            &[
                "unknown device",
                "device not found",
                "unknown session",
                "session not found",
                "already revoked",
                "not found",
            ],
        ),
        ChaosOpDomain::StreamProbe => contains_any(
            msg,
            &[
                "archived or removed",
                "is archived",
                "unknown card",
                "card not found",
                "unknown project",
                "project not found",
            ],
        ),
        ChaosOpDomain::StorageProbe => contains_any(
            msg,
            &[
                "draft_conflict",
                "revision",
                "stale",
                "conflict",
                "archived or removed",
                "is archived",
                "unknown card",
                "card not found",
                "unknown project",
                "project not found",
            ],
        ),
    }
}

pub(super) fn classify_chaos_err(ctx: &ChaosErrContext<'_>, msg: &str) -> Option<ChaosErrClass> {
    if ctx.faults.failpoint && matches_failpoint_err(msg) {
        return Some(ChaosErrClass::OperationalFailpoint);
    }
    if ctx.faults.storage && matches_storage_err(msg) {
        return Some(ChaosErrClass::OperationalStorage);
    }
    if ctx.faults.auth && matches_auth_err(msg) {
        return Some(ChaosErrClass::OperationalAuth);
    }
    if ctx.faults.github && matches_github_err(msg) {
        return Some(ChaosErrClass::OperationalGitHub);
    }
    if ctx.faults.herdr && matches_herdr_err(msg) {
        return Some(ChaosErrClass::OperationalHerdr);
    }
    if ctx.faults.transport && matches_transport_err(msg) {
        return Some(ChaosErrClass::OperationalTransport);
    }
    if matches_domain_err(ctx.domain, msg) {
        return Some(ChaosErrClass::DomainPrecondition);
    }
    None
}

pub(super) fn check_expected_chaos_err_ctx(
    world: Option<&SimWorld>,
    ctx: &ChaosErrContext<'_>,
    res: Result<Value>,
) -> Result<Option<Value>> {
    match res {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            let msg = format!("{err:#}").to_ascii_lowercase();
            if let Some(class) = classify_chaos_err(ctx, &msg) {
                if let Some(w) = world {
                    w.hit(class.coverage_key());
                }
                Ok(None)
            } else {
                bail!(
                    "Unexpected non-operational error during chaos op `{}` (domain={:?}, active_faults={:?}): {err:#}",
                    ctx.op,
                    ctx.domain,
                    ctx.faults
                );
            }
        }
    }
}

/// Compatibility wrapper used by `web_client` (`web.pair.create` / `web.session.revoke`).
pub(super) fn check_expected_chaos_err(op: &str, res: Result<Value>) -> Result<Option<Value>> {
    let ctx = ChaosErrContext {
        op,
        domain: ChaosOpDomain::AuthAndWeb,
        faults: ChaosActiveFaults::transport().union(ChaosActiveFaults::auth()),
    };
    check_expected_chaos_err_ctx(None, &ctx, res)
}

/// Run the randomized Chaos DST scenario for `(seed, ops)`.
pub fn run(seed: u64, ops: usize) -> Result<u64> {
    let (profile, generated) = generate_ops(seed, ops);
    run_ops(seed, &profile, &generated)
}

fn comment_snapshot(snapshot: &canban_types::Snapshot, id: &str) -> canban_types::Snapshot {
    let mut frame = canban_types::Snapshot::default();
    if let Some(card) = snapshot.cards.iter().find(|c| c.id == id) {
        frame.projects.extend(
            snapshot
                .projects
                .iter()
                .filter(|p| p.id == card.project_id)
                .cloned(),
        );
        frame.cards.push(card.clone());
        if let Some(summary) = snapshot.card_summaries.get(id) {
            frame.card_summaries.insert(id.to_owned(), summary.clone());
        }
        frame.client.record_entity_host(id, snapshot.card_host(id));
    }
    frame
        .client
        .host_summaries
        .clone_from(&snapshot.client.host_summaries);
    frame
}

/// Core Kanban/Card/Terminal/Env/Draft/Subscription state owned by [`ChaosRunner`].
struct ChaosCoreState {
    all_hosts: Vec<String>,
    remotes: Vec<String>,
    host_projects: Vec<(String, String)>,
    cards: Vec<TrackedCard>,
    shell_terms: Vec<(String, String, String)>,
    archived_cards: BTreeSet<String>,
    draft_revs: BTreeMap<(String, String), u64>,
    tracked_subs: Vec<(String, String, String)>,
    tracked_snippets: Vec<(String, String, u64)>,
    tracked_queued_wf_threads: Vec<String>,
    pub(super) tracked_autopilot_projects: BTreeSet<(String, String)>,
    env_secret_saved_count: u32,
}

/// Orchestrates a single Chaos DST execution across its cohesive domain sub-owners:
/// [`ChaosCoreState`], [`FaultState`], and [`WorkflowDeliveryState`].
struct ChaosRunner<'a> {
    seed: u64,
    profile: &'a ChaosProfile,
    oracle: InvariantOracle,
    core: ChaosCoreState,
    faults: FaultState,
    wf: WorkflowDeliveryState,
    /// Per-seed Swarm `ReadCache` instance configured with `profile.read_cache_budget_bytes`
    /// and fed live read responses (`card.list`, `timeline.list`) to verify eviction/budget bounds.
    swarm_read_cache: canban_ui::web_sync::WebSyncEngine,
    /// Last virtual-time (ms) partition/heal transition per remote host, enforcing
    /// `profile.partition_stability_ms` and `profile.unpartition_stability_ms`.
    partition_state_changed_ms: BTreeMap<String, u64>,
}

impl<'a> ChaosRunner<'a> {
    fn setup(world: &mut SimWorld, seed: u64, profile: &'a ChaosProfile) -> Result<Self> {
        let mut oracle = InvariantOracle::default();
        let all_hosts = profile.hosts();
        let remotes = profile.remote_hosts.clone();
        let wf_host = "remote-a".to_owned();
        let mut wf_dir = String::new();
        let needs_git_repo = profile.has_feature(ChaosFeature::WorktreeDelivery)
            || profile.has_feature(ChaosFeature::ReviewPr);

        // Create one active project per host in deterministic order.
        let mut host_projects: Vec<(String, String)> = Vec::new();
        for host in &all_hosts {
            let dir = world.project_dir(&format!("chaos-{host}"))?;
            if host == &wf_host {
                wf_dir = dir.clone();
                WorkflowDeliveryState::configure_wf_git_repo(world, profile, seed, &wf_host, &dir);
            }
            let mut create_params = json!({
                "host_id": host,
                "name": format!("Chaos {host}"),
                "directory": dir,
            });
            if host == &wf_host && needs_git_repo {
                create_params["target_branch"] = json!("main");
            }
            let p = world.client_call("project.create", create_params, None)?;
            let pid = p["id"].as_str().unwrap().to_owned();
            let _ = world.client_call(
                "scheduler.configure",
                json!({ "max_agents": profile.max_agents, "idle_minutes": 1 }),
                Some(&pid),
            )?;
            host_projects.push((host.clone(), pid));
        }

        let mut wf = WorkflowDeliveryState::setup(
            world,
            profile,
            wf_host.clone(),
            wf_dir,
            &host_projects,
            &remotes,
        )?;
        let faults = FaultState::setup(world, &mut oracle, profile, seed, &all_hosts, &remotes)?;
        wf.setup_github(world, profile)?;

        // Seed 1 initial card per host (2 on `wf_host` in delivery/review profiles) so early ops
        // always have targets without risking exhausting the last active card.
        let mut cards: Vec<TrackedCard> = Vec::new();
        for (idx, (host, pid)) in host_projects.iter().enumerate() {
            let seed_count = if host == &wf_host && needs_git_repo {
                2
            } else {
                1
            };
            for sub in 0..seed_count {
                let c = world.client_call(
                    "card.create",
                    canban_ui::with_ui_projection(
                        "card.create",
                        json!({
                            "project_id": pid,
                            "title": format!("Seed Card {idx}-{sub}"),
                            "body": "initial",
                        }),
                    ),
                    Some(pid),
                )?;
                let cid = c["id"].as_str().unwrap().to_owned();
                oracle.observe_write_receipt(PRIMARY_CLIENT, host, &c)?;
                oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.create", host, &c);
                oracle.record_committed_card(
                    server_key(host),
                    &cid,
                    pid,
                    c["revision"].as_u64().unwrap_or(1),
                );
                cards.push(TrackedCard {
                    host: host.clone(),
                    pid: pid.clone(),
                    cid,
                    creator: PRIMARY_CLIENT,
                    shared: true,
                });
            }
        }

        // Seed one real project-scoped sentinel secret so the online secret-leak scanner
        // actively guards every chaos seed (desktop and mobile) against transient plaintext leaks.
        if let Some((host, pid)) = host_projects.first() {
            let sentinel = format!("sk-chaos-sentinel-{seed}");
            oracle.track_secret(sentinel.clone());
            let env_res = world.client_call(
                "env.save",
                json!({
                    "scope": "project",
                    "target_id": pid,
                    "entries": {
                        "CHAOS_SENTINEL_SECRET": {
                            "kind": "secret",
                            "value": sentinel,
                        }
                    },
                }),
                Some(pid),
            )?;
            oracle.record_ui_write_receipt(PRIMARY_CLIENT, "env.save", host, &env_res);
        }

        world.advance(Duration::from_millis(200))?;
        oracle.check_step_invariants(world)?;

        Ok(Self {
            seed,
            profile,
            oracle,
            core: ChaosCoreState {
                all_hosts,
                remotes,
                host_projects,
                cards,
                shell_terms: Vec::new(),
                archived_cards: BTreeSet::new(),
                draft_revs: BTreeMap::new(),
                tracked_subs: Vec::new(),
                tracked_snippets: Vec::new(),
                tracked_queued_wf_threads: Vec::new(),
                tracked_autopilot_projects: BTreeSet::new(),
                env_secret_saved_count: 0,
            },
            faults,
            wf,
            swarm_read_cache: canban_ui::web_sync::WebSyncEngine::with_cache_budget(
                profile.read_cache_budget_bytes,
            ),
            partition_state_changed_ms: BTreeMap::new(),
        })
    }

    pub(super) fn active_faults_for(
        &self,
        world: &SimWorld,
        client_id: Option<&str>,
        target_host: Option<&str>,
        domain: ChaosOpDomain,
        extra: ChaosActiveFaults,
    ) -> ChaosActiveFaults {
        let stream_fault_on = |h: &str| {
            world.stream_fault_policy().effective_config(Some(h))
                != crate::net::StreamFaultConfig::default()
        };
        let transport = extra.transport
            || self.within_connectivity_grace(world)
            || match (client_id, target_host) {
                (Some(cid), Some(host)) => {
                    world.client_named(cid).is_none()
                        || world.server(server_key(host)).is_none()
                        || !host_is_connected(world, cid, host)
                        || (host != "local"
                            && (self.faults.partitioned_remotes.contains(host)
                                || world.link_has_active_net_fault(cid, server_key(host))
                                || self.profile.has_base_fail_rate()
                                || stream_fault_on(host)))
                }
                (Some(cid), None) => {
                    world.client_named(cid).is_none()
                        || !self.faults.partitioned_remotes.is_empty()
                        || self.profile.has_base_fail_rate()
                        || self.core.all_hosts.iter().any(|h| {
                            world.server(server_key(h)).is_none()
                                || !host_is_connected(world, cid, h)
                                || world.link_has_active_net_fault(cid, server_key(h))
                                || stream_fault_on(h)
                        })
                }
                (None, Some(host)) => world.server(server_key(host)).is_none(),
                (None, None) => false,
            };

        let auth = extra.auth
            || match target_host {
                Some(host) => self.faults.auth.is_host_revoked(host),
                None => self.faults.auth.is_revoked(),
            };

        let herdr = extra.herdr
            || match target_host {
                Some(host) => self.faults.offline_herdr_hosts.contains(host),
                None => !self.faults.offline_herdr_hosts.is_empty(),
            }
            || (matches!(
                domain,
                ChaosOpDomain::Terminal
                    | ChaosOpDomain::Workflow
                    | ChaosOpDomain::ReviewPr
                    | ChaosOpDomain::AgentSession
                    | ChaosOpDomain::Comment
            ) && self.profile.has_fault(ChaosFault::Herdr));

        let github = extra.github
            || (matches!(domain, ChaosOpDomain::GitHubSync | ChaosOpDomain::ReviewPr)
                && (self.profile.has_fault(ChaosFault::GitHub)
                    || world
                        .server(server_key(&self.wf.gh_host))
                        .is_some_and(|s| s.github_rate_limit_blocked_until(s.now_ms()).is_some())));

        ChaosActiveFaults {
            transport,
            auth,
            storage: extra.storage,
            failpoint: extra.failpoint,
            herdr,
            github,
        }
    }

    pub(super) fn check_chaos_err(
        &self,
        res: Result<Value>,
        world: &SimWorld,
        check: ChaosErrCheck<'_>,
    ) -> Result<Option<Value>> {
        match res {
            Ok(val) => Ok(Some(val)),
            Err(err) => {
                let faults = self.active_faults_for(
                    world,
                    check.client_id,
                    check.target_host,
                    check.domain,
                    check.extra,
                );
                let ctx = ChaosErrContext {
                    op: check.op,
                    domain: check.domain,
                    faults,
                };
                check_expected_chaos_err_ctx(Some(world), &ctx, Err(err))
            }
        }
    }

    /// Bounded virtual-time reconnect window after a connectivity-affecting op ran.
    fn within_connectivity_grace(&self, world: &SimWorld) -> bool {
        const GRACE_MS: u64 = 2 * RPC_READ_TIMEOUT_MS + 30_000;
        self.faults
            .last_conn_fault_ms
            .is_some_and(|t| world.now_ms().saturating_sub(t) <= GRACE_MS)
    }

    /// Counts currently active persistent concurrent fault conditions across the cluster
    /// for `FaultAtlas`-style bounded concurrent fault budgeting (`profile.max_concurrent_faults`).
    fn active_concurrent_faults(&self, world: &SimWorld) -> usize {
        let baseline_stream = crate::net::StreamFaultConfig {
            extra_read_latency_ms: if self.profile.sub_profile == ChaosSubProfile::ContinuousSwarm {
                self.profile.wan_asym_read_ms
            } else {
                0
            },
            ..crate::net::StreamFaultConfig::default()
        };
        let active_stream_faults = self
            .core
            .remotes
            .iter()
            .filter(|r| {
                let cur = world.stream_fault_policy().effective_config(Some(r));
                cur != crate::net::StreamFaultConfig::default() && cur != baseline_stream
            })
            .count();
        self.faults
            .partitioned_remotes
            .len()
            .saturating_add(self.faults.offline_herdr_hosts.len())
            .saturating_add(usize::from(self.faults.auth.is_revoked()))
            .saturating_add(active_stream_faults)
    }

    fn dispatch_op(&mut self, world: &mut SimWorld, step_idx: usize, op: &ChaosOp) -> Result<()> {
        // Enforce TigerBeetle `vopr.zig`-style partition/unpartition stability windows so
        // remote links hold partitioned or healthy state long enough for real sync/recovery
        // transitions instead of degenerate back-to-back coin-flips.
        let mut partition_transition_target: Option<String> = None;
        if let ChaosOp::NetworkFault {
            remote_idx,
            kind,
            second_client,
        } = op
            && !self.core.remotes.is_empty()
            && !(*second_client && self.profile.has_feature(ChaosFeature::MultiClient))
        {
            let target = self.core.remotes[*remote_idx % self.core.remotes.len()].clone();
            let now_ms = world.now_ms();
            let is_partitioned = self.faults.partitioned_remotes.contains(&target);
            match kind {
                0 | 1 if !is_partitioned => {
                    if let Some(&last_ms) = self.partition_state_changed_ms.get(&target)
                        && now_ms.saturating_sub(last_ms) < self.profile.unpartition_stability_ms
                    {
                        world.hit("chaos.swarm_stability_window_enforced");
                        return Ok(());
                    }
                    if self.active_concurrent_faults(world) >= self.profile.max_concurrent_faults {
                        world.hit("chaos.swarm_fault_budget_throttled");
                        return Ok(());
                    }
                    partition_transition_target = Some(target);
                }
                2 | 3 if is_partitioned => {
                    if let Some(&last_ms) = self.partition_state_changed_ms.get(&target)
                        && now_ms.saturating_sub(last_ms) < self.profile.partition_stability_ms
                    {
                        world.hit("chaos.swarm_stability_window_enforced");
                        return Ok(());
                    }
                    partition_transition_target = Some(target);
                }
                _ => {}
            }
        }

        // Enforce per-seed `FaultAtlas`-style bounded concurrent fault budget on additive
        // host-disrupting faults so seeds stay in the hardest survivable zone without
        // trivially knocking out every host simultaneously.
        let is_additive_host_fault = matches!(
            op,
            ChaosOp::CrashAndBounceServer { .. }
                | ChaosOp::RemoteHostReboot { .. }
                | ChaosOp::HostFreeze { .. }
        );
        if is_additive_host_fault
            && self.active_concurrent_faults(world) >= self.profile.max_concurrent_faults
        {
            world.hit("chaos.swarm_fault_budget_throttled");
            return Ok(());
        }

        let connectivity_op = matches!(
            op,
            ChaosOp::NetworkFault { .. }
                | ChaosOp::CrashAndBounceServer { .. }
                | ChaosOp::RemoteHostReboot { .. }
                | ChaosOp::BounceClient { .. }
                | ChaosOp::StreamFault { .. }
                | ChaosOp::GreyFault {
                    kind: GreyFaultKind::CellularBandwidthCap | GreyFaultKind::TransientPathClog,
                    ..
                }
                | ChaosOp::HalfOpenBlackhole { .. }
                | ChaosOp::HostFreeze { .. }
                | ChaosOp::AuthRevokeRecover { .. }
                | ChaosOp::DualWriteFailpoint { .. }
                | ChaosOp::ApiOrSchemaUpgrade { .. }
        );
        if connectivity_op {
            self.faults.last_conn_fault_ms = Some(world.now_ms());
        }
        let res = self.dispatch_op_inner(world, step_idx, op);
        if let Some(target) = partition_transition_target {
            self.partition_state_changed_ms
                .insert(target, world.now_ms());
        }
        if connectivity_op {
            self.faults.last_conn_fault_ms = Some(world.now_ms());
        }
        res
    }

    fn dispatch_op_inner(
        &mut self,
        world: &mut SimWorld,
        step_idx: usize,
        op: &ChaosOp,
    ) -> Result<()> {
        match op {
            ChaosOp::HerdrFault { .. }
            | ChaosOp::NetworkFault { .. }
            | ChaosOp::CrashAndBounceServer { .. }
            | ChaosOp::RemoteHostReboot { .. }
            | ChaosOp::BounceClient { .. }
            | ChaosOp::AdvanceTime { .. }
            | ChaosOp::ClockFault { .. }
            | ChaosOp::StreamFault { .. }
            | ChaosOp::AuthRevokeRecover { .. }
            | ChaosOp::ProjectArchiveRestore { .. }
            | ChaosOp::StorageFault { .. }
            | ChaosOp::GreyFault { .. }
            | ChaosOp::HalfOpenBlackhole { .. }
            | ChaosOp::HostFreeze { .. }
            | ChaosOp::ProjectBundleOp { .. }
            | ChaosOp::DualWriteFailpoint { .. } => self.exec_fault_op(world, op),

            ChaosOp::StartWorkflow { .. }
            | ChaosOp::DecideWorkflow { .. }
            | ChaosOp::StopWorkflow { .. }
            | ChaosOp::ReportExecution { .. }
            | ChaosOp::GitHubUpsertAndSync { .. }
            | ChaosOp::ScheduleOp { .. }
            | ChaosOp::WorktreeDeliveryOp { .. }
            | ChaosOp::AgentSessionOp { .. }
            | ChaosOp::WorkflowHotUpdate { .. }
            | ChaosOp::ReviewAndPrOp { .. }
            | ChaosOp::GitHubPollingOp { .. }
            | ChaosOp::ApiOrSchemaUpgrade { .. } => {
                self.exec_workflow_delivery_op(world, step_idx, op)
            }

            _ => self.exec_core_op(world, op),
        }
    }

    fn exec_core_op(&mut self, world: &mut SimWorld, op: &ChaosOp) -> Result<()> {
        let seed = self.seed;
        let stages = ["backlog", "develop", "review"];
        match op {
            ChaosOp::CreateCard { host_idx, tag } => {
                let (host, pid) =
                    &self.core.host_projects[*host_idx % self.core.host_projects.len()];
                let rkey = format!("chaos-card-{seed}-{tag}");
                let card_title = format!("Chaos Card #{tag}");
                if let Some(res) = self.check_chaos_err(
                    world.client_call(
                        "card.create",
                        canban_ui::with_ui_projection(
                            "card.create",
                            json!({
                                "project_id": pid,
                                "title": card_title,
                                "body": format!("seed-{seed}-tag-{tag}"),
                                "request_key": rkey,
                            }),
                        ),
                        Some(pid),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "card.create",
                        domain: ChaosOpDomain::Card,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(host.as_str()),
                        extra: ChaosActiveFaults::default(),
                    },
                )? && let Some(cid) = res["id"].as_str()
                {
                    let srv_name = server_key(host);
                    let raw_cid = strip_host_id(cid);
                    let offline_q = is_offline_queued(&res);
                    if !offline_q {
                        self.oracle
                            .observe_write_receipt(PRIMARY_CLIENT, host, &res)?;
                        self.oracle.record_ui_write_receipt(
                            PRIMARY_CLIENT,
                            "card.create",
                            host,
                            &res,
                        );
                    }
                    let confirmed = if let Some(srv_card) = world
                        .server(srv_name)
                        .and_then(|s| s.snapshot().ok())
                        .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                    {
                        self.oracle.record_committed_card(
                            srv_name,
                            &srv_card.id,
                            &srv_card.project_id,
                            srv_card.revision,
                        );
                        true
                    } else {
                        false
                    };
                    self.oracle.record_request_key_attempt_with_marker(
                        srv_name,
                        &rkey,
                        "card.create",
                        !offline_q && confirmed,
                        card_title,
                    );
                    self.core.cards.push(TrackedCard {
                        host: host.clone(),
                        pid: pid.clone(),
                        cid: cid.to_owned(),
                        creator: PRIMARY_CLIENT,
                        shared: confirmed,
                    });
                }
            }
            ChaosOp::UpdateCard { card_pick, tag } => {
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    let rev = lookup_card_rev(world, &cid);
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "card.update",
                            canban_ui::with_ui_projection(
                                "card.update",
                                json!({
                                    "card_id": cid,
                                    "revision": rev,
                                    "title": format!("Updated #{tag}"),
                                    "body": format!("body-{tag}"),
                                }),
                            ),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "card.update",
                            domain: ChaosOpDomain::Card,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? && !is_offline_queued(&res)
                    {
                        self.oracle
                            .observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                        self.oracle.record_ui_write_receipt(
                            PRIMARY_CLIENT,
                            "card.update",
                            &host,
                            &res,
                        );
                    }
                }
            }
            ChaosOp::MoveCard {
                card_pick,
                stage_idx,
                rank_mode,
                before_pick,
            } => {
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    let merged_snap = world.client_merged_snapshot()?;
                    // Tracked remote IDs can be qualified even when the merged snapshot
                    // uses raw IDs. Compare the host and raw identity before placing a Card.
                    let raw_cid = unqualified_entity_id(&cid);
                    let raw_pid = unqualified_entity_id(&pid);
                    let cur_card = merged_snap.cards.iter().find(|c| {
                        merged_snap.card_host(&c.id) == host
                            && unqualified_entity_id(&c.id) == raw_cid
                    });
                    let rev = cur_card.map(|c| c.revision).unwrap_or(1);
                    let cur_stage = cur_card
                        .map(|c| c.stage.as_str())
                        .unwrap_or("backlog")
                        .to_owned();
                    let mode = *rank_mode % 3;
                    let target_stage = if mode == 2 {
                        cur_stage.as_str()
                    } else {
                        stages[*stage_idx % stages.len()]
                    };
                    let mut params = json!({
                        "card_id": cid,
                        "revision": rev,
                        "stage": target_stage,
                    });
                    let mut ranked_target: Option<Option<String>> = None;
                    if mode != 0 {
                        let mut peers: Vec<&canban_types::Card> = merged_snap
                            .cards
                            .iter()
                            .filter(|c| {
                                c.active()
                                    && !c.resolved()
                                    && merged_snap.card_host(&c.id) == host
                                    && unqualified_entity_id(&c.project_id) == raw_pid
                                    && c.stage == target_stage
                                    && unqualified_entity_id(&c.id) != raw_cid
                            })
                            .collect();
                        peers.sort_by(|a, b| a.board_cmp(b));
                        let before_id = if peers.is_empty() || (mode == 2 && before_pick % 3 == 0) {
                            None
                        } else {
                            Some(peers[*before_pick % peers.len()].id.clone())
                        };
                        params["before_card_id"] = match &before_id {
                            Some(id) => json!(id),
                            None => Value::Null,
                        };
                        ranked_target = Some(before_id);
                    }
                    let stream_cfg = world.stream_fault_policy().effective_config(Some(&host));
                    let host_healthy_for_latency = !self.faults.partitioned_remotes.contains(&host)
                        && !world.link_has_active_net_fault(PRIMARY_CLIENT, server_key(&host))
                        && !stream_cfg.is_half_open_blackhole()
                        && stream_cfg.extra_read_latency_ms == 0
                        && stream_cfg.extra_write_latency_ms == 0;
                    let t0_move = world.now_ms();
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "card.move",
                            canban_ui::with_ui_projection("card.move", params),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "card.move",
                            domain: ChaosOpDomain::Card,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? && !is_offline_queued(&res)
                    {
                        if host_healthy_for_latency {
                            let elapsed = world.now_ms().saturating_sub(t0_move);
                            self.oracle.record_interactive_latency(
                                world,
                                "card.move",
                                &host,
                                elapsed,
                                5_000,
                            )?;
                        }
                        self.oracle
                            .observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                        self.oracle.record_ui_write_receipt(
                            PRIMARY_CLIENT,
                            "card.move",
                            &host,
                            &res,
                        );
                        if ranked_target.is_some() {
                            world.hit("chaos.ranked_card_move");
                        }
                    }
                }
            }
            ChaosOp::ArchiveCard { card_pick } => {
                // Always preserve at least 1 active server-confirmed card per host.
                let mut host_active_counts: BTreeMap<String, usize> = BTreeMap::new();
                for c in self
                    .core
                    .cards
                    .iter()
                    .filter(|c| c.shared && !self.core.archived_cards.contains(&c.cid))
                {
                    *host_active_counts.entry(c.host.clone()).or_insert(0) += 1;
                }
                let eligible_cards: Vec<TrackedCard> = self
                    .core
                    .cards
                    .iter()
                    .filter(|c| {
                        c.shared
                            && !self.core.archived_cards.contains(&c.cid)
                            && host_active_counts.get(&c.host).copied().unwrap_or(0) > 1
                    })
                    .cloned()
                    .collect();
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &eligible_cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    {
                        let rev = lookup_card_rev(world, &cid);
                        let srv_name = server_key(&host);
                        let raw_cid = strip_host_id(&cid);
                        let stream_cfg = world.stream_fault_policy().effective_config(Some(&host));
                        let host_healthy_for_latency =
                            !self.faults.partitioned_remotes.contains(&host)
                                && !world.link_has_active_net_fault(PRIMARY_CLIENT, srv_name)
                                && !stream_cfg.is_half_open_blackhole()
                                && stream_cfg.extra_read_latency_ms == 0
                                && stream_cfg.extra_write_latency_ms == 0;
                        let t0_arch = world.now_ms();
                        let archive_res = self.check_chaos_err(
                            world.client_call(
                                "card.archive",
                                canban_ui::with_ui_projection(
                                    "card.archive",
                                    json!({ "card_id": cid, "revision": rev, "view": "full" }),
                                ),
                                Some(&pid),
                            ),
                            world,
                            ChaosErrCheck {
                                op: "card.archive",
                                domain: ChaosOpDomain::Card,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&host),
                                extra: ChaosActiveFaults::default(),
                            },
                        )?;
                        if let Some(ref res) = archive_res
                            && !is_offline_queued(res)
                        {
                            if host_healthy_for_latency {
                                let elapsed = world.now_ms().saturating_sub(t0_arch);
                                self.oracle.record_interactive_latency(
                                    world,
                                    "card.archive",
                                    &host,
                                    elapsed,
                                    5_000,
                                )?;
                            }
                            self.oracle
                                .observe_write_receipt(PRIMARY_CLIENT, &host, res)?;
                            self.oracle.record_ui_write_receipt(
                                PRIMARY_CLIENT,
                                "card.archive",
                                &host,
                                res,
                            );
                        }
                        let archived_ok = archive_res.is_some();
                        let server_archived = world
                            .server(srv_name)
                            .and_then(|s| s.snapshot().ok())
                            .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                            .is_some_and(|c| !c.active());
                        if archived_ok || server_archived {
                            self.core.archived_cards.insert(cid);
                        }
                    }
                }
            }
            ChaosOp::AddComment { card_pick, tag } => {
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    let (body, params) = match *tag % 5 {
                        0 => {
                            let b = format!("@reviewer chaos-comment-{tag}");
                            (b.clone(), json!({ "card_id": cid, "body": b }))
                        }
                        1 => {
                            let b = format!("chaos-comment-suppressed-{tag}");
                            (
                                b.clone(),
                                json!({ "card_id": cid, "body": b, "mentions": [] }),
                            )
                        }
                        _ => {
                            let b = format!("chaos-comment-{tag}");
                            (b.clone(), json!({ "card_id": cid, "body": b }))
                        }
                    };
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "comment.add",
                            canban_ui::with_ui_projection("comment.add", params),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "comment.add",
                            domain: ChaosOpDomain::Comment,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        if !is_offline_queued(&res) {
                            self.oracle.record_ui_write_receipt(
                                PRIMARY_CLIENT,
                                "comment.add",
                                &host,
                                &res,
                            );
                        }
                        let srv_name = server_key(&host);
                        let raw_cid = strip_host_id(&cid);
                        if world
                            .server(srv_name)
                            .and_then(|s| s.events().ok())
                            .is_some_and(|evs| {
                                evs.iter().any(|e| {
                                    e.card_id == raw_cid
                                        && e.kind == "comment.created"
                                        && (e.data["body"].as_str() == Some(body.as_str())
                                            || e.message == body)
                                })
                            })
                        {
                            self.oracle
                                .record_committed_comment(srv_name, &raw_cid, body);
                        }
                    }
                }
            }
            ChaosOp::ListCards { host_idx } => {
                let (host, pid) =
                    &self.core.host_projects[*host_idx % self.core.host_projects.len()];
                let params = json!({ "project_id": pid, "limit": 5 });
                if let Some(val) = self.check_chaos_err(
                    world.client_call("card.list", params.clone(), Some(pid)),
                    world,
                    ChaosErrCheck {
                        op: "card.list",
                        domain: ChaosOpDomain::Card,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(host.as_str()),
                        extra: ChaosActiveFaults::default(),
                    },
                )? {
                    let _ = self.swarm_read_cache.record_online_read(
                        "card.list",
                        &params,
                        &val,
                        world.now_ms(),
                    );
                    ensure!(
                        self.swarm_read_cache.reads.total_bytes()
                            <= self.profile.read_cache_budget_bytes,
                        "Swarm ReadCache byte budget exceeded after card.list: {} > {}",
                        self.swarm_read_cache.reads.total_bytes(),
                        self.profile.read_cache_budget_bytes
                    );
                }
                world.hit("chaos.card_list");
            }
            ChaosOp::ReadTimeline { card_pick } => {
                let tl_params_opt = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                );
                if let Some((host, pid, cid)) = tl_params_opt {
                    let tl_params = json!({ "card_id": cid, "tail": true, "limit": 30 });
                    if let Some(val) = self.check_chaos_err(
                        world.client_call(
                            "timeline.list",
                            canban_ui::with_ui_projection("timeline.list", tl_params.clone()),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "timeline.list",
                            domain: ChaosOpDomain::Card,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        let _ = self.swarm_read_cache.record_online_read(
                            "timeline.list",
                            &tl_params,
                            &val,
                            world.now_ms(),
                        );
                        ensure!(
                            self.swarm_read_cache.reads.total_bytes()
                                <= self.profile.read_cache_budget_bytes,
                            "Swarm ReadCache byte budget exceeded after timeline.list: {} > {}",
                            self.swarm_read_cache.reads.total_bytes(),
                            self.profile.read_cache_budget_bytes
                        );
                        let parsed = canban_ui::presenter::parse_timeline_page(&val);
                        let mut tl_state = canban_ui::presenter::CardTimelineState::default();
                        let writes = self.oracle.shadow_ui_writes_mut(PRIMARY_CLIENT);
                        canban_ui::presenter::apply_tail_page(
                            &mut tl_state,
                            parsed.events,
                            parsed.highwater,
                            parsed.has_more_before,
                            parsed.oldest_sequence,
                            writes,
                            &cid,
                        );
                        ensure!(
                            tl_state.initialized
                                && tl_state.highwater < u64::MAX
                                && tl_state
                                    .events
                                    .windows(2)
                                    .all(|w| w[0].sequence <= w[1].sequence),
                            "UI CardTimelineState invariant failed on {cid}: highwater={} len={}",
                            tl_state.highwater,
                            tl_state.events.len()
                        );
                    }
                }
            }
            ChaosOp::OpenAndCheckCard { card_pick } => {
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    let visible = world
                        .client_merged_snapshot()?
                        .cards
                        .iter()
                        .any(|c| c.id == cid && c.active());
                    if visible {
                        let res =
                            InvariantOracle::assert_card_complete_and_readable(world, &cid, &pid)
                                .map(|_| Value::Null);
                        if self.faults.auth.is_host_revoked(&host) {
                            let _ = self.check_chaos_err(
                                res,
                                world,
                                ChaosErrCheck {
                                    op: "open_card(revoked)",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::auth(),
                                },
                            )?;
                        } else {
                            let _ = res?;
                        }
                    }
                }
            }
            ChaosOp::CreateShellTerminal { host_idx, tag } => {
                let (host, pid) =
                    &self.core.host_projects[*host_idx % self.core.host_projects.len()];
                if let Some(res) = self.check_chaos_err(
                    world.client_call(
                        "terminal.create",
                        json!({ "project_id": pid, "name": format!("Chaos Shell {tag}") }),
                        Some(pid),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "terminal.create",
                        domain: ChaosOpDomain::Terminal,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(host.as_str()),
                        extra: ChaosActiveFaults::default(),
                    },
                )? && let Some(tid) = res["id"].as_str()
                {
                    if !is_offline_queued(&res) {
                        self.oracle.record_ui_write_receipt(
                            PRIMARY_CLIENT,
                            "terminal.create",
                            host,
                            &res,
                        );
                    }
                    let tid = tid.to_owned();
                    let runtime = &res["runtime"];
                    // Failed launches retain an error row but have no observed terminal
                    // location. Project placement applies to a successfully launched shell.
                    let failed_launch = runtime["state"] == "unknown"
                        && runtime["connection"] == "unavailable"
                        && runtime["terminal"].is_null()
                        && runtime["error"].as_str().is_some_and(|e| !e.is_empty());
                    if !failed_launch
                        && world
                            .client_merged_snapshot()?
                            .terminals
                            .iter()
                            .any(|t| t.id == tid)
                    {
                        InvariantOracle::assert_terminal_in_project(world, &tid, pid)?;
                    }
                    self.core.shell_terms.push((host.clone(), pid.clone(), tid));
                }
            }
            ChaosOp::EndShellTerminal { term_pick } => {
                if !self.core.shell_terms.is_empty() {
                    let idx = *term_pick % self.core.shell_terms.len();
                    let (host, pid, tid) = self.core.shell_terms.remove(idx);
                    let snap = world.client_merged_snapshot()?;
                    let rows = canban_ui::terminals::entries(&snap);
                    if rows.iter().any(|e| e.saved.id == tid) {
                        let _ = InvariantOracle::assert_close_fallback_priority(
                            &snap,
                            &rows,
                            &BTreeSet::new(),
                            &tid,
                        )?;
                    }
                    let _ = self.check_chaos_err(
                        world.client_call(
                            "terminal.end",
                            json!({ "terminal_id": tid }),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "terminal.end",
                            domain: ChaosOpDomain::Terminal,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                }
            }
            ChaosOp::SaveGlobalEnv { tag, with_secret } => {
                if self.profile.is_desktop_local() {
                    let mut entries = serde_json::Map::new();
                    entries.insert(
                        "CHAOS_PLAIN".into(),
                        json!({ "kind": "plain", "value": format!("val-{tag}") }),
                    );
                    if *with_secret {
                        let sec = format!("sk-chaos-{seed}-{tag}");
                        self.oracle.track_secret(sec.clone());
                        entries.insert(
                            "CHAOS_SECRET".into(),
                            json!({ "kind": "secret", "value": sec }),
                        );
                        self.core.env_secret_saved_count += 1;
                        if !self.faults.partitioned_remotes.is_empty() {
                            self.oracle.mark_secret_queued_offline();
                        }
                    }
                    let expected_plain = EnvEntryMeta::Plain {
                        value: format!("val-{tag}"),
                    };
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "env.save",
                            json!({
                                "scope": "global",
                                "target_id": "",
                                "entries": Value::Object(entries),
                            }),
                            None,
                        ),
                        world,
                        ChaosErrCheck {
                            op: "env.save",
                            domain: ChaosOpDomain::EnvAndMisc,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some("local"),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        if !is_offline_queued(&res) {
                            self.oracle.record_ui_write_receipt(
                                PRIMARY_CLIENT,
                                "env.save",
                                "local",
                                &res,
                            );
                        }
                        if world
                            .server("local-server")
                            .and_then(|s| s.snapshot().ok())
                            .is_some_and(|snap| {
                                snap.global_env.get("CHAOS_PLAIN") == Some(&expected_plain)
                            })
                        {
                            self.oracle.record_committed_env(
                                "local-server",
                                "CHAOS_PLAIN",
                                expected_plain,
                            );
                        }
                    }
                    let _ = self.check_chaos_err(
                        world.client_sync_global_env_now().map(|()| Value::Null),
                        world,
                        ChaosErrCheck {
                            op: "env.sync",
                            domain: ChaosOpDomain::EnvAndMisc,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: None,
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                    world.hit("chaos.env_save");
                }
            }
            ChaosOp::ViewerPresence { card_pick, attach } => {
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    let payload = if *attach {
                        json!({
                            "client_id": "chaos-viewer",
                            "card_id": cid,
                            "terminal_id": null,
                        })
                    } else {
                        json!({
                            "client_id": "chaos-viewer",
                            "card_id": null,
                            "terminal_id": null,
                        })
                    };
                    let _ = self.check_chaos_err(
                        world.client_call("viewer.presence", payload, Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "viewer.presence",
                            domain: ChaosOpDomain::Card,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                    world.hit("chaos.viewer_presence");
                }
            }
            ChaosOp::NotificationsReadAll => {
                let _ = self.check_chaos_err(
                    world.client_call("notifications.read_all", json!({}), None),
                    world,
                    ChaosErrCheck {
                        op: "notifications.read_all",
                        domain: ChaosOpDomain::EnvAndMisc,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: None,
                        extra: ChaosActiveFaults::default(),
                    },
                )?;
            }
            ChaosOp::MultiClientRace {
                kind,
                remote_idx,
                card_pick,
                stage_idx,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::MultiClient)
                    && !self.core.remotes.is_empty()
                {
                    let target_host =
                        self.core.remotes[*remote_idx % self.core.remotes.len()].clone();
                    let target_pid = self
                        .core
                        .host_projects
                        .iter()
                        .find(|(h, _)| h == &target_host)
                        .map(|(_, p)| p.clone())
                        .unwrap();
                    let remote_active: Vec<(String, String, String)> = self
                        .core
                        .cards
                        .iter()
                        .filter(|c| {
                            c.shared
                                && c.host != "local"
                                && !self.core.archived_cards.contains(&c.cid)
                        })
                        .map(|c| (c.host.clone(), c.pid.clone(), c.cid.clone()))
                        .collect();

                    match kind % 5 {
                        0 => {
                            let h1 = world.client_spawn_on(
                                PRIMARY_CLIENT,
                                "card.create",
                                canban_ui::with_ui_projection(
                                    "card.create",
                                    json!({
                                        "project_id": target_pid,
                                        "title": format!("Race C1 #{tag}"),
                                        "body": format!("c1-{seed}-{tag}"),
                                    }),
                                ),
                                Some(&target_pid),
                            )?;
                            let h2 = world.client_spawn_on(
                                SECONDARY_CLIENT,
                                "card.create",
                                canban_ui::with_ui_projection(
                                    "card.create",
                                    json!({
                                        "project_id": target_pid,
                                        "title": format!("Race C2 #{tag}"),
                                        "body": format!("c2-{seed}-{tag}"),
                                    }),
                                ),
                                Some(&target_pid),
                            )?;
                            world.advance(Duration::from_millis(20))?;
                            let r1 = self.check_chaos_err(
                                world.await_call(h1, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c1.card.create",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&target_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            let r2 = self.check_chaos_err(
                                world.await_call(h2, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c2.card.create",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(SECONDARY_CLIENT),
                                    target_host: Some(&target_host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            for (creator, res_opt) in [(PRIMARY_CLIENT, r1), (SECONDARY_CLIENT, r2)]
                            {
                                if let Some(res) = res_opt
                                    && let Some(cid) = res["id"].as_str()
                                {
                                    if !is_offline_queued(&res) {
                                        self.oracle.observe_write_receipt(
                                            creator,
                                            &target_host,
                                            &res,
                                        )?;
                                        self.oracle.record_ui_write_receipt(
                                            creator,
                                            "card.create",
                                            &target_host,
                                            &res,
                                        );
                                    }
                                    let raw_cid = strip_host_id(cid);
                                    let confirmed = if let Some(srv_card) = world
                                        .server(&target_host)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            snap.cards.into_iter().find(|c| c.id == raw_cid)
                                        }) {
                                        self.oracle.record_committed_card(
                                            &target_host,
                                            &srv_card.id,
                                            &srv_card.project_id,
                                            srv_card.revision,
                                        );
                                        true
                                    } else {
                                        false
                                    };
                                    self.core.cards.push(TrackedCard {
                                        host: target_host.clone(),
                                        pid: target_pid.clone(),
                                        cid: cid.to_owned(),
                                        creator,
                                        shared: confirmed,
                                    });
                                }
                            }
                            world.hit("chaos.multi_client_race");
                        }
                        1 if !remote_active.is_empty() => {
                            let (host, pid, cid) =
                                remote_active[*card_pick % remote_active.len()].clone();
                            let rev1 = lookup_card_rev_on(world, PRIMARY_CLIENT, &cid);
                            let rev2 = lookup_card_rev_on(world, SECONDARY_CLIENT, &cid);
                            let p1 = json!({
                                "card_id": cid,
                                "revision": rev1,
                                "title": format!("Race Title C1 #{tag}"),
                            });
                            let p2 = if tag.is_multiple_of(2) {
                                json!({
                                    "card_id": cid,
                                    "revision": rev2,
                                    "body": format!("Race Disjoint Body C2 #{tag}"),
                                })
                            } else {
                                json!({
                                    "card_id": cid,
                                    "revision": rev2,
                                    "title": format!("Race Title C2 #{tag}"),
                                })
                            };
                            let h1 = world.client_spawn_on(
                                PRIMARY_CLIENT,
                                "card.update",
                                canban_ui::with_ui_projection("card.update", p1),
                                Some(&pid),
                            )?;
                            let h2 = world.client_spawn_on(
                                SECONDARY_CLIENT,
                                "card.update",
                                canban_ui::with_ui_projection("card.update", p2),
                                Some(&pid),
                            )?;
                            world.advance(Duration::from_millis(20))?;
                            if let Some(res1) = self.check_chaos_err(
                                world.await_call(h1, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c1.card.update",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? && !is_offline_queued(&res1)
                            {
                                self.oracle
                                    .observe_write_receipt(PRIMARY_CLIENT, &host, &res1)?;
                                self.oracle.record_ui_write_receipt(
                                    PRIMARY_CLIENT,
                                    "card.update",
                                    &host,
                                    &res1,
                                );
                            }
                            if let Some(res2) = self.check_chaos_err(
                                world.await_call(h2, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c2.card.update",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(SECONDARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? && !is_offline_queued(&res2)
                            {
                                self.oracle.observe_write_receipt(
                                    SECONDARY_CLIENT,
                                    &host,
                                    &res2,
                                )?;
                                self.oracle.record_ui_write_receipt(
                                    SECONDARY_CLIENT,
                                    "card.update",
                                    &host,
                                    &res2,
                                );
                            }
                            world.hit("chaos.multi_client_race");
                        }
                        2 if !remote_active.is_empty() => {
                            let (host, pid, cid) =
                                remote_active[*card_pick % remote_active.len()].clone();
                            let rev1 = lookup_card_rev_on(world, PRIMARY_CLIENT, &cid);
                            let rev2 = lookup_card_rev_on(world, SECONDARY_CLIENT, &cid);
                            let s1 = stages[*stage_idx % stages.len()];
                            let s2 = stages[(*stage_idx + 1) % stages.len()];
                            let h1 = world.client_spawn_on(
                                PRIMARY_CLIENT,
                                "card.move",
                                canban_ui::with_ui_projection(
                                    "card.move",
                                    json!({ "card_id": cid, "revision": rev1, "stage": s1 }),
                                ),
                                Some(&pid),
                            )?;
                            let h2 = world.client_spawn_on(
                                SECONDARY_CLIENT,
                                "card.move",
                                canban_ui::with_ui_projection(
                                    "card.move",
                                    json!({ "card_id": cid, "revision": rev2, "stage": s2 }),
                                ),
                                Some(&pid),
                            )?;
                            world.advance(Duration::from_millis(20))?;
                            if let Some(res1) = self.check_chaos_err(
                                world.await_call(h1, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c1.card.move",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? && !is_offline_queued(&res1)
                            {
                                self.oracle
                                    .observe_write_receipt(PRIMARY_CLIENT, &host, &res1)?;
                                self.oracle.record_ui_write_receipt(
                                    PRIMARY_CLIENT,
                                    "card.move",
                                    &host,
                                    &res1,
                                );
                            }
                            if let Some(res2) = self.check_chaos_err(
                                world.await_call(h2, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c2.card.move",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(SECONDARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? && !is_offline_queued(&res2)
                            {
                                self.oracle.observe_write_receipt(
                                    SECONDARY_CLIENT,
                                    &host,
                                    &res2,
                                )?;
                                self.oracle.record_ui_write_receipt(
                                    SECONDARY_CLIENT,
                                    "card.move",
                                    &host,
                                    &res2,
                                );
                            }
                            world.hit("chaos.multi_client_race");
                        }
                        3 if !remote_active.is_empty() => {
                            let (host, pid, cid) =
                                remote_active[*card_pick % remote_active.len()].clone();
                            let body1 = format!("race-c1-comment-{tag}");
                            let body2 = format!("race-c2-comment-{tag}");
                            let h1 = world.client_spawn_on(
                                PRIMARY_CLIENT,
                                "comment.add",
                                json!({ "card_id": cid, "body": body1 }),
                                Some(&pid),
                            )?;
                            let h2 = world.client_spawn_on(
                                SECONDARY_CLIENT,
                                "comment.add",
                                json!({ "card_id": cid, "body": body2 }),
                                Some(&pid),
                            )?;
                            world.advance(Duration::from_millis(20))?;
                            let r1 = self.check_chaos_err(
                                world.await_call(h1, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c1.comment.add",
                                    domain: ChaosOpDomain::Comment,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            let r2 = self.check_chaos_err(
                                world.await_call(h2, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c2.comment.add",
                                    domain: ChaosOpDomain::Comment,
                                    client_id: Some(SECONDARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            let raw_cid = strip_host_id(&cid);
                            if let Some(evs) = world.server(&host).and_then(|s| s.events().ok()) {
                                for (ok, body) in [(r1.is_some(), body1), (r2.is_some(), body2)] {
                                    if ok
                                        && evs.iter().any(|e| {
                                            e.card_id == raw_cid
                                                && e.kind == "comment.created"
                                                && (e.data["body"].as_str() == Some(body.as_str())
                                                    || e.message == body)
                                        })
                                    {
                                        self.oracle.record_committed_comment(&host, &raw_cid, body);
                                    }
                                }
                            }
                            world.hit("chaos.multi_client_race");
                        }
                        _ if remote_active.len() > self.core.remotes.len() => {
                            let (host, pid, cid) =
                                remote_active[*card_pick % remote_active.len()].clone();
                            let rev1 = lookup_card_rev_on(world, PRIMARY_CLIENT, &cid);
                            let rev2 = lookup_card_rev_on(world, SECONDARY_CLIENT, &cid);
                            let h1 = world.client_spawn_on(
                                PRIMARY_CLIENT,
                                "card.update",
                                json!({
                                    "card_id": cid,
                                    "revision": rev1,
                                    "body": format!("race-vs-archive-{tag}"),
                                }),
                                Some(&pid),
                            )?;
                            let stream_cfg =
                                world.stream_fault_policy().effective_config(Some(&host));
                            let host_healthy_for_latency = !self
                                .faults
                                .partitioned_remotes
                                .contains(&host)
                                && !world
                                    .link_has_active_net_fault(PRIMARY_CLIENT, server_key(&host))
                                && !stream_cfg.is_half_open_blackhole()
                                && stream_cfg.extra_read_latency_ms == 0
                                && stream_cfg.extra_write_latency_ms == 0;
                            let t0_race_arch = world.now_ms();
                            let h2 = world.client_spawn_on(
                                SECONDARY_CLIENT,
                                "card.archive",
                                json!({ "card_id": cid, "revision": rev2 }),
                                Some(&pid),
                            )?;
                            world.advance(Duration::from_millis(20))?;
                            let _ = self.check_chaos_err(
                                world.await_call(h1, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c1.update_vs_archive",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            let arch_res = self.check_chaos_err(
                                world.await_call(h2, 60_000),
                                world,
                                ChaosErrCheck {
                                    op: "race.c2.card.archive",
                                    domain: ChaosOpDomain::Card,
                                    client_id: Some(SECONDARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )?;
                            if let Some(ref res) = arch_res
                                && !is_offline_queued(res)
                                && host_healthy_for_latency
                            {
                                let elapsed = world.now_ms().saturating_sub(t0_race_arch);
                                self.oracle.record_interactive_latency(
                                    world,
                                    "card.archive",
                                    &host,
                                    elapsed,
                                    5_000,
                                )?;
                            }
                            let arch_ok = arch_res.is_some();
                            let raw_cid = strip_host_id(&cid);
                            let server_archived = world
                                .server(&host)
                                .and_then(|s| s.snapshot().ok())
                                .and_then(|snap| snap.cards.into_iter().find(|c| c.id == raw_cid))
                                .is_some_and(|c| !c.active());
                            if arch_ok || server_archived {
                                self.core.archived_cards.insert(cid);
                            }
                            world.hit("chaos.multi_client_race");
                        }
                        _ => {}
                    }
                }
            }
            ChaosOp::DraftOp {
                kind,
                host_idx,
                draft_pick,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::Drafts) {
                    let (host, pid) =
                        self.core.host_projects[*host_idx % self.core.host_projects.len()].clone();
                    let draft_id = format!("new-card:chaos-{seed}-{}", *draft_pick % 3);
                    let key = (host.clone(), draft_id.clone());
                    let cur_rev = self.core.draft_revs.get(&key).copied().unwrap_or(0);
                    match kind % 4 {
                        0 | 1 => {
                            // Create or update draft at expected revision.
                            if let Some(saved) = self.check_chaos_err(
                                world.client_call(
                                    "draft.save",
                                    json!({
                                        "host_id": host,
                                        "id": draft_id,
                                        "revision": cur_rev,
                                        "data": {
                                            "title": format!("Chaos Draft {tag}"),
                                            "body": format!("draft-body-{seed}-{tag}"),
                                        },
                                    }),
                                    Some(&pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "draft.save",
                                    domain: ChaosOpDomain::Draft,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? {
                                if let Some(new_rev) = saved["revision"].as_u64() {
                                    self.core.draft_revs.insert(key, new_rev);
                                }
                                world.hit("chaos.draft_ops");
                            }
                        }
                        2 => {
                            // Intentionally test stale revision conflict (or tombstone if rev >= 2).
                            let (rev_to_send, data) = if cur_rev >= 2 && tag.is_multiple_of(2) {
                                (cur_rev, Value::Null)
                            } else {
                                (
                                    cur_rev.saturating_sub(1),
                                    json!({ "title": format!("Stale Draft {tag}") }),
                                )
                            };
                            if let Some(saved) = self.check_chaos_err(
                                world.client_call(
                                    "draft.save",
                                    json!({
                                        "host_id": host,
                                        "id": draft_id,
                                        "revision": rev_to_send,
                                        "data": data,
                                    }),
                                    Some(&pid),
                                ),
                                world,
                                ChaosErrCheck {
                                    op: "draft.save(conflict_or_tombstone)",
                                    domain: ChaosOpDomain::Draft,
                                    client_id: Some(PRIMARY_CLIENT),
                                    target_host: Some(&host),
                                    extra: ChaosActiveFaults::default(),
                                },
                            )? && let Some(new_rev) = saved["revision"].as_u64()
                            {
                                self.core.draft_revs.insert(key, new_rev);
                            }
                            world.hit("chaos.draft_ops");
                        }
                        _ => {
                            // `draft.list`
                            if self
                                .check_chaos_err(
                                    world.client_call(
                                        "draft.list",
                                        json!({ "host_id": host }),
                                        Some(&pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "draft.list",
                                        domain: ChaosOpDomain::Draft,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?
                                .is_some()
                            {
                                world.hit("chaos.draft_ops");
                            }
                        }
                    }
                }
            }
            ChaosOp::SubscriptionOp {
                kind,
                card_pick,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::Subscriptions) {
                    match kind % 5 {
                        0 => {
                            // Register a durable consumer subscription on an active card.
                            if let Some((host, pid, cid)) = pick_active_card(
                                world,
                                PRIMARY_CLIENT,
                                &self.core.cards,
                                &self.core.archived_cards,
                                *card_pick,
                            ) && self.core.tracked_subs.len() < 6
                                && let Some(sub) = self.check_chaos_err(
                                    world.client_call(
                                        "subscription.save",
                                        json!({
                                            "host_id": host,
                                            "revision": 0,
                                            "enabled": true,
                                            "selector": {
                                                "card_id": cid,
                                                "types": ["comment.*", "card.*"],
                                            },
                                            "target": { "type": "consumer" },
                                        }),
                                        Some(&pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "subscription.save",
                                        domain: ChaosOpDomain::Subscription,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?
                                && let Some(sid) = sub["id"].as_str()
                            {
                                self.core.tracked_subs.push((host, pid, sid.to_owned()));
                                world.hit("chaos.subscription_ops");
                            }
                        }
                        1 => {
                            // `subscription.list` on `self.wf.wf_host`.
                            if self
                                .check_chaos_err(
                                    world.client_call(
                                        "subscription.list",
                                        json!({ "host_id": self.wf.wf_host }),
                                        Some(&self.wf.wf_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "subscription.list",
                                        domain: ChaosOpDomain::Subscription,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.wf.wf_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?
                                .is_some()
                            {
                                world.hit("chaos.subscription_ops");
                            }
                        }
                        2 => {
                            // `event.list` on `self.wf.wf_host`.
                            if self
                                .check_chaos_err(
                                    world.client_call(
                                        "event.list",
                                        json!({
                                            "host_id": self.wf.wf_host,
                                            "after": 0,
                                            "limit": 50,
                                        }),
                                        Some(&self.wf.wf_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "event.list",
                                        domain: ChaosOpDomain::Subscription,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&self.wf.wf_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?
                                .is_some()
                            {
                                world.hit("chaos.subscription_ops");
                            }
                        }
                        3 => {
                            // `subscription.deliveries` + `subscription.ack` on pending deliveries.
                            if !self.core.tracked_subs.is_empty() {
                                let (host, pid, sid) = self.core.tracked_subs
                                    [*card_pick % self.core.tracked_subs.len()]
                                .clone();
                                if let Some(deliv) = self.check_chaos_err(
                                    world.client_call(
                                        "subscription.deliveries",
                                        json!({ "host_id": host, "subscription_id": sid }),
                                        Some(&pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "subscription.deliveries",
                                        domain: ChaosOpDomain::Subscription,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )? {
                                    world.hit("chaos.subscription_ops");
                                    if let Some(pending_id) = deliv.as_array().and_then(|arr| {
                                        arr.iter()
                                            .find(|d| d["state"] == "pending")
                                            .and_then(|d| d["id"].as_str())
                                    }) {
                                        let _ = self.check_chaos_err(
                                            world.client_call(
                                                "subscription.ack",
                                                json!({
                                                    "host_id": host,
                                                    "delivery_id": pending_id,
                                                }),
                                                Some(&pid),
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "subscription.ack",
                                                domain: ChaosOpDomain::Subscription,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&host),
                                                extra: ChaosActiveFaults::default(),
                                            },
                                        )?;
                                    }
                                }
                            }
                        }
                        _ => {
                            // `subscription.retry` if any failed delivery exists, else emit a
                            // comment on a subscribed card to drive delivery generation.
                            if !self.core.tracked_subs.is_empty() {
                                let (host, pid, sid) = self.core.tracked_subs
                                    [*card_pick % self.core.tracked_subs.len()]
                                .clone();
                                if let Some(deliv) = self.check_chaos_err(
                                    world.client_call(
                                        "subscription.deliveries",
                                        json!({ "host_id": host, "subscription_id": sid }),
                                        Some(&pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "subscription.deliveries(retry_scan)",
                                        domain: ChaosOpDomain::Subscription,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )? {
                                    if let Some(failed_id) = deliv.as_array().and_then(|arr| {
                                        arr.iter()
                                            .find(|d| d["state"] == "failed")
                                            .and_then(|d| d["id"].as_str())
                                    }) {
                                        let _ = self.check_chaos_err(
                                            world.client_call(
                                                "subscription.retry",
                                                json!({
                                                    "host_id": host,
                                                    "delivery_id": failed_id,
                                                }),
                                                Some(&pid),
                                            ),
                                            world,
                                            ChaosErrCheck {
                                                op: "subscription.retry",
                                                domain: ChaosOpDomain::Subscription,
                                                client_id: Some(PRIMARY_CLIENT),
                                                target_host: Some(&host),
                                                extra: ChaosActiveFaults::default(),
                                            },
                                        )?;
                                    }
                                    world.hit("chaos.subscription_ops");
                                }
                            } else if let Some((host, pid, cid)) = pick_active_card(
                                world,
                                PRIMARY_CLIENT,
                                &self.core.cards,
                                &self.core.archived_cards,
                                *card_pick,
                            ) {
                                let _ = self.check_chaos_err(
                                    world.client_call(
                                        "comment.add",
                                        json!({
                                            "card_id": cid,
                                            "body": format!("sub-event-comment-{tag}"),
                                        }),
                                        Some(&pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "comment.add(sub_seed)",
                                        domain: ChaosOpDomain::Comment,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?;
                            }
                        }
                    }
                }
            }
            ChaosOp::ResolveReopenCard {
                card_pick,
                resolve,
                tag,
            } => {
                let merged_snap = world.client_merged_snapshot()?;
                let candidates: Vec<(String, String, String, u64, bool)> = self
                    .core
                    .cards
                    .iter()
                    .filter(|c| c.shared && !self.core.archived_cards.contains(&c.cid))
                    .filter_map(|tc| {
                        let c = merged_snap.cards.iter().find(|sc| sc.id == tc.cid)?;
                        if !c.active() || c.merged() {
                            return None;
                        }
                        Some((
                            tc.host.clone(),
                            tc.pid.clone(),
                            tc.cid.clone(),
                            c.revision,
                            c.resolved(),
                        ))
                    })
                    .collect();
                let preferred: Vec<_> = candidates
                    .iter()
                    .filter(|(_, _, _, _, is_res)| *is_res != *resolve)
                    .collect();
                let chosen = if !preferred.is_empty() {
                    Some(preferred[*card_pick % preferred.len()])
                } else if !candidates.is_empty() {
                    Some(&candidates[*card_pick % candidates.len()])
                } else {
                    None
                };
                if let Some((host, pid, cid, rev, is_resolved)) = chosen {
                    let (method, params) = if *is_resolved {
                        (
                            "card.reopen",
                            canban_ui::with_ui_projection(
                                "card.reopen",
                                json!({
                                    "card_id": cid,
                                    "revision": rev,
                                }),
                            ),
                        )
                    } else {
                        (
                            "card.resolve",
                            canban_ui::with_ui_projection(
                                "card.resolve",
                                json!({
                                    "card_id": cid,
                                    "revision": rev,
                                    "reason": format!("chaos resolve #{tag}"),
                                }),
                            ),
                        )
                    };
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(method, params, Some(pid)),
                        world,
                        ChaosErrCheck {
                            op: method,
                            domain: ChaosOpDomain::Card,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? && !is_offline_queued(&res)
                    {
                        self.oracle
                            .observe_write_receipt(PRIMARY_CLIENT, host, &res)?;
                        self.oracle
                            .record_ui_write_receipt(PRIMARY_CLIENT, method, host, &res);
                        world.hit("chaos.card_resolve_reopen");
                    }
                }
            }
            ChaosOp::AssignCard {
                card_pick,
                profile_idx,
            } => {
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    let rev = lookup_card_rev(world, &cid);
                    let profs = ["developer", "codex", "reviewer"];
                    let assignee = profs[*profile_idx % profs.len()];
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "card.update",
                            canban_ui::with_ui_projection(
                                "card.update",
                                json!({
                                    "card_id": cid,
                                    "revision": rev,
                                    "assignee": assignee,
                                }),
                            ),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "card.update",
                            domain: ChaosOpDomain::Card,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? && !is_offline_queued(&res)
                    {
                        ensure!(
                            res.get("assignee").is_none(),
                            "legacy assignee must never persist on card.update: {res}"
                        );
                        self.oracle
                            .observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                        self.oracle.record_ui_write_receipt(
                            PRIMARY_CLIENT,
                            "card.update",
                            &host,
                            &res,
                        );
                    }
                }
            }
            ChaosOp::UnassignCard { card_pick } => {
                if let Some((host, pid, cid)) = pick_active_card(
                    world,
                    PRIMARY_CLIENT,
                    &self.core.cards,
                    &self.core.archived_cards,
                    *card_pick,
                ) {
                    let rev = lookup_card_rev(world, &cid);
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "card.update",
                            canban_ui::with_ui_projection(
                                "card.update",
                                json!({
                                    "card_id": cid,
                                    "revision": rev,
                                    "assignee": Value::Null,
                                }),
                            ),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "card.update",
                            domain: ChaosOpDomain::Card,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? && !is_offline_queued(&res)
                    {
                        self.oracle
                            .observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                        self.oracle.record_ui_write_receipt(
                            PRIMARY_CLIENT,
                            "card.update",
                            &host,
                            &res,
                        );
                    }
                }
            }
            ChaosOp::AppFocus {
                project_pick,
                focused,
            } => {
                let target_pid = if *project_pick == 0 {
                    Some(self.wf.gh_pid.clone())
                } else if *project_pick == 1 {
                    self.core
                        .host_projects
                        .get(*project_pick as usize % self.core.host_projects.len())
                        .map(|(_, p)| p.clone())
                } else {
                    None
                };
                let route_pid = target_pid.as_deref().unwrap_or(&self.wf.gh_pid);
                let _ = self.check_chaos_err(
                    world.client_call(
                        "app.focus",
                        json!({
                            "project_id": target_pid,
                            "focused": *focused,
                        }),
                        Some(route_pid),
                    ),
                    world,
                    ChaosErrCheck {
                        op: "app.focus",
                        domain: ChaosOpDomain::EnvAndMisc,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: None,
                        extra: ChaosActiveFaults::default(),
                    },
                )?;
                world.hit("chaos.app_focus");
            }
            ChaosOp::BotChaos(bot_op) => {
                if let Err(err) =
                    crate::chaos_bots::execute_bot_chaos_op(world, &mut self.oracle, bot_op)
                {
                    let _ = self.check_chaos_err(
                        Err(err),
                        world,
                        ChaosErrCheck {
                            op: "bot_chaos",
                            domain: ChaosOpDomain::EnvAndMisc,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: None,
                            extra: ChaosActiveFaults::default(),
                        },
                    )?;
                }
            }
            ChaosOp::IdleStretch { duration_ms } => {
                let mut before_calls = BTreeMap::new();
                for (host_name, handle) in &world.servers {
                    if let Some(srv) = handle.server() {
                        before_calls.insert(host_name.clone(), srv.app_state_call_count());
                    }
                }
                let mut remaining = *duration_ms;
                while remaining > 0 {
                    let step_ms = remaining.min(1_000);
                    world.advance(Duration::from_millis(step_ms))?;
                    remaining -= step_ms;
                }
                let idle_budget = (*duration_ms / 1_000)
                    .max(1)
                    .saturating_mul(4)
                    .saturating_add(16);
                for (host_name, before) in before_calls {
                    if let Some(srv) = world.server(&host_name) {
                        let after = srv.app_state_call_count();
                        let delta = after.saturating_sub(before);
                        ensure!(
                            delta <= idle_budget,
                            "[{host_name}] CHAOS IDLE POLLING STORM: app_state_call_count jumped by {delta} (budget {idle_budget}) during {duration_ms}ms idle stretch"
                        );
                    }
                }
                world.hit("chaos.burst_idle_phase");
            }
            ChaosOp::PromptSnippetOp {
                kind,
                host_idx,
                snippet_pick,
                global_scope,
                pinned,
                tag,
            } => {
                let (host, pid) =
                    self.core.host_projects[*host_idx % self.core.host_projects.len()].clone();
                let use_global = *global_scope && self.profile.is_desktop_local();
                let target_host = if use_global {
                    "local".to_owned()
                } else {
                    host.clone()
                };
                if self.core.tracked_snippets.is_empty() || kind % 4 == 0 {
                    let req_key = format!("chaos-snip-{seed}-{tag}");
                    let params = if use_global {
                        json!({
                            "scope": "global",
                            "title": format!("Chaos Global Snip {tag}"),
                            "body": format!("global-body-{seed}-{tag}"),
                            "pinned": *pinned,
                            "request_key": req_key,
                        })
                    } else {
                        json!({
                            "scope": "project",
                            "project_id": pid,
                            "title": format!("Chaos Proj Snip {tag}"),
                            "body": format!("proj-body-{seed}-{tag}"),
                            "pinned": *pinned,
                            "request_key": req_key,
                        })
                    };
                    if let Some(created) = self.check_chaos_err(
                        world.client_call("snippet.create", params.clone(), Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "snippet.create",
                            domain: ChaosOpDomain::PromptSnippet,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&target_host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        if let Some(snip_id) = created["snippet"]["id"].as_str() {
                            let rev = created["snippet"]["revision"].as_u64().unwrap_or(1);
                            if !self
                                .core
                                .tracked_snippets
                                .iter()
                                .any(|(_, id, _)| id == snip_id)
                            {
                                self.core.tracked_snippets.push((
                                    target_host.clone(),
                                    snip_id.to_owned(),
                                    rev,
                                ));
                            }
                            if tag.is_multiple_of(3)
                                && let Some(dup) = self.check_chaos_err(
                                    world.client_call("snippet.create", params, Some(&pid)),
                                    world,
                                    ChaosErrCheck {
                                        op: "snippet.create(idempotent_retry)",
                                        domain: ChaosOpDomain::PromptSnippet,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&target_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?
                            {
                                ensure!(
                                    dup["snippet"]["id"].as_str() == Some(snip_id),
                                    "snippet.create request_key retry must deduplicate (expected {snip_id}, got {})",
                                    dup["snippet"]["id"]
                                );
                            }
                        }
                        world.hit("chaos.snippet.create");
                    }
                } else if kind % 4 == 1 || kind % 4 == 2 {
                    let idx = *snippet_pick % self.core.tracked_snippets.len();
                    let (s_host, s_id, s_rev) = self.core.tracked_snippets[idx].clone();
                    let mut params = json!({
                        "id": s_id,
                        "title": format!("Chaos Snip Updated {tag}"),
                        "pinned": *pinned,
                    });
                    if kind % 4 == 1 {
                        params["expected_revision"] = json!(s_rev);
                    }
                    if let Some(updated) = self.check_chaos_err(
                        world.client_call("snippet.update", params, Some(&pid)),
                        world,
                        ChaosErrCheck {
                            op: "snippet.update",
                            domain: ChaosOpDomain::PromptSnippet,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&s_host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        if let Some(new_rev) = updated["snippet"]["revision"].as_u64() {
                            self.core.tracked_snippets[idx].2 = new_rev;
                        }
                        world.hit("chaos.snippet.update");
                    }
                } else {
                    let idx = *snippet_pick % self.core.tracked_snippets.len();
                    let (s_host, s_id, _) = self.core.tracked_snippets[idx].clone();
                    if self
                        .check_chaos_err(
                            world.client_call("snippet.delete", json!({ "id": s_id }), Some(&pid)),
                            world,
                            ChaosErrCheck {
                                op: "snippet.delete",
                                domain: ChaosOpDomain::PromptSnippet,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&s_host),
                                extra: ChaosActiveFaults::default(),
                            },
                        )?
                        .is_some()
                    {
                        self.core.tracked_snippets.remove(idx);
                        world.hit("chaos.snippet.delete");
                    }
                }
                if *kind % 5 == 0
                    && let Some(prompts_val) = self.check_chaos_err(
                        world.client_call(
                            "chat.user_prompts.list",
                            json!({
                                "project_id": pid,
                                "limit": 25,
                                "max_chars_per_prompt": 120,
                            }),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "chat.user_prompts.list",
                            domain: ChaosOpDomain::PromptSnippet,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )?
                {
                    let count = prompts_val["prompts"].as_array().map_or(0, Vec::len);
                    ensure!(
                        count <= canban_types::MAX_USER_PROMPTS_LIMIT,
                        "chat.user_prompts.list exceeded MAX_USER_PROMPTS_LIMIT: {count}"
                    );
                    world.hit("chaos.chat.user_prompts.list");
                }
            }
            ChaosOp::WorkflowQueueTriggerOp {
                kind,
                card_pick,
                tag,
            } => {
                if self.profile.has_feature(ChaosFeature::Workflows) {
                    let wf_host = self.wf.wf_host.clone();
                    let wf_pid = self.wf.wf_pid.clone();
                    let wf_cards: Vec<String> = self
                        .core
                        .cards
                        .iter()
                        .filter(|c| {
                            c.shared
                                && c.host == wf_host
                                && !self.core.archived_cards.contains(&c.cid)
                        })
                        .map(|c| c.cid.clone())
                        .collect();
                    if !wf_cards.is_empty() {
                        let cid = &wf_cards[*card_pick % wf_cards.len()];
                        let tid = format!("thread:card:{cid}");
                        if kind % 3 == 1 && !self.core.tracked_queued_wf_threads.is_empty() {
                            let q_idx = *card_pick % self.core.tracked_queued_wf_threads.len();
                            let q_tid = self.core.tracked_queued_wf_threads[q_idx].clone();
                            if self
                                .check_chaos_err(
                                    world.client_call(
                                        "workflow.queue.cancel",
                                        json!({ "thread_id": q_tid }),
                                        Some(&wf_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "workflow.queue.cancel",
                                        domain: ChaosOpDomain::Workflow,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&wf_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?
                                .is_some()
                            {
                                self.core.tracked_queued_wf_threads.remove(q_idx);
                                world.hit("chaos.workflow_queue.cancel");
                            }
                        } else if kind % 3 == 1 {
                            if self
                                .check_chaos_err(
                                    world.client_call(
                                        "workflow.queue.cancel",
                                        json!({ "thread_id": tid }),
                                        Some(&wf_pid),
                                    ),
                                    world,
                                    ChaosErrCheck {
                                        op: "workflow.queue.cancel",
                                        domain: ChaosOpDomain::Workflow,
                                        client_id: Some(PRIMARY_CLIENT),
                                        target_host: Some(&wf_host),
                                        extra: ChaosActiveFaults::default(),
                                    },
                                )?
                                .is_some()
                            {
                                world.hit("chaos.workflow_queue.cancel");
                            }
                        } else if let Some(res) = self.check_chaos_err(
                            world.client_call(
                                "workflow.trigger",
                                json!({
                                    "thread_id": tid,
                                    "workflow_id": "chaos-flow",
                                    "entry": "start",
                                    "request_key": format!("chaos-wft-{seed}-{tag}"),
                                }),
                                Some(&wf_pid),
                            ),
                            world,
                            ChaosErrCheck {
                                op: "workflow.trigger",
                                domain: ChaosOpDomain::Workflow,
                                client_id: Some(PRIMARY_CLIENT),
                                target_host: Some(&wf_host),
                                extra: ChaosActiveFaults::default(),
                            },
                        )? {
                            match res["status"].as_str() {
                                Some("queued") => {
                                    if !self.core.tracked_queued_wf_threads.contains(&tid) {
                                        self.core.tracked_queued_wf_threads.push(tid);
                                    }
                                    world.hit("chaos.workflow_trigger.queued");
                                }
                                Some("started") => {
                                    world.hit("chaos.workflow_trigger.started");
                                }
                                other => {
                                    bail!("unexpected workflow.trigger status: {other:?}");
                                }
                            }
                        }
                    }
                }
            }
            ChaosOp::AutopilotOp {
                kind,
                host_idx,
                tag,
            } => {
                let (host, pid) =
                    if kind % 4 != 0 && !self.core.tracked_autopilot_projects.is_empty() {
                        let tracked: Vec<(String, String)> = self
                            .core
                            .tracked_autopilot_projects
                            .iter()
                            .cloned()
                            .collect();
                        tracked[*host_idx % tracked.len()].clone()
                    } else {
                        self.core.host_projects[*host_idx % self.core.host_projects.len()].clone()
                    };
                let key = (host.clone(), pid.clone());
                let is_tracked = self.core.tracked_autopilot_projects.contains(&key);
                if !is_tracked || kind % 4 == 0 {
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "autopilot.start",
                            json!({
                                "project_id": pid,
                                "goal": format!("Chaos autopilot goal {tag}"),
                                "card_cap": 2,
                                "max_wakeups": 3,
                            }),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "autopilot.start",
                            domain: ChaosOpDomain::Autopilot,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        ensure!(
                            res["autopilot"]["status"].as_str() == Some("running"),
                            "autopilot.start must return running status, got {}",
                            res["autopilot"]["status"]
                        );
                        self.core.tracked_autopilot_projects.insert(key);
                        world.hit("chaos.autopilot.start");
                    }
                } else if kind % 4 == 1 {
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "autopilot.pause",
                            json!({
                                "project_id": pid,
                                "summary": format!("Chaos pause {tag}"),
                            }),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "autopilot.pause",
                            domain: ChaosOpDomain::Autopilot,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        ensure!(
                            res["autopilot"]["status"].as_str() == Some("paused"),
                            "autopilot.pause must return paused status, got {}",
                            res["autopilot"]["status"]
                        );
                        ensure!(
                            res["autopilot"]["pending_wakeup_at"].is_null(),
                            "autopilot.pause must clear pending_wakeup_at, got {}",
                            res["autopilot"]["pending_wakeup_at"]
                        );
                        world.hit("chaos.autopilot.pause");
                    }
                } else if kind % 4 == 2 {
                    if let Some(res) = self.check_chaos_err(
                        world.client_call(
                            "autopilot.resume",
                            json!({ "project_id": pid }),
                            Some(&pid),
                        ),
                        world,
                        ChaosErrCheck {
                            op: "autopilot.resume",
                            domain: ChaosOpDomain::Autopilot,
                            client_id: Some(PRIMARY_CLIENT),
                            target_host: Some(&host),
                            extra: ChaosActiveFaults::default(),
                        },
                    )? {
                        ensure!(
                            res["autopilot"]["status"].as_str() == Some("running"),
                            "autopilot.resume must return running status, got {}",
                            res["autopilot"]["status"]
                        );
                        world.hit("chaos.autopilot.resume");
                    }
                } else if let Some(res) = self.check_chaos_err(
                    world.client_call("autopilot.stop", json!({ "project_id": pid }), Some(&pid)),
                    world,
                    ChaosErrCheck {
                        op: "autopilot.stop",
                        domain: ChaosOpDomain::Autopilot,
                        client_id: Some(PRIMARY_CLIENT),
                        target_host: Some(&host),
                        extra: ChaosActiveFaults::default(),
                    },
                )? {
                    ensure!(
                        res["autopilot"]["status"].as_str() == Some("off"),
                        "autopilot.stop must return off status, got {}",
                        res["autopilot"]["status"]
                    );
                    ensure!(
                        res["autopilot"]["pending_wakeup_at"].is_null(),
                        "autopilot.stop must clear pending_wakeup_at, got {}",
                        res["autopilot"]["pending_wakeup_at"]
                    );
                    self.core.tracked_autopilot_projects.remove(&key);
                    world.hit("chaos.autopilot.stop");
                }
            }

            _ => unreachable!("non-core ChaosOp routed to exec_core_op"),
        }
        Ok(())
    }

    pub(super) fn resolve_open_permissions_before_quiesce(
        &mut self,
        world: &mut SimWorld,
    ) -> Result<()> {
        self.resolve_open_permissions_excluding(world, None)
    }

    pub(super) fn resolve_open_permissions_excluding(
        &mut self,
        world: &mut SimWorld,
        excluded_host: Option<&str>,
    ) -> Result<()> {
        let seed = self.seed;
        let perm_hosts: Vec<(String, String)> = {
            let mut hs = Vec::new();
            if self.profile.is_desktop_local()
                && excluded_host != Some("local")
                && excluded_host != Some("local-server")
                && world.server("local-server").is_some()
            {
                hs.push(("local".to_owned(), "local-server".to_owned()));
            }
            for remote in &self.core.remotes {
                if excluded_host == Some(remote.as_str()) {
                    continue;
                }
                if world.server(remote).is_some() {
                    hs.push((remote.clone(), remote.clone()));
                }
            }
            hs
        };
        let mut resolved_perm_ids: BTreeSet<String> = BTreeSet::new();
        for round in 0..8usize {
            let mut open_perms: Vec<(String, String, u64)> = Vec::new();
            let mut has_active_acp = false;
            for (client_hid, srv_name) in &perm_hosts {
                // [B-ORACLE] Read-only snapshot inspection to locate open human permission prompts.
                if let Some(srv) = world.server(srv_name)
                    && let Ok(snap) = srv.snapshot()
                {
                    if snap
                        .chat_threads
                        .iter()
                        .any(|t| t.active_acp_state.is_some_and(|s| s.is_active()))
                    {
                        has_active_acp = true;
                    }
                    for act in snap.pending_actions {
                        if act.status.is_open()
                            && act.kind == "permission"
                            && !resolved_perm_ids.contains(&act.id)
                        {
                            open_perms.push((client_hid.clone(), act.id, act.created_at));
                        }
                    }
                }
            }
            open_perms.sort_by(|a, b| {
                (a.0.as_str(), a.2, a.1.as_str()).cmp(&(b.0.as_str(), b.2, b.1.as_str()))
            });
            let mut resolved_any = false;
            for (idx, (client_hid, action_id, _)) in open_perms.into_iter().enumerate() {
                let params = json!({
                    "host_id": client_hid,
                    "action_id": action_id,
                    "resolution_request_key": format!("chaos-quiesce-perm-{seed}-{round}-{idx}"),
                    "decision": "approve",
                    "option_id": "allow_once",
                    "choice": "approve",
                });
                let res = match world.client_call("action.resolve", params.clone(), None) {
                    Ok(v) => Ok(v),
                    Err(_) if client_hid != "local" => {
                        let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                            Ok(host_is_connected(w, PRIMARY_CLIENT, &client_hid))
                        });
                        world.client_call("action.resolve", params, None)
                    }
                    Err(e) => Err(e),
                };
                if res.as_ref().is_ok_and(|v| v["offline_queued"] != true) {
                    resolved_perm_ids.insert(action_id);
                    resolved_any = true;
                }
            }
            let has_queued_chat = world.client_names().into_iter().any(|cname| {
                world.client_sync_items_on(&cname).iter().any(|item| {
                    excluded_host != Some(item.host_id.as_str())
                        && matches!(item.state, SyncItemState::Queued | SyncItemState::InFlight)
                        && matches!(item.kind.as_str(), "Send Chat Message" | "Steer Chat Turn")
                })
            });
            if !resolved_any && !has_queued_chat && !has_active_acp {
                break;
            }
            let _ = world.wait_until(2_500, |w| {
                let new_open_perm = perm_hosts.iter().any(|(_, srv_name)| {
                    w.server(srv_name)
                        .and_then(|s| s.snapshot().ok())
                        .is_some_and(|snap| {
                            snap.pending_actions.iter().any(|a| {
                                a.status.is_open()
                                    && a.kind == "permission"
                                    && !resolved_perm_ids.contains(&a.id)
                            })
                        })
                });
                if new_open_perm {
                    return Ok(true);
                }
                let still_queued_chat = w.client_names().into_iter().any(|cname| {
                    w.client_sync_items_on(&cname).iter().any(|item| {
                        excluded_host != Some(item.host_id.as_str())
                            && matches!(item.state, SyncItemState::Queued | SyncItemState::InFlight)
                            && matches!(item.kind.as_str(), "Send Chat Message" | "Steer Chat Turn")
                    })
                });
                let still_active_acp = perm_hosts.iter().any(|(_, srv_name)| {
                    w.server(srv_name)
                        .and_then(|s| s.snapshot().ok())
                        .is_some_and(|snap| {
                            snap.chat_threads
                                .iter()
                                .any(|t| t.active_acp_state.is_some_and(|s| s.is_active()))
                        })
                });
                Ok(!still_queued_chat && !still_active_acp)
            });
        }
        Ok(())
    }

    fn verify_quiescence_and_budgets(
        &mut self,
        world: &mut SimWorld,
        web_client: &mut ChaosWebClient,
        op_count: usize,
    ) -> Result<()> {
        // Observe recovery before any forced polling or conflict resolution.
        world.hit("chaos.natural_quiesce_checked");
        let check_global_env =
            self.profile.is_desktop_local() && self.core.env_secret_saved_count > 0;
        let remotes = &self.core.remotes;
        let oracle = &self.oracle;
        world.quiesce_natural_with(2 * RPC_READ_TIMEOUT_MS, |world| {
            oracle.check_client_server_convergence_with(world, |item| {
                archived_edit_race(world, item)
            })?;
            if check_global_env {
                let local_env = world.server("local-server").unwrap().snapshot()?.global_env;
                for remote in remotes {
                    let remote_env = world.server(remote).unwrap().snapshot()?.global_env;
                    ensure!(
                        remote_env == local_env,
                        "Chaos remote host `{remote}` global_env diverged during natural recovery"
                    );
                }
            }
            Ok(())
        })?;
        world.hit("chaos.natural_quiesce_recovered");
        if check_global_env {
            world.hit("chaos.global_env_converged");
        }

        // Resolve ONLY genuine `SyncItemState::Conflict` items (cycling through ALL SyncAction
        // variants: Retry, UseMine, UseEdited, Discard!) plus the specific expected offline-edit
        // vs server-archive race across ALL live simulated clients.
        let mut retry_used = false;
        for round in 0..8usize {
            let mut any_resolved = false;
            for cname in world.client_names() {
                let sync_items = world.client_sync_items_on(&cname);
                let conflicts: Vec<_> = sync_items
                    .iter()
                    .filter(|i| matches!(i.state, SyncItemState::Conflict))
                    .cloned()
                    .collect();
                let expected_archived_fails: Vec<_> = sync_items
                    .iter()
                    .filter(|item| archived_edit_race(world, item))
                    .cloned()
                    .collect();
                if conflicts.is_empty() && expected_archived_fails.is_empty() {
                    continue;
                }
                any_resolved = true;
                for item in expected_archived_fails {
                    world.client_sync_action_on(
                        &cname,
                        &item.host_id,
                        &item.mutation_id,
                        SyncAction::Discard,
                    )?;
                    world.hit("chaos.archived_edit_race_discarded");
                }
                for (idx, item) in conflicts.into_iter().enumerate() {
                    let action = if !retry_used && round == 0 {
                        retry_used = true;
                        SyncAction::Retry
                    } else {
                        match (idx + round) % 3 {
                            0 => SyncAction::UseMine,
                            1 => SyncAction::UseEdited {
                                fields: BTreeMap::from([(
                                    "title".into(),
                                    format!("Chaos Resolved {round}-{idx}"),
                                )]),
                            },
                            _ => SyncAction::Discard,
                        }
                    };
                    world.client_sync_action_on(
                        &cname,
                        &item.host_id,
                        &item.mutation_id,
                        action,
                    )?;
                }
            }
            if !any_resolved {
                break;
            }
            let oracle = &self.oracle;
            world.quiesce_natural_with(RPC_READ_TIMEOUT_MS + 30_000, |world| {
                oracle.check_client_server_convergence_with(world, |item| {
                    archived_edit_race(world, item)
                })
            })?;
        }

        self.observe_delivery_batches_if_enabled(world);

        // Mounted Desktop + Native Mobile + WebUI (`WebSyncEngine`) Randomized Swarm UI/WAN Chaos
        // Driver (runs on full chaos runs with >= 15 ops so shrink stays fast).
        if op_count >= 15 {
            world.repair_all();
            // Disable enabled chaos bot schedules before mounted UI/ACP swarm tests so a
            // `*/15 * * * *` cron tick (e.g. `t=100_000ms` = `22:15:00Z`) cannot fire mid-steer
            // and consume `ui_wan_swarm_chaos`'s scripted `SimAcpBackend` turns.
            let enabled_bot_schedules: Vec<(String, String)> = {
                let mut out = Vec::new();
                for (srv_name, handle) in &world.servers {
                    let client_hid = if srv_name == "local-server" {
                        "local".to_owned()
                    } else {
                        srv_name.clone()
                    };
                    if let Some(srv) = handle.server()
                        && let Ok(snap) = srv.snapshot()
                    {
                        for sched in snap.bot_schedules {
                            if sched.enabled {
                                out.push((client_hid.clone(), sched.id));
                            }
                        }
                    }
                }
                out
            };
            for (client_hid, sched_id) in enabled_bot_schedules {
                let _ = world.client_call(
                    "bot.schedule.update",
                    json!({
                        "host_id": client_hid,
                        "id": sched_id,
                        "enabled": false,
                    }),
                    None,
                );
            }
            let _ = world.wait_until(15_000, all_servers_zero_active_turns);
            let target_remote = self.core.remotes.first().map(String::as_str);
            crate::scenarios::ui_wan_swarm_chaos::run_ui_wan_swarm_chaos_slice(
                world,
                self.seed,
                self.profile.is_desktop_local(),
                target_remote,
            )?;
            world.heal_and_quiesce(20_000)?;
            self.settle_post_ui_swarm_turns(world)?;
        }

        web_client.verify_quiescence(world)?;

        self.oracle.check_read_your_writes(world)?;
        self.oracle.check_at_most_once(world)?;
        self.oracle.check_quiescent_invariants(world)?;

        // Enforce strict multi-host wire-byte and principled `app_state_call_count()` budgets.
        let wire_snaps = world.sample_remote_transport_wire_stats();
        for (host_id, ws) in &wire_snaps {
            ensure!(
                ws.stats.wire_bytes <= 32 * 1024 * 1024,
                "[{host_id}] CHAOS WIRE BUDGET VIOLATION: remote transport wire_bytes={} exceeded 32 MiB",
                ws.stats.wire_bytes
            );
        }
        let fault_count = world.fault_count();
        let ui_swarm_overhead = if op_count >= 15 { 140u64 } else { 0u64 };
        for (host_name, handle) in &world.servers {
            if let Some(srv) = handle.server() {
                let native_clients = if host_name == "local-server" {
                    1u64
                } else {
                    world.clients.len().max(1) as u64
                };
                let has_web_client = (self.profile.is_desktop_local()
                    && host_name == "local-server")
                    || (!self.profile.is_desktop_local() && host_name == "remote-a");
                let active_clients = native_clients.saturating_add(u64::from(has_web_client));
                let base_ops_budget = (op_count as u64)
                    .saturating_mul(2u64.saturating_add(active_clients.saturating_mul(2)));
                let fault_reconnect_budget =
                    fault_count.saturating_mul(active_clients.saturating_mul(6));
                let max_app_state_per_server = base_ops_budget
                    .saturating_add(fault_reconnect_budget)
                    .saturating_add(ui_swarm_overhead)
                    .max(80);
                let calls = srv.app_state_call_count();
                ensure!(
                    calls <= max_app_state_per_server,
                    "[{host_name}] CHAOS APP_STATE BUDGET VIOLATION: app_state_call_count={calls} exceeded budget {max_app_state_per_server} for {op_count} ops (clients={active_clients}, faults={fault_count}, ui_swarm={ui_swarm_overhead})"
                );
            }
        }
        ensure!(
            self.swarm_read_cache.reads.total_bytes() <= self.profile.read_cache_budget_bytes,
            "Swarm ReadCache byte budget exceeded at quiescence: {} > {}",
            self.swarm_read_cache.reads.total_bytes(),
            self.profile.read_cache_budget_bytes
        );
        world.hit("chaos.swarm_read_cache_budget_verified");
        world.hit("chaos.wire_and_app_state_budget_checked");
        Ok(())
    }
}

/// Deep online invariant checker executed after every chaos step and after final quiesce.
///
/// Enforces fast, bounded per-step invariants before quiescence so transient mid-chaos
/// violations that would otherwise self-heal are caught on the exact offending step:
/// 1. Scheduler (`active_count <= max_agents`) & workflow bounds (`<= 1` active run per card,
///    `waiting_approval` human-gate parity).
/// 2. O(delta) incremental secret-leak scan over mutated live server snapshots, Herdr inputs,
///    and live client `.outbox.json` files.
/// 3. `at_most_once` operation-receipt and materialized side-effect uniqueness on live servers.
/// 4. Server-side card monotonicity/presence and client-to-server committed-write monotonicity.
/// 5. Per-host `exec_cmds` rate guardrail (`exec_cmds / virtual_secs`) so polling storms fail fast.
#[derive(Default)]
struct OnlineChaosChecker {
    secret_scanner: crate::oracle::OnlineSecretScanTracker,
    receipt_checker: crate::oracle::OnlineReceiptUniquenessTracker,
    client_ryw: crate::oracle::OnlineClientRywTracker,
}

impl OnlineChaosChecker {
    /// Burst allowance for initial setup/worktree operations before sustained rate applies.
    const EXEC_CMD_BURST_ALLOWANCE: u64 = 250;
    /// Maximum sustained `exec_cmds` per virtual second per host after warmup.
    const EXEC_CMD_MAX_PER_SEC: u64 = 10;
    /// Virtual-time warmup threshold (seconds) before enforcing the sustained rate guardrail.
    const EXEC_CMD_WARMUP_SECS: u64 = 30;

    fn check_step(
        &mut self,
        world: &SimWorld,
        oracle: &mut InvariantOracle,
        step_label: &str,
    ) -> Result<()> {
        let cache = crate::oracle::StepSnapshotCache::capture(world)?;

        if oracle
            .runtime
            .check_online_scheduler_and_workflow_bounds(world, &cache, step_label)?
        {
            world.hit("chaos.online_scheduler_bounds_checked");
        }
        if self
            .secret_scanner
            .check_step(world, &cache, oracle.tracked_secrets(), step_label)?
        {
            world.hit("chaos.online_secret_scan_checked");
        }
        if self.receipt_checker.check_step(world, &cache, step_label)? {
            world.hit("chaos.online_receipt_uniqueness_checked");
        }
        if self.client_ryw.check_step(world, &cache, step_label)? {
            world.hit("chaos.online_client_ryw_checked");
        }

        self.check_exec_cmd_rate(world, step_label)?;
        world.hit("chaos.online_checker_step");
        Ok(())
    }

    fn check_exec_cmd_rate(&self, world: &SimWorld, step_label: &str) -> Result<()> {
        let elapsed_secs = world.elapsed_ms() / 1_000;
        if elapsed_secs < Self::EXEC_CMD_WARMUP_SECS {
            return Ok(());
        }
        let max_exec_cmds = Self::EXEC_CMD_BURST_ALLOWANCE
            .saturating_add(elapsed_secs.saturating_mul(Self::EXEC_CMD_MAX_PER_SEC));
        for (host_name, handle) in &world.servers {
            let exec_cmds = handle.exec.command_count() as u64;
            ensure!(
                exec_cmds <= max_exec_cmds,
                "[{host_name}] ONLINE CHECKER EXEC_CMD STORM at {step_label}: exec_cmds={exec_cmds} over {elapsed_secs}s ({:.1} cmds/s) exceeded guardrail {max_exec_cmds} ({} + {}/s)",
                exec_cmds as f64 / elapsed_secs.max(1) as f64,
                Self::EXEC_CMD_BURST_ALLOWANCE,
                Self::EXEC_CMD_MAX_PER_SEC
            );
        }
        Ok(())
    }
}

/// Execute an explicit `(profile, ops)` sequence deterministically.
pub fn run_ops(seed: u64, profile: &ChaosProfile, ops: &[ChaosStep]) -> Result<u64> {
    let mut cfg = if profile.is_desktop_local() {
        SimWorldConfig::desktop_default(seed, "chaos")
    } else {
        SimWorldConfig::mobile_default(seed, "chaos")
    };
    cfg.remote_hosts = profile.remote_hosts.clone();
    cfg.host_clock_skew_ms = profile.host_clock_skew_ms.clone();
    cfg.min_latency_ms = profile.min_latency_ms;
    cfg.max_latency_ms = profile.max_latency_ms;
    cfg.fail_rate = 0.0;
    if profile.has_feature(ChaosFeature::MultiClient) {
        cfg.extra_clients = vec![SECONDARY_CLIENT.into()];
    }
    cfg.framed_local_transport = profile.uses_framed_local_transport();
    if profile.is_full_durability() {
        cfg.fs_durability = FsDurability::Full;
        cfg.sqlite_synchronous_off = false;
    }

    run_with_world(cfg, |world| {
        world.trace.set_ops(ops.len());
        world.trace.mix_str(if profile.is_desktop_local() {
            "profile:desktop"
        } else {
            "profile:mobile"
        });
        if profile.uses_framed_local_transport() {
            world.trace.mix_str("transport:local_framed");
        }
        world
            .trace
            .mix_str(&format!("sub_profile:{}", profile.sub_profile.snake_name()));
        world.trace.mix_u64(profile.read_cache_budget_bytes);
        world.trace.mix_u64(profile.partition_stability_ms);
        world.trace.mix_u64(profile.unpartition_stability_ms);
        world.trace.mix_u64(profile.max_concurrent_faults as u64);
        world.hit(if profile.is_desktop_local() {
            "chaos.profile.desktop"
        } else {
            "chaos.profile.mobile"
        });
        world.hit(&format!(
            "chaos.profile.{}",
            profile.sub_profile.snake_name()
        ));
        world.hit("chaos.swarm_distribution_sampled");
        if profile.sub_profile == ChaosSubProfile::ContinuousSwarm {
            world.hit("chaos.continuous_swarm_active");
        }
        if profile.has_feature(ChaosFeature::ColocateWorkflowAndGitHub) {
            world.hit("chaos.profile.colocated_wf_github");
        }
        if profile.is_full_durability() {
            world.hit("chaos.full_durability_profile");
        }

        let mut runner = ChaosRunner::setup(world, seed, profile)?;
        let web_server_key: &'static str = if profile.is_desktop_local() {
            "local-server"
        } else {
            "remote-a"
        };
        let mut web_client = ChaosWebClient::new(world, web_server_key, seed)?;

        if profile.has_base_fail_rate() {
            let rate = ratio_to_turmoil_rate(profile.base_fail_rate_ratio);
            for r in &runner.core.remotes {
                world.set_link_fail_rate(PRIMARY_CLIENT, r, rate);
                if profile.has_feature(ChaosFeature::MultiClient) {
                    world.set_link_fail_rate(SECONDARY_CLIENT, r, rate);
                }
            }
        }
        if profile.sub_profile == ChaosSubProfile::ContinuousSwarm && profile.wan_rtt_max_ms > 50 {
            let one_way_min = (profile.wan_rtt_min_ms / 2).max(1);
            let one_way_max = (profile.wan_rtt_max_ms / 2).max(one_way_min);
            for r in &runner.core.remotes {
                world.set_link_latency(PRIMARY_CLIENT, r, Duration::from_millis(one_way_min));
                world.set_link_max_message_latency(
                    PRIMARY_CLIENT,
                    r,
                    Duration::from_millis(one_way_max),
                );
                if profile.has_feature(ChaosFeature::MultiClient) {
                    world.set_link_latency(SECONDARY_CLIENT, r, Duration::from_millis(one_way_min));
                    world.set_link_max_message_latency(
                        SECONDARY_CLIENT,
                        r,
                        Duration::from_millis(one_way_max),
                    );
                }
                if profile.wan_asym_read_ms > 0 {
                    world.stream_fault_policy().set_for_host(
                        r.clone(),
                        crate::net::StreamFaultConfig {
                            extra_read_latency_ms: profile.wan_asym_read_ms,
                            ..crate::net::StreamFaultConfig::default()
                        },
                    );
                }
            }
        }

        let mut editor = super::file_editor_ui::EditorSession::new(
            world.now_ms(),
            seed,
            json!({"path":"/sim/reading.txt","text":super::file_editor_ui::fixture(),"revision":"1"}),
        )?;
        editor.edit(48)?;
        let mut terminal = super::terminal_reading::TerminalReading::new();
        let first = world.client_merged_snapshot()?;
        let comment_card = first
            .cards
            .first()
            .context("no Card for conversation replay")?
            .id
            .clone();
        let mut comment_frames = vec![comment_snapshot(&first, &comment_card)];
        let mut typing = vec![Some(0)];
        let mut online_checker = OnlineChaosChecker::default();
        online_checker.check_step(world, &mut runner.oracle, "init")?;

        for (step_idx, step) in ops.iter().enumerate() {
            let op = &step.backend;
            if let Some((history, count)) = step.output {
                terminal.output(history, count)?;
                world.hit(if history {
                    "chaos.terminal_history_held"
                } else {
                    "chaos.terminal_followed"
                });
            }
            match step.editor {
                Some(EditorInteraction::EditAt(line)) => {
                    editor.edit(line)?;
                    world.hit("chaos.editor_draft_selection");
                }
                Some(EditorInteraction::SwitchWithPendingRead) => {
                    editor.late_read(world.client_merged_snapshot()?)?;
                    world.hit("chaos.editor_late_read");
                }
                Some(EditorInteraction::Download(tag)) => {
                    editor.download_current(tag)?;
                    world.hit("chaos.editor_download");
                }
                None => {}
            }
            world.trace.mix_u64(step_idx as u64);

            runner.dispatch_op(world, step_idx, op)?;

            if profile.sub_profile == ChaosSubProfile::ContinuousSwarm
                && profile.wan_asym_read_ms > 0
            {
                for r in &runner.core.remotes {
                    let cur = world.stream_fault_policy().effective_config(Some(r));
                    if cur == crate::net::StreamFaultConfig::default() {
                        world.stream_fault_policy().set_for_host(
                            r.clone(),
                            crate::net::StreamFaultConfig {
                                extra_read_latency_ms: profile.wan_asym_read_ms,
                                ..crate::net::StreamFaultConfig::default()
                            },
                        );
                    }
                }
            }

            if let Some(ref web_op) = step.web {
                web_client.execute_op(world, web_op)?;
            }

            world.advance(Duration::from_millis(80))?;
            for cname in world.client_names() {
                let raw_evs = world.drain_client_events_named(&cname);
                if !raw_evs.is_empty() {
                    let backend_evs: Vec<canban_ui::backend::BackendEvent> = raw_evs
                        .into_iter()
                        .map(canban_ui::backend::BackendEvent::from_client_event)
                        .collect();
                    let runtime_only = canban_ui::is_runtime_only_event_batch(&backend_evs);
                    let plan = canban_ui::plan_backend_events(backend_evs, true);
                    if runtime_only && !plan.host_events.is_empty() {
                        ensure!(
                            plan.refresh_action == canban_ui::BackendRefreshAction::Runtime,
                            "[{cname}] runtime-only event batch did not plan Runtime refresh: {plan:?}"
                        );
                    }
                }
            }
            runner.observe_delivery_batches_if_enabled(world);
            if runner.faults.auth.is_revoked() {
                runner.oracle.check_auth_failed_zero_dials(world)?;
            }
            let snapshot = world.client_merged_snapshot()?;
            if comment_frames.len() == step_idx + 1
                && snapshot.cards.iter().any(|c| c.id == comment_card)
            {
                comment_frames.push(comment_snapshot(&snapshot, &comment_card));
                typing.push(step.reply);
            }
            editor
                .refresh(snapshot)
                .with_context(|| format!("Editor refresh after step {step_idx}: {op:?}"))?;
            world.hit("chaos.editor_snapshot_stable");
            runner.oracle.check_step_invariants(world)?;
            online_checker.check_step(world, &mut runner.oracle, &format!("step {step_idx}"))?;
        }

        if comment_frames.len() > 1 {
            super::mobile_ui::verify_comment(
                world.now_ms(),
                &comment_card,
                &comment_frames,
                &typing,
            )?;
            world.hit("chaos.comment_draft_survives_sync");
        }

        if profile.sub_profile == ChaosSubProfile::ContinuousSwarm && profile.wan_rtt_max_ms > 50 {
            for r in &runner.core.remotes {
                world.set_link_latency(
                    PRIMARY_CLIENT,
                    r,
                    Duration::from_millis(profile.min_latency_ms),
                );
                world.set_link_max_message_latency(
                    PRIMARY_CLIENT,
                    r,
                    Duration::from_millis(profile.max_latency_ms),
                );
                if profile.has_feature(ChaosFeature::MultiClient) {
                    world.set_link_latency(
                        SECONDARY_CLIENT,
                        r,
                        Duration::from_millis(profile.min_latency_ms),
                    );
                    world.set_link_max_message_latency(
                        SECONDARY_CLIENT,
                        r,
                        Duration::from_millis(profile.max_latency_ms),
                    );
                }
            }
        }

        // Enter Dirty-State Safety -> Random-Core Liveness directly from the end-of-chaos
        // cluster WITHOUT pre-healing all hosts first, followed by full-heal verification.
        runner.run_safety_extreme_to_liveness_core(
            world,
            &mut web_client,
            web_server_key,
            ops.len(),
        )?;
        runner.repair_all_and_recover_auth(world)?;
        runner.cleanup_schedules_and_github_before_quiesce(world)?;
        runner.restore_archived_project_before_quiesce(world)?;
        runner.resolve_open_permissions_before_quiesce(world)?;
        runner.verify_quiescence_and_budgets(world, &mut web_client, ops.len())?;
        online_checker.check_step(world, &mut runner.oracle, "post-quiesce")?;

        Ok(finalize_digest(world))
    })
}

#[inline(never)]
fn all_servers_zero_active_turns(world: &SimWorld) -> Result<bool> {
    for handle in world.servers.values() {
        let Some(srv) = handle.server() else {
            continue;
        };
        let snaps = srv.live_acp_session_snapshots();
        for snap in &snaps {
            if snap.3.has_active_turn() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

impl ChaosRunner<'_> {
    /// Settles any permissions and legitimate card-workflow ACP turns spawned by
    /// `run_ui_wan_swarm_chaos_slice` within a bounded virtual-time window (without weakening
    /// `SimWorld::assert_zero_active_turns()`). Kept `#[inline(never)]` so `rustc`'s SROA pass
    /// does not inline its MIR into `verify_quiescence_and_budgets`.
    #[inline(never)]
    fn settle_post_ui_swarm_turns(&mut self, world: &mut SimWorld) -> Result<()> {
        self.resolve_open_permissions_before_quiesce(world)?;
        let _ = world.wait_until(15_000, all_servers_zero_active_turns);
        world.heal_and_quiesce(15_000)
    }
}

pub(super) fn archived_edit_race(world: &SimWorld, item: &canban_types::SyncItemView) -> bool {
    if item.state != SyncItemState::Failed {
        return false;
    }
    let message = item.message.to_ascii_lowercase();
    let Some(snapshot) = world
        .server(server_key(&item.host_id))
        .and_then(|server| server.snapshot().ok())
    else {
        return false;
    };
    if message.contains("archived or removed") || message.contains("restore the card before") {
        let raw_card = strip_host_id(&item.card_id);
        return snapshot
            .cards
            .into_iter()
            .find(|card| card.id == raw_card)
            .is_some_and(|card| !card.active());
    }
    if message.contains("cards with merged code cannot be reopened") {
        let raw_card = strip_host_id(&item.card_id);
        return snapshot
            .cards
            .into_iter()
            .find(|card| card.id == raw_card)
            .is_some_and(|card| card.resolution.is_some());
    }
    if message.contains("chat thread")
        && (message.contains("is archived") || message.contains("not found"))
    {
        let raw_tid = strip_host_id(&item.card_id);
        return snapshot
            .chat_threads
            .into_iter()
            .find(|t| t.id == raw_tid)
            .is_none_or(|t| t.archived);
    }
    false
}

pub(super) fn ratio_to_turmoil_rate(ratio: crate::prng::Ratio) -> f64 {
    if ratio.numerator == 0 {
        0.0
    } else {
        ratio.numerator as f64 / ratio.denominator as f64
    }
}

pub(super) fn is_offline_queued(val: &Value) -> bool {
    val.get("offline_queued").and_then(Value::as_bool) == Some(true)
}

pub(super) fn host_is_connected(world: &SimWorld, client_id: &str, host_id: &str) -> bool {
    world
        .client_host_summaries_on(client_id)
        .iter()
        .find(|s| s.id == host_id)
        .is_some_and(|s| s.is_connected())
}

pub(super) fn server_key(host: &str) -> &str {
    if host == "local" {
        "local-server"
    } else {
        host
    }
}

pub(super) fn strip_host_id(id: &str) -> String {
    canban_types::split_qualified_host_id(id)
        .map(|(_, r)| r.to_owned())
        .unwrap_or_else(|| id.to_owned())
}

#[derive(Clone, Debug)]
pub(super) struct TrackedCard {
    host: String,
    pid: String,
    cid: String,
    creator: &'static str,
    shared: bool,
}

pub(super) fn pick_active_card(
    world: &SimWorld,
    client_id: &str,
    cards: &[TrackedCard],
    archived: &BTreeSet<String>,
    pick: usize,
) -> Option<(String, String, String)> {
    let client_snap = world.client_merged_snapshot_on(client_id).ok();
    let active: Vec<&TrackedCard> = cards
        .iter()
        .filter(|c| {
            if archived.contains(&c.cid) {
                return false;
            }
            if c.shared {
                true
            } else {
                c.creator == client_id
                    && client_snap
                        .as_ref()
                        .is_some_and(|s| s.cards.iter().any(|sc| sc.id == c.cid && sc.active()))
            }
        })
        .collect();
    if active.is_empty() {
        return None;
    }
    let chosen = active[pick % active.len()];
    Some((chosen.host.clone(), chosen.pid.clone(), chosen.cid.clone()))
}

pub(super) fn lookup_card_rev(world: &SimWorld, qualified_cid: &str) -> u64 {
    lookup_card_rev_on(world, PRIMARY_CLIENT, qualified_cid)
}

pub(super) fn lookup_card_rev_on(world: &SimWorld, client_id: &str, qualified_cid: &str) -> u64 {
    world
        .client_merged_snapshot_on(client_id)
        .ok()
        .and_then(|snap| {
            snap.cards
                .iter()
                .find(|c| c.id == qualified_cid)
                .map(|c| c.revision)
        })
        .unwrap_or(1)
}

/// Deterministically shrink a failing `(seed, max_ops)` Chaos trace via prefix binary search
/// followed by delta-debugging (`ddmin`) chunk and single-op deletion.
/// Returns `Ok(None)` if the seed passes without failing.
pub fn shrink(seed: u64, max_ops: usize) -> Result<Option<ShrinkReport>> {
    let (profile, ops) = generate_ops(seed, max_ops);
    let original_len = ops.len();
    let initial_err = match run_ops(seed, &profile, &ops) {
        Ok(_) => return Ok(None),
        Err(e) => format!("{e:#}"),
    };
    let (minimized, attempts, final_err) = shrink_ops(ops, initial_err, 64, |candidate| {
        run_ops(seed, &profile, candidate)
            .err()
            .map(|e| format!("{e:#}"))
    });
    Ok(Some(ShrinkReport {
        seed,
        original_len,
        minimized_len: minimized.len(),
        attempts: attempts + 1,
        ops: minimized,
        error: final_err,
    }))
}
