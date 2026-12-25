//! Swarm-Testing Randomized Chaos DST + Deterministic Shrinker (`chaos::shrink`):
//! - 6 focused deterministic Swarm Sub-Profiles (`ChaosSubProfile`: `DeliveryAndStorage`,
//!   `WorkflowAndSchedule`, `AuthMultiClientBlackhole`, `SessionsMentionReclaimClock`,
//!   `BundleGitHubPartition`, `FullMix`) selected deterministically from `seed` and preserved
//!   verbatim by `chaos::shrink`.
//! - 100% materialized `Vec<ChaosStep>` enabling exact replay & prefix+ddmin shrinking across
//!   core Kanban CRUD, workflows (`agent`/`script`/`deliver` + `workflow.apply` hot-updates),
//!   cron schedules (`skip`/`queue`/`allow`, carded & cardless), worktree + merge batches,
//!   `StorageFaultInjector` (`Busy`/`IoError`), `FaultyStream` byte-stream faults & >keepalive
//!   half-open blackhole stalls, 2-client concurrent races, `agent.*` / `@mention` / `card.adopt`
//!   / `viewer.presence`, `review.*` / `github.pr.*`, `draft.*`, `subscription.*`,
//!   `project.export` / `project.import`, live `device.revoke` + re-pair, secondary
//!   `project.archive`/`restore`, NTP clock steps/drift, and `FsDurability::Full` slices.
//! - Honest Armed-vs-Fired fault telemetry (`record_fault_armed` / `record_fault_fired`) with
//!   zero vacuous armed faults, split `chaos.delivery_batch_entered` vs `chaos.worktree_delivery_ops`,
//!   live-stream-gated `chaos.faulty_stream_*`, and unassisted convergence before conflict
//!   resolution and final `InvariantOracle` checks.
use crate::{
    exec::{SimGitRepo, SimShellOutcome},
    github::SimIssue,
    herdr::RunFault,
    net::StreamFaultConfig,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    web_sim::{SimHttpFault, SimWebEngineHandle, SimWebHost, SimWebStorage},
    world::{
        FsDurability, PRIMARY_CLIENT, SIM_PORT, SimWorld, SimWorldConfig, StorageFaultKind,
        run_with_world,
    },
};
use anyhow::{Context, Result, bail, ensure};
use canban_pty::PtyBackend as _;
use canban_types::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, EnvEntryMeta,
    FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE, FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB,
    FP_HERDR_AFTER_SEND_BEFORE_DB, FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB,
    FP_OUTBOX_MID_WRITE_TRUNCATE, FailpointAction, GLOBAL_PROJECT_ID, HostConnectionState,
    HostTransport, MAIN_THREAD_ID, MAX_MESSAGES_PER_THREAD, SavedHost, SyncAction, SyncItemState,
    unqualified_entity_id,
};
use canban_ui::web_engine::{
    WEB_CHAT_CACHE_STORAGE_KEY, WEB_CHAT_OUTBOX_STORAGE_KEY, WEB_DEVICE_PREFS_STORAGE_KEY,
    WEB_SESSION_PREFS_STORAGE_KEY, WS_CLOSE_SESSION_REVOKED, WS_PING_PROBE_TIMEOUT_MS,
    WebHost as _, WsAction, restore_project_from_prefs,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const SECONDARY_CLIENT: &str = "ui-client-2";
const NUM_CHAOS_OP_KINDS: usize = 46;
const RPC_READ_TIMEOUT_MS: u64 = canban_transport::DEFAULT_RPC_READ_TIMEOUT.as_millis() as u64;
const WEB_CHAOS_THEMES: [&str; 6] = [
    "canban",
    "dracula",
    "nord",
    "gruvbox",
    "tokyo-night",
    "one-dark",
];

const CHAOS_WORKFLOW_YAML: &str = r#"schema: 15
id: chaos-flow
name: Chaos Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: plan
steps:
  - id: plan
    uses: agent
    with:
      runtime: codex
      instruction: Execute chaos step
    next: approve
  - id: approve
    uses: approval
    with:
      title: Chaos Approval
    next: finish
    on_changes_requested: plan
  - id: finish
    uses: complete
"#;

const CHAOS_DELIVERY_WORKFLOW_YAML: &str = r#"schema: 15
id: chaos-flow
name: Chaos Delivery Flow
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: chaos_precheck
steps:
  - id: chaos_precheck
    stage: develop
    uses: script
    with:
      run: echo chaos-precheck
    next: plan
    on_failure: script_gate
  - id: script_gate
    stage: develop
    uses: approval
    with:
      title: Chaos Precheck Gate
    next: plan
    on_changes_requested: chaos_precheck
  - id: plan
    stage: develop
    uses: agent
    with:
      runtime: codex
      instruction: Execute chaos step in worktree
    next: ship
  - id: ship
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: true
      batch_size: 2
      test_command: sim-chaos-test --workspace
      max_conflict_attempts: 2
    next: finish
    on_changes_requested: plan
  - id: finish
    stage: review
    uses: complete
"#;

const CHAOS_REVIEW_WORKTREE_YAML: &str = r#"schema: 15
id: chaos-review-flow
name: Chaos Review Worktree Flow
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: finish
steps:
  - id: finish
    stage: review
    uses: complete
"#;

const CHAOS_CRON_YAML: &str = r#"schema: 15
id: chaos-cron
name: Chaos Cron Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  cron_card:
    cron: "* * * * *"
    timezone: UTC
    overlap: skip
    start_at: cron_work
    card:
      column: backlog
      title: "Chaos Cron Card #{{run_number}}"
      body: "Scheduled under chaos"
  cron_queue:
    cron: "* * * * *"
    timezone: UTC
    overlap: queue
    start_at: cron_work
  cron_allow:
    cron: "* * * * *"
    timezone: UTC
    overlap: allow
    start_at: cron_work
steps:
  - id: cron_work
    uses: agent
    with:
      runtime: codex
      instruction: Run scheduled chaos task
    next: cron_done
  - id: cron_done
    uses: complete
"#;

/// Focused Swarm Sub-Profile concentrating stress on specific subsystems while preserving
/// exact determinism for `(seed, ops)` replay and `chaos::shrink`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChaosSubProfile {
    DeliveryAndStorage,
    WorkflowAndSchedule,
    AuthMultiClientBlackhole,
    SessionsMentionReclaimClock,
    BundleGitHubPartition,
    FullMix,
}

impl ChaosSubProfile {
    pub const ALL: [ChaosSubProfile; 6] = [
        Self::DeliveryAndStorage,
        Self::WorkflowAndSchedule,
        Self::AuthMultiClientBlackhole,
        Self::SessionsMentionReclaimClock,
        Self::BundleGitHubPartition,
        Self::FullMix,
    ];

    pub fn from_seed(seed: u64) -> Self {
        match seed % 6 {
            0 => Self::DeliveryAndStorage,
            1 => Self::WorkflowAndSchedule,
            2 => Self::AuthMultiClientBlackhole,
            3 => Self::SessionsMentionReclaimClock,
            4 => Self::BundleGitHubPartition,
            _ => Self::FullMix,
        }
    }

    pub fn snake_name(self) -> &'static str {
        match self {
            Self::DeliveryAndStorage => "delivery_and_storage",
            Self::WorkflowAndSchedule => "workflow_and_schedule",
            Self::AuthMultiClientBlackhole => "auth_multi_client_blackhole",
            Self::SessionsMentionReclaimClock => "sessions_mention_reclaim_clock",
            Self::BundleGitHubPartition => "bundle_github_partition",
            Self::FullMix => "full_mix",
        }
    }
}

/// Per-seed Swarm-Testing profile randomizing topology, fault envelopes, and op weights.
#[derive(Clone, Debug)]
pub struct ChaosProfile {
    pub sub_profile: ChaosSubProfile,
    pub desktop_local: bool,
    pub remote_hosts: Vec<String>,
    pub host_clock_skew_ms: BTreeMap<String, i64>,
    pub min_latency_ms: u64,
    pub max_latency_ms: u64,
    pub base_fail_rate: f64,
    pub max_agents: usize,
    pub enable_partitions: bool,
    pub enable_crashes: bool,
    pub enable_client_bounce: bool,
    pub enable_herdr_faults: bool,
    pub enable_github_faults: bool,
    pub enable_workflows: bool,
    pub enable_reclaim_jumps: bool,
    pub enable_env_sync: bool,
    pub enable_clock_faults: bool,
    pub colocate_workflow_and_github: bool,
    pub enable_stream_faults: bool,
    pub enable_half_open_blackhole: bool,
    pub enable_multi_client: bool,
    pub enable_schedules: bool,
    pub enable_worktree_delivery: bool,
    pub enable_auth_faults: bool,
    pub enable_project_archive: bool,
    pub enable_storage_faults: bool,
    pub enable_sessions: bool,
    pub enable_workflow_hot_update: bool,
    pub enable_review_pr: bool,
    pub enable_drafts: bool,
    pub enable_subscriptions: bool,
    pub enable_bundle_ops: bool,
    pub enable_dual_write_failpoints: bool,
    pub framed_local_transport: bool,
    pub full_durability: bool,
    pub weights: [u32; NUM_CHAOS_OP_KINDS],
}

impl ChaosProfile {
    pub fn from_seed(seed: u64) -> Self {
        let sub_profile = ChaosSubProfile::from_seed(seed);
        let mut rng = StdRng::seed_from_u64(seed ^ 0xA5A5_5A5A_C0DE_CAFE);

        let desktop_local = match sub_profile {
            ChaosSubProfile::AuthMultiClientBlackhole => rng.random_bool(0.70),
            ChaosSubProfile::SessionsMentionReclaimClock => rng.random_bool(0.75),
            ChaosSubProfile::BundleGitHubPartition => rng.random_bool(0.75),
            _ => rng.random_bool(0.65),
        };
        let two_remotes = match sub_profile {
            ChaosSubProfile::AuthMultiClientBlackhole | ChaosSubProfile::BundleGitHubPartition => {
                true
            }
            _ => !desktop_local || rng.random_bool(0.8),
        };
        let remote_hosts: Vec<String> = if two_remotes {
            vec!["remote-a".into(), "remote-b".into()]
        } else {
            vec!["remote-a".into()]
        };
        let mut host_clock_skew_ms = BTreeMap::new();
        for h in &remote_hosts {
            host_clock_skew_ms.insert(h.clone(), rng.random_range(-15_000..=15_000));
        }
        let min_latency_ms = rng.random_range(1..=10);
        let max_latency_ms = min_latency_ms + rng.random_range(10..=40);
        let base_fail_rate = match sub_profile {
            ChaosSubProfile::DeliveryAndStorage => 0.0,
            _ if rng.random_bool(0.25) => rng.random_range(0.01..=0.04),
            _ => 0.0,
        };
        let max_agents = match sub_profile {
            ChaosSubProfile::WorkflowAndSchedule => rng.random_range(1..=2),
            ChaosSubProfile::DeliveryAndStorage => rng.random_range(2..=4),
            _ => rng.random_range(1..=4),
        };

        // Deterministic full-durability slice (`FsDurability::Full` + `PRAGMA synchronous = FULL`)
        // on 1/8th of seeds so CI stays fast while verifying real fsync paths under chaos.
        let full_durability = seed.is_multiple_of(8);

        // Exercise framed local transport (`AppServer::serve_local_stream` over `turmoil::net`)
        // deterministically on half of desktop sub-profiles while preserving in-process coverage
        // on the other half.
        let framed_local_transport = desktop_local
            && matches!(
                sub_profile,
                ChaosSubProfile::AuthMultiClientBlackhole
                    | ChaosSubProfile::WorkflowAndSchedule
                    | ChaosSubProfile::FullMix
            );

        // Enable per-instance dual-write crash failpoints on focused fault & full-mix sub-profiles.
        let enable_dual_write_failpoints = matches!(
            sub_profile,
            ChaosSubProfile::DeliveryAndStorage
                | ChaosSubProfile::SessionsMentionReclaimClock
                | ChaosSubProfile::BundleGitHubPartition
                | ChaosSubProfile::AuthMultiClientBlackhole
                | ChaosSubProfile::FullMix
        );

        let (
            enable_partitions,
            enable_crashes,
            enable_client_bounce,
            enable_herdr_faults,
            enable_github_faults,
            enable_workflows,
            enable_reclaim_jumps,
            enable_env_sync,
            enable_clock_faults,
            colocate_workflow_and_github,
            enable_stream_faults,
            enable_half_open_blackhole,
            enable_multi_client,
            enable_schedules,
            enable_worktree_delivery,
            enable_auth_faults,
            enable_project_archive,
            enable_storage_faults,
            enable_sessions,
            enable_workflow_hot_update,
            enable_review_pr,
            enable_drafts,
            enable_subscriptions,
            enable_bundle_ops,
        ) = match sub_profile {
            ChaosSubProfile::DeliveryAndStorage => (
                false,                 // partitions off so delivery batches progress cleanly
                true,                  // server crash/bounce
                rng.random_bool(0.30), // occasional client bounce
                rng.random_bool(0.45), // herdr faults
                false,                 // github faults off
                true,                  // workflows ON
                false,                 // reclaim jumps off
                desktop_local && rng.random_bool(0.35),
                false,                 // clock faults off
                false,                 // colocate off
                false,                 // stream faults off
                false,                 // blackhole off
                false,                 // single client
                false,                 // schedules off
                true,                  // worktree + uses: deliver ON
                false,                 // auth faults off
                rng.random_bool(0.30), // archive/restore
                true,                  // storage Busy/IoError ON
                rng.random_bool(0.30), // sessions
                rng.random_bool(0.35), // workflow hot-update
                false,                 // review/PR off (deliver owns worktree merge)
                rng.random_bool(0.35), // drafts
                false,                 // subscriptions off
                false,                 // bundle ops off
            ),
            ChaosSubProfile::WorkflowAndSchedule => (
                rng.random_bool(0.40), // light partitions
                true,                  // crashes
                rng.random_bool(0.35), // client bounce
                true,                  // herdr faults
                rng.random_bool(0.35), // github faults
                true,                  // workflows ON
                true,                  // time jumps for cron ticks
                desktop_local && rng.random_bool(0.45),
                rng.random_bool(0.40), // clock faults
                rng.random_bool(0.50), // colocate
                false,                 // stream faults off
                false,                 // blackhole off
                rng.random_bool(0.30), // multi-client
                true,                  // cron schedules ON
                rng.random_bool(0.50), // sometimes delivery workflow
                false,                 // auth faults off
                rng.random_bool(0.30), // archive
                rng.random_bool(0.60), // storage faults
                rng.random_bool(0.40), // sessions
                true,                  // workflow.apply hot-updates ON
                false,                 // review/PR off
                rng.random_bool(0.30), // drafts
                rng.random_bool(0.50), // subscriptions
                false,                 // bundle ops off
            ),
            ChaosSubProfile::AuthMultiClientBlackhole => (
                true,                  // partitions ON
                rng.random_bool(0.55), // crashes
                true,                  // client bounce ON
                rng.random_bool(0.30), // light herdr faults
                rng.random_bool(0.35), // light github
                rng.random_bool(0.35), // light workflows
                false,                 // reclaim jumps off
                desktop_local,         // env sync ON when desktop
                rng.random_bool(0.40), // clock faults
                false,                 // colocate
                true,                  // stream faults ON
                true,                  // >keepalive half-open blackhole ON
                true,                  // 2-client concurrent races ON
                false,                 // schedules off
                false,                 // worktree delivery off
                true,                  // device.revoke + re-pair ON
                rng.random_bool(0.35), // archive
                rng.random_bool(0.40), // storage faults
                false,                 // sessions off
                false,                 // workflow hot-update off
                false,                 // review/PR off
                rng.random_bool(0.50), // drafts under multi-client
                false,                 // subscriptions off
                false,                 // bundle ops off
            ),
            ChaosSubProfile::SessionsMentionReclaimClock => (
                rng.random_bool(0.45), // partitions
                true,                  // server crash/bounce
                rng.random_bool(0.45), // client bounce
                true,                  // herdr faults ON
                rng.random_bool(0.35), // github
                rng.random_bool(0.55), // workflows
                true,                  // 65..95s reclaim jumps ON
                desktop_local,         // env sync ON (exercises clock jumps + LWW!)
                true,                  // NTP clock jumps/drift ON
                false,                 // colocate
                rng.random_bool(0.40), // stream faults
                false,                 // blackhole off
                rng.random_bool(0.40), // multi-client
                false,                 // schedules off
                false,                 // delivery off
                false,                 // auth off
                rng.random_bool(0.30), // archive
                rng.random_bool(0.55), // storage faults
                true,                  // agent.open/@mention/adopt/reply/interrupt/end ON
                false,                 // workflow hot-update off
                false,                 // review/PR off
                rng.random_bool(0.40), // drafts
                rng.random_bool(0.40), // subscriptions
                false,                 // bundle ops off
            ),
            ChaosSubProfile::BundleGitHubPartition => (
                true,                  // network partitions ON
                rng.random_bool(0.55), // crashes
                rng.random_bool(0.45), // client bounce
                rng.random_bool(0.35), // light herdr
                true,                  // GitHub sync + faults ON
                false,                 // avoid conflicting auto-delivery workflow on review cards
                false,                 // reclaim jumps off
                desktop_local && rng.random_bool(0.65),
                rng.random_bool(0.35), // clock faults
                true,                  // co-locate GitHub + SimGitRepo on remote-a for github.pr.*
                rng.random_bool(0.45), // stream faults
                false,                 // blackhole off
                rng.random_bool(0.45), // multi-client
                false,                 // schedules off
                false,                 // delivery off (review.merge / github.pr.* owns worktrees)
                false,                 // auth off
                true,                  // project.archive/restore ON
                rng.random_bool(0.45), // storage faults
                false,                 // sessions off
                false,                 // hot-update off
                true,                  // review.* + github.pr.* ON
                true,                  // draft.* ON
                true,                  // subscription.* ON
                true,                  // project.export / project.import ON
            ),
            ChaosSubProfile::FullMix => {
                let wf = rng.random_bool(0.90);
                let deliv = wf && rng.random_bool(0.60);
                let rev_pr = !deliv && rng.random_bool(0.75);
                (
                    rng.random_bool(0.85), // partitions
                    rng.random_bool(0.85), // crashes
                    rng.random_bool(0.80), // client bounce
                    rng.random_bool(0.85), // herdr faults
                    rng.random_bool(0.85), // github faults
                    wf,                    // workflows
                    rng.random_bool(0.75), // reclaim jumps
                    desktop_local && rng.random_bool(0.90),
                    rng.random_bool(0.80), // clock faults
                    rev_pr || rng.random_bool(0.60),
                    rng.random_bool(0.80), // stream faults
                    rng.random_bool(0.65), // half-open blackhole
                    rng.random_bool(0.65), // multi-client
                    rng.random_bool(0.65), // schedules
                    deliv,                 // worktree delivery
                    rng.random_bool(0.60), // auth faults
                    rng.random_bool(0.65), // project archive
                    rng.random_bool(0.85), // storage faults
                    rng.random_bool(0.75), // sessions
                    wf && rng.random_bool(0.65),
                    rev_pr,                // review/PR
                    rng.random_bool(0.75), // drafts
                    rng.random_bool(0.75), // subscriptions
                    rng.random_bool(0.65), // bundle ops
                )
            }
        };

        let mut weights = [0u32; NUM_CHAOS_OP_KINDS];
        for w in &mut weights {
            *w = rng.random_range(1..=3);
        }

        // Apply focused sub-profile weight boosts.
        match sub_profile {
            ChaosSubProfile::DeliveryAndStorage => {
                weights[0] += 6; // CreateCard
                weights[1] += 2; // UpdateCard
                weights[11] += 10; // StartWorkflow
                weights[12] += 6; // DecideWorkflow (approve precheck script_gate)
                weights[13] = 1; // StopWorkflow (keep rare so runs reach ship!)
                weights[14] += 12; // ReportExecution (biased completed)
                weights[20] += 8; // CrashAndBounceServer
                weights[45] += 2; // RemoteHostReboot
                weights[22] += 3; // AdvanceTime
                weights[27] += 14; // WorktreeDeliveryOp (deliver + @merger + conflicts)
                weights[30] += 10; // StorageFault (Busy/IoError)
                weights[38] += 4; // DualWriteFailpoint
                weights[39] = 1; // ResolveReopenCard rare in delivery profile
                weights[3] = 1; // ArchiveCard rare
            }
            ChaosSubProfile::WorkflowAndSchedule => {
                weights[0] += 4; // CreateCard
                weights[2] += 6; // MoveCard
                weights[3] += 4; // ArchiveCard
                weights[11] += 8; // StartWorkflow
                weights[12] += 6; // DecideWorkflow
                weights[13] += 4; // StopWorkflow
                weights[14] += 8; // ReportExecution
                weights[18] += 5; // HerdrFault
                weights[20] += 5; // CrashAndBounceServer
                weights[22] += 8; // AdvanceTime (cron boundaries)
                weights[26] += 12; // ScheduleOp
                weights[27] += 6; // WorktreeDeliveryOp (when enabled)
                weights[30] += 4; // StorageFault
                weights[33] += 8; // WorkflowHotUpdate (workflow.apply)
                weights[39] += 2; // ResolveReopenCard
                weights[43] += 5; // GitHubPollingOp (when github faults enabled)
                weights[44] += 10; // BotChaos (Bots/Chat/ACP/MCP/PendingActions)
                weights[45] += 2; // RemoteHostReboot
            }
            ChaosSubProfile::AuthMultiClientBlackhole => {
                weights[0] += 4; // CreateCard
                weights[1] += 4; // UpdateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[4] += 3; // AddComment
                weights[10] += 4; // SaveGlobalEnv
                weights[19] += 8; // NetworkFault (partitions/oneway/hold/loss)
                weights[21] += 6; // BounceClient
                weights[24] += 10; // StreamFault (chunk/rst/eof/stall)
                weights[25] += 10; // MultiClientRace
                weights[28] += 10; // AuthRevokeRecover (invite/pair/revoke/re-pair)
                weights[31] += 8; // HalfOpenBlackhole (>keepalive)
                weights[38] += 4; // DualWriteFailpoint (FP#1/FP#5)
                weights[39] += 4; // ResolveReopenCard
            }
            ChaosSubProfile::SessionsMentionReclaimClock => {
                weights[0] += 4; // CreateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[4] += 4; // AddComment
                weights[8] += 4; // CreateShellTerminal
                weights[9] += 4; // EndShellTerminal
                weights[10] += 5; // SaveGlobalEnv (tests LWW under NTP jumps!)
                weights[15] += 8; // ViewerPresence
                weights[18] += 10; // HerdrFault (PTY crash/lose/overflow)
                weights[20] += 5; // CrashAndBounceServer
                weights[22] += 8; // AdvanceTime (65..95s reclaim jumps)
                weights[23] += 10; // ClockFault (forward/backward NTP steps & drift)
                weights[30] += 4; // StorageFault
                weights[32] += 14; // AgentSessionOp (agent.open/@mention/reply/interrupt/end/adopt)
                weights[38] += 5; // DualWriteFailpoint (FP#1/FP#2)
                weights[39] += 3; // ResolveReopenCard
                weights[44] += 6; // BotChaos (Bots/Chat/ACP/MCP/PendingActions)
                weights[45] += 2; // RemoteHostReboot
            }
            ChaosSubProfile::BundleGitHubPartition => {
                weights[0] += 4; // CreateCard
                weights[1] += 3; // UpdateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[4] += 4; // AddComment (drives subscription deliveries)
                weights[17] += 10; // GitHubUpsertAndSync
                weights[19] += 8; // NetworkFault (partitions)
                weights[29] += 7; // ProjectArchiveRestore
                weights[34] += 12; // ReviewAndPrOp (review.* + github.pr.*)
                weights[35] += 8; // DraftOp (draft.*)
                weights[36] += 8; // SubscriptionOp (subscription.* + event.list)
                weights[37] += 8; // ProjectBundleOp (project.export / project.import)
                weights[38] += 4; // DualWriteFailpoint (FP#3/FP#5)
                weights[39] += 3; // ResolveReopenCard
                weights[44] += 2; // BotChaos
                weights[45] += 2; // RemoteHostReboot
                weights[42] += 6; // AppFocus
                weights[43] += 12; // GitHubPollingOp (close unmerged PR / 403 / 429 / PR notif)
            }
            ChaosSubProfile::FullMix => {
                weights[0] += 3; // CreateCard
                weights[1] += 3; // UpdateCard
                weights[2] += 3; // MoveCard (ranked + stage)
                weights[3] += 2; // ArchiveCard
                weights[4] += 2; // AddComment
                weights[11] += 3; // StartWorkflow
                weights[14] += 3; // ReportExecution
                weights[17] += 2; // GitHubUpsertAndSync
                weights[19] += 3; // NetworkFault
                weights[20] += 3; // CrashAndBounceServer
                weights[24] += 4; // StreamFault
                weights[25] += 3; // MultiClientRace
                weights[26] += 3; // ScheduleOp
                weights[27] += 4; // WorktreeDeliveryOp
                weights[28] += 3; // AuthRevokeRecover
                weights[29] += 3; // ProjectArchiveRestore
                weights[30] += 3; // StorageFault
                weights[31] += 3; // HalfOpenBlackhole
                weights[32] += 3; // AgentSessionOp
                weights[33] += 2; // WorkflowHotUpdate
                weights[34] += 3; // ReviewAndPrOp
                weights[35] += 2; // DraftOp
                weights[36] += 2; // SubscriptionOp
                weights[37] += 2; // ProjectBundleOp
                weights[38] += 3; // DualWriteFailpoint
                weights[39] += 3; // ResolveReopenCard
                weights[42] += 3; // AppFocus
                weights[43] += 6; // GitHubPollingOp
                weights[44] += 12; // BotChaos (Bots/Chat/ACP/MCP/PendingActions)
                weights[45] += 2; // RemoteHostReboot
            }
        }

        // Ensure Bots/Chat/ACP/MCP/Channels/Worktree observation are exercised reliably across every swarm profile.
        weights[44] += 10;

        // Zero out weights for disabled subsystems so op selection never wastes steps.
        if !enable_env_sync {
            weights[10] = 0;
        }
        if !enable_workflows {
            weights[11] = 0;
            weights[12] = 0;
            weights[13] = 0;
            weights[14] = 0;
        }
        if !enable_github_faults {
            weights[17] = 0;
            weights[43] = 0;
        }
        if !enable_herdr_faults {
            weights[18] = 0;
        }
        if !enable_partitions {
            weights[19] = 0;
        }
        if !enable_crashes {
            weights[20] = 0;
        }
        if !enable_client_bounce {
            weights[21] = 0;
        }
        if !enable_clock_faults {
            weights[23] = 0;
        }
        if !enable_stream_faults {
            weights[24] = 0;
        }
        if !enable_multi_client {
            weights[25] = 0;
        }
        if !enable_schedules {
            weights[26] = 0;
        }
        if !enable_worktree_delivery {
            weights[27] = 0;
        }
        if !enable_auth_faults {
            weights[28] = 0;
        }
        if !enable_project_archive {
            weights[29] = 0;
        }
        if !enable_storage_faults {
            weights[30] = 0;
        }
        if !enable_half_open_blackhole {
            weights[31] = 0;
        }
        if !enable_sessions {
            weights[32] = 0;
        }
        if !enable_workflow_hot_update {
            weights[33] = 0;
        }
        if !enable_review_pr {
            weights[34] = 0;
        }
        if !enable_drafts {
            weights[35] = 0;
        }
        if !enable_subscriptions {
            weights[36] = 0;
        }
        if !enable_bundle_ops {
            weights[37] = 0;
        }
        if !enable_dual_write_failpoints {
            weights[38] = 0;
        }

        Self {
            sub_profile,
            desktop_local,
            remote_hosts,
            host_clock_skew_ms,
            min_latency_ms,
            max_latency_ms,
            base_fail_rate,
            max_agents,
            enable_partitions,
            enable_crashes,
            enable_client_bounce,
            enable_herdr_faults,
            enable_github_faults,
            enable_workflows,
            enable_reclaim_jumps,
            enable_env_sync,
            enable_clock_faults,
            colocate_workflow_and_github,
            enable_stream_faults,
            enable_half_open_blackhole,
            enable_multi_client,
            enable_schedules,
            enable_worktree_delivery,
            enable_auth_faults,
            enable_project_archive,
            enable_storage_faults,
            enable_sessions,
            enable_workflow_hot_update,
            enable_review_pr,
            enable_drafts,
            enable_subscriptions,
            enable_bundle_ops,
            enable_dual_write_failpoints,
            framed_local_transport,
            full_durability,
            weights,
        }
    }

    pub fn hosts(&self) -> Vec<String> {
        let mut hosts = Vec::new();
        if self.desktop_local {
            hosts.push("local".into());
        }
        hosts.extend(self.remote_hosts.iter().cloned());
        hosts
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChaosStep {
    backend: ChaosOp,
    editor: Option<EditorInteraction>,
    output: Option<(bool, u32)>,
    reply: Option<u32>,
    web: Option<WebChaosOp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EditorInteraction {
    EditAt(u32),
    SwitchWithPendingRead,
    Download(u32),
}

/// Deterministic materialized operation for Chaos DST replay and shrinking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChaosOp {
    CreateCard {
        host_idx: usize,
        tag: u32,
    },
    UpdateCard {
        card_pick: usize,
        tag: u32,
    },
    MoveCard {
        card_pick: usize,
        stage_idx: usize,
        rank_mode: u8,
        before_pick: usize,
    },
    ArchiveCard {
        card_pick: usize,
    },
    AddComment {
        card_pick: usize,
        tag: u32,
    },
    ListCards {
        host_idx: usize,
    },
    ReadTimeline {
        card_pick: usize,
    },
    OpenAndCheckCard {
        card_pick: usize,
    },
    CreateShellTerminal {
        host_idx: usize,
        tag: u32,
    },
    EndShellTerminal {
        term_pick: usize,
    },
    SaveGlobalEnv {
        tag: u32,
        with_secret: bool,
    },
    StartWorkflow {
        card_pick: usize,
        tag: u32,
    },
    DecideWorkflow {
        run_pick: usize,
        approve: bool,
        tag: u32,
    },
    StopWorkflow {
        run_pick: usize,
    },
    ReportExecution {
        term_pick: usize,
        state_idx: usize,
        tag: u32,
    },
    ViewerPresence {
        card_pick: usize,
        attach: bool,
    },
    NotificationsReadAll,
    GitHubUpsertAndSync {
        issue_num: u64,
        is_pr: bool,
        fault_kind: u8,
    },
    HerdrFault {
        host_idx: usize,
        kind: u8,
        tag: u32,
    },
    NetworkFault {
        remote_idx: usize,
        kind: u8,
        second_client: bool,
    },
    CrashAndBounceServer {
        host_idx: usize,
    },
    BounceClient {
        second_client: bool,
    },
    AdvanceTime {
        secs: u64,
    },
    ClockFault {
        host_idx: usize,
        kind: u8,
        delta_ms: i64,
        drift_ppm: i64,
    },
    /// Byte-stream fault injection via `FaultyStream` (1-byte chunking, read/write RST,
    /// EOF truncation, transient half-open read/write stalls, and explicit recovery).
    StreamFault {
        remote_idx: usize,
        kind: u8,
        byte_limit: u64,
        mutate: bool,
        card_pick: usize,
        tag: u32,
    },
    /// Overlapping 2-client concurrent RPC races (`ui-client` vs `ui-client-2` via `client_spawn_on`).
    MultiClientRace {
        kind: u8,
        remote_idx: usize,
        card_pick: usize,
        stage_idx: usize,
        tag: u32,
    },
    /// Cron schedule operations (`schedule.trigger`, `schedule.toggle`, `schedule.list`, and run completion).
    ScheduleOp {
        kind: u8,
        sched_pick: usize,
        enable: bool,
        tag: u32,
    },
    /// Worktree + `uses: script` / `uses: deliver` + git conflict + `batch.report` operations.
    WorktreeDeliveryOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Live `device.revoke` + re-pair recovery exercising `HostConnectionState::AuthFailed`.
    AuthRevokeRecover {
        recover: bool,
        tag: u32,
    },
    /// Secondary project `project.archive` / `project.archived.list` / `project.restore` + `note.save`.
    ProjectArchiveRestore {
        archive: bool,
        tag: u32,
    },
    /// SQLite `StorageFaultInjector` (`Busy` / `IoError`) armed immediately before a real write RPC
    /// followed by rollback verification and idempotent retry.
    StorageFault {
        host_idx: usize,
        is_io_error: bool,
        mutate_kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Over-keepalive bidirectional half-open blackhole stall (`half_open_blackhole_for_ms` /
    /// `arm_half_open_blackhole`) advancing virtual time past `app.subscribe` keepalive timeout,
    /// then healing via `heal_host`.
    HalfOpenBlackhole {
        remote_idx: usize,
        duration_ms: u64,
        mutate: bool,
        card_pick: usize,
        tag: u32,
    },
    /// Interactive agent session & mention ops (`agent.open`, `agent.bind`, `@mention` comment,
    /// `agent.reply`, `agent.interrupt`, `agent.end`, `card.adopt`).
    AgentSessionOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Hot-update workflow YAML on `wf_host` via `workflow.sources` -> `workflow.apply`.
    WorkflowHotUpdate {
        tag: u32,
    },
    /// Review & GitHub PR delivery RPCs (`review.run_agent`, `review.preview`, `review.send_agent`,
    /// `review.merge`, `github.pr.publish`, `github.pr.refresh`, `github.pr.merge`).
    ReviewAndPrOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Drafts RPCs (`draft.save` create/update/conflict/tombstone + `draft.list`).
    DraftOp {
        kind: u8,
        host_idx: usize,
        draft_pick: usize,
        tag: u32,
    },
    /// Durable event journal & subscriptions (`subscription.save`, `subscription.list`,
    /// `event.list`, `subscription.deliveries`, `subscription.ack`, `subscription.retry`).
    SubscriptionOp {
        kind: u8,
        card_pick: usize,
        tag: u32,
    },
    /// Project bundle roundtrip (`project.export`, secret-leak inspection, `project.import`
    /// cross-host & duplicate rejection).
    ProjectBundleOp {
        kind: u8,
        tag: u32,
    },
    /// Per-instance dual-write crash-window failpoints (`world.failpoints` / `world.client_failpoints`)
    /// armed strictly after preconditions hold and paired immediately with their triggering op so
    /// zero vacuous armed faults occur.
    DualWriteFailpoint {
        kind: u8,
        host_idx: usize,
        card_pick: usize,
        tag: u32,
    },
    /// Card manual resolution & reopening (`card.resolve` / `card.reopen`) exercising UI
    /// CommittedWrites overlay and column resolved-partition ordering.
    ResolveReopenCard {
        card_pick: usize,
        resolve: bool,
        tag: u32,
    },
    /// Assign an agent profile to an active Card (`card.update { assignee }`).
    AssignCard {
        card_pick: usize,
        profile_idx: usize,
    },
    /// Clear the assigned agent profile on an active Card (`card.update { assignee: null }`).
    UnassignCard {
        card_pick: usize,
    },
    /// Switch active project focus (`app.focus`) between focused, unfocused, and idle/none.
    AppFocus {
        project_pick: u8,
        focused: bool,
    },
    /// GitHub Issue #3 polling chaos: close PR without merging, inject primary 403 / secondary 429
    /// rate limits, or push a PR notification on `SimGitHub`.
    GitHubPollingOp {
        kind: u8,
        pr_num: u64,
        tag: u32,
    },
    /// Option C Bot/Chat/ACP/MCP/PendingAction randomized chaos operation.
    BotChaos(crate::chaos_bots::BotChaosOp),
    /// Full remote-host OS reboot (abrupt SIGKILL + TCP/WS drop + Herdr core_id reset + ACP/swarm kill).
    RemoteHostReboot {
        host_idx: usize,
        downtime_ms: u64,
        drop_acp_sessions: bool,
    },
}

/// Deterministic materialized operation for the full-stack WebUI participant in Chaos DST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebChaosOp {
    SwitchProject { project_pick: usize },
    ThemeConfigure { theme_idx: usize },
    SendChat { fault_kind: u8, tag: u32 },
    WsFlapAndStaleClose { zombie_ping: bool },
    StorageQuotaAndReload { tag: u32 },
    SessionRevokeAndRepair { use_ws_4401: bool, tag: u32 },
    SessionSwitchPair { tag: u32 },
}

/// Result of deterministic shrinking for a failing Chaos seed.
#[derive(Clone, Debug)]
pub struct ShrinkReport {
    pub seed: u64,
    pub original_len: usize,
    pub minimized_len: usize,
    pub attempts: usize,
    pub ops: Vec<ChaosStep>,
    pub error: String,
}

/// Generate a deterministic `(ChaosProfile, Vec<ChaosStep>)` for `(seed, max_ops)`.
pub fn generate_ops(seed: u64, max_ops: usize) -> (ChaosProfile, Vec<ChaosStep>) {
    let profile = ChaosProfile::from_seed(seed);
    let mut rng = StdRng::seed_from_u64(seed ^ 0x517C_C1B7_2722_0A95);
    let mut ui_rng = StdRng::seed_from_u64(seed ^ 0xED17_0A12);
    let mut web_rng = StdRng::seed_from_u64(seed ^ 0x7EB0_C11E_CAFE_1234);
    let total_weight: u32 = profile.weights.iter().sum::<u32>().max(1);
    let mut ops = Vec::with_capacity(max_ops);

    for step in 0..max_ops {
        let tag = step as u32 + 1;
        let mut roll = rng.random_range(0..total_weight);
        let mut kind = 0usize;
        for (idx, &w) in profile.weights.iter().enumerate() {
            if roll < w {
                kind = idx;
                break;
            }
            roll -= w;
        }
        let op = match kind {
            0 => ChaosOp::CreateCard {
                host_idx: rng.random_range(0..16),
                tag,
            },
            1 => ChaosOp::UpdateCard {
                card_pick: rng.random_range(0..64),
                tag,
            },
            2 => ChaosOp::MoveCard {
                card_pick: rng.random_range(0..64),
                stage_idx: rng.random_range(0..3),
                rank_mode: rng.random_range(0..3),
                before_pick: rng.random_range(0..64),
            },
            3 => ChaosOp::ArchiveCard {
                card_pick: rng.random_range(0..64),
            },
            4 => ChaosOp::AddComment {
                card_pick: rng.random_range(0..64),
                tag,
            },
            5 => ChaosOp::ListCards {
                host_idx: rng.random_range(0..16),
            },
            6 => ChaosOp::ReadTimeline {
                card_pick: rng.random_range(0..64),
            },
            7 => ChaosOp::OpenAndCheckCard {
                card_pick: rng.random_range(0..64),
            },
            8 => ChaosOp::CreateShellTerminal {
                host_idx: rng.random_range(0..16),
                tag,
            },
            9 => ChaosOp::EndShellTerminal {
                term_pick: rng.random_range(0..32),
            },
            10 => ChaosOp::SaveGlobalEnv {
                tag,
                with_secret: rng.random_bool(0.75),
            },
            11 => ChaosOp::StartWorkflow {
                card_pick: rng.random_range(0..64),
                tag,
            },
            12 => ChaosOp::DecideWorkflow {
                run_pick: rng.random_range(0..32),
                approve: if profile.sub_profile == ChaosSubProfile::DeliveryAndStorage {
                    rng.random_bool(0.85)
                } else {
                    rng.random_bool(0.65)
                },
                tag,
            },
            13 => ChaosOp::StopWorkflow {
                run_pick: rng.random_range(0..32),
            },
            14 => {
                let state_idx = if profile.sub_profile == ChaosSubProfile::DeliveryAndStorage {
                    if rng.random_bool(0.75) {
                        1 // completed
                    } else {
                        rng.random_range(0..3)
                    }
                } else if profile.enable_worktree_delivery && rng.random_bool(0.55) {
                    1
                } else {
                    rng.random_range(0..3)
                };
                ChaosOp::ReportExecution {
                    term_pick: rng.random_range(0..32),
                    state_idx,
                    tag,
                }
            }
            15 => ChaosOp::ViewerPresence {
                card_pick: rng.random_range(0..64),
                attach: rng.random_bool(0.6),
            },
            16 => ChaosOp::NotificationsReadAll,
            17 => ChaosOp::GitHubUpsertAndSync {
                issue_num: rng.random_range(1..=12),
                is_pr: rng.random_bool(0.35),
                fault_kind: rng.random_range(0..9),
            },
            18 => ChaosOp::HerdrFault {
                host_idx: rng.random_range(0..16),
                kind: rng.random_range(0..16),
                tag,
            },
            19 => ChaosOp::NetworkFault {
                remote_idx: rng.random_range(0..16),
                kind: rng.random_range(0..5),
                second_client: profile.enable_multi_client && rng.random_bool(0.35),
            },
            20 => ChaosOp::CrashAndBounceServer {
                host_idx: rng.random_range(0..16),
            },
            21 => ChaosOp::BounceClient {
                second_client: profile.enable_multi_client && rng.random_bool(0.40),
            },
            22 => {
                let jump_prob = match profile.sub_profile {
                    ChaosSubProfile::SessionsMentionReclaimClock
                    | ChaosSubProfile::WorkflowAndSchedule => 0.55,
                    _ => 0.35,
                };
                let secs = if profile.enable_reclaim_jumps && rng.random_bool(jump_prob) {
                    rng.random_range(65..=95)
                } else {
                    rng.random_range(1..=6)
                };
                ChaosOp::AdvanceTime { secs }
            }
            23 => ChaosOp::ClockFault {
                host_idx: rng.random_range(0..16),
                kind: rng.random_range(0..2),
                delta_ms: rng.random_range(-6_000..=8_000),
                drift_ppm: rng.random_range(-5_000..=5_000),
            },
            24 => ChaosOp::StreamFault {
                remote_idx: rng.random_range(0..16),
                kind: rng.random_range(0..7),
                // Small byte budgets guarantee RST/EOF fire cleanly on a single RPC frame.
                byte_limit: rng.random_range(8..=36),
                mutate: rng.random_bool(0.45),
                card_pick: rng.random_range(0..64),
                tag,
            },
            25 => ChaosOp::MultiClientRace {
                kind: rng.random_range(0..5),
                remote_idx: rng.random_range(0..16),
                card_pick: rng.random_range(0..64),
                stage_idx: rng.random_range(0..3),
                tag,
            },
            26 => ChaosOp::ScheduleOp {
                kind: rng.random_range(0..4),
                sched_pick: rng.random_range(0..16),
                enable: rng.random_bool(0.60),
                tag,
            },
            27 => ChaosOp::WorktreeDeliveryOp {
                kind: rng.random_range(0..6),
                card_pick: rng.random_range(0..64),
                tag,
            },
            28 => ChaosOp::AuthRevokeRecover {
                recover: rng.random_bool(0.55),
                tag,
            },
            29 => ChaosOp::ProjectArchiveRestore {
                archive: rng.random_bool(0.55),
                tag,
            },
            30 => ChaosOp::StorageFault {
                host_idx: rng.random_range(0..16),
                is_io_error: rng.random_bool(0.50),
                mutate_kind: rng.random_range(0..3),
                card_pick: rng.random_range(0..64),
                tag,
            },
            31 => ChaosOp::HalfOpenBlackhole {
                remote_idx: rng.random_range(0..16),
                // Exceeds the 45s `app.subscribe` heartbeat timeout (`3 * 15s`) so keepalive
                // timeout + disconnect + reconnect genuinely fires under virtual time!
                duration_ms: rng.random_range(48_000..=55_000),
                mutate: rng.random_bool(0.40),
                card_pick: rng.random_range(0..64),
                tag,
            },
            32 => ChaosOp::AgentSessionOp {
                kind: rng.random_range(0..6),
                card_pick: rng.random_range(0..64),
                tag,
            },
            33 => ChaosOp::WorkflowHotUpdate { tag },
            34 => ChaosOp::ReviewAndPrOp {
                kind: rng.random_range(0..6),
                card_pick: rng.random_range(0..64),
                tag,
            },
            35 => ChaosOp::DraftOp {
                kind: rng.random_range(0..4),
                host_idx: rng.random_range(0..16),
                draft_pick: rng.random_range(0..8),
                tag,
            },
            36 => ChaosOp::SubscriptionOp {
                kind: rng.random_range(0..5),
                card_pick: rng.random_range(0..64),
                tag,
            },
            37 => ChaosOp::ProjectBundleOp {
                kind: rng.random_range(0..3),
                tag,
            },
            38 => ChaosOp::DualWriteFailpoint {
                kind: rng.random_range(0..5),
                host_idx: rng.random_range(0..16),
                card_pick: rng.random_range(0..64),
                tag,
            },
            39 => ChaosOp::ResolveReopenCard {
                card_pick: rng.random_range(0..64),
                resolve: rng.random_bool(0.55),
                tag,
            },
            40 => ChaosOp::AssignCard {
                card_pick: rng.random_range(0..64),
                profile_idx: rng.random_range(0..3),
            },
            41 => ChaosOp::UnassignCard {
                card_pick: rng.random_range(0..64),
            },
            42 => ChaosOp::AppFocus {
                project_pick: rng.random_range(0..4),
                focused: rng.random_bool(0.55),
            },
            43 => ChaosOp::GitHubPollingOp {
                kind: rng.random_range(0..4),
                pr_num: rng.random_range(1..=6),
                tag,
            },
            44 => ChaosOp::BotChaos(crate::chaos_bots::sample_bot_chaos_op(&mut rng, tag)),
            _ => ChaosOp::RemoteHostReboot {
                host_idx: rng.random_range(0..8),
                downtime_ms: rng.random_range(500..=15_000),
                drop_acp_sessions: rng.random_bool(0.45),
            },
        };
        let editor = match ui_rng.random_range(0..12) {
            0 => Some(EditorInteraction::SwitchWithPendingRead),
            1..=4 => Some(EditorInteraction::EditAt(ui_rng.random_range(12..120))),
            5 => Some(EditorInteraction::Download(tag)),
            _ => None,
        };
        let output = ui_rng
            .random_bool(0.3)
            .then(|| (ui_rng.random_bool(0.5), ui_rng.random_range(1..=6)));
        let reply = ui_rng.random_bool(0.25).then_some(tag);
        let web = web_rng
            .random_bool(0.22)
            .then(|| match web_rng.random_range(0..7u8) {
                0 => WebChaosOp::SwitchProject {
                    project_pick: web_rng.random_range(0..16),
                },
                1 => WebChaosOp::ThemeConfigure {
                    theme_idx: web_rng.random_range(0..WEB_CHAOS_THEMES.len()),
                },
                2 => WebChaosOp::SendChat {
                    fault_kind: web_rng.random_range(0..4),
                    tag,
                },
                3 => WebChaosOp::WsFlapAndStaleClose {
                    zombie_ping: web_rng.random_bool(0.55),
                },
                4 => WebChaosOp::StorageQuotaAndReload { tag },
                5 => WebChaosOp::SessionRevokeAndRepair {
                    use_ws_4401: web_rng.random_bool(0.50),
                    tag,
                },
                _ => WebChaosOp::SessionSwitchPair { tag },
            });
        ops.push(ChaosStep {
            backend: op,
            editor,
            output,
            reply,
            web,
        });
    }

    (profile, ops)
}

/// Explicit expected-error classifier for Chaos RPCs:
/// allows ONLY expected operational errors under partitions, races, crashes, or injected faults,
/// and fails fast on schema/serialization/unknown-method/internal invariant bugs!
fn check_expected_chaos_err(op: &str, res: Result<Value>) -> Result<Option<Value>> {
    match res {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            let msg = format!("{err:#}").to_ascii_lowercase();
            let expected = [
                "offline",
                "unavailable",
                "connecting",
                "reconnecting",
                "partition",
                "disconnected",
                "not connected",
                "connection",
                "timed out",
                "timeout",
                "broken pipe",
                "reset by peer",
                "unexpected eof",
                "closed",
                "unreachable",
                "not reachable",
                "channel",
                "auth_failed",
                "revoked",
                "unauthorized",
                "re-authentication",
                "revision",
                "stale",
                "conflict",
                "draft_conflict",
                "sqlite_busy",
                "database is locked",
                "sqlite_ioerr",
                "disk i/o error",
                "failpoint",
                "outbox.mid_write_truncate",
                "herdr.after_terminal_run_before_db_commit",
                "herdr.after_send_before_db_commit",
                "github.after_pr_write_before_db_commit",
                "git.after_push_before_batch_finalize",
                "archived",
                "removed",
                "restore the card before",
                "terminal has no core binding",
                "terminal has no runtime binding",
                "terminal has no card agent run",
                "agent has no terminal",
                "original herdr core is unavailable",
                "caller terminal",
                "caller runtime",
                "caller directory",
                "already adopted",
                "not live",
                "provider conversation changed",
                "already replied",
                "end the previous agent",
                "not retryable",
                "not found",
                "unknown card",
                "unknown terminal",
                "unknown workflow",
                "unknown project",
                "already active",
                "already has an active",
                "already running",
                "already completed",
                "already stopped",
                "already ended",
                "already exists",
                "already merged",
                "resolve the existing human decision",
                "human review must be approved",
                "resolve the existing pr delivery",
                "resolved cards do not",
                "resolved cards cannot",
                "cannot be reopened",
                "drop target changed",
                "placed before itself",
                "review is stale",
                "merge unavailable",
                "no commits",
                "nothing to merge",
                "no worktree",
                "worktree",
                "pull request",
                "not linked",
                "has no branch",
                "only failed deliveries can be retried",
                "only pending",
                "not waiting",
                "not active",
                "workflow run is not",
                "batch is not",
                "batch test command",
                "live terminal",
                "unresolved",
                "cherry-pick",
                "schedule is disabled",
                "terminal finished",
                "finished",
                "rate limit",
                "403",
                "409",
                "422",
                "429",
                "500",
                "503",
                "simulated github",
                "simulated herdr",
                "herdr",
                "no live",
                "cursor_stale",
            ]
            .iter()
            .any(|needle| msg.contains(needle));
            if expected {
                Ok(None)
            } else {
                bail!("Unexpected non-operational error during chaos op `{op}`: {err:#}");
            }
        }
    }
}

/// Entrypoint for Chaos DST (`canban-sim --scenario chaos`).
pub fn run(seed: u64, ops: usize) -> Result<u64> {
    let (profile, seq) = generate_ops(seed, ops);
    run_ops(seed, &profile, &seq)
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
        frame
            .entity_hosts
            .insert(id.to_owned(), snapshot.card_host(id).to_owned());
    }
    frame.host_summaries.clone_from(&snapshot.host_summaries);
    frame
}

/// Execute an explicit `(profile, ops)` sequence deterministically.
pub fn run_ops(seed: u64, profile: &ChaosProfile, ops: &[ChaosStep]) -> Result<u64> {
    let mut cfg = if profile.desktop_local {
        SimWorldConfig::desktop_default(seed, "chaos")
    } else {
        SimWorldConfig::mobile_default(seed, "chaos")
    };
    cfg.remote_hosts = profile.remote_hosts.clone();
    cfg.host_clock_skew_ms = profile.host_clock_skew_ms.clone();
    cfg.min_latency_ms = profile.min_latency_ms;
    cfg.max_latency_ms = profile.max_latency_ms;
    // Keep network clean during deterministic world bootstrap; apply `profile.base_fail_rate`
    // right before entering the chaos operation loop.
    cfg.fail_rate = 0.0;
    if profile.enable_multi_client {
        cfg.extra_clients = vec![SECONDARY_CLIENT.into()];
    }
    cfg.framed_local_transport = profile.framed_local_transport;
    if profile.full_durability {
        cfg.fs_durability = FsDurability::Full;
        cfg.sqlite_synchronous_off = false;
    }

    run_with_world(cfg, |world| {
        world.trace.set_ops(ops.len());
        world.trace.mix_str(if profile.desktop_local {
            "profile:desktop"
        } else {
            "profile:mobile"
        });
        if profile.framed_local_transport {
            world.trace.mix_str("transport:local_framed");
        }
        world
            .trace
            .mix_str(&format!("sub_profile:{}", profile.sub_profile.snake_name()));
        world.hit(if profile.desktop_local {
            "chaos.profile.desktop"
        } else {
            "chaos.profile.mobile"
        });
        world.hit(&format!(
            "chaos.profile.{}",
            profile.sub_profile.snake_name()
        ));
        if profile.colocate_workflow_and_github {
            world.hit("chaos.profile.colocated_wf_github");
        }
        if profile.full_durability {
            world.hit("chaos.full_durability_profile");
        }

        let mut oracle = InvariantOracle::default();
        let all_hosts = profile.hosts();
        let remotes = profile.remote_hosts.clone();

        // Track partition/offline/auth state cleanly so we know when offline secret writes occur
        // and guarantee strict auth & archive recovery before quiescence.
        let mut partitioned_remotes: BTreeSet<String> = BTreeSet::new();
        let mut offline_herdr_hosts: BTreeSet<String> = BTreeSet::new();

        // Workflow host is always `remote-a` (present in both desktop & mobile topologies).
        let wf_host = "remote-a".to_owned();
        let mut wf_dir = String::new();
        let needs_git_repo = profile.enable_worktree_delivery || profile.enable_review_pr;

        // Create one active project per host in deterministic order.
        let mut host_projects: Vec<(String, String)> = Vec::new();
        for host in &all_hosts {
            let dir = world.project_dir(&format!("chaos-{host}"))?;
            if host == &wf_host {
                wf_dir = dir.clone();
                if needs_git_repo {
                    let exec = world.exec_runner(&wf_host).unwrap();
                    exec.register_git_repo(&dir, SimGitRepo::default());
                    if profile.enable_worktree_delivery {
                        if let Some(acp) = world.acp(&wf_host) {
                            acp.set_hold_merge_queue_turns(true);
                        }
                        exec.set_script_default(
                            "chaos_precheck",
                            SimShellOutcome::ok("chaos precheck passed\n")
                                .with_output("verdict", "green"),
                        );
                        exec.set_shell_default(
                            "sim-chaos-test",
                            SimShellOutcome::ok("chaos batch tests passed\n"),
                        );
                        if seed.is_multiple_of(2)
                            && profile.sub_profile != ChaosSubProfile::DeliveryAndStorage
                        {
                            exec.enqueue_script_outcomes(
                                "chaos_precheck",
                                [SimShellOutcome::fail(
                                    2,
                                    "chaos precheck attempt 1\n",
                                    "simulated precheck lint fail\n",
                                )],
                            );
                        }
                    }
                }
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
            // Configure fast idle reclaim (1 min) + per-seed agent budget!
            let _ = world.client_call(
                "scheduler.configure",
                json!({ "max_agents": profile.max_agents, "idle_minutes": 1 }),
                Some(&pid),
            )?;
            host_projects.push((host.clone(), pid));
        }

        // Install chaos workflow(s) (normal, worktree+script+deliver, or review-worktree,
        // plus optional cron schedule) on `remote-a`.
        let wf_pid = host_projects
            .iter()
            .find(|(h, _)| h == &wf_host)
            .map(|(_, p)| p.clone())
            .unwrap();
        let mut schedule_entries: Vec<(String, String)> = Vec::new(); // (schedule_id, rule_id)
        if profile.enable_workflows || profile.enable_schedules || profile.enable_review_pr {
            let sources = world.client_call(
                "workflow.sources",
                json!({ "project_id": wf_pid }),
                Some(&wf_pid),
            )?;
            let mut yaml_sources = Vec::new();
            if profile.enable_workflows {
                let wf_yaml = if profile.enable_worktree_delivery {
                    CHAOS_DELIVERY_WORKFLOW_YAML
                } else {
                    CHAOS_WORKFLOW_YAML
                };
                yaml_sources.push(json!({ "filename": "chaos-flow.yaml", "source": wf_yaml }));
            } else if profile.enable_review_pr {
                yaml_sources.push(json!({
                    "filename": "chaos-review-flow.yaml",
                    "source": CHAOS_REVIEW_WORKTREE_YAML,
                }));
            }
            if profile.enable_schedules {
                yaml_sources
                    .push(json!({ "filename": "chaos-cron.yaml", "source": CHAOS_CRON_YAML }));
            }
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": wf_pid,
                    "revision": sources["revision"],
                    "sources": yaml_sources,
                }),
                Some(&wf_pid),
            )?;
            if profile.enable_schedules {
                let sched_list = world.client_call(
                    "schedule.list",
                    json!({ "project_id": wf_pid }),
                    Some(&wf_pid),
                )?;
                if let Some(items) = sched_list["schedules"].as_array() {
                    for item in items {
                        if let (Some(sid), Some(rid)) =
                            (item["id"].as_str(), item["rule_id"].as_str())
                        {
                            schedule_entries.push((sid.to_owned(), rid.to_owned()));
                        }
                    }
                }
            }
        }

        // Optional live `device.revoke` + re-pair setup: give `ui-client` its own dedicated paired
        // device token on `auth_host` so revoking it hits `ui-client` cleanly without breaking
        // `ui-client-2`'s independent session.
        let auth_host = remotes
            .last()
            .cloned()
            .unwrap_or_else(|| "remote-a".to_owned());
        let mut auth_paired_device_id: Option<String> = None;
        let mut auth_revoked = false;
        if profile.enable_auth_faults && !remotes.is_empty() {
            let dev_id = pair_host_on_primary_client(world, &auth_host)?;
            auth_paired_device_id = Some(dev_id);
        }

        // Optional secondary project dedicated to `project.archive` / `project.restore` + `note.save`
        // while all primary `host_projects` remain continuously active!
        let archive_host = if remotes.len() >= 2 {
            "remote-b".to_owned()
        } else if profile.desktop_local {
            "local".to_owned()
        } else {
            "remote-a".to_owned()
        };
        let mut archive_proj: Option<(String, String, String, String, Option<String>)> = None;
        // (host, qualified_pid, raw_pid, raw_card_id, raw_note_id)
        let mut archive_proj_archived = false;
        if profile.enable_project_archive {
            let arch_dir = world.project_dir("chaos-archive-secondary")?;
            let ap = world.client_call(
                "project.create",
                json!({
                    "host_id": archive_host,
                    "name": format!("Chaos Secondary {seed}"),
                    "directory": arch_dir,
                }),
                None,
            )?;
            let arch_pid = ap["id"].as_str().unwrap().to_owned();
            let arch_raw_pid = strip_host_id(&arch_pid);
            let arch_card = world.client_call(
                "card.create",
                json!({
                    "project_id": arch_pid,
                    "title": format!("Secondary Archive Card {seed}"),
                    "body": "must survive archive/restore",
                }),
                Some(&arch_pid),
            )?;
            let arch_cid = arch_card["id"].as_str().unwrap().to_owned();
            let arch_raw_cid = strip_host_id(&arch_cid);
            oracle.record_committed_card(
                server_key(&archive_host),
                &arch_raw_cid,
                &arch_raw_pid,
                arch_card["revision"].as_u64().unwrap_or(1),
            );
            let arch_note = world.client_call(
                "note.save",
                json!({
                    "project_id": arch_pid,
                    "title": "Chaos Archive Note",
                    "body": format!("seed-{seed}-initial-note"),
                }),
                Some(&arch_pid),
            )?;
            let arch_raw_nid = arch_note["id"].as_str().map(strip_host_id);
            if let Some(ref nid) = arch_raw_nid {
                oracle.record_committed_note(
                    server_key(&archive_host),
                    nid,
                    &arch_raw_pid,
                    arch_note["revision"].as_u64().unwrap_or(1),
                );
            }
            archive_proj = Some((
                archive_host.clone(),
                arch_pid,
                arch_raw_pid,
                arch_raw_cid,
                arch_raw_nid,
            ));
        }

        // Optional dedicated source project for `project.export` -> `project.import` roundtrips
        // so cross-host imported project IDs never disturb primary `host_projects` IDs.
        let bundle_src_host = if profile.desktop_local {
            "local".to_owned()
        } else {
            "remote-a".to_owned()
        };
        let bundle_dst_host: Option<String> =
            all_hosts.iter().find(|h| *h != &bundle_src_host).cloned();
        let mut bundle_src_pid: Option<String> = None;
        let mut bundle_exported_path: Option<String> = None;
        let mut bundle_imported_hosts: BTreeSet<String> = BTreeSet::new();
        if profile.enable_bundle_ops && bundle_dst_host.is_some() {
            let b_dir = world.project_dir("chaos-bundle-src")?;
            let bp = world.client_call(
                "project.create",
                json!({
                    "host_id": bundle_src_host,
                    "name": format!("Chaos Bundle Src {seed}"),
                    "directory": b_dir,
                }),
                None,
            )?;
            let b_pid = bp["id"].as_str().unwrap().to_owned();
            let bc = world.client_call(
                "card.create",
                json!({
                    "project_id": b_pid,
                    "title": format!("Bundle Card {seed}"),
                    "body": "exported across hosts",
                }),
                Some(&b_pid),
            )?;
            let b_cid = bc["id"].as_str().unwrap().to_owned();
            oracle.record_committed_card(
                server_key(&bundle_src_host),
                &b_cid,
                &b_pid,
                bc["revision"].as_u64().unwrap_or(1),
            );
            let _ = world.client_call(
                "note.save",
                json!({
                    "project_id": b_pid,
                    "title": "Bundle Note",
                    "body": format!("bundle-note-{seed}"),
                }),
                Some(&b_pid),
            )?;
            bundle_src_pid = Some(b_pid);
        }

        // Bind simulated GitHub repo — co-located on `remote-a` whenever `enable_review_pr` or
        // `colocate_workflow_and_github` is active (or single-remote topology).
        let gh_host = if profile.colocate_workflow_and_github
            || profile.enable_review_pr
            || remotes.len() == 1
        {
            "remote-a".to_owned()
        } else {
            "remote-b".to_owned()
        };
        let gh_pid = host_projects
            .iter()
            .find(|(h, _)| h == &gh_host)
            .map(|(_, p)| p.clone())
            .unwrap();
        let gh_repo = "acme/canban-sim";
        if profile.enable_github_faults || profile.enable_review_pr {
            world.github.add_repo(gh_repo, 9001, "main");
            world
                .github
                .set_collaborators(gh_repo, vec!["alice".into()]);
            world.github.upsert_issue(
                gh_repo,
                SimIssue {
                    number: 1,
                    title: "Seeded Chaos Issue".into(),
                    body: "Initial issue".into(),
                    state: "open".into(),
                    author: "alice".into(),
                    labels: vec!["chaos".into()],
                    updated_at: "2026-06-01T00:00:00Z".into(),
                    is_pr: false,
                    draft: false,
                    merged: false,
                    head_sha: String::new(),
                    head_ref: String::new(),
                    base_ref: String::new(),
                    check_conclusion: None,
                },
            );
            let _ = world.client_call(
                "project.github",
                json!({
                    "project_id": gh_pid,
                    "repository": gh_repo,
                    "intake": "all",
                    "pr_intake": "all",
                    "include_drafts": true,
                }),
                Some(&gh_pid),
            )?;
        }

        // Deterministic creation-ordered entity lists (NEVER indexed by random UUID sort order!).
        let mut cards: Vec<TrackedCard> = Vec::new();
        let mut shell_terms: Vec<(String, String, String)> = Vec::new(); // (host, pid, qualified_tid)
        let mut tracked_wf_runs: Vec<(String, String, String)> = Vec::new(); // (host, pid, qualified_run_id)
        let mut archived_cards: BTreeSet<String> = BTreeSet::new();
        let mut seen_delivery_batches: BTreeSet<String> = BTreeSet::new();
        let mut draft_revs: BTreeMap<(String, String), u64> = BTreeMap::new();
        let mut tracked_subs: Vec<(String, String, String)> = Vec::new(); // (host, pid, sub_id)
        let mut queued_shell_test_fails: usize = 0;
        let mut published_pr_branches: BTreeSet<String> = BTreeSet::new();
        let mut gh_clock_high_water_ms: u64 =
            world.server(&gh_host).map(|s| s.now_ms()).unwrap_or(0);

        // Seed 1 initial card per host (2 on `wf_host` in delivery/review profiles) so early ops
        // always have targets without risking exhausting the last active card.
        for (idx, (host, pid)) in host_projects.iter().enumerate() {
            let seed_count = if host == &wf_host
                && (profile.enable_worktree_delivery || profile.enable_review_pr)
            {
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

        world.advance(Duration::from_millis(200))?;
        oracle.check_step_invariants(world)?;

        let web_server_key: &'static str = if profile.desktop_local {
            "local-server"
        } else {
            "remote-a"
        };
        let mut web_client = ChaosWebClient::new(world, web_server_key, seed)?;

        if profile.base_fail_rate > 0.0 {
            for r in &remotes {
                world.set_link_fail_rate(PRIMARY_CLIENT, r, profile.base_fail_rate);
                if profile.enable_multi_client {
                    world.set_link_fail_rate(SECONDARY_CLIENT, r, profile.base_fail_rate);
                }
            }
        }

        let stages = ["backlog", "develop", "review"];
        let mut env_secret_saved_count = 0u32;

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

            match op {
                ChaosOp::CreateCard { host_idx, tag } => {
                    let (host, pid) = &host_projects[*host_idx % host_projects.len()];
                    let rkey = format!("chaos-card-{seed}-{tag}");
                    let card_title = format!("Chaos Card #{tag}");
                    if let Some(res) = check_expected_chaos_err(
                        "card.create",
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
                    )? && let Some(cid) = res["id"].as_str()
                    {
                        let srv_name = server_key(host);
                        let raw_cid = strip_host_id(cid);
                        let offline_q = is_offline_queued(&res);
                        if !offline_q {
                            oracle.observe_write_receipt(PRIMARY_CLIENT, host, &res)?;
                            oracle.record_ui_write_receipt(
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
                            oracle.record_committed_card(
                                srv_name,
                                &srv_card.id,
                                &srv_card.project_id,
                                srv_card.revision,
                            );
                            true
                        } else {
                            false
                        };
                        oracle.record_request_key_attempt_with_marker(
                            srv_name,
                            &rkey,
                            "card.create",
                            !offline_q && confirmed,
                            card_title,
                        );
                        cards.push(TrackedCard {
                            host: host.clone(),
                            pid: pid.clone(),
                            cid: cid.to_owned(),
                            creator: PRIMARY_CLIENT,
                            shared: confirmed,
                        });
                    }
                }
                ChaosOp::UpdateCard { card_pick, tag } => {
                    if let Some((host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                    {
                        let rev = lookup_card_rev(world, &cid);
                        if let Some(res) = check_expected_chaos_err(
                            "card.update",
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
                        )? && !is_offline_queued(&res)
                        {
                            oracle.observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                            oracle.record_ui_write_receipt(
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
                    if let Some((host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                    {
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
                            let before_id =
                                if peers.is_empty() || (mode == 2 && before_pick % 3 == 0) {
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
                        let host_healthy_for_latency = !partitioned_remotes.contains(&host)
                            && !world.link_has_active_net_fault(PRIMARY_CLIENT, server_key(&host))
                            && !stream_cfg.is_half_open_blackhole()
                            && stream_cfg.extra_read_latency_ms == 0
                            && stream_cfg.extra_write_latency_ms == 0;
                        let t0_move = world.now_ms();
                        if let Some(res) = check_expected_chaos_err(
                            "card.move",
                            world.client_call(
                                "card.move",
                                canban_ui::with_ui_projection("card.move", params),
                                Some(&pid),
                            ),
                        )? && !is_offline_queued(&res)
                        {
                            if host_healthy_for_latency {
                                let elapsed = world.now_ms().saturating_sub(t0_move);
                                oracle.record_interactive_latency(
                                    world,
                                    "card.move",
                                    &host,
                                    elapsed,
                                    5_000,
                                )?;
                            }
                            oracle.observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                            oracle.record_ui_write_receipt(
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
                    for c in cards
                        .iter()
                        .filter(|c| c.shared && !archived_cards.contains(&c.cid))
                    {
                        *host_active_counts.entry(c.host.clone()).or_insert(0) += 1;
                    }
                    let eligible_cards: Vec<TrackedCard> = cards
                        .iter()
                        .filter(|c| {
                            c.shared
                                && !archived_cards.contains(&c.cid)
                                && host_active_counts.get(&c.host).copied().unwrap_or(0) > 1
                        })
                        .cloned()
                        .collect();
                    if let Some((host, pid, cid)) = pick_active_card(
                        world,
                        PRIMARY_CLIENT,
                        &eligible_cards,
                        &archived_cards,
                        *card_pick,
                    ) {
                        {
                            let rev = lookup_card_rev(world, &cid);
                            let srv_name = server_key(&host);
                            let raw_cid = strip_host_id(&cid);
                            let stream_cfg =
                                world.stream_fault_policy().effective_config(Some(&host));
                            let host_healthy_for_latency = !partitioned_remotes.contains(&host)
                                && !world.link_has_active_net_fault(PRIMARY_CLIENT, srv_name)
                                && !stream_cfg.is_half_open_blackhole()
                                && stream_cfg.extra_read_latency_ms == 0
                                && stream_cfg.extra_write_latency_ms == 0;
                            let t0_arch = world.now_ms();
                            let archive_res = check_expected_chaos_err(
                                "card.archive",
                                world.client_call(
                                    "card.archive",
                                    canban_ui::with_ui_projection(
                                        "card.archive",
                                        json!({ "card_id": cid, "revision": rev, "view": "full" }),
                                    ),
                                    Some(&pid),
                                ),
                            )?;
                            if let Some(ref res) = archive_res
                                && !is_offline_queued(res)
                            {
                                if host_healthy_for_latency {
                                    let elapsed = world.now_ms().saturating_sub(t0_arch);
                                    oracle.record_interactive_latency(
                                        world,
                                        "card.archive",
                                        &host,
                                        elapsed,
                                        5_000,
                                    )?;
                                }
                                oracle.observe_write_receipt(PRIMARY_CLIENT, &host, res)?;
                                oracle.record_ui_write_receipt(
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
                                archived_cards.insert(cid);
                            }
                        }
                    }
                }
                ChaosOp::AddComment { card_pick, tag } => {
                    if let Some((host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                    {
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
                        if let Some(res) = check_expected_chaos_err(
                            "comment.add",
                            world.client_call(
                                "comment.add",
                                canban_ui::with_ui_projection("comment.add", params),
                                Some(&pid),
                            ),
                        )? {
                            if !is_offline_queued(&res) {
                                oracle.record_ui_write_receipt(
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
                                oracle.record_committed_comment(srv_name, &raw_cid, body);
                            }
                        }
                    }
                }
                ChaosOp::ListCards { host_idx } => {
                    let (_host, pid) = &host_projects[*host_idx % host_projects.len()];
                    let _ = check_expected_chaos_err(
                        "card.list",
                        world.client_call(
                            "card.list",
                            json!({ "project_id": pid, "limit": 5 }),
                            Some(pid),
                        ),
                    )?;
                    world.hit("chaos.card_list");
                }
                ChaosOp::ReadTimeline { card_pick } => {
                    if let Some((_host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                        && let Some(val) = check_expected_chaos_err(
                            "timeline.list",
                            world.client_call(
                                "timeline.list",
                                canban_ui::with_ui_projection(
                                    "timeline.list",
                                    json!({ "card_id": cid, "tail": true, "limit": 30 }),
                                ),
                                Some(&pid),
                            ),
                        )?
                    {
                        let parsed = canban_ui::presenter::parse_timeline_page(&val);
                        let mut tl_state = canban_ui::presenter::CardTimelineState::default();
                        let writes = oracle
                            .shadow_ui_writes
                            .entry(PRIMARY_CLIENT.to_owned())
                            .or_default();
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
                ChaosOp::OpenAndCheckCard { card_pick } => {
                    if let Some((host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                    {
                        let visible = world
                            .client_merged_snapshot()?
                            .cards
                            .iter()
                            .any(|c| c.id == cid && c.active());
                        if visible {
                            let res = InvariantOracle::assert_card_complete_and_readable(
                                world, &cid, &pid,
                            )
                            .map(|_| Value::Null);
                            if auth_revoked && host == auth_host {
                                let _ = check_expected_chaos_err("open_card(revoked)", res)?;
                            } else {
                                let _ = res?;
                            }
                        }
                    }
                }
                ChaosOp::CreateShellTerminal { host_idx, tag } => {
                    let (host, pid) = &host_projects[*host_idx % host_projects.len()];
                    if let Some(res) = check_expected_chaos_err(
                        "terminal.create",
                        world.client_call(
                            "terminal.create",
                            json!({ "project_id": pid, "name": format!("Chaos Shell {tag}") }),
                            Some(pid),
                        ),
                    )? && let Some(tid) = res["id"].as_str()
                    {
                        if !is_offline_queued(&res) {
                            oracle.record_ui_write_receipt(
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
                        shell_terms.push((host.clone(), pid.clone(), tid));
                    }
                }
                ChaosOp::EndShellTerminal { term_pick } => {
                    if !shell_terms.is_empty() {
                        let idx = *term_pick % shell_terms.len();
                        let (_host, pid, tid) = shell_terms.remove(idx);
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
                        let _ = check_expected_chaos_err(
                            "terminal.end",
                            world.client_call(
                                "terminal.end",
                                json!({ "terminal_id": tid }),
                                Some(&pid),
                            ),
                        )?;
                    }
                }
                ChaosOp::SaveGlobalEnv { tag, with_secret } => {
                    if profile.desktop_local {
                        let mut entries = serde_json::Map::new();
                        entries.insert(
                            "CHAOS_PLAIN".into(),
                            json!({ "kind": "plain", "value": format!("val-{tag}") }),
                        );
                        if *with_secret {
                            let sec = format!("sk-chaos-{seed}-{tag}");
                            oracle.track_secret(sec.clone());
                            entries.insert(
                                "CHAOS_SECRET".into(),
                                json!({ "kind": "secret", "value": sec }),
                            );
                            env_secret_saved_count += 1;
                            if !partitioned_remotes.is_empty() {
                                oracle.mark_secret_queued_offline();
                            }
                        }
                        let expected_plain = EnvEntryMeta::Plain {
                            value: format!("val-{tag}"),
                        };
                        if let Some(res) = check_expected_chaos_err(
                            "env.save",
                            world.client_call(
                                "env.save",
                                json!({
                                    "scope": "global",
                                    "target_id": "",
                                    "entries": Value::Object(entries),
                                }),
                                None,
                            ),
                        )? {
                            if !is_offline_queued(&res) {
                                oracle.record_ui_write_receipt(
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
                                oracle.record_committed_env(
                                    "local-server",
                                    "CHAOS_PLAIN",
                                    expected_plain,
                                );
                            }
                        }
                        let _ = check_expected_chaos_err(
                            "env.sync",
                            world.client_sync_global_env_now().map(|()| Value::Null),
                        )?;
                        world.hit("chaos.env_save");
                    }
                }
                ChaosOp::StartWorkflow { card_pick, tag } => {
                    if profile.enable_workflows {
                        start_workflow_on_wf_host(
                            world,
                            &mut oracle,
                            &wf_host,
                            &cards,
                            &archived_cards,
                            &mut tracked_wf_runs,
                            *card_pick,
                            seed,
                            *tag,
                        )?;
                    }
                }
                ChaosOp::DecideWorkflow {
                    run_pick,
                    approve,
                    tag,
                } => {
                    let _ = decide_waiting_workflow(
                        world, &wf_host, &wf_pid, *run_pick, *approve, seed, *tag,
                    )?;
                }
                ChaosOp::StopWorkflow { run_pick } => {
                    if !tracked_wf_runs.is_empty() {
                        let (_, pid, q_rid) = &tracked_wf_runs[*run_pick % tracked_wf_runs.len()];
                        let _ = check_expected_chaos_err(
                            "workflow.stop",
                            world.client_call(
                                "workflow.stop",
                                json!({ "run_id": q_rid }),
                                Some(pid),
                            ),
                        )?;
                    }
                }
                ChaosOp::ReportExecution {
                    term_pick,
                    state_idx,
                    tag,
                } => {
                    let states = ["working", "completed", "blocked"];
                    let state = states[*state_idx % states.len()];
                    let _ = report_running_execution(
                        world,
                        &wf_host,
                        profile.enable_worktree_delivery,
                        *term_pick,
                        state,
                        seed,
                        *tag,
                    )?;
                }
                ChaosOp::ViewerPresence { card_pick, attach } => {
                    if let Some((_host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                    {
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
                        let _ = check_expected_chaos_err(
                            "viewer.presence",
                            world.client_call("viewer.presence", payload, Some(&pid)),
                        )?;
                        world.hit("chaos.viewer_presence");
                    }
                }
                ChaosOp::NotificationsReadAll => {
                    let _ = check_expected_chaos_err(
                        "notifications.read_all",
                        world.client_call("notifications.read_all", json!({}), None),
                    )?;
                }
                ChaosOp::GitHubUpsertAndSync {
                    issue_num,
                    is_pr,
                    fault_kind,
                } => {
                    if profile.enable_github_faults {
                        world.github.upsert_issue(
                            gh_repo,
                            SimIssue {
                                number: *issue_num,
                                title: format!("Chaos GH #{issue_num}"),
                                body: format!("seed-{seed}"),
                                state: "open".into(),
                                author: if *issue_num % 3 == 0 {
                                    "mallory".into()
                                } else {
                                    "alice".into()
                                },
                                labels: vec!["chaos".into()],
                                updated_at: format!(
                                    "2026-06-01T00:{:02}:{:02}Z",
                                    (step_idx / 60) % 60,
                                    step_idx % 60
                                ),
                                is_pr: *is_pr,
                                draft: false,
                                merged: false,
                                head_sha: if *is_pr {
                                    format!("sha-{issue_num}-{step_idx}")
                                } else {
                                    String::new()
                                },
                                head_ref: if *is_pr {
                                    format!("feat/{issue_num}")
                                } else {
                                    String::new()
                                },
                                base_ref: if *is_pr { "main".into() } else { String::new() },
                                check_conclusion: is_pr.then(|| "success".into()),
                            },
                        );

                        // Clear stale host-offline / budget limits before deciding next fault so
                        // each armed fault is clean and observable.
                        world.github.set_host_offline(&gh_host, false);
                        world.github.set_host_rate_limit_budget(&gh_host, None, 0);
                        world.github.set_rate_limit_budget(None, 0);

                        let gh_srv_now = world.server(&gh_host).map(|s| s.now_ms()).unwrap_or(0);
                        let gh_clock_ready = gh_srv_now >= gh_clock_high_water_ms;
                        gh_clock_high_water_ms = gh_clock_high_water_ms.max(gh_srv_now);

                        let gh_rate_limited = world.server(&gh_host).is_some_and(|s| {
                            s.github_rate_limit_blocked_until(s.now_ms()).is_some()
                        });
                        let gh_project_active = world
                            .server(&gh_host)
                            .and_then(|s| s.snapshot().ok())
                            .is_some_and(|snap| {
                                snap.projects.iter().any(|p| {
                                    p.id == gh_pid && p.github.as_ref().is_some_and(|g| !g.paused)
                                })
                            });
                        let gh_stream_cfg =
                            world.stream_fault_policy().effective_config(Some(&gh_host));
                        let can_drive_sync = world.server(&gh_host).is_some()
                            && !partitioned_remotes.contains(&gh_host)
                            && !world.link_has_active_net_fault(PRIMARY_CLIENT, &gh_host)
                            && !gh_stream_cfg.is_half_open_blackhole()
                            && !(auth_revoked && gh_host == auth_host)
                            && host_is_connected(world, PRIMARY_CLIENT, &gh_host)
                            && gh_clock_ready
                            && !gh_rate_limited
                            && gh_project_active;

                        let mut armed_fault: Option<(&'static str, bool)> = None;
                        // (fault_name, expects_error_or_stat_err)
                        if can_drive_sync {
                            match fault_kind {
                                1 => {
                                    world.github.inject_error(500, vec![]);
                                    crate::trace::record_fault_armed("github.http_500");
                                    armed_fault = Some(("github.http_500", true));
                                }
                                2 => {
                                    world
                                        .github
                                        .inject_stale_response_once("/issues", json!([]));
                                    crate::trace::record_fault_armed("github.stale_response");
                                    armed_fault = Some(("github.stale_response", false));
                                }
                                3 => {
                                    world.github.inject_secondary_rate_limit(429, 10);
                                    crate::trace::record_fault_armed("github.secondary_rate_limit");
                                    armed_fault = Some(("github.secondary_rate_limit", true));
                                }
                                5 => {
                                    world.github.inject_stale_response_once("/pulls", json!([]));
                                    crate::trace::record_fault_armed("github.stale_response");
                                    armed_fault = Some(("github.stale_response", false));
                                }
                                6 => {
                                    world.github.inject_io_error(
                                        std::io::ErrorKind::ConnectionReset,
                                        "simulated github io reset",
                                    );
                                    crate::trace::record_fault_armed("github.io_error");
                                    armed_fault = Some(("github.io_error", true));
                                }
                                7 => {
                                    world.github.set_host_offline(&gh_host, true);
                                    crate::trace::record_fault_armed("github.host_offline");
                                    armed_fault = Some(("github.host_offline", true));
                                }
                                8 => {
                                    let reset_secs = (world.now_ms() / 1000).saturating_add(300);
                                    world.github.set_host_rate_limit_budget(
                                        &gh_host,
                                        Some(0),
                                        reset_secs,
                                    );
                                    crate::trace::record_fault_armed("github.rate_limit_budget");
                                    armed_fault = Some(("github.rate_limit_budget", true));
                                }
                                _ => {}
                            }
                        }

                        let stats_before = world.github.stats();
                        let sync_method = if armed_fault.is_some() {
                            "github.sync"
                        } else {
                            "github.sync.request"
                        };
                        let _sync_res = check_expected_chaos_err(
                            sync_method,
                            world.client_call(
                                sync_method,
                                json!({ "project_id": gh_pid }),
                                Some(&gh_pid),
                            ),
                        )?;
                        let mut stats_after = world.github.stats();
                        // If a transient drop or async `github.sync.request` prevented the armed
                        // GitHub fault from firing yet, retry `github.sync` over `MultiHostClient`
                        // (Noise_XX+zstd+yamux / framed local — zero `server_call` bypass).
                        if let Some((_, expects_err)) = armed_fault {
                            let hit_already = if expects_err {
                                stats_after.responses_error > stats_before.responses_error
                            } else {
                                stats_after.total_requests > stats_before.total_requests
                            };
                            if !hit_already && world.client_named(PRIMARY_CLIENT).is_some() {
                                let _ = check_expected_chaos_err(
                                    "github.sync(client_retry)",
                                    world.client_call(
                                        "github.sync",
                                        json!({
                                            "host_id": gh_host,
                                            "project_id": gh_pid,
                                        }),
                                        Some(&gh_pid),
                                    ),
                                )?;
                                stats_after = world.github.stats();
                            }
                        }

                        if let Some((fault_name, expects_err)) = armed_fault {
                            let fired = if expects_err {
                                stats_after.responses_error > stats_before.responses_error
                            } else {
                                stats_after.total_requests > stats_before.total_requests
                            };
                            if fired {
                                crate::trace::record_fault_fired(fault_name);
                                match fault_name {
                                    "github.io_error" => world.hit("chaos.github_io_error"),
                                    "github.host_offline" => world.hit("chaos.github_host_offline"),
                                    "github.rate_limit_budget" => {
                                        world.hit("chaos.github_rate_limit_budget")
                                    }
                                    _ => {}
                                }
                            }
                            // Immediately clean up sticky per-host fault after firing so subsequent
                            // review/PR ops aren't starved unless explicitly faulted again.
                            world.github.set_host_offline(&gh_host, false);
                            world.github.set_host_rate_limit_budget(&gh_host, None, 0);
                            world.github.clear_injected_faults();
                        }
                        world.hit("chaos.github_sync");
                    }
                }
                ChaosOp::HerdrFault {
                    host_idx,
                    kind,
                    tag,
                } => {
                    let host = all_hosts[*host_idx % all_hosts.len()].clone();
                    let srv_name = server_key(&host).to_owned();
                    let host_pid = host_projects
                        .iter()
                        .find(|(h, _)| h == &host)
                        .map(|(_, p)| p.clone())
                        .unwrap();
                    if world.server(&srv_name).is_some()
                        && let Some(herdr) = world.herdr(&srv_name)
                    {
                        let addrs = herdr.terminal_addresses();
                        let live_addr = addrs
                            .iter()
                            .find(|a| {
                                herdr
                                    .terminal_record(a)
                                    .is_some_and(|r| r["state"].as_str() == Some("live"))
                            })
                            .cloned();
                        match kind {
                            0..=3 => {
                                if let Some(addr) = live_addr
                                    .as_deref()
                                    .or_else(|| addrs.first().map(String::as_str))
                                {
                                    let st = match kind {
                                        0 => "working",
                                        1 => "idle",
                                        2 => "done",
                                        _ => "blocked",
                                    };
                                    herdr.set_status(addr, st, Some(u64::from(*tag)));
                                }
                            }
                            4 => {
                                if let Some(addr) = addrs.first() {
                                    let stale = herdr.seq().saturating_sub(2).max(1);
                                    herdr.inject_stale_event(addr, stale, "error");
                                }
                            }
                            5 => herdr.emit_missed_snapshot(),
                            6 => herdr.drop_subscribers(),
                            7 => {
                                let now_off = !offline_herdr_hosts.contains(&host);
                                if now_off {
                                    offline_herdr_hosts.insert(host.clone());
                                    crate::trace::record_fault_armed("herdr.offline");
                                    herdr.set_offline(true);
                                    // Trigger a real Herdr-dependent RPC over `MultiHostClient` so offline error fires.
                                    let r = if world.client_named(PRIMARY_CLIENT).is_some() {
                                        check_expected_chaos_err(
                                            "terminal.create(herdr_offline)",
                                            world.client_call(
                                                "terminal.create",
                                                json!({
                                                    "host_id": host,
                                                    "project_id": host_pid,
                                                    "name": format!("Offline Probe {tag}"),
                                                }),
                                                Some(&host_pid),
                                            ),
                                        )?
                                    } else {
                                        None
                                    };
                                    world.advance(Duration::from_millis(120))?;
                                    if r.is_none() || herdr.subscriber_count() == 0 {
                                        crate::trace::record_fault_fired("herdr.offline");
                                        world.hit("chaos.herdr_offline_toggle");
                                    }
                                } else {
                                    offline_herdr_hosts.remove(&host);
                                    herdr.set_offline(false);
                                    world.hit("chaos.herdr_offline_toggle");
                                }
                            }
                            8 => {
                                if !offline_herdr_hosts.contains(&host)
                                    && herdr.subscriber_count() > 0
                                {
                                    let prev_core = herdr.core_id();
                                    let new_core = format!("chaos-core-{host}-{seed}-{tag}");
                                    crate::trace::record_fault_armed("herdr.restart_core");
                                    if tag % 3 == 0 {
                                        herdr.restart_core_silent(&new_core);
                                        world.advance(Duration::from_millis(250))?;
                                        if herdr.core_id() != prev_core {
                                            crate::trace::record_fault_fired("herdr.restart_core");
                                            world.hit("chaos.herdr_restart_core");
                                        }
                                    } else {
                                        herdr.restart_core(&new_core);
                                        let evicted = herdr.core_id() != prev_core
                                            && herdr.subscriber_count() == 0;
                                        world.advance(Duration::from_millis(250))?;
                                        if evicted {
                                            crate::trace::record_fault_fired("herdr.restart_core");
                                            world.hit("chaos.herdr_restart_core");
                                        }
                                    }
                                }
                            }
                            9 => {
                                let host_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                    && (host == "local"
                                        || (!partitioned_remotes.contains(&host)
                                            && !(auth_revoked && host == auth_host)
                                            && host_is_connected(world, PRIMARY_CLIENT, &host)));
                                if !offline_herdr_hosts.contains(&host) && host_reachable {
                                    let fault = match tag % 3 {
                                        0 => RunFault::FailBeforeCreate(
                                            "simulated herdr run failure".into(),
                                        ),
                                        1 => RunFault::OrphanAfterCreate(
                                            "simulated herdr orphan timeout".into(),
                                        ),
                                        _ => RunFault::FirstMessageUnsent,
                                    };
                                    let terms_before = herdr.terminal_addresses().len();
                                    crate::trace::record_fault_armed("herdr.run_fault");
                                    herdr.inject_next_run_fault(fault.clone());
                                    // Immediately launch a shell terminal over `MultiHostClient` so
                                    // `terminal.run` executes and consumes the armed RunFault!
                                    let res = check_expected_chaos_err(
                                        "terminal.create(run_fault)",
                                        world.client_call(
                                            "terminal.create",
                                            json!({
                                                "host_id": host,
                                                "project_id": host_pid,
                                                "name": format!("RunFault Probe {tag}"),
                                            }),
                                            Some(&host_pid),
                                        ),
                                    )?;
                                    world.advance(Duration::from_millis(200))?;
                                    let terms_after = herdr.terminal_addresses().len();
                                    let fired = match fault {
                                        RunFault::FailBeforeCreate(_) => {
                                            res.is_none() || terms_after == terms_before
                                        }
                                        RunFault::OrphanAfterCreate(_)
                                        | RunFault::FirstMessageUnsent => {
                                            res.is_none() || terms_after > terms_before
                                        }
                                    };
                                    if fired {
                                        crate::trace::record_fault_fired("herdr.run_fault");
                                        world.hit("chaos.herdr_run_fault");
                                    }
                                    herdr.clear_injected_faults();
                                }
                            }
                            10 => {
                                if !offline_herdr_hosts.contains(&host)
                                    && herdr.subscriber_count() > 0
                                    && let Some(addr) = live_addr.as_deref()
                                {
                                    crate::trace::record_fault_armed("herdr.event_drop");
                                    herdr.drop_next_events(1);
                                    // Emit a real event immediately so the drop fires now!
                                    herdr.set_status(addr, "working", Some(u64::from(*tag)));
                                    crate::trace::record_fault_fired("herdr.event_drop");
                                    world.hit("chaos.herdr_drop_events");
                                }
                            }
                            11 => {
                                if !offline_herdr_hosts.contains(&host)
                                    && herdr.subscriber_count() > 0
                                    && let Some(addr) = live_addr.as_deref()
                                {
                                    crate::trace::record_fault_armed("herdr.event_dup");
                                    herdr.duplicate_next_events(1);
                                    // Emit a real event immediately so duplication fires now!
                                    herdr.set_status(addr, "idle", Some(u64::from(*tag)));
                                    crate::trace::record_fault_fired("herdr.event_dup");
                                    world.hit("chaos.herdr_dup_events");
                                }
                            }
                            12 => {
                                if !offline_herdr_hosts.contains(&host)
                                    && herdr.subscriber_count() > 0
                                    && let Some(addr) = live_addr.as_deref()
                                {
                                    crate::trace::record_fault_armed("herdr.event_reorder");
                                    herdr.buffer_next_events_for_reorder(2);
                                    herdr.set_status(addr, "working", Some(u64::from(*tag)));
                                    herdr.set_status(addr, "idle", Some(u64::from(*tag) + 1));
                                    herdr.flush_reordered_events();
                                    crate::trace::record_fault_fired("herdr.event_reorder");
                                    world.hit("chaos.herdr_reorder_events");
                                }
                            }
                            13 => {
                                if !offline_herdr_hosts.contains(&host)
                                    && herdr.subscriber_count() > 0
                                    && let Some(addr) = live_addr.as_deref()
                                {
                                    let drops_before = herdr.overflow_drop_count();
                                    crate::trace::record_fault_armed("herdr.sub_overflow");
                                    herdr.simulate_subscriber_overflow(addr);
                                    if herdr.overflow_drop_count() > drops_before {
                                        crate::trace::record_fault_fired("herdr.sub_overflow");
                                        world.hit("chaos.herdr_sub_overflow");
                                    }
                                }
                            }
                            14 => {
                                // Only arm `hang_kill` when we have an owned shell terminal on
                                // this host whose live Herdr address we immediately invoke
                                // `terminal.end` on so `terminal.kill` genuinely fires!
                                let host_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                    && (host == "local"
                                        || (!partitioned_remotes.contains(&host)
                                            && !(auth_revoked && host == auth_host)
                                            && host_is_connected(world, PRIMARY_CLIENT, &host)));
                                if !offline_herdr_hosts.contains(&host)
                                    && host_reachable
                                    && let Some(pos) =
                                        shell_terms.iter().position(|(h, _, _)| h == &host)
                                {
                                    let (_, pid, q_tid) = shell_terms[pos].clone();
                                    let raw_tid = strip_host_id(&q_tid);
                                    let target_addr = world
                                        .server(&srv_name)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            snap.terminals
                                                .into_iter()
                                                .find(|t| t.id == raw_tid)
                                                .and_then(|t| t.runtime)
                                                .and_then(|r| r.terminal)
                                        });
                                    if let Some(addr) = target_addr {
                                        let kills_before = herdr.killed_terminals().len();
                                        crate::trace::record_fault_armed("herdr.hang_kill");
                                        herdr.set_hang_kill(&addr, true);
                                        let _ = check_expected_chaos_err(
                                            "terminal.end(hang_kill)",
                                            world.client_call(
                                                "terminal.end",
                                                json!({
                                                    "host_id": host,
                                                    "terminal_id": q_tid,
                                                }),
                                                Some(&pid),
                                            ),
                                        )?;
                                        world.advance(Duration::from_millis(120))?;
                                        herdr.set_hang_kill(&addr, false);
                                        if herdr.killed_terminals().len() > kills_before {
                                            crate::trace::record_fault_fired("herdr.hang_kill");
                                            world.hit("chaos.herdr_hang_kill");
                                            shell_terms.remove(pos);
                                        }
                                    }
                                }
                            }
                            _ => {
                                if !offline_herdr_hosts.contains(&host)
                                    && let Some(addr) = live_addr.as_deref()
                                    && herdr
                                        .terminal_record(addr)
                                        .is_some_and(|r| !r["pid"].is_null())
                                {
                                    herdr.clear_injected_faults();
                                    crate::trace::record_fault_armed("herdr.lose_terminal");
                                    herdr.lose_terminal(addr, "simulated_pty_lost");
                                    world.advance(Duration::from_millis(200))?;
                                    if herdr.terminal_record(addr).is_none_or(|r| {
                                        r["state"].as_str() != Some("live")
                                            || r["pid"].is_null()
                                            || r["reason"].as_str() == Some("simulated_pty_lost")
                                    }) {
                                        crate::trace::record_fault_fired("herdr.lose_terminal");
                                        world.hit("chaos.herdr_lose_terminal");
                                    }
                                }
                            }
                        }
                    }
                }
                ChaosOp::NetworkFault {
                    remote_idx,
                    kind,
                    second_client,
                } => {
                    if !remotes.is_empty() {
                        let target = &remotes[*remote_idx % remotes.len()];
                        let client_name = if *second_client && profile.enable_multi_client {
                            SECONDARY_CLIENT
                        } else {
                            PRIMARY_CLIENT
                        };
                        match kind {
                            0 => {
                                world.partition(client_name, target);
                                if client_name == PRIMARY_CLIENT {
                                    partitioned_remotes.insert(target.clone());
                                }
                                world.hit("chaos.net_partition");
                            }
                            1 => {
                                world.partition_oneway(target, client_name);
                                if client_name == PRIMARY_CLIENT {
                                    partitioned_remotes.insert(target.clone());
                                }
                                world.hit("chaos.net_oneway");
                            }
                            2 => {
                                world.repair(client_name, target);
                                if client_name == PRIMARY_CLIENT {
                                    partitioned_remotes.remove(target);
                                }
                            }
                            3 => {
                                world.hold(client_name, target);
                                world.advance(Duration::from_millis(60))?;
                                world.release(client_name, target);
                                if client_name == PRIMARY_CLIENT {
                                    // Turmoil's `hold` + `release` resets both link directions to
                                    // `State::Healthy`, clearing any prior partition.
                                    partitioned_remotes.remove(target);
                                }
                            }
                            _ => {
                                world.set_link_fail_rate(client_name, target, 0.05);
                                world.advance(Duration::from_millis(80))?;
                                world.set_link_fail_rate(
                                    client_name,
                                    target,
                                    profile.base_fail_rate,
                                );
                            }
                        }
                    }
                }
                ChaosOp::CrashAndBounceServer { host_idx } => {
                    let target = &all_hosts[*host_idx % all_hosts.len()];
                    let srv_name = server_key(target);
                    if world.server(srv_name).is_some() {
                        world.crash_server(srv_name)?;
                        world.advance(Duration::from_millis(120))?;
                        world.bounce_server(srv_name)?;
                        world.hit("chaos.server_crash_bounce");
                        if target == "local" {
                            world.hit("chaos.local_server_bounce");
                        }
                    }
                }
                ChaosOp::RemoteHostReboot {
                    host_idx,
                    downtime_ms,
                    drop_acp_sessions,
                } => {
                    let target = if !profile.remote_hosts.is_empty() {
                        &profile.remote_hosts[*host_idx % profile.remote_hosts.len()]
                    } else {
                        &all_hosts[*host_idx % all_hosts.len()]
                    };
                    let srv_name = server_key(target);
                    if world.server(srv_name).is_some() {
                        world.reboot_host(
                            srv_name,
                            crate::world::RebootHostOptions {
                                downtime_ms: *downtime_ms,
                                reset_herdr: true,
                                acp_disk_sessions: if *drop_acp_sessions {
                                    crate::world::AcpDiskSessionSurvival::DropSessions
                                } else {
                                    crate::world::AcpDiskSessionSurvival::Preserve
                                },
                                tear_swarm_sidecar: *drop_acp_sessions,
                            },
                        )?;
                        world.hit("chaos.remote_host_reboot");
                        if *drop_acp_sessions {
                            world.hit("chaos.remote_host_reboot_drop_acp");
                        }
                    }
                }
                ChaosOp::BounceClient { second_client } => {
                    if *second_client && profile.enable_multi_client {
                        world.crash_client_named(SECONDARY_CLIENT)?;
                        oracle.reset_ui_shadow_client(SECONDARY_CLIENT);
                        world.advance(Duration::from_millis(120))?;
                        world.bounce_client_named(SECONDARY_CLIENT)?;
                    } else {
                        world.crash_client()?;
                        oracle.reset_ui_shadow_client(PRIMARY_CLIENT);
                        world.advance(Duration::from_millis(120))?;
                        world.bounce_client()?;
                        if auth_revoked {
                            // A freshly restarted client legitimately performs 1 initial dial to
                            // re-discover AuthFailed before halting again.
                            oracle
                                .auth_failed_baselines
                                .remove(&(PRIMARY_CLIENT.to_owned(), auth_host.clone()));
                        }
                    }
                    world.hit("chaos.client_bounce");
                }
                ChaosOp::AdvanceTime { secs } => {
                    if *secs >= 60 {
                        let mut remaining = *secs;
                        while remaining > 0 {
                            let chunk = remaining.min(15);
                            world.advance(Duration::from_secs(chunk))?;
                            remaining -= chunk;
                        }
                        world.hit("chaos.reclaim_time_jump");
                    } else {
                        world.advance(Duration::from_secs(*secs))?;
                    }
                }
                ChaosOp::ClockFault {
                    host_idx,
                    kind,
                    delta_ms,
                    drift_ppm,
                } => {
                    let host = &all_hosts[*host_idx % all_hosts.len()];
                    let srv_name = server_key(host);
                    if let Some(handle) = world.servers.get(srv_name) {
                        if *kind == 0 {
                            handle.clock.jump_ms(*delta_ms);
                            world.hit("chaos.clock_jump");
                        } else {
                            handle.clock.set_drift_ppm(*drift_ppm);
                            world.hit("chaos.clock_drift");
                        }
                    }
                }
                ChaosOp::StreamFault {
                    remote_idx,
                    kind,
                    byte_limit,
                    mutate,
                    card_pick,
                    tag,
                } => {
                    if profile.enable_stream_faults && !remotes.is_empty() {
                        let start = *remote_idx % remotes.len();
                        let live_target = (0..remotes.len()).find_map(|offset| {
                            let cand = &remotes[(start + offset) % remotes.len()];
                            let ok = !partitioned_remotes.contains(cand)
                                && !(auth_revoked && cand == &auth_host)
                                && world.server(cand).is_some()
                                && host_is_connected(world, PRIMARY_CLIENT, cand);
                            ok.then(|| cand.clone())
                        });
                        let target = live_target
                            .clone()
                            .unwrap_or_else(|| remotes[start].clone());
                        let target_pid = host_projects
                            .iter()
                            .find(|(h, _)| h == &target)
                            .map(|(_, p)| p.clone())
                            .unwrap();
                        let blocked_cards_on_target: BTreeSet<String> = world
                            .client_sync_items()
                            .into_iter()
                            .filter(|item| item.host_id == target)
                            .map(|item| strip_host_id(&item.card_id))
                            .collect();
                        let unblocked_cards: Vec<_> = cards
                            .iter()
                            .filter(|c| {
                                c.shared
                                    && c.host == target
                                    && !archived_cards.contains(&c.cid)
                                    && !blocked_cards_on_target.contains(&strip_host_id(&c.cid))
                            })
                            .collect();
                        let target_card = (!unblocked_cards.is_empty()).then(|| {
                            unblocked_cards[*card_pick % unblocked_cards.len()]
                                .cid
                                .clone()
                        });
                        // Strictly gate stream faults & coverage hits on a live connected stream!
                        let can_drive_live = live_target.is_some();

                        let spawn_probe =
                            |w: &mut SimWorld| -> Result<crate::world::ClientCallHandle> {
                                if *mutate && let Some(ref cid) = target_card {
                                    w.client_spawn(
                                        "comment.add",
                                        json!({
                                            "card_id": cid,
                                            "body": format!("stream-fault-comment-{tag}"),
                                        }),
                                        Some(&target_pid),
                                    )
                                } else {
                                    w.client_spawn(
                                        "card.list",
                                        json!({ "project_id": target_pid, "limit": 5 }),
                                        Some(&target_pid),
                                    )
                                }
                            };

                        if can_drive_live {
                            match kind % 7 {
                                0 | 6 => {
                                    // 1-byte framing chunking across live yamux + JSON-RPC frames.
                                    crate::trace::record_fault_armed("net.stream_chunk");
                                    let before =
                                        crate::trace::coverage_hit_count("net.fault.read_chunk");
                                    world.stream_fault_policy().set_for_host(
                                        target.clone(),
                                        StreamFaultConfig {
                                            max_read_chunk: Some(1),
                                            ..StreamFaultConfig::default()
                                        },
                                    );
                                    let h = spawn_probe(world)?;
                                    check_expected_chaos_err(
                                        "stream_fault.chunk",
                                        world.await_call(h, 60_000),
                                    )?;
                                    world.stream_fault_policy().clear_for_host(&target);
                                    if crate::trace::coverage_hit_count("net.fault.read_chunk")
                                        > before
                                    {
                                        crate::trace::record_fault_fired("net.stream_chunk");
                                        world.hit("chaos.faulty_stream_chunk");
                                    }
                                }
                                1 => {
                                    // Mid-stream TCP RST during write.
                                    crate::trace::record_fault_armed("net.stream_write_rst");
                                    let before =
                                        crate::trace::coverage_hit_count("net.fault.write_rst");
                                    world.stream_fault_policy().set_for_host(
                                        target.clone(),
                                        StreamFaultConfig {
                                            rst_after_write_bytes: Some(*byte_limit),
                                            ..StreamFaultConfig::default()
                                        },
                                    );
                                    let h = spawn_probe(world)?;
                                    check_expected_chaos_err(
                                        "stream_fault.write_rst",
                                        world.await_call(h, 15_000),
                                    )?;
                                    world.stream_fault_policy().clear_for_host(&target);
                                    if crate::trace::coverage_hit_count("net.fault.write_rst")
                                        > before
                                    {
                                        crate::trace::record_fault_fired("net.stream_write_rst");
                                        world.hit("chaos.faulty_stream_rst");
                                        world.hit("chaos.faulty_stream_rst_or_eof");
                                    }
                                }
                                2 => {
                                    // Mid-stream TCP RST during read.
                                    crate::trace::record_fault_armed("net.stream_read_rst");
                                    let before =
                                        crate::trace::coverage_hit_count("net.fault.read_rst");
                                    world.stream_fault_policy().set_for_host(
                                        target.clone(),
                                        StreamFaultConfig {
                                            rst_after_read_bytes: Some(*byte_limit),
                                            ..StreamFaultConfig::default()
                                        },
                                    );
                                    let h = spawn_probe(world)?;
                                    check_expected_chaos_err(
                                        "stream_fault.read_rst",
                                        world.await_call(h, 15_000),
                                    )?;
                                    world.stream_fault_policy().clear_for_host(&target);
                                    if crate::trace::coverage_hit_count("net.fault.read_rst")
                                        > before
                                    {
                                        crate::trace::record_fault_fired("net.stream_read_rst");
                                        world.hit("chaos.faulty_stream_rst");
                                        world.hit("chaos.faulty_stream_rst_or_eof");
                                    }
                                }
                                3 => {
                                    // Mid-stream clean 0-byte EOF truncation.
                                    crate::trace::record_fault_armed("net.stream_read_eof");
                                    let before =
                                        crate::trace::coverage_hit_count("net.fault.read_eof");
                                    world.stream_fault_policy().set_for_host(
                                        target.clone(),
                                        StreamFaultConfig {
                                            eof_after_read_bytes: Some(*byte_limit),
                                            ..StreamFaultConfig::default()
                                        },
                                    );
                                    let h = spawn_probe(world)?;
                                    check_expected_chaos_err(
                                        "stream_fault.read_eof",
                                        world.await_call(h, 15_000),
                                    )?;
                                    world.stream_fault_policy().clear_for_host(&target);
                                    if crate::trace::coverage_hit_count("net.fault.read_eof")
                                        > before
                                    {
                                        crate::trace::record_fault_fired("net.stream_read_eof");
                                        world.hit("chaos.faulty_stream_eof");
                                        world.hit("chaos.faulty_stream_rst_or_eof");
                                    }
                                }
                                4 => {
                                    // Transient half-open read blackhole stall -> clear to resume.
                                    crate::trace::record_fault_armed("net.stream_stall_reads");
                                    let before = crate::trace::coverage_hit_count(
                                        "net.fault.read_blackhole",
                                    );
                                    world.stream_fault_policy().set_for_host(
                                        target.clone(),
                                        StreamFaultConfig {
                                            stall_reads: true,
                                            ..StreamFaultConfig::default()
                                        },
                                    );
                                    let h = spawn_probe(world)?;
                                    // Wait until the probe's inbound read actually hits the
                                    // blackhole (covering variable RTT or packet-loss retransmits),
                                    // then hold the stall for 240ms before clearing to resume.
                                    let _ = world.wait_until(5_000, |_| {
                                        Ok(crate::trace::coverage_hit_count(
                                            "net.fault.read_blackhole",
                                        ) > before)
                                    });
                                    world.advance(Duration::from_millis(240))?;
                                    world.stream_fault_policy().clear_for_host(&target);
                                    check_expected_chaos_err(
                                        "stream_fault.stall_reads",
                                        world.await_call(h, 60_000),
                                    )?;
                                    if crate::trace::coverage_hit_count("net.fault.read_blackhole")
                                        > before
                                    {
                                        crate::trace::record_fault_fired("net.stream_stall_reads");
                                        world.hit("chaos.faulty_stream_stall");
                                    }
                                }
                                5 => {
                                    // Transient half-open write blackhole stall -> clear to resume.
                                    crate::trace::record_fault_armed("net.stream_stall_writes");
                                    let before = crate::trace::coverage_hit_count(
                                        "net.fault.write_blackhole",
                                    );
                                    world.stream_fault_policy().set_for_host(
                                        target.clone(),
                                        StreamFaultConfig {
                                            stall_writes: true,
                                            ..StreamFaultConfig::default()
                                        },
                                    );
                                    let h = spawn_probe(world)?;
                                    let _ = world.wait_until(5_000, |_| {
                                        Ok(crate::trace::coverage_hit_count(
                                            "net.fault.write_blackhole",
                                        ) > before)
                                    });
                                    world.advance(Duration::from_millis(240))?;
                                    world.stream_fault_policy().clear_for_host(&target);
                                    check_expected_chaos_err(
                                        "stream_fault.stall_writes",
                                        world.await_call(h, 60_000),
                                    )?;
                                    if crate::trace::coverage_hit_count("net.fault.write_blackhole")
                                        > before
                                    {
                                        crate::trace::record_fault_fired("net.stream_stall_writes");
                                        world.hit("chaos.faulty_stream_stall");
                                    }
                                }
                                _ => unreachable!(),
                            }
                        } else if kind % 7 == 6 {
                            world.stream_fault_policy().clear_for_host(&target);
                        }
                    }
                }
                ChaosOp::MultiClientRace {
                    kind,
                    remote_idx,
                    card_pick,
                    stage_idx,
                    tag,
                } => {
                    if profile.enable_multi_client && !remotes.is_empty() {
                        let target_host = remotes[*remote_idx % remotes.len()].clone();
                        let target_pid = host_projects
                            .iter()
                            .find(|(h, _)| h == &target_host)
                            .map(|(_, p)| p.clone())
                            .unwrap();
                        let remote_active: Vec<(String, String, String)> = cards
                            .iter()
                            .filter(|c| {
                                c.shared && c.host != "local" && !archived_cards.contains(&c.cid)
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
                                let r1 = check_expected_chaos_err(
                                    "race.c1.card.create",
                                    world.await_call(h1, 60_000),
                                )?;
                                let r2 = check_expected_chaos_err(
                                    "race.c2.card.create",
                                    world.await_call(h2, 60_000),
                                )?;
                                for (creator, res_opt) in
                                    [(PRIMARY_CLIENT, r1), (SECONDARY_CLIENT, r2)]
                                {
                                    if let Some(res) = res_opt
                                        && let Some(cid) = res["id"].as_str()
                                    {
                                        if !is_offline_queued(&res) {
                                            oracle.observe_write_receipt(
                                                creator,
                                                &target_host,
                                                &res,
                                            )?;
                                            oracle.record_ui_write_receipt(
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
                                            oracle.record_committed_card(
                                                &target_host,
                                                &srv_card.id,
                                                &srv_card.project_id,
                                                srv_card.revision,
                                            );
                                            true
                                        } else {
                                            false
                                        };
                                        cards.push(TrackedCard {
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
                                if let Some(res1) = check_expected_chaos_err(
                                    "race.c1.card.update",
                                    world.await_call(h1, 60_000),
                                )? && !is_offline_queued(&res1)
                                {
                                    oracle.observe_write_receipt(PRIMARY_CLIENT, &host, &res1)?;
                                    oracle.record_ui_write_receipt(
                                        PRIMARY_CLIENT,
                                        "card.update",
                                        &host,
                                        &res1,
                                    );
                                }
                                if let Some(res2) = check_expected_chaos_err(
                                    "race.c2.card.update",
                                    world.await_call(h2, 60_000),
                                )? && !is_offline_queued(&res2)
                                {
                                    oracle.observe_write_receipt(SECONDARY_CLIENT, &host, &res2)?;
                                    oracle.record_ui_write_receipt(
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
                                if let Some(res1) = check_expected_chaos_err(
                                    "race.c1.card.move",
                                    world.await_call(h1, 60_000),
                                )? && !is_offline_queued(&res1)
                                {
                                    oracle.observe_write_receipt(PRIMARY_CLIENT, &host, &res1)?;
                                    oracle.record_ui_write_receipt(
                                        PRIMARY_CLIENT,
                                        "card.move",
                                        &host,
                                        &res1,
                                    );
                                }
                                if let Some(res2) = check_expected_chaos_err(
                                    "race.c2.card.move",
                                    world.await_call(h2, 60_000),
                                )? && !is_offline_queued(&res2)
                                {
                                    oracle.observe_write_receipt(SECONDARY_CLIENT, &host, &res2)?;
                                    oracle.record_ui_write_receipt(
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
                                let r1 = check_expected_chaos_err(
                                    "race.c1.comment.add",
                                    world.await_call(h1, 60_000),
                                )?;
                                let r2 = check_expected_chaos_err(
                                    "race.c2.comment.add",
                                    world.await_call(h2, 60_000),
                                )?;
                                let raw_cid = strip_host_id(&cid);
                                if let Some(evs) = world.server(&host).and_then(|s| s.events().ok())
                                {
                                    for (ok, body) in [(r1.is_some(), body1), (r2.is_some(), body2)]
                                    {
                                        if ok
                                            && evs.iter().any(|e| {
                                                e.card_id == raw_cid
                                                    && e.kind == "comment.created"
                                                    && (e.data["body"].as_str()
                                                        == Some(body.as_str())
                                                        || e.message == body)
                                            })
                                        {
                                            oracle.record_committed_comment(&host, &raw_cid, body);
                                        }
                                    }
                                }
                                world.hit("chaos.multi_client_race");
                            }
                            _ if remote_active.len() > remotes.len() => {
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
                                let host_healthy_for_latency = !partitioned_remotes.contains(&host)
                                    && !world.link_has_active_net_fault(
                                        PRIMARY_CLIENT,
                                        server_key(&host),
                                    )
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
                                let _ = check_expected_chaos_err(
                                    "race.c1.update_vs_archive",
                                    world.await_call(h1, 60_000),
                                )?;
                                let arch_res = check_expected_chaos_err(
                                    "race.c2.card.archive",
                                    world.await_call(h2, 60_000),
                                )?;
                                if let Some(ref res) = arch_res
                                    && !is_offline_queued(res)
                                    && host_healthy_for_latency
                                {
                                    let elapsed = world.now_ms().saturating_sub(t0_race_arch);
                                    oracle.record_interactive_latency(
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
                                    .and_then(|snap| {
                                        snap.cards.into_iter().find(|c| c.id == raw_cid)
                                    })
                                    .is_some_and(|c| !c.active());
                                if arch_ok || server_archived {
                                    archived_cards.insert(cid);
                                }
                                world.hit("chaos.multi_client_race");
                            }
                            _ => {}
                        }
                    }
                }
                ChaosOp::ScheduleOp {
                    kind,
                    sched_pick,
                    enable,
                    tag,
                } => {
                    if profile.enable_schedules && !schedule_entries.is_empty() {
                        let (sid, rule_id) =
                            &schedule_entries[*sched_pick % schedule_entries.len()];
                        match kind % 4 {
                            0 => {
                                let before_ids: BTreeSet<String> = world
                                    .server(&wf_host)
                                    .and_then(|s| s.snapshot().ok())
                                    .map(|snap| {
                                        snap.scheduled_runs.into_iter().map(|r| r.id).collect()
                                    })
                                    .unwrap_or_default();
                                let _ = check_expected_chaos_err(
                                    "schedule.trigger",
                                    world.client_call(
                                        "schedule.trigger",
                                        json!({
                                            "project_id": wf_pid,
                                            "workflow_id": "chaos-cron",
                                            "rule_id": rule_id,
                                        }),
                                        Some(&wf_pid),
                                    ),
                                )?;
                                if let Some(snap) =
                                    world.server(&wf_host).and_then(|s| s.snapshot().ok())
                                {
                                    for sr in &snap.scheduled_runs {
                                        if !before_ids.contains(&sr.id) {
                                            oracle.record_committed_scheduled_run(
                                                &wf_host,
                                                &sr.id,
                                                &sr.project_id,
                                                &sr.rule_id,
                                            );
                                        }
                                    }
                                }
                                world.hit("chaos.schedule_ops");
                            }
                            1 => {
                                if let Some(res) = check_expected_chaos_err(
                                    "schedule.toggle",
                                    world.client_call(
                                        "schedule.toggle",
                                        json!({ "schedule_id": sid, "enabled": *enable }),
                                        Some(&wf_pid),
                                    ),
                                )? && !is_offline_queued(&res)
                                {
                                    oracle.record_ui_write_receipt(
                                        PRIMARY_CLIENT,
                                        "schedule.toggle",
                                        &wf_host,
                                        &res,
                                    );
                                }
                                world.hit("chaos.schedule_ops");
                            }
                            2 => {
                                let _ = check_expected_chaos_err(
                                    "schedule.list",
                                    world.client_call(
                                        "schedule.list",
                                        json!({ "project_id": wf_pid }),
                                        Some(&wf_pid),
                                    ),
                                )?;
                                world.hit("chaos.schedule_ops");
                            }
                            _ => {
                                if let Some(srv) = world.server(&wf_host) {
                                    let snap = srv.snapshot()?;
                                    let mut active_scheds: Vec<_> = snap
                                        .scheduled_runs
                                        .iter()
                                        .filter(|r| {
                                            !r.creates_card
                                                && r.active()
                                                && r.terminal_id.as_deref().is_none_or(|tid| {
                                                    snap.terminals
                                                        .iter()
                                                        .find(|t| t.id == tid)
                                                        .and_then(|t| t.runtime.as_ref())
                                                        .is_none_or(|rt| {
                                                            rt.connection != "replaced"
                                                        })
                                                })
                                        })
                                        .collect();
                                    active_scheds.sort_by_key(|r| (r.scheduled_at, r.number));
                                    if let Some(sr) = active_scheds.first() {
                                        oracle.record_committed_scheduled_run(
                                            &wf_host,
                                            &sr.id,
                                            &sr.project_id,
                                            &sr.rule_id,
                                        );
                                        // [B-WORKER] Local agent worker reports scheduled execution completion to its host AppServer.
                                        let _ = check_expected_chaos_err(
                                            "execution.report(schedule)",
                                            world.server_call(
                                                &wf_host,
                                                "execution.report",
                                                json!({
                                                    "schedule_run_id": sr.id,
                                                    "state": "completed",
                                                    "message": format!("chaos schedule done {tag}"),
                                                    "request_key": format!("chaos-srep-{seed}-{tag}"),
                                                }),
                                            ),
                                        )?;
                                        world.hit("chaos.schedule_ops");
                                    }
                                }
                            }
                        }
                    }
                }
                ChaosOp::WorktreeDeliveryOp {
                    kind,
                    card_pick,
                    tag,
                } => {
                    if profile.enable_worktree_delivery && !wf_dir.is_empty() {
                        match kind % 6 {
                            0 => {
                                // Inject script or batch test failure to exercise rework & `@merger`.
                                if let Some(exec) = world.exec_runner(&wf_host) {
                                    if tag.is_multiple_of(2) {
                                        exec.enqueue_script_outcomes(
                                            "chaos_precheck",
                                            [SimShellOutcome::fail(
                                                2,
                                                format!("chaos script {tag}\n"),
                                                "simulated chaos precheck failure\n",
                                            )],
                                        );
                                    } else {
                                        exec.enqueue_shell_outcomes(
                                            "sim-chaos-test",
                                            [SimShellOutcome::fail(
                                                1,
                                                format!("chaos batch test {tag}\n"),
                                                "simulated chaos batch test failure\n",
                                            )],
                                        );
                                        queued_shell_test_fails += 1;
                                    }
                                    world.hit("chaos.worktree_delivery_ops");
                                }
                            }
                            1 => {
                                // Inject a git merge conflict on the next `deliver` batch integration.
                                if let Some(exec) = world.exec_runner(&wf_host) {
                                    exec.inject_merge_conflict(
                                        &wf_dir,
                                        vec![format!("src/chaos_conflict_{tag}.rs")],
                                    );
                                    world.hit("chaos.worktree_delivery_ops");
                                }
                            }
                            2 => {
                                // Drive any active `@merger` `MergeBatch` (`state == "running"`)
                                // via `batch.report`, or run a standalone worktree cycle.
                                if let Some(srv) = world.server(&wf_host) {
                                    let snap = srv.snapshot()?;
                                    let mut batches: Vec<_> = snap
                                        .merge_batches
                                        .iter()
                                        .filter(|b| b.state == "running")
                                        .collect();
                                    batches.sort_by_key(|b| b.created_at);
                                    if let Some(batch) = batches.first() {
                                        oracle.record_committed_merge_batch(
                                            &wf_host,
                                            &batch.id,
                                            &batch.project_id,
                                        );
                                        if seen_delivery_batches.insert(batch.id.clone()) {
                                            world.hit("chaos.delivery_batch_entered");
                                        }
                                        if let Some(exec) = world.exec_runner(&wf_host)
                                            && Path::new(&batch.worktree).is_dir()
                                        {
                                            let evict_card = batch
                                                .conflict_card_number
                                                .filter(|_| tag.is_multiple_of(2));
                                            let rkey = format!("chaos-batch-{seed}-{tag}");
                                            if let Some(cnum) = evict_card {
                                                let _ =
                                                    exec.abort_worktree_conflict(&batch.worktree);
                                                let params = json!({
                                                    "batch_id": batch.id,
                                                    "state": "completed",
                                                    "evict": [cnum],
                                                    "message": format!("chaos evict card {cnum}"),
                                                    "request_key": rkey,
                                                });
                                                // [B-WORKER] Local @merger worker reports merge batch eviction to its host AppServer.
                                                let res = check_expected_chaos_err(
                                                    "batch.report",
                                                    world.server_call(
                                                        &wf_host,
                                                        "batch.report",
                                                        params,
                                                    ),
                                                )?;
                                                oracle.record_request_key_attempt(
                                                    &wf_host,
                                                    &rkey,
                                                    "batch.report",
                                                    res.is_some(),
                                                );
                                            } else {
                                                let _ = exec
                                                    .resolve_worktree_and_commit(&batch.worktree);
                                                let params = json!({
                                                    "batch_id": batch.id,
                                                    "state": "completed",
                                                    "message": format!("chaos resolve batch {tag}"),
                                                    "request_key": rkey,
                                                });
                                                let ran_test_cmds = exec
                                                    .recorded_commands()
                                                    .iter()
                                                    .filter(|c| {
                                                        c.args
                                                            .iter()
                                                            .any(|a| a.contains("sim-chaos-test"))
                                                    })
                                                    .count();
                                                let can_fire_fp4 = profile
                                                    .enable_dual_write_failpoints
                                                    && batch.sync_upstream
                                                    && ran_test_cmds >= queued_shell_test_fails
                                                    && exec.head_sha(&wf_dir).as_deref()
                                                        == Some(batch.target_head.as_str());
                                                if can_fire_fp4 {
                                                    let fp = world.failpoints(&wf_host);
                                                    let before_fired = fp
                                                        .stats_for(
                                                            FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE,
                                                        )
                                                        .fired;
                                                    fp.arm(
                                                        FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE,
                                                        FailpointAction::FailOnce(format!(
                                                            "chaos-fp4-{seed}-{tag}"
                                                        )),
                                                    );
                                                    // [B-WORKER] Local @merger worker reports merge batch completion to its host AppServer.
                                                    let first = check_expected_chaos_err(
                                                        "batch.report(fp4)",
                                                        world.server_call(
                                                            &wf_host,
                                                            "batch.report",
                                                            params.clone(),
                                                        ),
                                                    )?;
                                                    fp.disarm(
                                                        FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE,
                                                    );
                                                    let fp4_fired = fp
                                                        .stats_for(
                                                            FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE,
                                                        )
                                                        .fired
                                                        > before_fired;
                                                    oracle.record_request_key_attempt(
                                                        &wf_host,
                                                        &rkey,
                                                        "batch.report",
                                                        first.is_some(),
                                                    );
                                                    if first.is_none() {
                                                        // [B-WORKER] Local @merger worker idempotent retry of batch.report.
                                                        let retry = check_expected_chaos_err(
                                                            "batch.report(fp4_retry)",
                                                            world.server_call(
                                                                &wf_host,
                                                                "batch.report",
                                                                params,
                                                            ),
                                                        )?;
                                                        oracle.record_request_key_attempt(
                                                            &wf_host,
                                                            &rkey,
                                                            "batch.report",
                                                            retry.is_some(),
                                                        );
                                                    }
                                                    if fp4_fired {
                                                        world.hit("chaos.failpoint_git_after_push");
                                                    }
                                                } else {
                                                    // [B-WORKER] Local @merger worker reports merge batch completion to its host AppServer.
                                                    let res = check_expected_chaos_err(
                                                        "batch.report",
                                                        world.server_call(
                                                            &wf_host,
                                                            "batch.report",
                                                            params,
                                                        ),
                                                    )?;
                                                    oracle.record_request_key_attempt(
                                                        &wf_host,
                                                        &rkey,
                                                        "batch.report",
                                                        res.is_some(),
                                                    );
                                                }
                                            };
                                        }
                                        world.hit("chaos.worktree_delivery_ops");
                                    } else if let Some(wt_res) = check_expected_chaos_err(
                                        "worktree.create",
                                        world.client_call(
                                            "worktree.create",
                                            json!({
                                                "project_id": wf_pid,
                                                "branch": format!("chaos/wt-{seed}-{tag}"),
                                                "launch": "none",
                                            }),
                                            Some(&wf_pid),
                                        ),
                                    )? && let Some(wt_id) =
                                        wt_res["worktree"]["id"].as_str()
                                    {
                                        let _ = check_expected_chaos_err(
                                            "worktree.status",
                                            world.client_call(
                                                "worktree.status",
                                                json!({ "worktree_id": wt_id }),
                                                Some(&wf_pid),
                                            ),
                                        )?;
                                        let _ = check_expected_chaos_err(
                                            "worktree.remove",
                                            world.client_call(
                                                "worktree.remove",
                                                json!({ "worktree_id": wt_id, "force": true }),
                                                Some(&wf_pid),
                                            ),
                                        )?;
                                        // Standalone worktree ops count ONLY as `worktree_delivery_ops`,
                                        // NEVER as `chaos.delivery_batch_entered`!
                                        world.hit("chaos.worktree_delivery_ops");
                                    }
                                }
                            }
                            3 => {
                                // Commit deterministic changes inside any card's active worktree on `wf_host`.
                                if let Some(srv) = world.server(&wf_host)
                                    && let Some(exec) = world.exec_runner(&wf_host)
                                {
                                    let snap = srv.snapshot()?;
                                    let mut wt_cards: Vec<_> = snap
                                        .cards
                                        .iter()
                                        .filter(|c| {
                                            c.active()
                                                && c.worktree
                                                    .as_deref()
                                                    .is_some_and(|w| Path::new(w).is_dir())
                                        })
                                        .collect();
                                    wt_cards.sort_by_key(|c| c.number);
                                    if !wt_cards.is_empty() {
                                        let card = wt_cards[*card_pick % wt_cards.len()];
                                        let wt = card.worktree.as_deref().unwrap();
                                        let _ = exec.commit_in_worktree(
                                            wt,
                                            &format!("feat: chaos worktree edit {tag}"),
                                        );
                                        world.hit("chaos.worktree_delivery_ops");
                                    }
                                }
                            }
                            4 => {
                                // Toggle `card.hold_auto_merge` (releasing held cards so they enter delivery!).
                                let wf_cards: Vec<_> = cards
                                    .iter()
                                    .filter(|c| {
                                        c.shared
                                            && c.host == wf_host
                                            && !archived_cards.contains(&c.cid)
                                    })
                                    .collect();
                                if !wf_cards.is_empty() {
                                    let tc = wf_cards[*card_pick % wf_cards.len()];
                                    let (pid, cid) = (&tc.pid, &tc.cid);
                                    let raw_cid = strip_host_id(cid);
                                    let currently_held = world
                                        .server(&wf_host)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            snap.cards.into_iter().find(|c| c.id == raw_cid)
                                        })
                                        .is_some_and(|c| c.hold_auto_merge);
                                    let desired_hold = if currently_held {
                                        false
                                    } else {
                                        tag.is_multiple_of(3)
                                    };
                                    let rev = lookup_card_rev(world, cid);
                                    if let Some(res) = check_expected_chaos_err(
                                        "card.hold_auto_merge",
                                        world.client_call(
                                            "card.hold_auto_merge",
                                            canban_ui::with_ui_projection(
                                                "card.hold_auto_merge",
                                                json!({
                                                    "card_id": cid,
                                                    "revision": rev,
                                                    "hold": desired_hold,
                                                }),
                                            ),
                                            Some(pid),
                                        ),
                                    )? && !is_offline_queued(&res)
                                    {
                                        oracle.observe_write_receipt(
                                            PRIMARY_CLIENT,
                                            &wf_host,
                                            &res,
                                        )?;
                                        oracle.record_ui_write_receipt(
                                            PRIMARY_CLIENT,
                                            "card.hold_auto_merge",
                                            &wf_host,
                                            &res,
                                        );
                                    }
                                    world.hit("chaos.worktree_delivery_ops");
                                }
                            }
                            _ => {
                                // Advance the delivery pipeline naturally: approve waiting gates,
                                // complete running worktree agents, or start a fresh delivery run!
                                let advanced = decide_waiting_workflow(
                                    world, &wf_host, &wf_pid, *card_pick, true, seed, *tag,
                                )? || report_running_execution(
                                    world,
                                    &wf_host,
                                    true,
                                    *card_pick,
                                    "completed",
                                    seed,
                                    *tag,
                                )?;
                                if !advanced {
                                    start_workflow_on_wf_host(
                                        world,
                                        &mut oracle,
                                        &wf_host,
                                        &cards,
                                        &archived_cards,
                                        &mut tracked_wf_runs,
                                        *card_pick,
                                        seed,
                                        *tag,
                                    )?;
                                }
                                world.hit("chaos.worktree_delivery_ops");
                            }
                        }
                    }
                }
                ChaosOp::AuthRevokeRecover { recover, tag: _ } => {
                    if profile.enable_auth_faults && world.server(&auth_host).is_some() {
                        if !auth_revoked {
                            if let Some(dev_id) = auth_paired_device_id.take() {
                                // [B-ADMIN] Server-side host revocation of paired desktop device.
                                let res = world.server_call(
                                    &auth_host,
                                    "device.revoke",
                                    json!({ "device_id": dev_id }),
                                );
                                if check_expected_chaos_err("device.revoke", res)?.is_some() {
                                    auth_revoked = true;
                                    world.advance(Duration::from_millis(200))?;
                                    if !partitioned_remotes.contains(&auth_host) {
                                        let _ = world.wait_until(5_000, |w| {
                                            Ok(w.client_host_summaries_on(PRIMARY_CLIENT)
                                                .iter()
                                                .any(|s| {
                                                    s.id == auth_host
                                                        && matches!(
                                                            s.connection,
                                                            HostConnectionState::AuthFailed { .. }
                                                        )
                                                }))
                                        });
                                    }
                                    oracle.check_auth_failed_zero_dials(world)?;
                                    let _ = check_expected_chaos_err(
                                        "project.list(revoked)",
                                        world.client_call(
                                            "project.list",
                                            json!({ "host_id": auth_host }),
                                            None,
                                        ),
                                    )?;
                                    oracle.check_auth_failed_zero_dials(world)?;
                                }
                            }
                        } else if *recover && !partitioned_remotes.contains(&auth_host) {
                            oracle.check_auth_failed_zero_dials(world)?;
                            world.stream_fault_policy().clear_for_host(&auth_host);
                            let repair_res = pair_host_on_primary_client(world, &auth_host)
                                .map(|dev_id| json!({ "device_id": dev_id }));
                            if let Some(val) = check_expected_chaos_err("auth.re_pair", repair_res)?
                                && let Some(new_dev_id) = val["device_id"].as_str()
                            {
                                auth_paired_device_id = Some(new_dev_id.to_owned());
                                auth_revoked = false;
                                oracle.check_auth_failed_zero_dials(world)?;
                                world.hit("chaos.auth_revoke_recover");
                            } else {
                                // Explicit user re-pair attempt may dial once before failing under
                                // transient packet loss; refresh the AuthFailed baseline so future
                                // steps strictly verify zero *background* dials.
                                oracle
                                    .auth_failed_baselines
                                    .remove(&(PRIMARY_CLIENT.to_owned(), auth_host.clone()));
                                oracle.check_auth_failed_zero_dials(world)?;
                            }
                        }
                    }
                }
                ChaosOp::ProjectArchiveRestore { archive, tag } => {
                    if let Some((
                        ref arch_host,
                        ref arch_pid,
                        ref arch_raw_pid,
                        ref arch_raw_cid,
                        ref mut arch_raw_nid,
                    )) = archive_proj
                    {
                        let srv_name = server_key(arch_host);
                        if !archive_proj_archived && *archive {
                            let arch_ok = check_expected_chaos_err(
                                "project.archive",
                                world.client_call(
                                    "project.archive",
                                    json!({ "project_id": arch_pid }),
                                    Some(arch_pid),
                                ),
                            )?
                            .is_some();
                            let gone_on_srv = world
                                .server(srv_name)
                                .and_then(|s| s.snapshot().ok())
                                .is_some_and(|snap| {
                                    !snap.projects.iter().any(|p| p.id == *arch_raw_pid)
                                });
                            if arch_ok || gone_on_srv {
                                oracle.clear_committed_project(srv_name, arch_raw_pid);
                                archive_proj_archived = true;
                                let _ = check_expected_chaos_err(
                                    "project.archived.list",
                                    world.client_call(
                                        "project.archived.list",
                                        json!({ "host_id": arch_host }),
                                        None,
                                    ),
                                )?;
                            }
                        } else if archive_proj_archived {
                            let rest_ok = check_expected_chaos_err(
                                "project.restore",
                                world.client_call(
                                    "project.restore",
                                    json!({ "host_id": arch_host, "project_id": arch_raw_pid }),
                                    None,
                                ),
                            )?
                            .is_some();
                            let back_on_srv = world
                                .server(srv_name)
                                .and_then(|s| s.snapshot().ok())
                                .is_some_and(|snap| {
                                    snap.projects.iter().any(|p| p.id == *arch_raw_pid)
                                });
                            if rest_ok || back_on_srv {
                                archive_proj_archived = false;
                                oracle.mark_project_restored(srv_name, arch_raw_pid);
                                if let Some(snap) =
                                    world.server(srv_name).and_then(|s| s.snapshot().ok())
                                {
                                    ensure!(
                                        snap.cards.iter().any(|c| c.id == *arch_raw_cid),
                                        "[{srv_name}] Secondary archive card {arch_raw_cid} vanished across project.archive -> project.restore!"
                                    );
                                    if let Some(c) =
                                        snap.cards.iter().find(|c| c.id == *arch_raw_cid)
                                    {
                                        oracle.record_committed_card(
                                            srv_name,
                                            &c.id,
                                            &c.project_id,
                                            c.revision,
                                        );
                                    }
                                    if let Some(nid) = arch_raw_nid.as_deref() {
                                        ensure!(
                                            snap.notes.iter().any(|n| n.id == nid),
                                            "[{srv_name}] Secondary archive note {nid} vanished across project.archive -> project.restore!"
                                        );
                                        if let Some(n) = snap.notes.iter().find(|n| n.id == nid) {
                                            oracle.record_committed_note(
                                                srv_name,
                                                &n.id,
                                                &n.project_id,
                                                n.revision,
                                            );
                                        }
                                    }
                                }
                                world.hit("chaos.project_archive_restore");
                            }
                        } else if let Some(res) = check_expected_chaos_err(
                            "note.save",
                            world.client_call(
                                "note.save",
                                json!({
                                    "project_id": arch_pid,
                                    "title": "Chaos Archive Note",
                                    "body": format!("seed-{seed}-note-{tag}"),
                                }),
                                Some(arch_pid),
                            ),
                        )? && let Some(nid) = res["id"].as_str()
                        {
                            let raw_nid = strip_host_id(nid);
                            *arch_raw_nid = Some(raw_nid.clone());
                            if let Some(n) = world
                                .server(srv_name)
                                .and_then(|s| s.snapshot().ok())
                                .and_then(|snap| snap.notes.into_iter().find(|n| n.id == raw_nid))
                            {
                                oracle.record_committed_note(
                                    srv_name,
                                    &n.id,
                                    &n.project_id,
                                    n.revision,
                                );
                            }
                        }
                    }
                }
                ChaosOp::StorageFault {
                    host_idx,
                    is_io_error,
                    mutate_kind,
                    card_pick,
                    tag,
                } => {
                    if profile.enable_storage_faults && world.client_named(PRIMARY_CLIENT).is_some()
                    {
                        // Select a live host currently reachable over `MultiHostClient` so the
                        // user write RPC routes through real Noise_XX+zstd+yamux / framed local
                        // transport with zero `server_call` bypasses.
                        let picked = (0..host_projects.len()).find_map(|offset| {
                            let (h, p) = &host_projects[(*host_idx + offset) % host_projects.len()];
                            let sn = server_key(h);
                            let reachable = world.server(sn).is_some()
                                && (h == "local"
                                    || (!partitioned_remotes.contains(h)
                                        && !(auth_revoked && h == &auth_host)
                                        && host_is_connected(world, PRIMARY_CLIENT, h)));
                            reachable.then(|| (h.clone(), p.clone()))
                        });
                        if let Some((host, pid)) = picked
                            && let srv_name = server_key(&host).to_owned()
                            && let Some(faults) = world.storage_faults(&srv_name).map(Arc::clone)
                        {
                            let fault_kind = if *is_io_error {
                                StorageFaultKind::IoError
                            } else {
                                StorageFaultKind::Busy
                            };
                            let fault_name = if *is_io_error {
                                "storage.io_error"
                            } else {
                                "storage.busy"
                            };
                            let req_key = format!("chaos-sf-{seed}-{tag}");

                            // Pick a concrete write RPC (card.create, comment.add, or draft.save)
                            // that executes immediately via `MultiHostClient` while the storage fault is armed!
                            let host_card = cards
                                .iter()
                                .filter(|c| {
                                    c.shared && c.host == host && !archived_cards.contains(&c.cid)
                                })
                                .nth(
                                    *card_pick
                                        % cards
                                            .iter()
                                            .filter(|c| {
                                                c.shared
                                                    && c.host == host
                                                    && !archived_cards.contains(&c.cid)
                                            })
                                            .count()
                                            .max(1),
                                )
                                .map(|c| c.cid.clone());

                            let before_triggers = faults.triggered_count();
                            faults.inject_next(fault_kind);
                            crate::trace::record_fault_armed(fault_name);

                            let sf_card_title = format!("SF Card #{tag}");
                            let (method, client_params, comment_meta) = match mutate_kind % 3 {
                                1 if host_card.is_some() => {
                                    let q_cid = host_card.unwrap();
                                    let raw_cid = strip_host_id(&q_cid);
                                    let body = format!("sf-comment-{seed}-{tag}");
                                    (
                                        "comment.add",
                                        canban_ui::with_ui_projection(
                                            "comment.add",
                                            json!({
                                                "card_id": q_cid,
                                                "body": body,
                                                "request_key": req_key,
                                            }),
                                        ),
                                        Some((raw_cid, body)),
                                    )
                                }
                                2 => {
                                    let draft_id = format!("new-card:chaos-sf-{seed}-{tag}");
                                    let data = json!({ "body": format!("sf-draft-{tag}") });
                                    (
                                        "draft.save",
                                        json!({
                                            "host_id": host,
                                            "id": draft_id,
                                            "revision": 0,
                                            "data": data,
                                        }),
                                        None,
                                    )
                                }
                                _ => (
                                    "card.create",
                                    canban_ui::with_ui_projection(
                                        "card.create",
                                        json!({
                                            "project_id": pid,
                                            "title": sf_card_title,
                                            "body": format!("sf-rollback-{seed}-{tag}"),
                                            "request_key": req_key,
                                        }),
                                    ),
                                    None,
                                ),
                            };

                            let first_res = check_expected_chaos_err(
                                "storage_fault.write",
                                world.client_call(method, client_params.clone(), Some(&pid)),
                            )?;
                            faults.clear();

                            let fired = faults.triggered_count() > before_triggers;
                            if fired {
                                crate::trace::record_fault_fired(fault_name);
                                world.hit(if *is_io_error {
                                    "chaos.storage_fault_io_error"
                                } else {
                                    "chaos.storage_fault_busy"
                                });
                                // Idempotent retry after clean SQLite rollback!
                                if method == "card.create" {
                                    oracle.record_request_key_attempt_with_marker(
                                        &srv_name,
                                        &req_key,
                                        "card.create",
                                        first_res.as_ref().is_some_and(|v| !is_offline_queued(v)),
                                        sf_card_title.clone(),
                                    );
                                } else if method == "comment.add"
                                    && let Some((_, ref body)) = comment_meta
                                {
                                    oracle.record_request_key_attempt_with_marker(
                                        &srv_name,
                                        &req_key,
                                        "comment.add",
                                        first_res.as_ref().is_some_and(|v| !is_offline_queued(v)),
                                        body.clone(),
                                    );
                                }
                                if first_res.is_none() {
                                    let retry_res = check_expected_chaos_err(
                                        "storage_fault.retry",
                                        world.client_call(method, client_params, Some(&pid)),
                                    )?;
                                    if let Some(val) = retry_res {
                                        let acked = !is_offline_queued(&val);
                                        if method == "card.create"
                                            && let Some(cid) = val["id"].as_str()
                                        {
                                            if acked {
                                                oracle.observe_write_receipt(
                                                    PRIMARY_CLIENT,
                                                    &host,
                                                    &val,
                                                )?;
                                                oracle.record_ui_write_receipt(
                                                    PRIMARY_CLIENT,
                                                    "card.create",
                                                    &host,
                                                    &val,
                                                );
                                            }
                                            oracle.record_request_key_attempt_with_marker(
                                                &srv_name,
                                                &req_key,
                                                "card.create",
                                                acked,
                                                sf_card_title.clone(),
                                            );
                                            let raw_cid = strip_host_id(cid);
                                            if let Some(srv_card) = world
                                                .server(&srv_name)
                                                .and_then(|s| s.snapshot().ok())
                                                .and_then(|snap| {
                                                    snap.cards.into_iter().find(|c| c.id == raw_cid)
                                                })
                                            {
                                                oracle.record_committed_card(
                                                    &srv_name,
                                                    &srv_card.id,
                                                    &srv_card.project_id,
                                                    srv_card.revision,
                                                );
                                                let q_cid = if host == "local" {
                                                    srv_card.id
                                                } else {
                                                    canban_types::qualify_host_id(
                                                        &host,
                                                        &srv_card.id,
                                                    )
                                                };
                                                cards.push(TrackedCard {
                                                    host: host.clone(),
                                                    pid: pid.clone(),
                                                    cid: q_cid,
                                                    creator: PRIMARY_CLIENT,
                                                    shared: true,
                                                });
                                            }
                                        } else if method == "comment.add"
                                            && let Some((raw_cid, body)) = comment_meta
                                        {
                                            if acked {
                                                oracle.record_ui_write_receipt(
                                                    PRIMARY_CLIENT,
                                                    "comment.add",
                                                    &host,
                                                    &val,
                                                );
                                            }
                                            oracle.record_request_key_attempt_with_marker(
                                                &srv_name,
                                                &req_key,
                                                "comment.add",
                                                acked,
                                                body.clone(),
                                            );
                                            if world
                                                .server(&srv_name)
                                                .and_then(|s| s.events().ok())
                                                .is_some_and(|evs| {
                                                    evs.iter().any(|e| {
                                                        e.card_id == raw_cid
                                                            && e.kind == "comment.created"
                                                            && (e.data["body"].as_str()
                                                                == Some(body.as_str())
                                                                || e.message == body)
                                                    })
                                                })
                                            {
                                                oracle.record_committed_comment(
                                                    &srv_name, &raw_cid, body,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                ChaosOp::HalfOpenBlackhole {
                    remote_idx,
                    duration_ms,
                    mutate,
                    card_pick,
                    tag,
                } => {
                    if profile.enable_half_open_blackhole && !remotes.is_empty() {
                        let start = *remote_idx % remotes.len();
                        let live_target = (0..remotes.len()).find_map(|offset| {
                            let cand = &remotes[(start + offset) % remotes.len()];
                            let ok = !partitioned_remotes.contains(cand)
                                && !(auth_revoked && cand == &auth_host)
                                && world.server(cand).is_some()
                                && host_is_connected(world, PRIMARY_CLIENT, cand);
                            ok.then(|| cand.clone())
                        });
                        if let Some(target) = live_target {
                            let target_pid = host_projects
                                .iter()
                                .find(|(h, _)| h == &target)
                                .map(|(_, p)| p.clone())
                                .unwrap();
                            let target_card = cards
                                .iter()
                                .filter(|c| {
                                    c.shared && c.host == target && !archived_cards.contains(&c.cid)
                                })
                                .nth(
                                    *card_pick
                                        % cards
                                            .iter()
                                            .filter(|c| {
                                                c.shared
                                                    && c.host == target
                                                    && !archived_cards.contains(&c.cid)
                                            })
                                            .count()
                                            .max(1),
                                )
                                .map(|c| c.cid.clone());

                            crate::trace::record_fault_armed("net.half_open_blackhole");
                            world
                                .stream_fault_policy()
                                .arm_half_open_blackhole(&target, Some(*duration_ms));

                            let client = world.client_named(PRIMARY_CLIENT).unwrap();
                            let before_timeout = client.heartbeat_timeouts(&target);
                            let blackhole_hits = || {
                                crate::trace::coverage_hit_count("net.fault.read_blackhole")
                                    + crate::trace::coverage_hit_count("net.fault.write_blackhole")
                            };
                            let before_blackhole = blackhole_hits();

                            // Leave the subscription in charge of detecting this fault. A routed
                            // RPC has its own deadline and can disconnect the transport earlier.
                            let start_ms = world.elapsed_ms();
                            while world.elapsed_ms() - start_ms < 48_000
                                && client.heartbeat_timeouts(&target) == before_timeout
                            {
                                world.advance(Duration::from_millis(500))?;
                            }
                            let saw_keepalive_timeout =
                                client.heartbeat_timeouts(&target) > before_timeout;
                            let blackhole_fired = blackhole_hits() > before_blackhole;
                            world.stream_fault_policy().heal_host(&target);
                            let h = if *mutate && let Some(ref cid) = target_card {
                                world.client_spawn(
                                    "comment.add",
                                    json!({
                                        "card_id": cid,
                                        "body": format!("blackhole-comment-{tag}"),
                                    }),
                                    Some(&target_pid),
                                )?
                            } else {
                                world.client_spawn(
                                    "card.list",
                                    json!({ "project_id": target_pid, "limit": 5 }),
                                    Some(&target_pid),
                                )?
                            };

                            // Other active faults can still affect this host. The end-of-run
                            // natural gate checks recovery once all faults have been repaired.
                            check_expected_chaos_err(
                                "half_open_blackhole.probe",
                                world.await_call(h, 60_000),
                            )?;
                            if blackhole_fired {
                                crate::trace::record_fault_fired("net.half_open_blackhole");
                                world.hit("chaos.half_open_blackhole");
                                world.hit("chaos.faulty_stream_stall");
                            }
                            if saw_keepalive_timeout {
                                world.hit("chaos.keepalive_timeout_fired");
                            }
                        }
                    }
                }
                ChaosOp::AgentSessionOp {
                    kind,
                    card_pick,
                    tag,
                } => {
                    if profile.enable_sessions && world.server(&wf_host).is_some() {
                        let wf_cards: Vec<_> = cards
                            .iter()
                            .filter(|c| {
                                c.shared && c.host == wf_host && !archived_cards.contains(&c.cid)
                            })
                            .collect();
                        if !wf_cards.is_empty() {
                            let tc = wf_cards[*card_pick % wf_cards.len()];
                            let (pid, cid) = (tc.pid.clone(), tc.cid.clone());
                            let raw_cid = strip_host_id(&cid);
                            match kind % 3 {
                                0 => {
                                    // `agent.open` routed cleanly to ACP Bot session.
                                    if check_expected_chaos_err(
                                        "agent.open",
                                        world.client_call(
                                            "agent.open",
                                            json!({
                                                "card_id": cid,
                                                "profile_id": "codex",
                                                "request_key": format!("chaos-open-{seed}-{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
                                    )?
                                    .is_some()
                                    {
                                        world.hit("chaos.agent_open");
                                        world.hit("chaos.agent_session_ops");
                                    }
                                }
                                1 => {
                                    // `@mention` comment triggering `Question` creation.
                                    let body = format!("@codex chaos mention #{tag}");
                                    if check_expected_chaos_err(
                                        "comment.add(@mention)",
                                        world.client_call(
                                            "comment.add",
                                            json!({
                                                "card_id": cid,
                                                "body": body,
                                                "mentions": ["codex"],
                                                "request_key": format!("chaos-mention-{seed}-{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
                                    )?
                                    .is_some()
                                    {
                                        if world
                                            .server(&wf_host)
                                            .and_then(|s| s.events().ok())
                                            .is_some_and(|evs| {
                                                evs.iter().any(|e| {
                                                    e.card_id == raw_cid
                                                        && e.kind == "comment.created"
                                                        && (e.data["body"].as_str()
                                                            == Some(body.as_str())
                                                            || e.message == body)
                                                })
                                            })
                                        {
                                            oracle.record_committed_comment(
                                                &wf_host, &raw_cid, body,
                                            );
                                        }
                                        world.hit("chaos.mention_comment");
                                        world.hit("chaos.agent_session_ops");
                                    }
                                }
                                _ => {
                                    let body = format!("@codex chaos follow-up #{tag}");
                                    if check_expected_chaos_err(
                                        "comment.add(@mention_fallback)",
                                        world.client_call(
                                            "comment.add",
                                            json!({
                                                "card_id": cid,
                                                "body": body,
                                                "mentions": ["codex"],
                                            }),
                                            Some(&pid),
                                        ),
                                    )?
                                    .is_some()
                                    {
                                        world.hit("chaos.mention_comment");
                                        world.hit("chaos.agent_session_ops");
                                    }
                                }
                            }
                        }
                    }
                }
                ChaosOp::WorkflowHotUpdate { tag } => {
                    if profile.enable_workflow_hot_update
                        && let Some(sources) = check_expected_chaos_err(
                            "workflow.sources",
                            world.client_call(
                                "workflow.sources",
                                json!({ "project_id": wf_pid }),
                                Some(&wf_pid),
                            ),
                        )?
                    {
                        let mut yaml_sources = Vec::new();
                        if profile.enable_workflows {
                            let base = if profile.enable_worktree_delivery {
                                CHAOS_DELIVERY_WORKFLOW_YAML
                            } else {
                                CHAOS_WORKFLOW_YAML
                            };
                            let updated = base.replace(
                                "Execute chaos step",
                                &format!("Execute chaos step rev-{tag}"),
                            );
                            yaml_sources.push(json!({
                                "filename": "chaos-flow.yaml",
                                "source": updated,
                            }));
                        }
                        if profile.enable_schedules {
                            let updated_cron = CHAOS_CRON_YAML.replace(
                                "Run scheduled chaos task",
                                &format!("Run scheduled chaos task rev-{tag}"),
                            );
                            yaml_sources.push(json!({
                                "filename": "chaos-cron.yaml",
                                "source": updated_cron,
                            }));
                        }
                        if !yaml_sources.is_empty()
                            && check_expected_chaos_err(
                                "workflow.apply",
                                world.client_call(
                                    "workflow.apply",
                                    json!({
                                        "project_id": wf_pid,
                                        "revision": sources["revision"],
                                        "sources": yaml_sources,
                                    }),
                                    Some(&wf_pid),
                                ),
                            )?
                            .is_some()
                        {
                            world.hit("chaos.workflow_hot_update");
                        }
                    }
                }
                ChaosOp::ReviewAndPrOp {
                    kind,
                    card_pick,
                    tag,
                } => {
                    if profile.enable_review_pr && world.server(&wf_host).is_some() {
                        let wf_cards: Vec<_> = cards
                            .iter()
                            .filter(|c| {
                                c.shared && c.host == wf_host && !archived_cards.contains(&c.cid)
                            })
                            .collect();
                        if !wf_cards.is_empty() {
                            let tc = wf_cards[*card_pick % wf_cards.len()];
                            let (pid, cid) = (tc.pid.clone(), tc.cid.clone());
                            let raw_cid = strip_host_id(&cid);
                            match kind % 6 {
                                0 => {
                                    // `review.run_agent` -> prepares card worktree & launches diff-review agent!
                                    if check_expected_chaos_err(
                                        "review.run_agent",
                                        world.client_call(
                                            "review.run_agent",
                                            json!({
                                                "card_id": cid,
                                                "runtime_id": "codex",
                                                "focus": format!("chaos review focus #{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
                                    )?
                                    .is_some()
                                    {
                                        world.advance(Duration::from_millis(160))?;
                                        // Commit a change inside the prepared worktree so preview/merge/PR have a diff.
                                        if let Some(wt) = world
                                            .server(&wf_host)
                                            .and_then(|s| s.snapshot().ok())
                                            .and_then(|snap| {
                                                snap.cards
                                                    .into_iter()
                                                    .find(|c| c.id == raw_cid)
                                                    .and_then(|c| c.worktree)
                                            })
                                            && Path::new(&wt).is_dir()
                                            && let Some(exec) = world.exec_runner(&wf_host)
                                        {
                                            let _ = exec.commit_in_worktree(
                                                &wt,
                                                &format!("feat(review): chaos commit {tag}"),
                                            );
                                            // Finish the review agent PTY cleanly on half the ops
                                            // so subsequent `review.merge` / `github.pr.publish` /
                                            // FP#3 ops see `merge_allowed: true`!
                                            if tag.is_multiple_of(2)
                                                && let Some(herdr) = world.herdr(&wf_host)
                                                && let Some(addr) = world
                                                    .server(&wf_host)
                                                    .and_then(|s| s.snapshot().ok())
                                                    .and_then(|snap| {
                                                        snap.terminals.into_iter().find_map(|t| {
                                                            let a = t.agent?;
                                                            if a.card_id == raw_cid && !a.finished()
                                                            {
                                                                a.terminal
                                                            } else {
                                                                None
                                                            }
                                                        })
                                                    })
                                            {
                                                herdr.finish_terminal(&addr, 0, "exited");
                                            }
                                        }
                                        world.hit("chaos.review_ops");
                                    }
                                }
                                1 => {
                                    // `review.preview` on any card with a worktree.
                                    if let Some(wt_card) =
                                        pick_worktree_card(world, &wf_host, &wf_cards, *card_pick)
                                    {
                                        let (w_pid, w_cid, w_path) = wt_card;
                                        if let Some(exec) = world.exec_runner(&wf_host)
                                            && Path::new(&w_path).is_dir()
                                        {
                                            let _ = exec.commit_in_worktree(
                                                &w_path,
                                                &format!("feat(preview): chaos {tag}"),
                                            );
                                        }
                                        if check_expected_chaos_err(
                                            "review.preview",
                                            world.client_call(
                                                "review.preview",
                                                json!({ "card_id": w_cid }),
                                                Some(&w_pid),
                                            ),
                                        )?
                                        .is_some()
                                        {
                                            world.hit("chaos.review_ops");
                                        }
                                    }
                                }
                                2 => {
                                    // `review.send_agent` (alternating `"card"` and `"terminal"` modes).
                                    if let Some((w_pid, w_cid, _)) =
                                        pick_worktree_card(world, &wf_host, &wf_cards, *card_pick)
                                    {
                                        let payload = if tag.is_multiple_of(2) {
                                            json!({
                                                "mode": "card",
                                                "card_id": w_cid,
                                                "runtime_id": "codex",
                                                "move_to_develop": false,
                                                "context_label": format!("chaos review #{tag}"),
                                                "summary": format!("Chaos inline review #{tag}"),
                                                "comments": [{
                                                    "path": "src/change_1.rs",
                                                    "line": 1,
                                                    "side": "RIGHT",
                                                    "snippet": "// sim",
                                                    "body": format!("Check edge case #{tag}"),
                                                }],
                                                "request_key": format!("chaos-rsend-{seed}-{tag}"),
                                            })
                                        } else {
                                            json!({
                                                "mode": "terminal",
                                                "project_id": w_pid,
                                                "runtime_id": "codex",
                                                "context_label": format!("chaos review term #{tag}"),
                                                "summary": format!("Chaos terminal review #{tag}"),
                                                "comments": [],
                                                "request_key": format!("chaos-rsend-{seed}-{tag}"),
                                            })
                                        };
                                        if check_expected_chaos_err(
                                            "review.send_agent",
                                            world.client_call(
                                                "review.send_agent",
                                                payload,
                                                Some(&w_pid),
                                            ),
                                        )?
                                        .is_some()
                                        {
                                            world.hit("chaos.review_ops");
                                        }
                                    }
                                }
                                3 => {
                                    // `review.merge` (only if >1 active card remains on `wf_host`).
                                    if wf_cards.len() > 1
                                        && let Some((w_pid, w_cid, w_path)) = pick_worktree_card(
                                            world, &wf_host, &wf_cards, *card_pick,
                                        )
                                    {
                                        if let Some(exec) = world.exec_runner(&wf_host)
                                            && Path::new(&w_path).is_dir()
                                        {
                                            let _ = exec.commit_in_worktree(
                                                &w_path,
                                                &format!("feat(merge): chaos {tag}"),
                                            );
                                        }
                                        if let Some(prev) = check_expected_chaos_err(
                                            "review.preview(for_merge)",
                                            world.client_call(
                                                "review.preview",
                                                json!({ "card_id": w_cid }),
                                                Some(&w_pid),
                                            ),
                                        )? && prev["merge_allowed"] == true
                                            && let Some(token) = prev["token"].as_str()
                                        {
                                            let rev = lookup_card_rev(world, &w_cid);
                                            if check_expected_chaos_err(
                                                "review.merge",
                                                world.client_call(
                                                    "review.merge",
                                                    json!({
                                                        "card_id": w_cid,
                                                        "revision": rev,
                                                        "token": token,
                                                        "request_key": format!("chaos-rmerge-{seed}-{tag}"),
                                                    }),
                                                    Some(&w_pid),
                                                ),
                                            )?
                                            .is_some()
                                            {
                                                let w_raw = strip_host_id(&w_cid);
                                                if world
                                                    .server(&wf_host)
                                                    .and_then(|s| s.snapshot().ok())
                                                    .and_then(|snap| {
                                                        snap.cards
                                                            .into_iter()
                                                            .find(|c| c.id == w_raw)
                                                    })
                                                    .is_some_and(|c| !c.active())
                                                {
                                                    archived_cards.insert(w_cid);
                                                }
                                                world.hit("chaos.review_ops");
                                            }
                                        }
                                    }
                                }
                                4 => {
                                    // `github.pr.publish` on a committed worktree card when GitHub is co-located.
                                    if gh_host == wf_host
                                        && let Some((w_pid, w_cid, w_path)) = pick_worktree_card(
                                            world, &wf_host, &wf_cards, *card_pick,
                                        )
                                    {
                                        let w_raw = strip_host_id(&w_cid);
                                        if let Some(exec) = world.exec_runner(&wf_host)
                                            && Path::new(&w_path).is_dir()
                                            && let Ok(head) = exec.commit_in_worktree(
                                                &w_path,
                                                &format!("feat(pr): chaos {tag}"),
                                            )
                                            && let Some(branch) = world
                                                .server(&wf_host)
                                                .and_then(|s| s.snapshot().ok())
                                                .and_then(|snap| {
                                                    snap.cards
                                                        .into_iter()
                                                        .find(|c| c.id == w_raw)
                                                        .and_then(|c| c.branch)
                                                })
                                        {
                                            world.github.set_branch_head(gh_repo, &branch, &head);
                                        }
                                        if let Some(prev) = check_expected_chaos_err(
                                            "review.preview(for_pr)",
                                            world.client_call(
                                                "review.preview",
                                                json!({ "card_id": w_cid }),
                                                Some(&w_pid),
                                            ),
                                        )? && prev["merge_allowed"] == true
                                            && let Some(token) = prev["token"].as_str()
                                        {
                                            let rev = lookup_card_rev(world, &w_cid);
                                            if check_expected_chaos_err(
                                                "github.pr.publish",
                                                world.client_call(
                                                    "github.pr.publish",
                                                    json!({
                                                        "card_id": w_cid,
                                                        "revision": rev,
                                                        "token": token,
                                                        "request_key": format!("chaos-prpub-{seed}-{tag}"),
                                                    }),
                                                    Some(&w_pid),
                                                ),
                                            )?
                                            .is_some()
                                            {
                                                if let Some(br) = world
                                                    .server(&wf_host)
                                                    .and_then(|s| s.snapshot().ok())
                                                    .and_then(|snap| {
                                                        snap.cards
                                                            .into_iter()
                                                            .find(|c| c.id == w_raw)
                                                            .and_then(|c| c.branch)
                                                    })
                                                {
                                                    published_pr_branches.insert(br);
                                                }
                                                world.hit("chaos.github_pr_ops");
                                            }
                                        }
                                    }
                                }
                                _ => {
                                    // `github.pr.refresh` (+ optional `github.pr.merge`) on any card with an open PR.
                                    if gh_host == wf_host
                                        && let Some(snap) =
                                            world.server(&wf_host).and_then(|s| s.snapshot().ok())
                                    {
                                        let pr_card = snap.cards.into_iter().find(|c| {
                                            c.active()
                                                && c.pull_request
                                                    .as_ref()
                                                    .is_some_and(|pr| !pr.merged)
                                        });
                                        if let Some(card) = pr_card {
                                            let q_cid =
                                                canban_types::qualify_host_id(&wf_host, &card.id);
                                            if check_expected_chaos_err(
                                                "github.pr.refresh",
                                                world.client_call(
                                                    "github.pr.refresh",
                                                    json!({ "card_id": q_cid }),
                                                    Some(&wf_pid),
                                                ),
                                            )?
                                            .is_some()
                                            {
                                                world.hit("chaos.github_pr_ops");
                                            }
                                            if tag.is_multiple_of(2)
                                                && wf_cards.len() > 1
                                                && let Some(head) = card
                                                    .pull_request
                                                    .as_ref()
                                                    .map(|pr| pr.head.clone())
                                                    .filter(|s| !s.is_empty())
                                            {
                                                let rev = lookup_card_rev(world, &q_cid);
                                                if check_expected_chaos_err(
                                                    "github.pr.merge",
                                                    world.client_call(
                                                        "github.pr.merge",
                                                        json!({
                                                            "card_id": q_cid,
                                                            "revision": rev,
                                                            "head": head,
                                                            "request_key": format!("chaos-prmerge-{seed}-{tag}"),
                                                        }),
                                                        Some(&wf_pid),
                                                    ),
                                                )?
                                                .is_some()
                                                {
                                                    if world
                                                        .server(&wf_host)
                                                        .and_then(|s| s.snapshot().ok())
                                                        .and_then(|s| {
                                                            s.cards
                                                                .into_iter()
                                                                .find(|c| c.id == card.id)
                                                        })
                                                        .is_some_and(|c| !c.active())
                                                    {
                                                        archived_cards.insert(q_cid);
                                                    }
                                                    world.hit("chaos.github_pr_ops");
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                ChaosOp::DraftOp {
                    kind,
                    host_idx,
                    draft_pick,
                    tag,
                } => {
                    if profile.enable_drafts {
                        let (host, pid) = host_projects[*host_idx % host_projects.len()].clone();
                        let draft_id = format!("new-card:chaos-{seed}-{}", *draft_pick % 3);
                        let key = (host.clone(), draft_id.clone());
                        let cur_rev = draft_revs.get(&key).copied().unwrap_or(0);
                        match kind % 4 {
                            0 | 1 => {
                                // Create or update draft at expected revision.
                                if let Some(saved) = check_expected_chaos_err(
                                    "draft.save",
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
                                )? {
                                    if let Some(new_rev) = saved["revision"].as_u64() {
                                        draft_revs.insert(key, new_rev);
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
                                if let Some(saved) = check_expected_chaos_err(
                                    "draft.save(conflict_or_tombstone)",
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
                                )? && let Some(new_rev) = saved["revision"].as_u64()
                                {
                                    draft_revs.insert(key, new_rev);
                                }
                                world.hit("chaos.draft_ops");
                            }
                            _ => {
                                // `draft.list`
                                if check_expected_chaos_err(
                                    "draft.list",
                                    world.client_call(
                                        "draft.list",
                                        json!({ "host_id": host }),
                                        Some(&pid),
                                    ),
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
                    if profile.enable_subscriptions {
                        match kind % 5 {
                            0 => {
                                // Register a durable consumer subscription on an active card.
                                if let Some((host, pid, cid)) = pick_active_card(
                                    world,
                                    PRIMARY_CLIENT,
                                    &cards,
                                    &archived_cards,
                                    *card_pick,
                                ) && tracked_subs.len() < 6
                                    && let Some(sub) = check_expected_chaos_err(
                                        "subscription.save",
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
                                    )?
                                    && let Some(sid) = sub["id"].as_str()
                                {
                                    tracked_subs.push((host, pid, sid.to_owned()));
                                    world.hit("chaos.subscription_ops");
                                }
                            }
                            1 => {
                                // `subscription.list` on `wf_host`.
                                if check_expected_chaos_err(
                                    "subscription.list",
                                    world.client_call(
                                        "subscription.list",
                                        json!({ "host_id": wf_host }),
                                        Some(&wf_pid),
                                    ),
                                )?
                                .is_some()
                                {
                                    world.hit("chaos.subscription_ops");
                                }
                            }
                            2 => {
                                // `event.list` on `wf_host`.
                                if check_expected_chaos_err(
                                    "event.list",
                                    world.client_call(
                                        "event.list",
                                        json!({
                                            "host_id": wf_host,
                                            "after": 0,
                                            "limit": 50,
                                        }),
                                        Some(&wf_pid),
                                    ),
                                )?
                                .is_some()
                                {
                                    world.hit("chaos.subscription_ops");
                                }
                            }
                            3 => {
                                // `subscription.deliveries` + `subscription.ack` on pending deliveries.
                                if !tracked_subs.is_empty() {
                                    let (host, pid, sid) =
                                        tracked_subs[*card_pick % tracked_subs.len()].clone();
                                    if let Some(deliv) = check_expected_chaos_err(
                                        "subscription.deliveries",
                                        world.client_call(
                                            "subscription.deliveries",
                                            json!({ "host_id": host, "subscription_id": sid }),
                                            Some(&pid),
                                        ),
                                    )? {
                                        world.hit("chaos.subscription_ops");
                                        if let Some(pending_id) = deliv.as_array().and_then(|arr| {
                                            arr.iter()
                                                .find(|d| d["state"] == "pending")
                                                .and_then(|d| d["id"].as_str())
                                        }) {
                                            let _ = check_expected_chaos_err(
                                                "subscription.ack",
                                                world.client_call(
                                                    "subscription.ack",
                                                    json!({
                                                        "host_id": host,
                                                        "delivery_id": pending_id,
                                                    }),
                                                    Some(&pid),
                                                ),
                                            )?;
                                        }
                                    }
                                }
                            }
                            _ => {
                                // `subscription.retry` if any failed delivery exists, else emit a
                                // comment on a subscribed card to drive delivery generation.
                                if !tracked_subs.is_empty() {
                                    let (host, pid, sid) =
                                        tracked_subs[*card_pick % tracked_subs.len()].clone();
                                    if let Some(deliv) = check_expected_chaos_err(
                                        "subscription.deliveries(retry_scan)",
                                        world.client_call(
                                            "subscription.deliveries",
                                            json!({ "host_id": host, "subscription_id": sid }),
                                            Some(&pid),
                                        ),
                                    )? {
                                        if let Some(failed_id) = deliv.as_array().and_then(|arr| {
                                            arr.iter()
                                                .find(|d| d["state"] == "failed")
                                                .and_then(|d| d["id"].as_str())
                                        }) {
                                            let _ = check_expected_chaos_err(
                                                "subscription.retry",
                                                world.client_call(
                                                    "subscription.retry",
                                                    json!({
                                                        "host_id": host,
                                                        "delivery_id": failed_id,
                                                    }),
                                                    Some(&pid),
                                                ),
                                            )?;
                                        }
                                        world.hit("chaos.subscription_ops");
                                    }
                                } else if let Some((_host, pid, cid)) = pick_active_card(
                                    world,
                                    PRIMARY_CLIENT,
                                    &cards,
                                    &archived_cards,
                                    *card_pick,
                                ) {
                                    let _ = check_expected_chaos_err(
                                        "comment.add(sub_seed)",
                                        world.client_call(
                                            "comment.add",
                                            json!({
                                                "card_id": cid,
                                                "body": format!("sub-event-comment-{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
                                    )?;
                                }
                            }
                        }
                    }
                }
                ChaosOp::ProjectBundleOp { kind, tag } => {
                    if profile.enable_bundle_ops
                        && let Some(ref b_pid) = bundle_src_pid
                        && let Some(ref dst_host) = bundle_dst_host
                    {
                        match kind % 3 {
                            0 => {
                                // `project.export` + verify bundle exists & zero leaked secrets.
                                let path = world.temp_file_path(&format!(
                                    "chaos-bundle-{seed}-{tag}.canban.tar.zst"
                                ))?;
                                let path_str = path.to_string_lossy().into_owned();
                                if let Some(exp) = check_expected_chaos_err(
                                    "project.export",
                                    world.client_call(
                                        "project.export",
                                        json!({
                                            "project_id": b_pid,
                                            "output": path_str,
                                            "include_archived": true,
                                            "overwrite": true,
                                        }),
                                        Some(b_pid),
                                    ),
                                )? && exp["exported"].as_bool() == Some(true)
                                    && path.exists()
                                {
                                    let raw_bytes = std::fs::read(&path)?;
                                    for secret in &oracle.tracked_secrets {
                                        ensure!(
                                            !raw_bytes
                                                .windows(secret.len())
                                                .any(|w| w == secret.as_bytes()),
                                            "SECURITY VIOLATION: tracked secret leaked into exported chaos bundle!"
                                        );
                                    }
                                    bundle_exported_path = Some(path_str);
                                    world.hit("chaos.bundle_export");
                                }
                            }
                            1 => {
                                // `project.import` onto distinct destination host (with `pause_github: true`).
                                if let Some(ref b_path) = bundle_exported_path
                                    && !bundle_imported_hosts.contains(dst_host)
                                {
                                    let imp_dir =
                                        world.project_dir(&format!("chaos-bundle-imp-{tag}"))?;
                                    if let Some(imp) = check_expected_chaos_err(
                                        "project.import",
                                        world.client_call(
                                            "project.import",
                                            json!({
                                                "host_id": dst_host,
                                                "file": b_path,
                                                "directory": imp_dir,
                                                "name": format!("Chaos Imported {seed}-{tag}"),
                                                "pause_github": true,
                                            }),
                                            None,
                                        ),
                                    )? && imp["imported"].as_bool() == Some(true)
                                    {
                                        bundle_imported_hosts.insert(dst_host.clone());
                                        world.hit("chaos.bundle_import");
                                    }
                                } else if bundle_exported_path.is_none() {
                                    // Export first if not yet exported.
                                    let path = world.temp_file_path(&format!(
                                        "chaos-bundle-init-{seed}-{tag}.canban.tar.zst"
                                    ))?;
                                    let path_str = path.to_string_lossy().into_owned();
                                    if let Some(exp) = check_expected_chaos_err(
                                        "project.export(auto)",
                                        world.client_call(
                                            "project.export",
                                            json!({
                                                "project_id": b_pid,
                                                "output": path_str,
                                                "include_archived": true,
                                                "overwrite": true,
                                            }),
                                            Some(b_pid),
                                        ),
                                    )? && exp["exported"].as_bool() == Some(true)
                                    {
                                        bundle_exported_path = Some(path_str);
                                        world.hit("chaos.bundle_export");
                                    }
                                }
                            }
                            _ => {
                                // Test duplicate-import rejection onto `bundle_src_host`!
                                if let Some(ref b_path) = bundle_exported_path {
                                    let dup_dir =
                                        world.project_dir(&format!("chaos-bundle-dup-{tag}"))?;
                                    let _ = check_expected_chaos_err(
                                        "project.import(duplicate)",
                                        world.client_call(
                                            "project.import",
                                            json!({
                                                "host_id": bundle_src_host,
                                                "file": b_path,
                                                "directory": dup_dir,
                                                "name": format!("Dup {tag}"),
                                                "pause_github": true,
                                            }),
                                            None,
                                        ),
                                    )?;
                                    world.hit("chaos.bundle_ops");
                                }
                            }
                        }
                    }
                }
                ChaosOp::DualWriteFailpoint {
                    kind,
                    host_idx,
                    card_pick,
                    tag,
                } => {
                    if profile.enable_dual_write_failpoints {
                        match kind % 5 {
                            0 => {
                                // FP #1: `FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB`
                                let picked = world.client_named(PRIMARY_CLIENT).and_then(|_| {
                                    (0..host_projects.len()).find_map(|offset| {
                                        let (h, p) = &host_projects
                                            [(*host_idx + offset) % host_projects.len()];
                                        let sn = server_key(h);
                                        let reachable = world.server(sn).is_some()
                                            && !offline_herdr_hosts.contains(h)
                                            && (h == "local"
                                                || (!partitioned_remotes.contains(h)
                                                    && !(auth_revoked && h == &auth_host)
                                                    && host_is_connected(
                                                        world,
                                                        PRIMARY_CLIENT,
                                                        h,
                                                    )));
                                        reachable.then(|| (h.clone(), p.clone()))
                                    })
                                });
                                if let Some((host, pid)) = picked {
                                    let srv_name = server_key(&host);
                                    let fp = world.failpoints(srv_name);
                                    let before_fired =
                                        fp.stats_for(FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB).fired;
                                    fp.arm(
                                        FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB,
                                        FailpointAction::FailOnce(format!(
                                            "chaos-fp1-{seed}-{tag}"
                                        )),
                                    );
                                    let res = check_expected_chaos_err(
                                        "fp1.terminal.create",
                                        world.client_call(
                                            "terminal.create",
                                            json!({
                                                "host_id": host,
                                                "project_id": pid,
                                                "name": format!("Chaos FP1 Shell {tag}"),
                                                "request_key": format!("chaos-fp1-term-{seed}-{tag}"),
                                            }),
                                            Some(&pid),
                                        ),
                                    )?;
                                    fp.disarm(FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB);
                                    let fp1_fired =
                                        fp.stats_for(FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB).fired
                                            > before_fired;
                                    if let Some(val) = res
                                        && !is_offline_queued(&val)
                                        && let Some(tid) = val["id"].as_str()
                                    {
                                        let _ = check_expected_chaos_err(
                                            "fp1.terminal.close",
                                            world.client_call(
                                                "terminal.close",
                                                json!({
                                                    "host_id": host,
                                                    "terminal_id": tid,
                                                    "request_key": format!("chaos-fp1-close-{seed}-{tag}"),
                                                }),
                                                Some(&pid),
                                            ),
                                        )?;
                                    }
                                    if fp1_fired {
                                        world.hit("chaos.failpoint_herdr_terminal_run");
                                    }
                                }
                            }
                            1 => {
                                // FP #2: `FP_HERDR_AFTER_SEND_BEFORE_DB`
                                let wf_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                    && (wf_host == "local"
                                        || (!partitioned_remotes.contains(&wf_host)
                                            && !(auth_revoked && wf_host == auth_host)
                                            && host_is_connected(world, PRIMARY_CLIENT, &wf_host)));
                                if wf_reachable
                                    && world.server(&wf_host).is_some()
                                    && !offline_herdr_hosts.contains(&wf_host)
                                    && let Some(herdr) = world.herdr(&wf_host)
                                {
                                    let cur_core_id = herdr.core_id();
                                    let target = world
                                        .server(&wf_host)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            snap.terminals.into_iter().find_map(|t| {
                                                let a = t.agent?;
                                                if a.state != "running"
                                                    || a.connection_state != "connected"
                                                    || a.core_id.as_deref()
                                                        != Some(cur_core_id.as_str())
                                                {
                                                    return None;
                                                }
                                                let addr = a.terminal?;
                                                let live = herdr
                                                    .call(
                                                        "terminal.get",
                                                        json!({ "terminal": addr }),
                                                    )
                                                    .ok()
                                                    .is_some_and(|v| v["state"] == "live");
                                                if !live {
                                                    return None;
                                                }
                                                let card_active = snap
                                                    .cards
                                                    .iter()
                                                    .any(|c| c.id == a.card_id && c.active());
                                                let has_open_q = snap.questions.iter().any(|q| {
                                                    q.card_id == a.card_id
                                                        && q.profile_id == a.profile.id
                                                        && matches!(
                                                            q.state.as_str(),
                                                            "pending" | "delivering"
                                                        )
                                                });
                                                if card_active && !has_open_q {
                                                    Some((a.card_id, a.profile.id))
                                                } else {
                                                    None
                                                }
                                            })
                                        });
                                    if let Some((raw_cid, prof_id)) = target {
                                        let fp = world.failpoints(&wf_host);
                                        let before_fired =
                                            fp.stats_for(FP_HERDR_AFTER_SEND_BEFORE_DB).fired;
                                        let fp2_key = format!("chaos-fp2-mention-{seed}-{tag}");
                                        let body = format!("@{prof_id} chaos fp2 mention #{tag}");
                                        let q_cid = if wf_host == "local" {
                                            raw_cid.clone()
                                        } else {
                                            canban_types::qualify_host_id(&wf_host, &raw_cid)
                                        };
                                        fp.arm(
                                            FP_HERDR_AFTER_SEND_BEFORE_DB,
                                            FailpointAction::FailOnce(format!(
                                                "chaos-fp2-{seed}-{tag}"
                                            )),
                                        );
                                        let res = check_expected_chaos_err(
                                            "fp2.comment.add",
                                            world.client_call(
                                                "comment.add",
                                                json!({
                                                    "host_id": wf_host,
                                                    "card_id": q_cid,
                                                    "body": body,
                                                    "mentions": [prof_id],
                                                    "request_key": fp2_key,
                                                }),
                                                Some(&wf_pid),
                                            ),
                                        )?;
                                        let _ = world.wait_until(3_000, |w| {
                                            Ok(w.failpoints(&wf_host)
                                                .stats_for(FP_HERDR_AFTER_SEND_BEFORE_DB)
                                                .fired
                                                > before_fired)
                                        });
                                        fp.disarm(FP_HERDR_AFTER_SEND_BEFORE_DB);
                                        if res.as_ref().is_some_and(|v| !is_offline_queued(v)) {
                                            oracle.record_request_key_attempt_with_marker(
                                                &wf_host,
                                                &fp2_key,
                                                "comment.add",
                                                true,
                                                body.clone(),
                                            );
                                            oracle
                                                .record_committed_comment(&wf_host, &raw_cid, body);
                                        }
                                        if fp.stats_for(FP_HERDR_AFTER_SEND_BEFORE_DB).fired
                                            > before_fired
                                        {
                                            world.hit("chaos.failpoint_herdr_send");
                                        }
                                    }
                                }
                            }
                            2 => {
                                // FP #3: `FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB`
                                let wf_reachable = world.client_named(PRIMARY_CLIENT).is_some()
                                    && (wf_host == "local"
                                        || (!partitioned_remotes.contains(&wf_host)
                                            && !(auth_revoked && wf_host == auth_host)
                                            && host_is_connected(world, PRIMARY_CLIENT, &wf_host)));
                                if profile.enable_review_pr
                                    && wf_reachable
                                    && gh_host == wf_host
                                    && world.server(&wf_host).is_some()
                                {
                                    let raw_wf_pid = strip_host_id(&wf_pid);
                                    let candidate = world
                                        .server(&wf_host)
                                        .and_then(|s| s.snapshot().ok())
                                        .and_then(|snap| {
                                            let gh_ready = snap
                                                .projects
                                                .iter()
                                                .find(|p| p.id == raw_wf_pid)
                                                .and_then(|p| p.github.as_ref())
                                                .and_then(|g| g.synced_at)
                                                .is_some();
                                            if !gh_ready {
                                                return None;
                                            }
                                            let eligible: Vec<_> = snap
                                                .cards
                                                .iter()
                                                .filter(|c| {
                                                    let has_live_agent =
                                                        snap.terminals.iter().any(|t| {
                                                            t.agent.as_ref().is_some_and(|a| {
                                                                a.card_id == c.id && !a.finished()
                                                            })
                                                        });
                                                    c.active()
                                                        && !has_live_agent
                                                        && c.pull_request.is_none()
                                                        && c.worktree
                                                            .as_deref()
                                                            .is_some_and(|w| Path::new(w).is_dir())
                                                        && c.branch.as_deref().is_some_and(|b| {
                                                            !published_pr_branches.contains(b)
                                                        })
                                                })
                                                .collect();
                                            if eligible.is_empty() {
                                                return None;
                                            }
                                            let c = eligible[*card_pick % eligible.len()];
                                            Some((
                                                c.id.clone(),
                                                c.revision,
                                                c.worktree.clone().unwrap(),
                                                c.branch.clone().unwrap(),
                                            ))
                                        });
                                    if let Some((raw_cid, _rev, wt_path, branch)) = candidate
                                        && let Some(exec) = world.exec_runner(&wf_host)
                                    {
                                        let q_cid = if wf_host == "local" {
                                            raw_cid.clone()
                                        } else {
                                            canban_types::qualify_host_id(&wf_host, &raw_cid)
                                        };
                                        world.github.clear_injected_faults();
                                        if let Ok(head) = exec.commit_in_worktree(
                                            &wt_path,
                                            &format!("feat(fp3): chaos pr {tag}"),
                                        ) {
                                            world.github.set_branch_head(gh_repo, &branch, &head);
                                            if let Some(prev) = check_expected_chaos_err(
                                                "fp3.review.preview",
                                                world.client_call(
                                                    "review.preview",
                                                    json!({
                                                        "host_id": wf_host,
                                                        "card_id": q_cid,
                                                    }),
                                                    Some(&wf_pid),
                                                ),
                                            )? && prev["merge_allowed"] == true
                                                && let Some(token) = prev["token"].as_str()
                                                && let Some(fresh_rev) = world
                                                    .server(&wf_host)
                                                    .and_then(|s| s.snapshot().ok())
                                                    .and_then(|snap| {
                                                        snap.cards
                                                            .into_iter()
                                                            .find(|c| c.id == raw_cid)
                                                            .map(|c| c.revision)
                                                    })
                                            {
                                                let fp = world.failpoints(&wf_host);
                                                let before_fired = fp
                                                    .stats_for(FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB)
                                                    .fired;
                                                fp.arm(
                                                    FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB,
                                                    FailpointAction::FailOnce(format!(
                                                        "chaos-fp3-{seed}-{tag}"
                                                    )),
                                                );
                                                let pub_res = check_expected_chaos_err(
                                                    "fp3.github.pr.publish",
                                                    world.client_call(
                                                        "github.pr.publish",
                                                        json!({
                                                            "host_id": wf_host,
                                                            "card_id": q_cid,
                                                            "revision": fresh_rev,
                                                            "token": token,
                                                            "request_key": format!("chaos-fp3-pr-{seed}-{tag}"),
                                                        }),
                                                        Some(&wf_pid),
                                                    ),
                                                )?;
                                                fp.disarm(FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB);
                                                let fp3_fired = fp
                                                    .stats_for(FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB)
                                                    .fired
                                                    > before_fired;
                                                if pub_res.is_some() {
                                                    published_pr_branches.insert(branch);
                                                    let _ = check_expected_chaos_err(
                                                        "fp3.github.pr.refresh",
                                                        world.client_call(
                                                            "github.pr.refresh",
                                                            json!({
                                                                "host_id": wf_host,
                                                                "card_id": q_cid,
                                                            }),
                                                            Some(&wf_pid),
                                                        ),
                                                    )?;
                                                }
                                                if fp3_fired {
                                                    world.hit("chaos.failpoint_github_pr_write");
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            3 => {
                                // FP #4: `FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE`
                                if profile.enable_worktree_delivery
                                    && let Some(srv) = world.server(&wf_host)
                                    && let Some(exec) = world.exec_runner(&wf_host)
                                {
                                    let snap = srv.snapshot()?;
                                    let batch = snap.merge_batches.into_iter().find(|b| {
                                        b.state == "running"
                                            && b.sync_upstream
                                            && Path::new(&b.worktree).is_dir()
                                    });
                                    let ran_test_cmds = exec
                                        .recorded_commands()
                                        .iter()
                                        .filter(|c| {
                                            c.args.iter().any(|a| a.contains("sim-chaos-test"))
                                        })
                                        .count();
                                    if let Some(batch) = batch
                                        && ran_test_cmds >= queued_shell_test_fails
                                        && exec.head_sha(&wf_dir).as_deref()
                                            == Some(batch.target_head.as_str())
                                    {
                                        oracle.record_committed_merge_batch(
                                            &wf_host,
                                            &batch.id,
                                            &batch.project_id,
                                        );
                                        let _ = exec.resolve_worktree_and_commit(&batch.worktree);
                                        let rkey = format!("chaos-fp4-batch-{seed}-{tag}");
                                        let params = json!({
                                            "batch_id": batch.id,
                                            "state": "completed",
                                            "message": format!("chaos fp4 resolve {tag}"),
                                            "request_key": rkey,
                                        });
                                        let fp = world.failpoints(&wf_host);
                                        let before_fired = fp
                                            .stats_for(FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE)
                                            .fired;
                                        fp.arm(
                                            FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE,
                                            FailpointAction::FailOnce(format!(
                                                "chaos-fp4-{seed}-{tag}"
                                            )),
                                        );
                                        // [B-WORKER] Local @merger worker reports merge batch completion to its host AppServer.
                                        let first = check_expected_chaos_err(
                                            "fp4.batch.report",
                                            world.server_call(
                                                &wf_host,
                                                "batch.report",
                                                params.clone(),
                                            ),
                                        )?;
                                        fp.disarm(FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE);
                                        let fp4_fired = fp
                                            .stats_for(FP_GIT_AFTER_PUSH_BEFORE_BATCH_FINALIZE)
                                            .fired
                                            > before_fired;
                                        oracle.record_request_key_attempt(
                                            &wf_host,
                                            &rkey,
                                            "batch.report",
                                            first.is_some(),
                                        );
                                        if first.is_none() {
                                            // [B-WORKER] Local @merger worker idempotent retry of batch.report.
                                            let retry = check_expected_chaos_err(
                                                "fp4.batch.report.retry",
                                                world.server_call(&wf_host, "batch.report", params),
                                            )?;
                                            oracle.record_request_key_attempt(
                                                &wf_host,
                                                &rkey,
                                                "batch.report",
                                                retry.is_some(),
                                            );
                                        }
                                        if fp4_fired {
                                            world.hit("chaos.failpoint_git_after_push");
                                        }
                                    }
                                }
                            }
                            _ => {
                                // FP #5: `FP_OUTBOX_MID_WRITE_TRUNCATE`
                                // Only arm against an empty outbox. Host summaries count the
                                // internal Global Env sync pointers that the sync list hides.
                                // A torn production temp file preserves the previous outbox.
                                let outbox_is_empty = |world: &SimWorld, host: &str| {
                                    world.client_host_summaries().iter().any(|summary| {
                                        summary.id == host && summary.pending_mutations == 0
                                    })
                                };
                                if !remotes.is_empty() {
                                    let candidate = remotes
                                        .iter()
                                        .rev()
                                        .find(|r| {
                                            !(auth_revoked && **r == auth_host)
                                                && outbox_is_empty(world, r)
                                                && ((partitioned_remotes.contains(*r)
                                                    && !host_is_connected(
                                                        world,
                                                        PRIMARY_CLIENT,
                                                        r,
                                                    ))
                                                    || (profile.enable_partitions
                                                        && world.server(r).is_some()))
                                        })
                                        .cloned();
                                    if let Some(target) = candidate
                                        && let Some((_, target_pid)) = host_projects
                                            .iter()
                                            .find(|(h, _)| h == &target)
                                            .cloned()
                                    {
                                        let was_partitioned = partitioned_remotes.contains(&target);
                                        let mut crashed_for_fp5 = false;
                                        if !was_partitioned {
                                            world.crash_server(&target)?;
                                            crashed_for_fp5 = true;
                                            world.partition(PRIMARY_CLIENT, &target);
                                            let _ = world.wait_until(8_000, |w| {
                                                Ok(!host_is_connected(w, PRIMARY_CLIENT, &target))
                                            });
                                        }
                                        let still_disconnected = !host_is_connected(
                                            world,
                                            PRIMARY_CLIENT,
                                            &target,
                                        ) && !world
                                            .client_host_summaries_on(PRIMARY_CLIENT)
                                            .iter()
                                            .any(|s| {
                                                s.id == target
                                                    && matches!(
                                                        s.connection,
                                                        HostConnectionState::AuthFailed { .. }
                                                    )
                                            });
                                        if still_disconnected && outbox_is_empty(world, &target) {
                                            let fp = world.client_failpoints(PRIMARY_CLIENT);
                                            let before_fired =
                                                fp.stats_for(FP_OUTBOX_MID_WRITE_TRUNCATE).fired;
                                            fp.arm(
                                                FP_OUTBOX_MID_WRITE_TRUNCATE,
                                                FailpointAction::FailOnce(format!(
                                                    "chaos-fp5-{seed}-{tag}"
                                                )),
                                            );
                                            let _ = check_expected_chaos_err(
                                                "fp5.outbox.card.create",
                                                world.client_call(
                                                    "card.create",
                                                    json!({
                                                        "project_id": target_pid,
                                                        "title": format!("Chaos FP5 Torn {tag}"),
                                                        "request_key": format!("chaos-fp5-{seed}-{tag}"),
                                                    }),
                                                    Some(&target_pid),
                                                ),
                                            )?;
                                            fp.disarm(FP_OUTBOX_MID_WRITE_TRUNCATE);
                                            let fp5_fired =
                                                fp.stats_for(FP_OUTBOX_MID_WRITE_TRUNCATE).fired
                                                    > before_fired;
                                            // Bounce primary client to quarantine torn `.outbox.json`.
                                            oracle.reset_ui_shadow_client(PRIMARY_CLIENT);
                                            world.bounce_client()?;
                                            if auth_revoked {
                                                oracle.auth_failed_baselines.remove(&(
                                                    PRIMARY_CLIENT.to_owned(),
                                                    auth_host.clone(),
                                                ));
                                            }
                                            if fp5_fired {
                                                world.hit("chaos.failpoint_outbox_truncate");
                                            }
                                        }
                                        if !was_partitioned {
                                            world.repair(PRIMARY_CLIENT, &target);
                                        }
                                        if crashed_for_fp5 {
                                            world.bounce_server(&target)?;
                                        }
                                    }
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
                    let candidates: Vec<(String, String, String, u64, bool)> = cards
                        .iter()
                        .filter(|c| c.shared && !archived_cards.contains(&c.cid))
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
                        if let Some(res) = check_expected_chaos_err(
                            method,
                            world.client_call(method, params, Some(pid)),
                        )? && !is_offline_queued(&res)
                        {
                            oracle.observe_write_receipt(PRIMARY_CLIENT, host, &res)?;
                            oracle.record_ui_write_receipt(PRIMARY_CLIENT, method, host, &res);
                            world.hit("chaos.card_resolve_reopen");
                        }
                    }
                }
                ChaosOp::AssignCard {
                    card_pick,
                    profile_idx,
                } => {
                    if let Some((host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                    {
                        let rev = lookup_card_rev(world, &cid);
                        let profs = ["developer", "codex", "reviewer"];
                        let assignee = profs[*profile_idx % profs.len()];
                        if let Some(res) = check_expected_chaos_err(
                            "card.update",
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
                        )? && !is_offline_queued(&res)
                        {
                            ensure!(
                                res.get("assignee").is_none(),
                                "legacy assignee must never persist on card.update: {res}"
                            );
                            oracle.observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                            oracle.record_ui_write_receipt(
                                PRIMARY_CLIENT,
                                "card.update",
                                &host,
                                &res,
                            );
                        }
                    }
                }
                ChaosOp::UnassignCard { card_pick } => {
                    if let Some((host, pid, cid)) =
                        pick_active_card(world, PRIMARY_CLIENT, &cards, &archived_cards, *card_pick)
                    {
                        let rev = lookup_card_rev(world, &cid);
                        if let Some(res) = check_expected_chaos_err(
                            "card.update",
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
                        )? && !is_offline_queued(&res)
                        {
                            oracle.observe_write_receipt(PRIMARY_CLIENT, &host, &res)?;
                            oracle.record_ui_write_receipt(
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
                        Some(gh_pid.clone())
                    } else if *project_pick == 1 {
                        host_projects
                            .get(*project_pick as usize % host_projects.len())
                            .map(|(_, p)| p.clone())
                    } else {
                        None
                    };
                    let route_pid = target_pid.as_deref().unwrap_or(&gh_pid);
                    let _ = check_expected_chaos_err(
                        "app.focus",
                        world.client_call(
                            "app.focus",
                            json!({
                                "project_id": target_pid,
                                "focused": *focused,
                            }),
                            Some(route_pid),
                        ),
                    )?;
                    world.hit("chaos.app_focus");
                }
                ChaosOp::GitHubPollingOp { kind, pr_num, tag } => {
                    if profile.enable_github_faults {
                        let srv_blocked = world.server(&gh_host).is_some_and(|s| {
                            s.github_rate_limit_blocked_until(s.now_ms()).is_some()
                        });
                        let can_drive = world.server(&gh_host).is_some()
                            && !partitioned_remotes.contains(&gh_host)
                            && !(auth_revoked && gh_host == auth_host)
                            && host_is_connected(world, PRIMARY_CLIENT, &gh_host);
                        match kind {
                            0 => {
                                if world.github.close_pr_unmerged(gh_repo, *pr_num) {
                                    let synced = if can_drive && !srv_blocked {
                                        check_expected_chaos_err(
                                            "github.sync",
                                            world.client_call(
                                                "github.sync",
                                                json!({ "project_id": gh_pid }),
                                                Some(&gh_pid),
                                            ),
                                        )?
                                        .is_some()
                                    } else {
                                        false
                                    };
                                    let server_observed_closed = synced
                                        && world.server(server_key(&gh_host)).is_some_and(|s| {
                                            s.snapshot().is_ok_and(|snap| {
                                                snap.cards.iter().any(|c| {
                                                    c.pull_request.as_ref().is_some_and(|pr| {
                                                        pr.number == *pr_num && pr.state == "closed"
                                                    })
                                                })
                                            })
                                        });
                                    if server_observed_closed {
                                        oracle.record_closed_pr(world, gh_repo, *pr_num);
                                    }
                                    world.hit("chaos.github_close_pr_unmerged");
                                }
                            }
                            1 if step_idx % 2 == 0 => {
                                if can_drive && !srv_blocked {
                                    let reset_secs = world
                                        .server(&gh_host)
                                        .map(|s| s.now_ms() / 1000)
                                        .unwrap_or_else(|| world.now_ms() / 1000)
                                        .saturating_add(60);
                                    world.github.inject_primary_rate_limit(reset_secs);
                                    let _ = check_expected_chaos_err(
                                        "github.sync",
                                        world.client_call(
                                            "github.sync",
                                            json!({ "project_id": gh_pid }),
                                            Some(&gh_pid),
                                        ),
                                    )?;
                                    world.hit("chaos.github_primary_rate_limit");
                                }
                            }
                            1 | 2 => {
                                if can_drive && !srv_blocked {
                                    world.github.inject_secondary_rate_limit(429, 30);
                                    let _ = check_expected_chaos_err(
                                        "github.sync",
                                        world.client_call(
                                            "github.sync",
                                            json!({ "project_id": gh_pid }),
                                            Some(&gh_pid),
                                        ),
                                    )?;
                                    world.hit("chaos.github_secondary_rate_limit");
                                }
                            }
                            _ => {
                                world.github.push_pr_notification(
                                    format!("chaos-notif-{tag}"),
                                    gh_repo,
                                    *pr_num,
                                    format!("Chaos PR #{pr_num}"),
                                    format!(
                                        "2026-06-01T04:{:02}:{:02}Z",
                                        (step_idx / 60) % 60,
                                        step_idx % 60
                                    ),
                                );
                                world.hit("chaos.github_push_pr_notification");
                            }
                        }
                    }
                }
                ChaosOp::BotChaos(bot_op) => {
                    crate::chaos_bots::execute_bot_chaos_op(world, &mut oracle, bot_op)?;
                }
            }

            if let Some(ref web_op) = step.web {
                web_client.execute_op(world, web_op)?;
            }

            // Advance a small virtual tick, observe any real delivery batches, classify real client
            // event batches through `canban_ui`, and check step invariants after EVERY SINGLE OP!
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
            if profile.enable_worktree_delivery {
                observe_delivery_batches(
                    world,
                    &mut oracle,
                    &wf_host,
                    &mut seen_delivery_batches,
                    &mut archived_cards,
                );
            }
            if auth_revoked {
                oracle.check_auth_failed_zero_dials(world)?;
            }
            let snapshot = world.client_merged_snapshot()?;
            // The conversation owns its input until the Card is removed.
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
            oracle.check_step_invariants(world)?;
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

        // Clean pre-quiescence recovery:
        // 1. Repair links/stream/storage/failpoints/GitHub/Herdr/clock faults and ensure all
        //    servers/clients are running WITHOUT manually calling `reconnect` or
        //    `poll_remotes_once_async` yet!
        world.repair_all();
        world.github.clear_injected_faults();
        for h in world.servers.values() {
            h.storage_faults.clear();
            h.failpoints.clear();
            h.clock.reset_adjustments();
            h.herdr.clear_injected_faults();
            h.herdr.set_offline(false);
        }
        for c in world.clients.values() {
            c.failpoints.clear();
        }
        let crashed_servers: Vec<String> = world
            .servers
            .iter()
            .filter(|(_, h)| h.server().is_none())
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_servers {
            world.bounce_server(&name)?;
        }
        let crashed_clients: Vec<String> = world
            .clients
            .iter()
            .filter(|(_, h)| h.client().is_none())
            .map(|(n, _)| n.clone())
            .collect();
        for name in crashed_clients {
            world.bounce_client_named(&name)?;
        }

        // 2. Re-pair `auth_host` if still revoked so strict `Connected` + convergence checks run,
        //    and let `PRIMARY_CLIENT` naturally reconnect to healed remotes before sending final
        //    user-facing cleanup RPCs over real `MultiHostClient` (zero `server_call` bypasses).
        if auth_revoked {
            oracle.check_auth_failed_zero_dials(world)?;
            let _new_dev_id = pair_host_on_primary_client(world, &auth_host)?;
            oracle.check_auth_failed_zero_dials(world)?;
            world.hit("chaos.auth_revoke_recover");
        }
        if !remotes.is_empty() {
            let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                Ok(remotes
                    .iter()
                    .all(|r| host_is_connected(w, PRIMARY_CLIENT, r)))
            });
        }

        // 3. Disable cron schedules and flush pending GitHub cache updates via `MultiHostClient`
        //    so the convergence check sees stable authoritative state after the last generated op.
        //    A previously half-open/RST yamux connection may surface on the first post-repair RPC
        //    before `MultiHostClient` reconnects; retry once after reconnect so cleanup converges.
        for (sid, _) in &schedule_entries {
            let toggle_params = json!({
                "host_id": wf_host,
                "schedule_id": sid,
                "enabled": false,
            });
            if world
                .client_call("schedule.toggle", toggle_params.clone(), Some(&wf_pid))
                .is_err()
            {
                let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                    Ok(host_is_connected(w, PRIMARY_CLIENT, &wf_host))
                });
                let _ = world.client_call("schedule.toggle", toggle_params, Some(&wf_pid))?;
            }
        }
        // Complete any still-active simulated cardless scheduled runs on `wf_host` (in DST,
        // SimHerdr PTYs have no autonomous LLM worker to emit `execution.report`), releasing
        // their `scheduler.max_agents` slots so outbox-queued `chat.send`/`chat.steer` turns
        // retrying after transient concurrency budget exhaustion can converge naturally.
        if profile.enable_schedules
            && let Some(srv) = world.server(server_key(&wf_host))
            && let Ok(snap) = srv.snapshot()
        {
            let mut pending_cardless: Vec<_> = snap
                .scheduled_runs
                .into_iter()
                .filter(|r| !r.creates_card && r.active())
                .collect();
            pending_cardless.sort_by(|a, b| {
                (a.state != "queued", a.scheduled_at, a.number, a.id.as_str()).cmp(&(
                    b.state != "queued",
                    b.scheduled_at,
                    b.number,
                    b.id.as_str(),
                ))
            });
            for (idx, sr) in pending_cardless.into_iter().enumerate() {
                oracle.record_committed_scheduled_run(
                    server_key(&wf_host),
                    &sr.id,
                    &sr.project_id,
                    &sr.rule_id,
                );
                // [B-WORKER] Local agent worker reports pre-quiesce cardless schedule completion to its host AppServer.
                let _ = world.server_call(
                    server_key(&wf_host),
                    "execution.report",
                    json!({
                        "schedule_run_id": sr.id,
                        "state": "completed",
                        "message": format!("chaos pre-quiesce schedule finish {idx}"),
                        "request_key": format!("chaos-quiesce-srep-{seed}-{idx}"),
                    }),
                );
            }
        }
        if (profile.enable_github_faults || profile.enable_review_pr)
            && world.server(server_key(&gh_host)).is_some()
        {
            let _ = world.client_call(
                "github.sync",
                json!({
                    "host_id": gh_host,
                    "project_id": gh_pid,
                }),
                Some(&gh_pid),
            );
        }

        // 4. Restore secondary archived project via `MultiHostClient` if still archived so full
        //    roundtrip & convergence check runs cleanly over the real transport.
        if archive_proj_archived
            && let Some((
                ref arch_host,
                ref arch_q_pid,
                ref arch_raw_pid,
                ref arch_raw_cid,
                ref arch_raw_nid,
            )) = archive_proj
        {
            let srv_name = server_key(arch_host);
            let restore_params = json!({
                "host_id": arch_host,
                "project_id": arch_q_pid,
            });
            if world
                .client_call("project.restore", restore_params.clone(), Some(arch_q_pid))
                .is_err()
            {
                let _ = world.wait_until(2 * RPC_READ_TIMEOUT_MS, |w| {
                    Ok(host_is_connected(w, PRIMARY_CLIENT, arch_host))
                });
                let _ = world.client_call("project.restore", restore_params, Some(arch_q_pid))?;
            }
            oracle.mark_project_restored(srv_name, arch_raw_pid);
            let snap = world.server(srv_name).unwrap().snapshot()?;
            ensure!(
                snap.cards.iter().any(|c| c.id == *arch_raw_cid),
                "[{srv_name}] Secondary archive card {arch_raw_cid} vanished after pre-quiescence restore!"
            );
            if let Some(c) = snap.cards.iter().find(|c| c.id == *arch_raw_cid) {
                oracle.record_committed_card(srv_name, &c.id, &c.project_id, c.revision);
            }
            if let Some(nid) = arch_raw_nid.as_deref() {
                ensure!(
                    snap.notes.iter().any(|n| n.id == nid),
                    "[{srv_name}] Secondary archive note {nid} vanished after pre-quiescence restore!"
                );
                if let Some(n) = snap.notes.iter().find(|n| n.id == nid) {
                    oracle.record_committed_note(srv_name, &n.id, &n.project_id, n.revision);
                }
            }
            world.hit("chaos.project_archive_restore");
        }

        // 5. Resolve any still-open permission `PendingAction`s via real `MultiHostClient`
        //    `action.resolve` RPCs (zero `server_call` bypasses). In DST there is no autonomous
        //    human operator to click Approve/Deny during `quiesce_natural`, so a thread left in
        //    `WaitingPermission` would otherwise stay busy forever and keep any queued follow-up
        //    `chat.send`/`chat.steer` retrying `is_transient_busy_error` until timeout.
        let perm_hosts: Vec<(String, String)> = {
            let mut hs = Vec::new();
            if profile.desktop_local && world.server("local-server").is_some() {
                hs.push(("local".to_owned(), "local-server".to_owned()));
            }
            for remote in &remotes {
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
                    matches!(item.state, SyncItemState::Queued | SyncItemState::InFlight)
                        && matches!(item.kind.as_str(), "Send Chat Message" | "Steer Chat Turn")
                })
            });
            if !resolved_any && !has_queued_chat && !has_active_acp {
                break;
            }
            // Allow resumed turns and any deferred outbox `chat.send`/`chat.steer` retries
            // (backoff <= 2000ms) to either open a follow-up permission or settle cleanly.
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
                        matches!(item.state, SyncItemState::Queued | SyncItemState::InFlight)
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

        // Observe recovery before any forced polling or conflict resolution. The exact archive
        // race can require user action, just like a Conflict, and is handled separately below.
        world.hit("chaos.natural_quiesce_checked");
        let check_global_env = profile.desktop_local && env_secret_saved_count > 0;
        // Allow a pending RPC to exhaust its deadline and the push supervisor to recover
        // even if it starts another refresh while processing events on the old connection.
        world.quiesce_natural_with(2 * RPC_READ_TIMEOUT_MS, |world| {
            oracle.check_client_server_convergence_with(world, |item| {
                archived_edit_race(world, item)
            })?;
            if check_global_env {
                let local_env = world.server("local-server").unwrap().snapshot()?.global_env;
                for remote in &remotes {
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
        // vs server-archive race where the server genuinely archived the card while an offline
        // mutation was queued — across ALL live simulated clients!
        // NEVER discard any other `SyncItemState::Failed`!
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
            // An empty outbox does not make the conflict resolution visible on other clients.
            // Wait for their subscriptions to catch up, while allowing the next round to resolve
            // any remaining per-Card conflicts or verified archive races.
            world.quiesce_natural_with(RPC_READ_TIMEOUT_MS + 30_000, |world| {
                oracle.check_client_server_convergence_with(world, |item| {
                    archived_edit_race(world, item)
                })
            })?;
        }

        if profile.enable_worktree_delivery {
            observe_delivery_batches(
                world,
                &mut oracle,
                &wf_host,
                &mut seen_delivery_batches,
                &mut archived_cards,
            );
        }

        // Item #3: Mounted Desktop + Native Mobile + WebUI (`WebSyncEngine`) Randomized Swarm
        // UI/WAN Chaos Driver (runs on full chaos runs with >= 15 ops so shrink stays fast).
        if ops.len() >= 15 {
            world.repair_all();
            let target_remote = remotes.first().map(String::as_str);
            crate::scenarios::multihost_ui_interaction::run_ui_wan_swarm_chaos_slice(
                world,
                seed,
                profile.desktop_local,
                target_remote,
            )?;
            world.heal_and_quiesce(20_000)?;
        }

        // Final strict quiescent convergence check for the full-stack `WebClientEngine` participant
        // against `AppServer` SQLite (`app.state` snapshot, `chat.messages.list`, preferences,
        // zero duplicates, and quota/session isolation coverage).
        web_client.verify_quiescence(world)?;

        // Final strict quiescent invariant check (RYW, At-Most-Once, fails on ANY unexpected
        // `SyncItemState::Failed`, divergence on ANY client, SQLite integrity error, post-bounce
        // stuck state, or secret leak!).
        oracle.check_read_your_writes(world)?;
        oracle.check_at_most_once(world)?;
        oracle.check_quiescent_invariants(world)?;

        // Item #7: Enforce strict multi-host wire-byte and `app_state_call_count()` budgets across all
        // chaos seeds (no longer discarding `sample_remote_transport_wire_stats()`!).
        let wire_snaps = world.sample_remote_transport_wire_stats();
        for (host_id, ws) in &wire_snaps {
            ensure!(
                ws.stats.wire_bytes <= 32 * 1024 * 1024,
                "[{host_id}] CHAOS WIRE BUDGET VIOLATION: remote transport wire_bytes={} exceeded 32 MiB",
                ws.stats.wire_bytes
            );
        }
        let max_app_state_per_server = (ops.len() as u64).saturating_mul(6).max(80);
        for (host_name, handle) in &world.servers {
            if let Some(srv) = handle.server() {
                let calls = srv.app_state_call_count();
                ensure!(
                    calls <= max_app_state_per_server,
                    "[{host_name}] CHAOS APP_STATE BUDGET VIOLATION: app_state_call_count={calls} exceeded budget {max_app_state_per_server} for {} ops",
                    ops.len()
                );
            }
        }
        world.hit("chaos.wire_and_app_state_budget_checked");
        Ok(finalize_digest(world))
    })
}

struct ChaosWebClient {
    server_key: &'static str,
    seed: u64,
    storage: SimWebStorage,
    host: SimWebHost,
    actor: SimWebEngineHandle,
    expected_theme: String,
    expected_last_project: Option<String>,
    committed_client_keys: BTreeSet<String>,
    quota_tested: bool,
    session_isolation_tested: bool,
}

impl ChaosWebClient {
    fn new(world: &mut SimWorld, server_key: &'static str, seed: u64) -> Result<Self> {
        ensure!(
            world.server(server_key).is_some(),
            "missing web chaos server {server_key}"
        );
        let storage = SimWebStorage::new();
        let host = SimWebHost::for_turmoil(world, server_key, storage.clone(), world.now_ms());
        let actor = SimWebEngineHandle::spawn(world, host.clone())?;
        actor.run(world, 15_000, |engine| async move {
            engine.set_chat_send_trigger_turn(Some(false));
            Ok(())
        })?;

        let mut client = Self {
            server_key,
            seed,
            storage,
            host,
            actor,
            expected_theme: WEB_CHAOS_THEMES[0].to_owned(),
            expected_last_project: None,
            committed_client_keys: BTreeSet::new(),
            quota_tested: false,
            session_isolation_tested: false,
        };
        let paired = client.pair_fresh_session(world, "Sim Chaos Mobile Web")?;
        ensure!(
            paired.is_some(),
            "initial chaos web pairing failed for {server_key}"
        );
        Ok(client)
    }

    fn desktop_can_reach(&self, world: &SimWorld) -> bool {
        if world.client_named(PRIMARY_CLIENT).is_none() {
            return false;
        }
        let client_hid = world.client_host_id_for_server(self.server_key);
        client_hid == "local" || host_is_connected(world, PRIMARY_CLIENT, client_hid)
    }

    fn sync_clock_and_server(&mut self, world: &SimWorld) -> Result<bool> {
        if world.server(self.server_key).is_none() {
            return Ok(false);
        }
        let next_now = self.host.now_ms().max(world.now_ms());
        self.host.set_now_ms(next_now);
        Ok(true)
    }

    fn pair_fresh_session(&mut self, world: &mut SimWorld, label: &str) -> Result<Option<String>> {
        if !self.desktop_can_reach(world) {
            return Ok(None);
        }
        let client_host_id = world.client_host_id_for_server(self.server_key).to_owned();
        let Some(created) = check_expected_chaos_err(
            "web.pair.create",
            world.client_call(
                "web.pair.create",
                json!({
                    "host_id": client_host_id,
                    "ttl_secs": 3600,
                }),
                None,
            ),
        )?
        else {
            return Ok(None);
        };
        let pair_code = created["code"]
            .as_str()
            .context("web.pair.create missing code")?
            .to_owned();
        self.host.set_online(true);
        let label = label.to_owned();
        let status = self.actor.run(world, 20_000, move |engine| async move {
            engine
                .auth_pair(&pair_code, &label)
                .await
                .map_err(|e| anyhow::anyhow!("chaos web auth_pair failed: {e}"))
        })?;
        ensure!(
            status.authenticated && status.session_id.is_some(),
            "chaos web auth_pair returned unauthenticated status: {status:?}"
        );
        Ok(status.session_id)
    }

    fn ensure_authenticated(&mut self, world: &mut SimWorld) -> Result<bool> {
        let authed = self.actor.run(world, 15_000, |engine| async move {
            Ok(engine.is_authenticated())
        })?;
        if !authed {
            if self
                .pair_fresh_session(world, "Sim Chaos Re-pair")?
                .is_none()
            {
                return Ok(false);
            }
            self.expected_last_project = None;
        }
        Ok(true)
    }

    fn reload_client(&mut self, world: &mut SimWorld) -> Result<()> {
        let next_host = self.host.spawn_tab();
        let next_actor = SimWebEngineHandle::spawn(world, next_host.clone())?;
        next_actor.run(world, 15_000, |engine| async move {
            engine.set_chat_send_trigger_turn(Some(false));
            Ok(())
        })?;
        self.host = next_host;
        self.actor = next_actor;
        Ok(())
    }

    fn advance_host_to_wakeup(&self, world: &mut SimWorld) -> Result<()> {
        if let Some(wakeup) = self.actor.run(world, 15_000, |engine| async move {
            Ok(engine.next_outbox_wakeup_ms())
        })? {
            let target = wakeup.max(self.host.now_ms()).saturating_add(1);
            self.host.set_now_ms(target);
        }
        Ok(())
    }

    fn execute_op(&mut self, world: &mut SimWorld, op: &WebChaosOp) -> Result<()> {
        if !self.sync_clock_and_server(world)? {
            return Ok(());
        }
        self.storage.set_byte_quota(None);
        self.host.set_online(true);
        if !self.ensure_authenticated(world)? {
            return Ok(());
        }

        match op {
            WebChaosOp::SwitchProject { project_pick } => {
                // [B-ORACLE] Read server project list to pick a valid target project ID.
                let Some(srv) = world.server(self.server_key) else {
                    return Ok(());
                };
                let snap = srv.snapshot()?;
                let mut candidates: Vec<String> =
                    snap.projects.iter().map(|p| p.id.clone()).collect();
                candidates.push(GLOBAL_PROJECT_ID.to_owned());
                candidates.sort();
                candidates.dedup();
                let target_pid = candidates[*project_pick % candidates.len()].clone();

                let rpc_before = self.host.rpc_call_count("utilities.configure");
                let pid_req = target_pid.clone();
                let configured = self.actor.run(world, 15_000, move |engine| async move {
                    engine
                        .call_routed("utilities.configure", json!({ "last_project": pid_req }))
                        .await
                        .map_err(|e| anyhow::anyhow!("chaos web switch project failed: {e}"))
                })?;
                ensure!(
                    configured["preferences"]["last_project"].as_str() == Some(target_pid.as_str()),
                    "chaos web utilities.configure did not persist last_project={target_pid}: {configured}"
                );
                ensure!(
                    self.host.rpc_call_count("utilities.configure") == rpc_before,
                    "chaos web utilities.configure must remain device/session local and never hit /api/rpc"
                );
                ensure!(
                    self.storage
                        .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                        .is_some_and(|raw| raw.contains(&target_pid)),
                    "chaos web SimWebStorage missing persisted last_project={target_pid}"
                );
                self.expected_last_project = Some(target_pid.clone());

                // Reload client on `"web-client"` LocalSet and verify `last_project` + `theme`
                // restore cleanly over real cross-host `turmoil` TCP + SimWebStorage.
                self.reload_client(world)?;
                let projects_for_restore = snap.projects.clone();
                let (auth_status, state_val) =
                    self.actor.run(world, 20_000, |reloaded| async move {
                        let s = reloaded
                            .auth_session()
                            .await
                            .map_err(|e| anyhow::anyhow!("chaos web reload auth_session: {e}"))?;
                        let v = reloaded
                            .call_routed("utilities.state", json!({}))
                            .await
                            .map_err(|e| {
                                anyhow::anyhow!("chaos web reload utilities.state: {e}")
                            })?;
                        Ok((s, v))
                    })?;
                ensure!(
                    auth_status.authenticated,
                    "reloaded chaos web client lost session after project switch"
                );
                ensure!(
                    state_val["preferences"]["last_project"].as_str() == Some(target_pid.as_str())
                        && state_val["preferences"]["theme"].as_str()
                            == Some(self.expected_theme.as_str()),
                    "reloaded chaos web prefs mismatch (expected project={target_pid}, theme={}): {state_val}",
                    self.expected_theme
                );
                if target_pid != GLOBAL_PROJECT_ID {
                    let restored = restore_project_from_prefs(&projects_for_restore, &state_val);
                    ensure!(
                        restored.as_deref() == Some(target_pid.as_str()),
                        "restore_project_from_prefs returned {restored:?}, expected {target_pid}"
                    );
                }
                world.hit("chaos.web.switch_project_reload");
            }
            WebChaosOp::ThemeConfigure { theme_idx } => {
                let mut idx = *theme_idx % WEB_CHAOS_THEMES.len();
                if WEB_CHAOS_THEMES[idx] == self.expected_theme {
                    idx = (idx + 1) % WEB_CHAOS_THEMES.len();
                }
                let theme = WEB_CHAOS_THEMES[idx];
                let Some(cookie) = self.host.cookie_token() else {
                    return Ok(());
                };
                // Fetch server-side desktop.json preferences over real cross-host `turmoil` TCP HTTP.
                let host_state_before =
                    world.web_rpc(self.server_key, &cookie, "utilities.state", json!({}))?;
                let rpc_before = self.host.rpc_call_count("utilities.configure");
                let configured = self.actor.run(world, 15_000, move |engine| async move {
                    engine
                        .call_routed("utilities.configure", json!({ "theme": theme }))
                        .await
                        .map_err(|e| anyhow::anyhow!("chaos web theme configure failed: {e}"))
                })?;
                ensure!(
                    configured["preferences"]["theme"].as_str() == Some(theme),
                    "chaos web theme configure mismatch: {configured}"
                );
                ensure!(
                    self.host.rpc_call_count("utilities.configure") == rpc_before,
                    "chaos web theme configure hit /api/rpc"
                );
                let host_state_after =
                    world.web_rpc(self.server_key, &cookie, "utilities.state", json!({}))?;
                ensure!(
                    host_state_before["preferences"] == host_state_after["preferences"],
                    "chaos web utilities.configure mutated host desktop.json! before={host_state_before} after={host_state_after}"
                );
                ensure!(
                    self.storage
                        .get_raw(WEB_DEVICE_PREFS_STORAGE_KEY)
                        .is_some_and(|raw| raw.contains(theme)),
                    "chaos web device theme missing from SimWebStorage"
                );
                self.expected_theme = theme.to_owned();
                world.hit("chaos.web.theme_device_local");
            }
            WebChaosOp::SendChat { fault_kind, tag } => {
                let content = format!("Chaos web chat seed={} tag={tag}", self.seed);
                let host = self.host.clone();
                let storage = self.storage.clone();
                let key = match fault_kind % 4 {
                    0 => self.actor.run(world, 20_000, move |engine| async move {
                        let k = engine
                            .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                            .await;
                        let (acked, _, _) = engine.flush_outbox_once().await;
                        ensure!(
                            acked >= 1 && engine.outbox_len() == 0,
                            "clean online WebSendChat failed to flush (acked={acked}, rem={})",
                            engine.outbox_len()
                        );
                        Ok(k)
                    })?,
                    1 => self.actor.run(world, 20_000, move |engine| async move {
                        host.set_online(false);
                        let k = engine
                            .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                            .await;
                        ensure!(
                            storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some()
                                && engine.outbox_len() >= 1,
                            "offline WebSendChat did not persist outbox item"
                        );
                        host.set_online(true);
                        let (acked, _, _) = engine.flush_outbox_once().await;
                        ensure!(
                            acked >= 1 && engine.outbox_len() == 0,
                            "offline->online WebSendChat failed to drain (acked={acked}, rem={})",
                            engine.outbox_len()
                        );
                        Ok(k)
                    })?,
                    2 => {
                        let k = self.actor.run(world, 20_000, move |engine| async move {
                            host.queue_fault(
                                "chat.send",
                                SimHttpFault::SyntheticStatus(503, "simulated 503".into()),
                            );
                            let k = engine
                                .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                                .await;
                            let (acked1, _, _) = engine.flush_outbox_once().await;
                            ensure!(
                                acked1 == 0 && engine.outbox_len() >= 1,
                                "503 WebSendChat must stay queued in outbox"
                            );
                            Ok(k)
                        })?;
                        self.advance_host_to_wakeup(world)?;
                        self.actor.run(world, 20_000, |engine_retry| async move {
                            let (acked2, _, _) = engine_retry.flush_outbox_once().await;
                            ensure!(
                                acked2 >= 1 && engine_retry.outbox_len() == 0,
                                "503 retry WebSendChat failed to drain (acked={acked2}, rem={})",
                                engine_retry.outbox_len()
                            );
                            Ok(())
                        })?;
                        k
                    }
                    _ => {
                        let k = self.actor.run(world, 20_000, move |engine| async move {
                            host.queue_fault("chat.send", SimHttpFault::DropAckAfterServerCommit);
                            let k = engine
                                .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                                .await;
                            let (acked1, _, _) = engine.flush_outbox_once().await;
                            ensure!(
                                acked1 == 0 && engine.outbox_len() >= 1,
                                "DropAckAfterServerCommit must leave outbox item queued for idempotent retry"
                            );
                            Ok(k)
                        })?;
                        self.advance_host_to_wakeup(world)?;
                        self.actor.run(world, 20_000, |engine_retry| async move {
                            let (acked2, _, _) = engine_retry.flush_outbox_once().await;
                            ensure!(
                                acked2 >= 1 && engine_retry.outbox_len() == 0,
                                "DropAckAfterServerCommit idempotent retry failed to converge (acked={acked2}, rem={})",
                                engine_retry.outbox_len()
                            );
                            Ok(())
                        })?;
                        k
                    }
                };
                self.committed_client_keys.insert(key);
                world.hit("chaos.web.send_chat_outbox");
            }
            WebChaosOp::WsFlapAndStaleClose { zombie_ping } => {
                let host = self.host.clone();
                let do_zombie_ping = *zombie_ping;
                self.actor.run(world, 15_000, move |engine| async move {
                    let _ = engine.disconnect_ws();
                    let _ = engine.connect_ws();
                    let gen1 = engine.active_socket_gen();
                    let _ = engine.on_ws_open(gen1);
                    ensure!(
                        engine.ws_is_connected(),
                        "expected WS connected after open(gen1)"
                    );
                    ensure!(
                        !engine.is_duplicate_chat_delta_seq(42)
                            && engine.is_duplicate_chat_delta_seq(42)
                            && engine.is_duplicate_chat_delta_seq(1),
                        "same-connection chat delta dedup failed on gen1"
                    );

                    // Transient error on `gen1` + duplicate same-gen `closed` MUST dedup,
                    // then reconnect advances socket generation to `gen2`,
                    // and late stale `onclose(gen1, 1006)` / `onclose(gen1, 4401)` MUST be ignored!
                    let _ = engine.on_ws_error(gen1);
                    let dup_close = engine.on_ws_closed_sync(gen1, Some(1006));
                    ensure!(
                        dup_close.is_empty() && engine.ws_attempt_failed(),
                        "duplicate same-gen on_ws_closed_sync after on_ws_error must dedup: {dup_close:?}"
                    );
                    host.advance_ms(600);
                    let _ = engine.reconnect_now();
                    let gen2 = engine.active_socket_gen();
                    ensure!(gen2 > gen1, "reconnect_now must advance socket gen");
                    let _ = engine.on_ws_open(gen2);
                    ensure!(
                        !engine.is_duplicate_chat_delta_seq(1)
                            && engine.is_duplicate_chat_delta_seq(1),
                        "WS reconnect on_ws_open(gen2) must clear last_delta_seq so server-restart seq=1 is accepted"
                    );
                    let stale_close = engine.on_ws_closed(gen1, Some(1006)).await;
                    let stale_4401 = engine
                        .on_ws_closed(gen1, Some(WS_CLOSE_SESSION_REVOKED))
                        .await;
                    ensure!(
                        stale_close.is_empty()
                            && stale_4401.is_empty()
                            && engine.active_socket_gen() == gen2
                            && engine.ws_is_connected()
                            && engine.is_authenticated(),
                        "stale WS close(gen={gen1}) corrupted active WS gen={gen2}"
                    );

                    if do_zombie_ping {
                        // Adaptive ping probe (used by production WASM silence/slow-RPC watchdog):
                        // any valid WS frame cancels the pending probe without tearing down the socket.
                        let adaptive_acts = engine.start_ping_probe_with_timeout(4_000, false);
                        ensure!(
                            adaptive_acts.iter().any(|a| matches!(
                                a,
                                WsAction::SchedulePingTimeout { delay_ms: 4_000, .. }
                            )) && engine.ws_ping_probe_pending(),
                            "adaptive ping probe must arm pending probe with 4000ms timeout: {adaptive_acts:?}"
                        );
                        let frame_acts = engine.on_ws_frame_activity(gen2);
                        ensure!(
                            frame_acts.contains(&WsAction::FlushOutbox)
                                && !engine.ws_ping_probe_pending()
                                && engine.ws_is_connected(),
                            "WS frame activity must cancel adaptive ping probe cleanly: {frame_acts:?}"
                        );

                        // Foreground resume sends ping probe; silence past `WS_PING_PROBE_TIMEOUT_MS`
                        // must tear down zombie socket and schedule reconnect.
                        let _ = engine.on_foreground();
                        let probe_gen = engine
                            .pending_ping_probe_gen()
                            .context("on_foreground must arm a ping probe when WS is connected")?;
                        host.advance_ms(WS_PING_PROBE_TIMEOUT_MS + 50);
                        let _ = engine.on_ws_ping_timeout(probe_gen);
                        ensure!(
                            !engine.ws_is_connected(),
                            "zombie ping timeout must close stale WS connection"
                        );
                        let _ = engine.reconnect_now();
                        let gen3 = engine.active_socket_gen();
                        let _ = engine.on_ws_open(gen3);
                        ensure!(
                            engine.ws_is_connected() && gen3 > gen2,
                            "WS failed to recover after zombie ping timeout"
                        );
                    }

                    // Exercise `proxy_auth_required` halt and recovery via real `WebClientEngine`
                    // methods (`mark_proxy_auth_required` -> `TriggerProxyReauth` ->
                    // `clear_proxy_auth_required` -> `reconnect_now` -> `on_ws_open`).
                    let cur_gen = engine.active_socket_gen();
                    let proxy_acts = engine.mark_proxy_auth_required();
                    ensure!(
                        proxy_acts == vec![WsAction::CloseSocket { socket_gen: cur_gen }]
                            && engine.proxy_auth_required()
                            && !engine.ws_is_connected()
                            && engine.ws_banner_visible()
                            && engine.is_authenticated(),
                        "mark_proxy_auth_required must close active socket, halt retries, and preserve auth: {proxy_acts:?}"
                    );
                    let halted_rec = engine.reconnect_now();
                    ensure!(
                        halted_rec == vec![WsAction::TriggerProxyReauth]
                            && !engine.ws_is_connected(),
                        "reconnect_now while proxy_auth_required must emit TriggerProxyReauth: {halted_rec:?}"
                    );
                    engine.clear_proxy_auth_required();
                    ensure!(
                        !engine.proxy_auth_required(),
                        "clear_proxy_auth_required must clear proxy_auth_required gate"
                    );
                    let rec_after_proxy = engine.reconnect_now();
                    let gen_rec = engine.active_socket_gen();
                    ensure!(
                        gen_rec > cur_gen
                            && rec_after_proxy.iter().any(|a| matches!(
                                a,
                                WsAction::Connect { socket_gen, .. } if *socket_gen == gen_rec
                            )),
                        "reconnect_now after clear_proxy_auth_required must open fresh socket: {rec_after_proxy:?}"
                    );
                    let _ = engine.on_ws_open(gen_rec);
                    ensure!(
                        engine.ws_is_connected()
                            && !engine.ws_banner_visible()
                            && !engine.proxy_auth_required(),
                        "WS failed to recover after clearing proxy_auth_required"
                    );
                    Ok(())
                })?;
                world.hit("chaos.web.ws_flap_and_stale_close");
                world.hit("chaos.web.proxy_auth_halt_and_recover");
            }
            WebChaosOp::StorageQuotaAndReload { tag } => {
                // Ensure both device (`theme`) and session (`last_project`) prefs exist in storage
                // so we prove both survive `QuotaExceededError` eviction of `chat_cache`!
                let target_proj = self
                    .expected_last_project
                    .clone()
                    .unwrap_or_else(|| GLOBAL_PROJECT_ID.to_owned());
                let cur_theme = if self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    && self.expected_theme == WEB_CHAOS_THEMES[0]
                {
                    WEB_CHAOS_THEMES[1].to_owned()
                } else {
                    self.expected_theme.clone()
                };
                if self.expected_last_project.is_none()
                    || self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    || self
                        .storage
                        .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                        .is_none()
                {
                    let proj_req = target_proj.clone();
                    let theme_req = cur_theme.clone();
                    self.actor.run(world, 15_000, move |engine| async move {
                        let _ = engine
                            .call_routed(
                                "utilities.configure",
                                json!({ "theme": theme_req, "last_project": proj_req }),
                            )
                            .await
                            .map_err(|e| anyhow::anyhow!("seed prefs for quota op: {e}"))?;
                        Ok(())
                    })?;
                    self.expected_theme = cur_theme;
                    self.expected_last_project = Some(target_proj);
                }

                // Populate a large (>20KB) `chat_cache` entry so a tight byte quota forces priority
                // eviction of `chat_cache` while keeping `outbox` and `prefs` intact!
                let now_ms = self.host.now_ms();
                let bloated_msg = ChatMessage {
                    id: format!("sim-quota-pad-{}-{tag}", self.seed),
                    thread_id: MAIN_THREAD_ID.to_owned(),
                    sequence: 1,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: "Q".repeat(24_000),
                    }],
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                self.actor.run(world, 15_000, move |engine| async move {
                    engine
                        .store_chat_full_page(MAIN_THREAD_ID, vec![bloated_msg])
                        .await;
                    Ok(())
                })?;
                let cache_bytes = self
                    .storage
                    .get_raw(WEB_CHAT_CACHE_STORAGE_KEY)
                    .map(|s| s.len())
                    .unwrap_or(0);
                ensure!(
                    cache_bytes > 20_000,
                    "expected >20KB chat_cache before QuotaExceeded op, got {cache_bytes}B"
                );

                let quota_before = self.storage.quota_exceeded_count();
                self.storage.set_byte_quota(Some(cache_bytes));
                self.host.set_online(false);
                let seed = self.seed;
                let tag_val = *tag;
                let q_key = self.actor.run(world, 15_000, move |engine_q| async move {
                    Ok(engine_q
                        .enqueue_chat_send(
                            MAIN_THREAD_ID.to_owned(),
                            format!("Chaos quota survivor seed={seed} tag={tag_val}"),
                            false,
                        )
                        .await)
                })?;
                ensure!(
                    self.storage.quota_exceeded_count() > quota_before,
                    "QuotaExceededError did not fire during chaos WebStorageQuotaAndReload"
                );
                ensure!(
                    self.storage.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_none(),
                    "QuotaExceededError must evict chat_cache first"
                );
                ensure!(
                    self.storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some()
                        && self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some()
                        && self
                            .storage
                            .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                            .is_some(),
                    "outbox and prefs MUST survive QuotaExceeded eviction"
                );

                // Release quota, bring network back online, reload browser client, flush outbox
                // over real cross-host `turmoil` TCP, and verify SQLite convergence!
                self.storage.set_byte_quota(None);
                self.host.set_online(true);
                self.reload_client(world)?;
                let exp_theme = self.expected_theme.clone();
                let exp_proj = self.expected_last_project.clone();
                let q_key_check = q_key.clone();
                self.actor.run(world, 30_000, move |after| async move {
                    let _ = after.on_network_change(true);
                    let s = after
                        .auth_session()
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota auth_session: {e}"))?;
                    ensure!(s.authenticated, "session lost after quota + reload");
                    let prefs = after
                        .call_routed("utilities.state", json!({}))
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota utilities.state: {e}"))?;
                    ensure!(
                        prefs["preferences"]["theme"].as_str() == Some(exp_theme.as_str())
                            && prefs["preferences"]["last_project"].as_str() == exp_proj.as_deref(),
                        "prefs did not survive QuotaExceeded + reload: {prefs}"
                    );
                    ensure!(
                        after.outbox_len() >= 1,
                        "outbox message vanished after QuotaExceeded + reload"
                    );
                    let (acked, _, _) = after.flush_outbox_once().await;
                    ensure!(
                        acked >= 1 && after.outbox_len() == 0,
                        "post-quota outbox failed to flush (acked={acked}, rem={})",
                        after.outbox_len()
                    );
                    after.clear_snapshot_hash();
                    let snap = after
                        .merged_snapshot_if_changed()
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota app.state: {e}"))?
                        .context("post-quota snapshot")?;
                    let main_seq = snap
                        .chat_threads
                        .iter()
                        .find(|t| t.id == MAIN_THREAD_ID)
                        .map(|t| t.last_sequence)
                        .unwrap_or(0);
                    let synced = after
                        .sync_chat_thread(MAIN_THREAD_ID, main_seq, false, false)
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota sync_chat_thread: {e}"))?;
                    ensure!(
                        synced
                            .iter()
                            .any(|m| m.client_request_key.as_deref() == Some(q_key_check.as_str())),
                        "quota-surviving message missing after reload sync"
                    );
                    Ok(())
                })?;
                self.committed_client_keys.insert(q_key);
                self.quota_tested = true;
                world.hit("chaos.web.storage_quota_and_reload");
            }
            WebChaosOp::SessionRevokeAndRepair { use_ws_4401, tag } => {
                // Populate device `theme` + session `last_project` + offline outbox + chat_cache before revoking.
                let host = self.host.clone();
                let seed = self.seed;
                let tag_val = *tag;
                let cur_theme = if self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    && self.expected_theme == WEB_CHAOS_THEMES[0]
                {
                    WEB_CHAOS_THEMES[1].to_owned()
                } else {
                    self.expected_theme.clone()
                };
                let theme_req = cur_theme.clone();
                let cur_sid = self.actor.run(world, 20_000, move |engine| async move {
                    let cur_sid = engine.session_id();
                    let _ = engine
                        .call_routed(
                            "utilities.configure",
                            json!({ "theme": theme_req, "last_project": GLOBAL_PROJECT_ID }),
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("seed prefs pre-revoke: {e}"))?;
                    let _ = engine
                        .sync_chat_thread(MAIN_THREAD_ID, 0, true, false)
                        .await;
                    host.set_online(false);
                    let _ = engine
                        .enqueue_chat_send(
                            MAIN_THREAD_ID.to_owned(),
                            format!("Pre-revoke unsent msg seed={seed} tag={tag_val}"),
                            false,
                        )
                        .await;
                    Ok(cur_sid)
                })?;
                self.expected_theme = cur_theme;

                let mut revoked_via_http = false;
                if !*use_ws_4401
                    && let Some(sid) = cur_sid
                    && self.desktop_can_reach(world)
                {
                    let client_host_id =
                        world.client_host_id_for_server(self.server_key).to_owned();
                    let rev = check_expected_chaos_err(
                        "web.session.revoke",
                        world.client_call(
                            "web.session.revoke",
                            json!({ "host_id": client_host_id, "id": sid }),
                            None,
                        ),
                    )?;
                    if rev.is_some() {
                        self.host.set_online(true);
                        self.actor.run(world, 20_000, |engine_http| async move {
                            let res = engine_http.call_routed("app.state", json!({})).await;
                            ensure!(
                                res.is_err(),
                                "revoked web session must fail HTTP RPC with 401"
                            );
                            Ok(())
                        })?;
                        revoked_via_http = true;
                    }
                }
                if !revoked_via_http {
                    self.actor.run(world, 15_000, |engine_ws| async move {
                        let _ = engine_ws.connect_ws();
                        let g = engine_ws.active_socket_gen();
                        let _ = engine_ws.on_ws_open(g);
                        let _ = engine_ws
                            .on_ws_closed(g, Some(WS_CLOSE_SESSION_REVOKED))
                            .await;
                        Ok(())
                    })?;
                }

                let (authed_after, outbox_after, state_after) =
                    self.actor.run(world, 15_000, |engine_check| async move {
                        let authed = engine_check.is_authenticated();
                        let olen = engine_check.outbox_len();
                        let state = engine_check
                            .call_routed("utilities.state", json!({}))
                            .await
                            .map_err(|e| anyhow::anyhow!("utilities.state after revoke: {e}"))?;
                        Ok((authed, olen, state))
                    })?;
                ensure!(
                    !authed_after
                        && outbox_after == 0
                        && self.storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_none()
                        && self.storage.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_none()
                        && self
                            .storage
                            .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                            .is_none()
                        && self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some(),
                    "session revoke (401/4401) must clear chat_cache/outbox/last_project while keeping device theme!"
                );
                ensure!(
                    state_after["preferences"]["theme"].as_str()
                        == Some(self.expected_theme.as_str())
                        && state_after["preferences"]["last_project"].is_null(),
                    "post-revoke utilities.state mismatch (expected theme={}, last_project=null): {state_after}",
                    self.expected_theme
                );
                self.expected_last_project = None;

                // Re-pair cleanly via Desktop `MultiHostClient` + `turmoil` TCP HTTP if reachable.
                let _ = self.pair_fresh_session(world, "Sim Chaos Post-Revoke")?;
                self.session_isolation_tested = true;
                world.hit("chaos.web.session_revoke_and_repair");
            }
            WebChaosOp::SessionSwitchPair { tag } => {
                if !self.desktop_can_reach(world) {
                    return Ok(());
                }
                let client_host_id = world.client_host_id_for_server(self.server_key).to_owned();
                let Some(created) = check_expected_chaos_err(
                    "web.pair.create",
                    world.client_call(
                        "web.pair.create",
                        json!({
                            "host_id": client_host_id,
                            "ttl_secs": 3600,
                        }),
                        None,
                    ),
                )?
                else {
                    return Ok(());
                };
                let pair_code = created["code"]
                    .as_str()
                    .context("web.pair.create missing code")?
                    .to_owned();
                let cur_theme = if self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    && self.expected_theme == WEB_CHAOS_THEMES[0]
                {
                    WEB_CHAOS_THEMES[1].to_owned()
                } else {
                    self.expected_theme.clone()
                };
                let theme_req = cur_theme.clone();
                let label = format!("Sim Chaos Switch {tag}");
                self.host.set_online(true);
                self.actor.run(world, 20_000, move |engine| async move {
                    let old_sid = engine.session_id();
                    ensure!(old_sid.is_some(), "expected active session before switch");
                    let _ = engine
                        .call_routed(
                            "utilities.configure",
                            json!({ "theme": theme_req, "last_project": GLOBAL_PROJECT_ID }),
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("seed prefs before session switch: {e}"))?;
                    ensure!(
                        !engine.is_duplicate_chat_delta_seq(77)
                            && engine.is_duplicate_chat_delta_seq(77),
                        "expected last_delta_seq recorded before session switch"
                    );
                    let switched = engine
                        .request_auth_pair(&pair_code, &label)
                        .await
                        .map_err(|e| anyhow::anyhow!("chaos web request_auth_pair failed: {e}"))?;
                    ensure!(
                        switched.authenticated
                            && switched.session_id.is_some()
                            && switched.session_id != old_sid
                            && engine.session_id() == old_sid
                            && engine.preferences().session.last_project.as_deref()
                                == Some(GLOBAL_PROJECT_ID),
                        "request_auth_pair must not prematurely mutate local session/prefs: switched={switched:?} cur={:?}",
                        engine.session_id()
                    );
                    engine.set_authenticated(&switched).await;
                    ensure!(
                        engine.session_id() == switched.session_id
                            && engine.preferences().session.session_id == switched.session_id
                            && engine.preferences().session.last_project.is_none()
                            && engine.preferences().device.theme == theme_req
                            && !engine.is_duplicate_chat_delta_seq(1),
                        "session switch via set_authenticated must clear stale session prefs/delta seq and preserve device theme: {:?}",
                        engine.preferences()
                    );
                    Ok(())
                })?;
                self.expected_theme = cur_theme;
                self.expected_last_project = None;
                self.session_isolation_tested = true;
                world.hit("chaos.web.session_switch_request_auth_pair");
            }
        }
        Ok(())
    }

    fn verify_quiescence(&mut self, world: &mut SimWorld) -> Result<()> {
        ensure!(
            self.sync_clock_and_server(world)?,
            "web chaos server `{}` unavailable at quiescence",
            self.server_key
        );
        self.storage.set_byte_quota(None);
        self.host.set_online(true);
        ensure!(
            self.ensure_authenticated(world)?,
            "web chaos client failed to authenticate at quiescence on `{}`",
            self.server_key
        );

        // Drain any remaining outbox items cleanly over real cross-host `turmoil` TCP.
        self.advance_host_to_wakeup(world)?;
        let (web_snap, cached_msgs, db_msgs, prefs_state) =
            self.actor.run(world, 30_000, |engine| async move {
                let _ = engine.flush_outbox_once().await;
                ensure!(
                    engine.outbox_len() == 0,
                    "chaos web outbox non-empty at quiescence: {}",
                    engine.outbox_len()
                );
                engine.clear_snapshot_hash();
                let web_snap = engine
                    .merged_snapshot_if_changed()
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence web app.state: {e}"))?
                    .context("quiescence web snapshot missing")?;
                let main_seq = web_snap
                    .chat_threads
                    .iter()
                    .find(|t| t.id == MAIN_THREAD_ID)
                    .map(|t| t.last_sequence)
                    .unwrap_or(0);
                let cached_msgs = engine
                    .sync_chat_thread(MAIN_THREAD_ID, main_seq, false, false)
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence sync_chat_thread: {e}"))?;
                let db_raw = engine
                    .call_routed(
                        "chat.messages.list",
                        json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence chat.messages.list: {e}"))?;
                let db_msgs: Vec<ChatMessage> = serde_json::from_value(db_raw["messages"].clone())
                    .context("deserialize quiescence db chat messages")?;
                let prefs_state = engine
                    .call_routed("utilities.state", json!({}))
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence utilities.state: {e}"))?;
                Ok((web_snap, cached_msgs, db_msgs, prefs_state))
            })?;

        // 1. Strict snapshot convergence between `WebClientEngine` and `AppServer` SQLite.
        // [B-ORACLE] Read authoritative server snapshot directly for convergence verification.
        let srv_snap = world
            .server(self.server_key)
            .with_context(|| {
                format!(
                    "missing web chaos server `{}` at quiescence",
                    self.server_key
                )
            })?
            .snapshot()?;
        let srv_projects: BTreeSet<&str> =
            srv_snap.projects.iter().map(|p| p.id.as_str()).collect();
        let web_projects: BTreeSet<&str> =
            web_snap.projects.iter().map(|p| p.id.as_str()).collect();
        ensure!(
            srv_projects == web_projects,
            "chaos web active projects diverged from AppServer SQLite (srv={srv_projects:?}, web={web_projects:?})"
        );
        let srv_cards: BTreeMap<&str, u64> = srv_snap
            .cards
            .iter()
            .filter(|c| c.active())
            .map(|c| (c.id.as_str(), c.revision))
            .collect();
        let web_cards: BTreeMap<&str, u64> = web_snap
            .cards
            .iter()
            .filter(|c| c.active())
            .map(|c| (c.id.as_str(), c.revision))
            .collect();
        ensure!(
            srv_cards == web_cards,
            "chaos web active cards/revisions diverged from AppServer SQLite (srv_len={}, web_len={})",
            srv_cards.len(),
            web_cards.len()
        );

        // 2. Strict chat cache <-> SQLite convergence + zero duplicate client_request_keys.
        let cached_ids: Vec<(String, u64)> = cached_msgs
            .iter()
            .map(|m| (m.id.clone(), m.sequence))
            .collect();
        let db_ids: Vec<(String, u64)> =
            db_msgs.iter().map(|m| (m.id.clone(), m.sequence)).collect();
        ensure!(
            cached_ids == db_ids,
            "chaos WebClientEngine chat cache diverged from AppServer SQLite (cached={}, db={})",
            cached_ids.len(),
            db_ids.len()
        );
        let mut seen_keys = BTreeSet::new();
        for msg in &db_msgs {
            if let Some(ref k) = msg.client_request_key {
                ensure!(
                    seen_keys.insert(k.clone()),
                    "duplicate client_request_key `{k}` found in AppServer SQLite!"
                );
            }
        }
        // Check all committed keys within the retained tail window are present in SQLite.
        if db_msgs.len() < MAX_MESSAGES_PER_THREAD {
            for k in &self.committed_client_keys {
                ensure!(
                    seen_keys.contains(k),
                    "committed chaos web chat message key `{k}` missing from AppServer SQLite!"
                );
            }
        }

        // 3. Strict device/session preference consistency.
        ensure!(
            prefs_state["preferences"]["theme"].as_str() == Some(self.expected_theme.as_str())
                && prefs_state["preferences"]["last_project"].as_str()
                    == self.expected_last_project.as_deref(),
            "quiescence web preferences diverged (expected theme={}, last_project={:?}): {prefs_state}",
            self.expected_theme,
            self.expected_last_project
        );

        world.hit("chaos.web.engine_full_stack_sync_converged");
        if self.quota_tested && self.session_isolation_tested {
            world.hit("chaos.web.storage_quota_and_session_isolation");
        }
        Ok(())
    }
}

fn archived_edit_race(world: &SimWorld, item: &canban_types::SyncItemView) -> bool {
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

fn is_offline_queued(val: &Value) -> bool {
    val.get("offline_queued").and_then(Value::as_bool) == Some(true)
}

fn host_is_connected(world: &SimWorld, client_id: &str, host_id: &str) -> bool {
    world
        .client_host_summaries_on(client_id)
        .iter()
        .find(|s| s.id == host_id)
        .is_some_and(|s| s.is_connected())
}

#[allow(clippy::too_many_arguments)]
fn start_workflow_on_wf_host(
    world: &mut SimWorld,
    oracle: &mut InvariantOracle,
    wf_host: &str,
    cards: &[TrackedCard],
    archived_cards: &BTreeSet<String>,
    tracked_wf_runs: &mut Vec<(String, String, String)>,
    card_pick: usize,
    seed: u64,
    tag: u32,
) -> Result<bool> {
    let wf_cards: Vec<_> = cards
        .iter()
        .filter(|c| c.shared && c.host == wf_host && !archived_cards.contains(&c.cid))
        .collect();
    if wf_cards.is_empty() {
        return Ok(false);
    }
    let tc = wf_cards[card_pick % wf_cards.len()];
    let (pid, cid) = (&tc.pid, &tc.cid);
    if let Some(res) = check_expected_chaos_err(
        "workflow.start",
        world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "chaos-flow",
                "card_id": cid,
                "entry": "start",
                "request_key": format!("chaos-wf-{seed}-{tag}"),
            }),
            Some(pid),
        ),
    )? && let Some(rid) = res["id"].as_str()
    {
        let q_rid = if rid.contains("::") {
            rid.to_owned()
        } else {
            canban_types::qualify_host_id(wf_host, rid)
        };
        let raw_rid = strip_host_id(&q_rid);
        if let Some(srv_run) = world
            .server(wf_host)
            .and_then(|s| s.snapshot().ok())
            .and_then(|snap| snap.workflow_runs.into_iter().find(|r| r.id == raw_rid))
        {
            oracle.record_committed_workflow_run(
                wf_host,
                &srv_run.id,
                &srv_run.project_id,
                &srv_run.workflow_id,
                srv_run.visit,
            );
        }
        tracked_wf_runs.push((wf_host.to_owned(), pid.clone(), q_rid));
        world.hit("chaos.workflow_start");
        return Ok(true);
    }
    Ok(false)
}

fn decide_waiting_workflow(
    world: &mut SimWorld,
    wf_host: &str,
    wf_pid: &str,
    run_pick: usize,
    approve: bool,
    seed: u64,
    tag: u32,
) -> Result<bool> {
    if let Some(srv) = world.server(wf_host) {
        let snap = srv.snapshot()?;
        let mut waiting: Vec<_> = snap
            .workflow_runs
            .iter()
            .filter(|r| r.state == "waiting_approval")
            .collect();
        waiting.sort_by_key(|r| (r.visit, r.definition_revision));
        if !waiting.is_empty() {
            let wf = waiting[run_pick % waiting.len()];
            if let Some(raw_cid) = wf.card_id.as_deref()
                && let Some(card) = snap.cards.iter().find(|c| c.id == raw_cid)
            {
                let q_rid = canban_types::qualify_host_id(wf_host, &wf.id);
                let decision = if approve { "approve" } else { "rework" };
                let _ = check_expected_chaos_err(
                    "workflow.decide",
                    world.client_call(
                        "workflow.decide",
                        json!({
                            "run_id": q_rid,
                            "visit": wf.visit,
                            "revision": card.revision,
                            "decision": decision,
                            "feedback": "chaos decision",
                            "request_key": format!("chaos-dec-{seed}-{tag}"),
                        }),
                        Some(wf_pid),
                    ),
                )?;
                world.hit("chaos.workflow_decide");
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn report_running_execution(
    world: &mut SimWorld,
    wf_host: &str,
    enable_worktree_delivery: bool,
    term_pick: usize,
    state: &str,
    seed: u64,
    tag: u32,
) -> Result<bool> {
    if let Some(srv) = world.server(wf_host) {
        let snap = srv.snapshot()?;
        let mut running: Vec<_> = snap
            .terminals
            .iter()
            .filter(|t| {
                t.agent
                    .as_ref()
                    .is_some_and(|a| a.state == "running" && a.terminal.is_some())
            })
            .collect();
        running.sort_by_key(|t| t.created_at);
        if !running.is_empty() {
            let t = running[term_pick % running.len()];
            let mut finished_addr: Option<String> = None;
            if state == "completed"
                && enable_worktree_delivery
                && let Some(agent) = t.agent.as_ref()
            {
                if let Some(wt_path) = snap
                    .cards
                    .iter()
                    .find(|c| c.id == agent.card_id)
                    .and_then(|c| c.worktree.as_deref())
                    && Path::new(wt_path).is_dir()
                    && let Some(exec) = world.exec_runner(wf_host)
                {
                    let _ = exec.commit_in_worktree(wt_path, &format!("feat: chaos commit {tag}"));
                }
                finished_addr = agent.terminal.clone();
            }
            // [B-WORKER] Local agent worker reports terminal execution state to its host AppServer.
            let _ = check_expected_chaos_err(
                "execution.report",
                world.server_call(
                    wf_host,
                    "execution.report",
                    json!({
                        "terminal_id": t.id,
                        "state": state,
                        "message": format!("chaos report {tag}"),
                        "request_key": format!("chaos-rep-{seed}-{tag}"),
                    }),
                ),
            )?;
            if let Some(addr) = finished_addr
                && let Some(herdr) = world.herdr(wf_host)
            {
                herdr.finish_terminal(&addr, 0, "exited");
            }
            world.hit("chaos.execution_report");
            return Ok(true);
        }
    }
    Ok(false)
}

/// Observes real merge batch entries (`uses: deliver` -> `merge_batch` integration) on `wf_host`,
/// recording persistent `MergeBatch` durability in `oracle` and hitting `chaos.delivery_batch_entered`
/// strictly when a real merge batch enters integration (never on standalone worktree ops).
fn observe_delivery_batches(
    world: &SimWorld,
    oracle: &mut InvariantOracle,
    wf_host: &str,
    seen_delivery_batches: &mut BTreeSet<String>,
    archived_cards: &mut BTreeSet<String>,
) {
    let Some(srv) = world.server(wf_host) else {
        return;
    };
    if let Ok(snap) = srv.snapshot() {
        for batch in &snap.merge_batches {
            if matches!(
                batch.state.as_str(),
                "queued" | "running" | "completed" | "failed"
            ) {
                oracle.record_committed_merge_batch(wf_host, &batch.id, &batch.project_id);
                if seen_delivery_batches.insert(batch.id.clone()) {
                    world.hit("chaos.delivery_batch_entered");
                }
            }
        }
        for card in &snap.cards {
            if !card.active() {
                archived_cards.insert(canban_types::qualify_host_id(wf_host, &card.id));
            }
        }
    }
    if let Ok(events) = srv.events() {
        for ev in &events {
            if matches!(
                ev.kind.as_str(),
                "review.merged" | "review.batch_test_failed" | "review.merge_conflict"
            ) && let Some(bid) = ev.data["batch_id"].as_str()
                && seen_delivery_batches.insert(bid.to_owned())
            {
                world.hit("chaos.delivery_batch_entered");
            }
        }
    }
}

fn pick_worktree_card(
    world: &SimWorld,
    wf_host: &str,
    wf_cards: &[&TrackedCard],
    pick: usize,
) -> Option<(String, String, String)> {
    let snap = world.server(wf_host)?.snapshot().ok()?;
    let eligible: Vec<(String, String, String)> = wf_cards
        .iter()
        .filter_map(|tc| {
            let raw = unqualified_entity_id(&tc.cid);
            let card = snap.cards.iter().find(|c| c.id == raw && c.active())?;
            let wt = card.worktree.as_deref()?;
            if Path::new(wt).is_dir() {
                Some((tc.pid.clone(), tc.cid.clone(), wt.to_owned()))
            } else {
                None
            }
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }
    Some(eligible[pick % eligible.len()].clone())
}

fn server_key(host: &str) -> &str {
    if host == "local" {
        "local-server"
    } else {
        host
    }
}

fn strip_host_id(id: &str) -> String {
    canban_types::split_qualified_host_id(id)
        .map(|(_, r)| r.to_owned())
        .unwrap_or_else(|| id.to_owned())
}

#[derive(Clone, Debug)]
struct TrackedCard {
    host: String,
    pid: String,
    cid: String,
    creator: &'static str,
    shared: bool,
}

fn pick_active_card(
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

fn lookup_card_rev(world: &SimWorld, qualified_cid: &str) -> u64 {
    lookup_card_rev_on(world, PRIMARY_CLIENT, qualified_cid)
}

fn lookup_card_rev_on(world: &SimWorld, client_id: &str, qualified_cid: &str) -> u64 {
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

/// Pairs (or re-pairs in-place) `remote_host` on `"ui-client"` using a fresh single-use
/// `device.invite.create` code and returns the server-side `device_id` matching `"ui-client"`'s
/// Noise public key.
fn pair_host_on_primary_client(world: &mut SimWorld, remote_host: &str) -> Result<String> {
    let client_fp = world.client_keypair(PRIMARY_CLIENT)?.fingerprint();

    // [B-ADMIN] Server-side host pairing invite creation.
    let invite = world.server_call(
        remote_host,
        "device.invite.create",
        json!({ "ttl_secs": 300 }),
    )?;
    let code = invite["code"]
        .as_str()
        .context("device.invite.create missing code")?
        .to_owned();
    let server_pubkey = invite["server_pubkey"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| world.servers[remote_host].server_pubkey());
    let host_owned = remote_host.to_owned();
    let addr = format!("{remote_host}:{SIM_PORT}");
    let _summary = world.client_run_on(PRIMARY_CLIENT, 30_000, move |client| async move {
        client
            .add_host_with_pairing_code_async(
                SavedHost {
                    id: host_owned.clone(),
                    name: host_owned,
                    transport: HostTransport::Tcp {
                        addr,
                        server_pubkey,
                        tailscale_auth: false,
                    },
                    ssh_target: None,
                    server_id: None,
                    enabled: true,
                    added_at: 0,
                },
                Some(code),
            )
            .await
    })?;

    // [B-ADMIN] Server-side host device list verification for paired fingerprint.
    let after = world.server_call(remote_host, "device.list", json!({}))?;
    let dev_id = after["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["pubkey_fingerprint"].as_str() == Some(client_fp.as_str()))
        .and_then(|d| d["id"].as_str().map(str::to_owned))
        .with_context(|| {
            format!(
                "No paired device matching client fingerprint {client_fp} found on {remote_host}"
            )
        })?;
    Ok(dev_id)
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

/// Formats a concise human-readable profile descriptor for a chaos `seed`, combining its
/// deterministic Swarm sub-profile with topology and durability flags.
pub fn profile_name(seed: u64) -> String {
    let profile = ChaosProfile::from_seed(seed);
    let mut tags = vec![if profile.desktop_local {
        "desktop"
    } else {
        "mobile"
    }];
    if profile.framed_local_transport {
        tags.push("framed_local");
    }
    if profile.full_durability {
        tags.push("full_durability");
    }
    format!("{} ({})", profile.sub_profile.snake_name(), tags.join(", "))
}

/// Extracts a stable error-class fingerprint prefix from a failure message so `shrink_ops`
/// preserves the original failure class instead of drifting onto an unrelated error when deleting
/// ops, while still matching when dynamic IDs, revisions, or counts shift across shrunk traces.
pub fn error_class_fingerprint(err: &str) -> String {
    fn strip_leading_brackets(mut s: &str) -> &str {
        loop {
            let trimmed = s.trim_start();
            if let Some(rest) = trimmed.strip_prefix('[')
                && let Some(end) = rest.find(']')
            {
                s = &rest[end + 1..];
            } else {
                return trimmed;
            }
        }
    }

    fn normalize_segment(seg: &str) -> String {
        let stripped = strip_leading_brackets(seg);
        let before_paren = stripped.split('(').next().unwrap_or(stripped).trim();
        let mut out = Vec::new();
        for tok in before_paren.split_whitespace() {
            if tok.starts_with('\'') && tok.ends_with('\'')
                || tok.starts_with('"') && tok.ends_with('"')
            {
                out.push("_");
            } else if tok.chars().any(|c| c.is_ascii_digit()) {
                out.push("#");
            } else {
                out.push(tok);
            }
        }
        out.join(" ")
    }

    let first_line = err
        .lines()
        .find_map(|line| line.trim().strip_prefix("Reason:").map(str::trim))
        .filter(|line| !line.is_empty())
        .unwrap_or_else(|| err.lines().next().unwrap_or(err).trim());
    let mut parts = first_line.split(": ");
    let first = parts.next().map(normalize_segment).unwrap_or_default();
    if let Some(second_raw) = parts.next() {
        let second = normalize_segment(second_raw);
        if !second.is_empty() {
            return format!("{first}: {second}");
        }
    }
    first
}

/// Generic deterministic shrinker (prefix binary search + bounded ddmin deletion).
/// Pins the original failure's error-class fingerprint so shrinking cannot drift onto a
/// different failure class.
pub fn shrink_ops<T: Clone, F>(
    ops: Vec<T>,
    initial_error: String,
    max_attempts: usize,
    mut reproduces: F,
) -> (Vec<T>, usize, String)
where
    F: FnMut(&[T]) -> Option<String>,
{
    let mut best = ops;
    let mut best_err = initial_error;
    let target_fp = error_class_fingerprint(&best_err);
    let mut attempts = 0usize;

    // 1. Prefix binary search: find shortest failing prefix `best[..hi]` preserving failure class.
    if !best.is_empty() && attempts < max_attempts {
        let mut lo = 0usize;
        let mut hi = best.len();
        while lo < hi && attempts < max_attempts {
            let mid = lo + (hi - lo) / 2;
            attempts += 1;
            if let Some(err) = reproduces(&best[..mid])
                && error_class_fingerprint(&err) == target_fp
            {
                hi = mid;
                best_err = err;
            } else {
                lo = mid + 1;
            }
        }
        best.truncate(hi);
    }

    // 2. Bounded ddmin: remove chunks of size `granularity` from `best`, halving down to 1.
    let mut chunk = (best.len() / 2).max(1);
    while !best.is_empty() && attempts < max_attempts {
        let mut progressed = false;
        let mut start = 0usize;
        while start < best.len() && attempts < max_attempts {
            let end = (start + chunk).min(best.len());
            let mut candidate = Vec::with_capacity(best.len() - (end - start));
            candidate.extend_from_slice(&best[..start]);
            candidate.extend_from_slice(&best[end..]);
            attempts += 1;
            if let Some(err) = reproduces(&candidate)
                && error_class_fingerprint(&err) == target_fp
            {
                best = candidate;
                best_err = err;
                progressed = true;
            } else {
                start = end;
            }
        }
        if chunk == 1 {
            if !progressed {
                break;
            }
        } else {
            chunk = (chunk / 2).max(1);
        }
    }

    (best, attempts, best_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_profiles_cycle_deterministically_and_preserve_shrink_profile() {
        let seen: BTreeSet<&str> = (0..6u64)
            .map(|s| ChaosProfile::from_seed(s).sub_profile.snake_name())
            .collect();
        assert_eq!(seen.len(), 6);
        for (idx, expected) in ChaosSubProfile::ALL.iter().enumerate() {
            let (prof, ops) = generate_ops(idx as u64, 15);
            assert_eq!(prof.sub_profile, *expected);
            assert_eq!(ops.len(), 15);
            // Replay of `generate_ops` yields identical profile and ops.
            let (prof2, ops2) = generate_ops(idx as u64, 15);
            assert_eq!(prof2.sub_profile, prof.sub_profile);
            assert_eq!(ops2, ops);
        }
    }

    #[test]
    fn shrink_ops_pins_error_class_fingerprint_and_prevents_drift() {
        // Ops 0..10 fail with the target error iff op 3 and op 8 are present,
        // while any subset containing op 1 without op 3 fails with a DIFFERENT error class.
        let ops: Vec<usize> = (0..10).collect();
        let initial_err =
            "[primary][remote-a] RYW VIOLATION: Card c99 regressed to rev 2 < 5".to_owned();
        let (minimized, _attempts, final_err) = shrink_ops(ops, initial_err, 64, |cand| {
            if cand.contains(&3) && cand.contains(&8) {
                Some(format!(
                    "[primary][remote-b] RYW VIOLATION: Card c{} regressed to rev 1 < 3",
                    cand.len()
                ))
            } else if cand.contains(&1) {
                Some("[local-server] DURABILITY VIOLATION: committed Card c1 vanished!".into())
            } else {
                None
            }
        });
        assert_eq!(
            minimized,
            vec![3, 8],
            "shrink_ops must not drift onto the shorter unrelated DURABILITY VIOLATION on [1]"
        );
        assert!(
            final_err.contains("RYW VIOLATION"),
            "final error must retain pinned class, got: {final_err}"
        );

        let formatted = "=== CANBAN DST FAILURE ===\nScenario: chaos\nSeed: 42\nDigest: 0x0123456789abcdef\nReason: [primary] RYW VIOLATION: Card c99 regressed to rev 2 < 5\n";
        assert_eq!(
            error_class_fingerprint(formatted),
            "RYW VIOLATION: Card # regressed to rev # < #"
        );
        assert!(profile_name(0).starts_with("delivery_and_storage ("));
    }
}
