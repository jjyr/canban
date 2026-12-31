//! Universal Invariant Oracle checking data correctness, durability, SQLite integrity,
//! workflow/Herdr safety, UI projection fidelity, ACP/channel protocol invariants, and
//! canonical state digests across all Canban DST domains.
//!
//! Decomposed by domain ownership into cohesive sub-oracles:
//! - [`SyncDurabilityOracle`] (`sync_durability.rs`): RYW, monotonicity, durability, outbox, SQLite, ranks.
//! - [`UiProjectionOracle`] (`ui_projection.rs`): shadow `CommittedWrites`, `SnapshotIndex`, overview, quick-merge, host epochs.
//! - [`RuntimeWorkflowOracle`] (`runtime_workflow.rs`): Herdr, scheduler slots, GitHub polling, workflows, reboot, timeline parity.
//! - `convergence.rs`: multi-host/client/WebUI convergence and canonical state digesting.
//! - `acp_channels.rs`: ACP payload, Telegram HTML, and channel protocol invariants.

mod acp_channels;
mod convergence;
mod runtime_workflow;
mod sync_durability;
mod ui_projection;

pub use acp_channels::{
    check_acp_payload_invariants, check_channel_protocol_invariants, validate_telegram_html,
};
pub use convergence::{
    OnlineClientRywTracker, assert_host_converged, assert_webui_snapshot_converged,
    canonical_state_digest,
};
pub use runtime_workflow::{
    RuntimeWorkflowOracle, assert_task_timeline_events_parity, check_task_timeline_parity,
};
pub use sync_durability::{
    CommittedCardExpectation, CommittedNoteExpectation, CommittedWorkflowRunExpectation,
    RequestKeyAttempt, SyncDurabilityOracle,
};
pub use ui_projection::UiProjectionOracle;

use anyhow::{Context, Result, bail, ensure};
use canban_types::{Card, EnvEntryMeta, Snapshot};
use rusqlite::{Connection, OpenFlags};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    rc::Rc,
};

use crate::world::SimWorld;

/// Deterministic virtual latency sample recorded for an interactive RPC under DST.
#[derive(Clone, Debug)]
pub struct InteractiveOpTiming {
    pub method: String,
    pub host: String,
    pub elapsed_ms: u64,
    pub budget_ms: u64,
}

/// Oracle enforcing deterministic virtual latency budgets for interactive operations
/// (non-blocking async receipts) across randomized chaos runs.
#[derive(Default, Debug)]
pub struct InteractiveLatencyBudgetOracle {
    pub samples: Vec<InteractiveOpTiming>,
    pub max_observed_ms: BTreeMap<String, u64>,
}

impl InteractiveLatencyBudgetOracle {
    pub fn record(
        &mut self,
        world: &SimWorld,
        method: &str,
        host: &str,
        elapsed_ms: u64,
        budget_ms: u64,
    ) -> Result<()> {
        ensure!(
            elapsed_ms <= budget_ms,
            "INTERACTIVE LATENCY BUDGET VIOLATION: {method} on host '{host}' took {elapsed_ms}ms > budget {budget_ms}ms (expected fast non-blocking async receipt)"
        );
        self.samples.push(InteractiveOpTiming {
            method: method.to_owned(),
            host: host.to_owned(),
            elapsed_ms,
            budget_ms,
        });
        self.max_observed_ms
            .entry(method.to_owned())
            .and_modify(|cur| *cur = (*cur).max(elapsed_ms))
            .or_insert(elapsed_ms);
        world.hit("oracle.interactive_latency_budget_checked");
        world.hit(&format!("oracle.latency_budget.{method}"));
        Ok(())
    }

    pub fn verify_all(&self, world: &SimWorld) -> Result<()> {
        for s in &self.samples {
            ensure!(
                s.elapsed_ms <= s.budget_ms,
                "INTERACTIVE LATENCY BUDGET VIOLATION (quiescence audit): {} on '{}' took {}ms > budget {}ms",
                s.method,
                s.host,
                s.elapsed_ms,
                s.budget_ms
            );
        }
        if !self.samples.is_empty() {
            world.hit("oracle.interactive_latency_budget_verified");
        }
        Ok(())
    }
}

/// Coordinates all domain-owned invariant sub-oracles across simulation steps and quiescence.
///
/// Tracks historical observations across simulation steps to detect regressions
/// (e.g., revision rollback, `CardRead` regression, lost durable writes, resurrected read
/// notifications, plaintext secret leaks, UI projection drift, or unsafe idle reclamation).
#[derive(Default)]
pub struct InvariantOracle {
    /// Sync monotonicity, RYW, archive-epoch, at-most-once, durability, outbox, and SQLite invariants.
    pub sync: SyncDurabilityOracle,
    /// Shadow UI projection (`CommittedWrites`, `SnapshotIndex`, overview, quick-merge, host epochs).
    pub ui: UiProjectionOracle,
    /// Herdr runtime parity, scheduler slots, GitHub backoff/polling, workflow, and post-bounce invariants.
    pub runtime: RuntimeWorkflowOracle,
    /// Deterministic virtual latency budget tracker for interactive operations.
    pub interactive_latency: InteractiveLatencyBudgetOracle,
}

impl InvariantOracle {
    pub fn record_interactive_latency(
        &mut self,
        world: &SimWorld,
        method: &str,
        host: &str,
        elapsed_ms: u64,
        budget_ms: u64,
    ) -> Result<()> {
        self.interactive_latency
            .record(world, method, host, elapsed_ms, budget_ms)
    }

    pub fn track_secret(&mut self, secret: impl Into<String>) {
        self.sync.track_secret(secret);
    }

    pub fn tracked_secrets(&self) -> &[String] {
        self.sync.tracked_secrets()
    }

    pub fn outbox_files_scanned(&self) -> usize {
        self.sync.outbox_files_scanned()
    }

    pub fn clear_auth_failed_baseline(&mut self, client_id: &str, host_id: &str) {
        self.sync.clear_auth_failed_baseline(client_id, host_id);
    }

    /// Marks that at least one tracked secret was queued offline, so quiescence MUST verify
    /// that at least one `.outbox.json` file was actually scanned on disk.
    pub fn mark_secret_queued_offline(&mut self) {
        self.sync.mark_secret_queued_offline();
    }

    pub fn allow_failed_mutation(&mut self, mutation_id: impl Into<String>) {
        self.sync.allow_failed_mutation(mutation_id);
    }

    pub fn record_notice_read(&mut self, host_id: &str, notice_id: impl Into<String>) {
        self.sync.record_notice_read(host_id, notice_id);
    }

    /// Registers a Herdr terminal as protected against unsolicited inputs or kills, snapshotting
    /// its current `sent_inputs` count on `host_name`.
    pub fn protect_terminal(
        &mut self,
        world: &SimWorld,
        host_name: &str,
        herdr_addr: impl Into<String>,
    ) {
        self.runtime.protect_terminal(world, host_name, herdr_addr);
    }

    pub fn unprotect_terminal(&mut self, host_name: &str, herdr_addr: &str) {
        self.runtime.unprotect_terminal(host_name, herdr_addr);
    }

    /// Records a committed Card write that must remain durable across server bounces.
    pub fn record_committed_card(
        &mut self,
        host_name: &str,
        card_id: &str,
        project_id: &str,
        revision: u64,
    ) {
        self.sync
            .record_committed_card(host_name, card_id, project_id, revision);
    }

    /// Records a committed Comment body on a Card that must remain durable across bounces.
    pub fn record_committed_comment(
        &mut self,
        host_name: &str,
        card_id: &str,
        body: impl Into<String>,
    ) {
        self.sync.record_committed_comment(host_name, card_id, body);
    }

    /// Records a committed global env entry that must remain durable across bounces.
    pub fn record_committed_env(
        &mut self,
        host_name: &str,
        key: impl Into<String>,
        meta: EnvEntryMeta,
    ) {
        self.sync.record_committed_env(host_name, key, meta);
    }

    /// Removes a committed global env entry after an intentional `env.delete`.
    pub fn remove_committed_env(&mut self, host_name: &str, key: &str) {
        self.sync.remove_committed_env(host_name, key);
    }

    /// Records a committed `WorkflowRun` that must survive crashes/bounces with monotonic `visit`.
    pub fn record_committed_workflow_run(
        &mut self,
        host_name: &str,
        run_id: &str,
        project_id: &str,
        workflow_id: &str,
        visit: u32,
    ) {
        self.sync
            .record_committed_workflow_run(host_name, run_id, project_id, workflow_id, visit);
    }

    /// Records a committed persistent `MergeBatch` that must survive crashes/bounces.
    pub fn record_committed_merge_batch(
        &mut self,
        host_name: &str,
        batch_id: &str,
        project_id: &str,
    ) {
        self.sync
            .record_committed_merge_batch(host_name, batch_id, project_id);
    }

    /// Records a committed `ScheduledRun` that must survive crashes/bounces.
    pub fn record_committed_scheduled_run(
        &mut self,
        host_name: &str,
        run_id: &str,
        project_id: &str,
        rule_id: &str,
    ) {
        self.sync
            .record_committed_scheduled_run(host_name, run_id, project_id, rule_id);
    }

    /// Records a committed Project `Note` that must survive crashes/bounces.
    pub fn record_committed_note(
        &mut self,
        host_name: &str,
        note_id: &str,
        project_id: &str,
        revision: u64,
    ) {
        self.sync
            .record_committed_note(host_name, note_id, project_id, revision);
    }

    /// Clears committed durability expectations belonging to a project intentionally archived via `project.archive`.
    pub fn clear_committed_project(&mut self, host_name: &str, project_id: &str) {
        let removed_cards = self.sync.clear_committed_project(host_name, project_id);
        self.ui.clear_archived_project_cards(&removed_cards);
    }

    /// Resets per-client in-memory shadow UI state when that client process crashes and bounces.
    pub fn reset_ui_shadow_client(&mut self, client_id: &str) {
        self.ui.reset_ui_shadow_client(client_id);
    }

    /// Feeds a real acknowledged write receipt (from an RPC wrapped with `canban_ui::with_ui_projection`)
    /// into the shadow `canban_ui::presenter::CommittedWrites` overlay for `client_id`.
    pub fn record_ui_write_receipt(
        &mut self,
        client_id: &str,
        method: &str,
        host_id: &str,
        receipt: &serde_json::Value,
    ) {
        self.ui
            .record_ui_write_receipt(client_id, method, host_id, receipt);
    }

    /// Returns (or initializes) the shadow `CommittedWrites` overlay for `client_id`.
    pub fn shadow_ui_writes_mut(
        &mut self,
        client_id: &str,
    ) -> &mut canban_ui::presenter::CommittedWrites {
        self.ui.shadow_ui_writes_mut(client_id)
    }

    /// Marks an archived project as restored via `project.restore`.
    pub fn mark_project_restored(&mut self, host_name: &str, project_id: &str) {
        self.sync.mark_project_restored(host_name, project_id);
    }

    /// Records a client-acknowledged or client-observed `Card.revision` floor for Read-Your-Writes
    /// and monotonic-read verification. Fails immediately if `rev` regresses below a previously
    /// observed revision for the same `(client_id, host_id, raw_card_id)`.
    pub fn observe_card_revision(
        &mut self,
        client_id: &str,
        host_id: &str,
        card_id: &str,
        rev: i64,
    ) -> Result<()> {
        self.sync
            .observe_card_revision(client_id, host_id, card_id, rev)
    }

    /// Extracts `(id, revision)` from a mutating card RPC response (`card.create`, `card.update`,
    /// `card.move`, `card.resolve`, `card.reopen`, `card.archive`, `card.restore`,
    /// `card.review.set_status`, `card.review.set_note`, etc.) and updates `min_seen_rev`.
    pub fn observe_write_receipt(
        &mut self,
        client_id: &str,
        host_id: &str,
        receipt: &serde_json::Value,
    ) -> Result<()> {
        self.sync.observe_write_receipt(client_id, host_id, receipt)
    }

    /// Verifies Read-Your-Writes (RYW) and Monotonic Reads across all live clients and servers.
    pub fn check_read_your_writes(&mut self, world: &SimWorld) -> Result<()> {
        self.sync.check_read_your_writes(world)
    }

    /// Mid-step monotonic read check (non-blocking write receipts allowed to still be in flight).
    pub fn check_read_your_writes_step(&mut self, world: &SimWorld) -> Result<()> {
        self.sync.check_read_your_writes_step(world)
    }

    /// Records a mutating RPC `request_key` attempt on `host` (idempotent across retries, dropped
    /// replies, `SQLITE_IOERR`, failpoint crashes, and `bounce_server`).
    pub fn record_request_key_attempt(
        &mut self,
        host: &str,
        request_key: &str,
        kind: &str,
        acknowledged: bool,
    ) {
        self.sync
            .record_request_key_attempt(host, request_key, kind, acknowledged);
    }

    /// Records a mutating RPC `request_key` attempt together with a unique domain effect marker
    /// (e.g., Card title, Comment body, Note title) so `check_at_most_once` also asserts
    /// materialized domain-table multiplicity (`<= 1` before ack, `== 1` after ack).
    pub fn record_request_key_attempt_with_marker(
        &mut self,
        host: &str,
        request_key: &str,
        kind: &str,
        acknowledged: bool,
        effect_marker: impl Into<String>,
    ) {
        self.sync.record_request_key_attempt_with_marker(
            host,
            request_key,
            kind,
            acknowledged,
            effect_marker,
        );
    }

    /// Verifies At-Most-Once execution for every tracked `(host, request_key)` directly against
    /// SQLite `operations` AND materialized domain tables (`cards`, `events`, `project_notes`,
    /// `workflow_runs`) on every live server.
    pub fn check_at_most_once(&self, world: &SimWorld) -> Result<()> {
        self.sync.check_at_most_once(world)
    }

    /// Verifies that every remote host slot currently in `HostConnectionState::AuthFailed`
    /// issues 0 background reconnect attempts (`client_dial_count` and `reconnect_count` stay flat)
    /// while halted.
    pub fn check_auth_failed_zero_dials(&mut self, world: &SimWorld) -> Result<()> {
        self.sync.check_auth_failed_zero_dials(world)
    }

    /// Explicitly asserts that `(client_name, host_id)` is currently in `AuthFailed` (or
    /// `KeyMismatch`) and has performed 0 additional dials and 0 reconnects since the caller's
    /// recorded baseline.
    pub fn assert_auth_failed_zero_dials_for(
        &mut self,
        world: &SimWorld,
        client_name: &str,
        host_id: &str,
        baseline_dials: u64,
        baseline_reconnects: u32,
    ) -> Result<()> {
        self.sync.assert_auth_failed_zero_dials_for(
            world,
            client_name,
            host_id,
            baseline_dials,
            baseline_reconnects,
        )
    }

    /// Snapshots the baseline PR + `reviews` + `comments` request count for a PR once it is
    /// observed closed so subsequent steps can verify it is not re-polled for reviews/comments.
    pub fn record_closed_pr(&mut self, world: &SimWorld, repo: &str, number: u64) {
        self.runtime.record_closed_pr(world, repo, number);
    }

    /// Verifies GitHub API polling safety invariants across every live server host.
    pub fn check_github_polling_invariants(&mut self, world: &SimWorld) -> Result<()> {
        self.runtime.check_github_polling_invariants(world)
    }

    /// Runs invariants that MUST hold at every step (even mid-partition or mid-chaos).
    pub fn check_step_invariants(&mut self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_step_invariants_cached(world, &cache)
    }

    fn check_step_invariants_cached(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        self.runtime.check_github_polling_invariants(world)?;
        self.sync
            .check_server_monotonicity_and_notifications(world, cache)?;
        self.sync
            .check_no_plaintext_secrets_in_outbox(world, cache)?;
        self.ui.check_client_merged_view_invariants(world, cache)?;
        self.runtime
            .check_herdr_runtime_parity_cached(world, cache)?;
        self.runtime.check_workflow_invariants(world, cache)?;
        acp_channels::check_step_invariants_cached(world, cache)?;
        self.runtime.check_snapshot_boundedness(world, cache)?;
        self.sync.check_committed_durability_cached(world, cache)?;
        self.sync.check_column_ranks_ordered_cached(world, cache)?;
        self.ui
            .check_step_projection_invariants_cached(world, cache, &self.sync)?;
        self.sync
            .check_step_ryw_auth_and_wire_cached(world, cache)?;
        Ok(())
    }

    /// Verifies the universal wire-level zero-duplicate transmission oracle (`WireDedupAudit`)
    /// across all `MultiHostClient` and WebUI wire streams, recording coverage when any wire
    /// frames or audited RPCs were observed.
    pub fn check_wire_dedup_invariants(world: &SimWorld) -> Result<()> {
        SyncDurabilityOracle::check_wire_dedup_invariants(world)
    }

    /// Runs convergence, durability, recovery, wire-dedup, and SQLite integrity invariants that
    /// MUST hold once network faults are healed and drained.
    pub fn check_quiescent_invariants(&mut self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_step_invariants_cached(world, &cache)?;
        self.sync
            .check_quiescent_ryw_amo_and_outbox_cached(world, &cache)?;
        convergence::check_client_server_convergence_cached(
            world,
            &cache,
            self.sync.allow_failed_ids(),
            |_| false,
        )?;
        crate::oracle_bots::check_bots_client_server_parity_cached(world, &cache)?;
        RuntimeWorkflowOracle::check_task_timeline_parity_cached(world, &cache)?;
        self.interactive_latency.verify_all(world)?;
        self.ui
            .check_ui_quick_merge_oracle_cached(world, true, &cache)?;
        if self.ui.has_tracked_writes() {
            self.ui
                .check_ui_committed_writes_cached(world, true, &cache, &self.sync)?;
        }
        RuntimeWorkflowOracle::check_no_zombie_replaced_schedules(world, &cache)?;
        crate::oracle_bots::check_bots_quiescent_reboot_invariants_cached(world, &cache)?;
        RuntimeWorkflowOracle::check_quiescent_reboot_invariants_cached(world, &cache)?;
        Self::check_wire_dedup_invariants(world)?;
        SyncDurabilityOracle::check_sqlite_integrity_cached(world, &cache)?;
        RuntimeWorkflowOracle::check_post_bounce_recovery_all(world, &cache)?;
        self.sync.check_resource_leak_gate(world)?;
        world.hit("oracle.quiescent_invariants_checked");
        Ok(())
    }

    /// Alias for end-of-scenario universal invariants (convergence + durability + wire-dedup + SQLite).
    pub fn check_final_invariants(&mut self, world: &SimWorld) -> Result<()> {
        self.check_quiescent_invariants(world)
    }

    /// Verifies that all recorded committed writes (cards, comments, global env, workflow runs,
    /// persistent merge batches, scheduled runs, and notes) remain durable on every live server.
    pub fn check_committed_durability(&self, world: &SimWorld) -> Result<()> {
        self.sync.check_committed_durability(world)
    }

    /// Runs SQLite `PRAGMA foreign_key_check` and `PRAGMA quick_check` read-only on every
    /// simulated server's `canban.sqlite` database.
    pub fn check_sqlite_integrity(world: &SimWorld) -> Result<()> {
        SyncDurabilityOracle::check_sqlite_integrity(world)
    }

    /// Post-bounce startup recovery check on a single server host: asserts zero `AgentRun`s stuck
    /// in `"starting"` and zero `Question`s stuck in `"delivering"`.
    pub fn check_post_bounce_recovery(world: &SimWorld, host_name: &str) -> Result<()> {
        RuntimeWorkflowOracle::check_post_bounce_recovery(world, host_name)
    }

    /// Verifies that a visible Card is completely readable via `MultiHostClient`.
    pub fn assert_card_complete_and_readable(
        world: &mut SimWorld,
        card_id: &str,
        project_id: &str,
    ) -> Result<Card> {
        RuntimeWorkflowOracle::assert_card_complete_and_readable(world, card_id, project_id)
    }

    /// Verifies that a newly created project terminal is immediately placed under its Project
    /// in the pure UI terminal projection.
    pub fn assert_terminal_in_project(
        world: &SimWorld,
        terminal_id: &str,
        expected_project_id: &str,
    ) -> Result<()> {
        RuntimeWorkflowOracle::assert_terminal_in_project(world, terminal_id, expected_project_id)
    }

    /// Verifies that `canban_ui::terminals::fallback_after_close` obeys the 4-tier priority order.
    pub fn assert_close_fallback_priority(
        snapshot: &Snapshot,
        rows: &[canban_ui::terminals::Entry],
        closing: &BTreeSet<String>,
        closed_id: &str,
    ) -> Result<Option<String>> {
        RuntimeWorkflowOracle::assert_close_fallback_priority(snapshot, rows, closing, closed_id)
    }

    /// At quiescence, verifies client `merged_snapshot()` matches every enabled live server.
    pub(crate) fn check_client_server_convergence_with<F>(
        &self,
        world: &SimWorld,
        allow_pending: F,
    ) -> Result<()>
    where
        F: Fn(&canban_types::SyncItemView) -> bool,
    {
        let cache = StepSnapshotCache::capture(world)?;
        convergence::check_client_server_convergence_cached(
            world,
            &cache,
            self.sync.allow_failed_ids(),
            allow_pending,
        )
    }

    /// Shadow UI `CommittedWrites` write-receipt overlay oracle.
    pub fn check_ui_committed_writes(
        &mut self,
        world: &SimWorld,
        at_quiescence: bool,
    ) -> Result<()> {
        self.ui
            .check_ui_committed_writes(world, at_quiescence, &self.sync)
    }

    /// Shadow UI `SnapshotIndex` / `build_card_status` / `LinkLookup` / `KnownTagsIndex` parity oracle.
    pub fn check_ui_index_oracle(&mut self, world: &SimWorld) -> Result<()> {
        self.ui.check_ui_index_oracle(world)
    }

    /// Shadow UI `OverviewSnapshot` (`build_overview` + `overview_badge_counts`) parity oracle.
    pub fn check_ui_overview_oracle(&self, world: &SimWorld) -> Result<()> {
        self.ui.check_ui_overview_oracle(world)
    }

    /// Shadow UI `quick_merge` eligibility & commit-message parity oracle.
    pub fn check_ui_quick_merge_oracle(&self, world: &SimWorld, at_quiescence: bool) -> Result<()> {
        self.ui.check_ui_quick_merge_oracle(world, at_quiescence)
    }

    /// Shadow UI `apply_host_summaries` (`HostSummary.reconnect_count -> host_connect_epochs`) check.
    pub fn check_ui_host_connect_epochs(&mut self, world: &SimWorld) -> Result<()> {
        self.ui.check_ui_host_connect_epochs(world)
    }

    /// Verifies per-column `Card::board_cmp` strict total ordering and non-overflowing ranks.
    pub fn check_column_ranks_ordered(&self, world: &SimWorld) -> Result<()> {
        self.sync.check_column_ranks_ordered(world)
    }
}

type CachedThreadMessages = (Rc<Vec<canban_bots::ChatMessage>>, u64);

/// Per-step read-only cache of every live server's `Snapshot` and every live client's
/// `merged_snapshot`, populated once per `check_step_invariants` / `check_quiescent_invariants`
/// pass so sub-checks share identical immutable snapshots without redundant SQLite reads or
/// snapshot merges/clones.
pub(crate) struct StepSnapshotCache {
    servers: BTreeMap<String, Snapshot>,
    clients: BTreeMap<String, Snapshot>,
    server_homes: BTreeMap<String, std::path::PathBuf>,
    server_json_bytes: std::cell::RefCell<BTreeMap<String, Rc<Vec<u8>>>>,
    server_ro_conns: std::cell::RefCell<BTreeMap<String, Option<Connection>>>,
    thread_messages: std::cell::RefCell<BTreeMap<(String, String), CachedThreadMessages>>,
}

impl StepSnapshotCache {
    pub(crate) fn capture(world: &SimWorld) -> Result<Self> {
        let mut servers = BTreeMap::new();
        let mut server_homes = BTreeMap::new();
        for (host_name, handle) in &world.servers {
            server_homes.insert(host_name.clone(), handle.home.clone());
            if let Some(server) = handle.server() {
                servers.insert(host_name.clone(), server.snapshot()?);
            }
        }
        let mut clients = BTreeMap::new();
        for client_name in world.client_names() {
            clients.insert(
                client_name.clone(),
                world.client_merged_snapshot_on(&client_name)?,
            );
        }
        Ok(Self {
            servers,
            clients,
            server_homes,
            server_json_bytes: std::cell::RefCell::new(BTreeMap::new()),
            server_ro_conns: std::cell::RefCell::new(BTreeMap::new()),
            thread_messages: std::cell::RefCell::new(BTreeMap::new()),
        })
    }

    pub(crate) fn server(&self, host_name: &str) -> Option<&Snapshot> {
        self.servers.get(host_name)
    }

    pub(crate) fn client(&self, client_name: &str) -> Option<&Snapshot> {
        self.clients.get(client_name)
    }

    pub(crate) fn server_snapshot_json(&self, host_name: &str) -> Result<Option<Rc<Vec<u8>>>> {
        if let Some(existing) = self.server_json_bytes.borrow().get(host_name) {
            return Ok(Some(Rc::clone(existing)));
        }
        let Some(snap) = self.servers.get(host_name) else {
            return Ok(None);
        };
        let bytes = Rc::new(
            serde_json::to_vec(snap)
                .with_context(|| format!("[{host_name}] failed to serialize server Snapshot"))?,
        );
        self.server_json_bytes
            .borrow_mut()
            .insert(host_name.to_owned(), Rc::clone(&bytes));
        Ok(Some(bytes))
    }

    pub(crate) fn with_server_ro_conn<T>(
        &self,
        host_name: &str,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<Option<T>> {
        if !self.server_ro_conns.borrow().contains_key(host_name) {
            let conn = if let Some(home) = self.server_homes.get(host_name) {
                let db_path = home.join("canban.sqlite");
                if db_path.exists() {
                    Some(
                        Connection::open_with_flags(
                            &db_path,
                            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                        )
                        .with_context(|| {
                            format!(
                                "[{host_name}] failed to open {} read-only",
                                db_path.display()
                            )
                        })?,
                    )
                } else {
                    None
                }
            } else {
                None
            };
            self.server_ro_conns
                .borrow_mut()
                .insert(host_name.to_owned(), conn);
        }
        let guard = self.server_ro_conns.borrow();
        let Some(conn) = guard.get(host_name).and_then(Option::as_ref) else {
            return Ok(None);
        };
        f(conn).map(Some)
    }

    pub(crate) fn cached_thread_messages(
        &self,
        server: &canban_app_server::AppServer,
        host_name: &str,
        thread_id: &str,
    ) -> Result<(Rc<Vec<canban_bots::ChatMessage>>, u64)> {
        let key = (host_name.to_owned(), thread_id.to_owned());
        if let Some((existing, read_seq)) = self.thread_messages.borrow().get(&key) {
            return Ok((Rc::clone(existing), *read_seq));
        }
        let page = server.call(
            "chat.messages.list",
            serde_json::json!({ "thread_id": thread_id, "limit": 1000 }),
        )?;
        let read_seq = page
            .get("read_cursor")
            .and_then(|v| v.get("last_read_sequence"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let messages: Vec<canban_bots::ChatMessage> = serde_json::from_value(
            page.get("messages")
                .cloned()
                .unwrap_or_else(|| serde_json::json!([])),
        )?;
        let rc = Rc::new(messages);
        self.thread_messages
            .borrow_mut()
            .insert(key, (Rc::clone(&rc), read_seq));
        Ok((rc, read_seq))
    }
}

pub(super) fn strip_host_prefix(id: &str) -> String {
    canban_types::split_qualified_host_id(id)
        .map(|(_, raw)| raw.to_owned())
        .unwrap_or_else(|| id.to_owned())
}

pub(super) fn normalize_client_host_id(host: &str) -> String {
    if host == "local-server" {
        "local".to_owned()
    } else {
        host.to_owned()
    }
}

pub(super) fn normalize_server_host_name(host: &str) -> String {
    if host == "local" {
        "local-server".to_owned()
    } else {
        host.to_owned()
    }
}

pub(super) fn entity_belongs_to_host(snap: &Snapshot, id: &str, host_id: &str) -> bool {
    let target = normalize_client_host_id(host_id);
    if let Some((h, _)) = canban_types::split_qualified_host_id(id) {
        return normalize_client_host_id(h) == target;
    }
    if snap.client.entity_hosts.is_empty() {
        return true;
    }
    snap.client
        .host_for(id)
        .map(|h| normalize_client_host_id(h) == target)
        .unwrap_or(target == "local")
}

/// Deterministic FNV-1a 64-bit hash used for O(delta) outbox content fingerprinting.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn collect_outbox_files_recursive(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_outbox_files_recursive(&path, out);
        } else if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.ends_with(".outbox.json"))
        {
            out.insert(path);
        }
    }
}

type ServerSecretFingerprint = (serde_json::Value, usize, usize, usize, u64, usize);

/// O(delta) online secret-leak scanner for live server snapshots, Herdr terminal inputs,
/// and live client `.outbox.json` files.
///
/// Keyed by deterministic revision/content fingerprints so unchanged snapshots and outboxes
/// skip redundant scans while any transient mid-chaos secret leak is caught immediately.
#[derive(Default)]
pub struct OnlineSecretScanTracker {
    /// `host_name -> (state_revision, cards_len, notes_len, terminals_len, card_rev_sum, secrets_len)`
    server_fingerprints: BTreeMap<String, ServerSecretFingerprint>,
    /// `host_name -> (scanned_herdr_input_count, secrets_len)`
    herdr_scanned: BTreeMap<String, (usize, usize)>,
    /// `outbox_path -> (byte_len, fnv1a_64, secrets_len)`
    outbox_fingerprints: BTreeMap<PathBuf, (usize, u64, usize)>,
}

impl OnlineSecretScanTracker {
    /// Scans newly mutated/observed live server snapshots, newly appended Herdr terminal inputs,
    /// and newly mutated live client `.outbox.json` files for every registered sentinel secret.
    ///
    /// Returns `Ok(true)` only when `!secrets.is_empty()` and at least one delta was scanned.
    pub(crate) fn check_step(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
        secrets: &[String],
        step_label: &str,
    ) -> Result<bool> {
        if secrets.is_empty() {
            return Ok(false);
        }
        let secret_count = secrets.len();
        let mut scanned_any = false;

        for (host_name, handle) in &world.servers {
            if let Some(server) = handle.server()
                && let Some(snap) = cache.server(host_name)
            {
                let rev_sum: u64 = snap
                    .cards
                    .iter()
                    .fold(0u64, |acc, c| acc.wrapping_add(c.revision));
                let fp: ServerSecretFingerprint = (
                    server.state_revision_for_sim(),
                    snap.cards.len(),
                    snap.notes.len(),
                    snap.terminals.len(),
                    rev_sum,
                    secret_count,
                );
                if self.server_fingerprints.get(host_name) != Some(&fp) {
                    if let Some(raw_bytes) = cache.server_snapshot_json(host_name)? {
                        let serialized = std::str::from_utf8(&raw_bytes).with_context(|| {
                            format!(
                                "[{host_name}] serialized server Snapshot JSON was not valid UTF-8"
                            )
                        })?;
                        for secret in secrets {
                            ensure!(
                                !serialized.contains(secret.as_str()),
                                "[{host_name}] ONLINE SECRET LEAK VIOLATION at {step_label}: sentinel secret leaked in server Snapshot JSON"
                            );
                        }
                        scanned_any = true;
                    }
                    self.server_fingerprints.insert(host_name.clone(), fp);
                }
            } else {
                self.server_fingerprints.remove(host_name);
            }

            let sent_inputs = handle.herdr.sent_inputs();
            let (prev_len, prev_secrets) =
                self.herdr_scanned.get(host_name).copied().unwrap_or((0, 0));
            if sent_inputs.len() > prev_len || secret_count != prev_secrets {
                let start = if secret_count != prev_secrets || sent_inputs.len() < prev_len {
                    0
                } else {
                    prev_len
                };
                for send in &sent_inputs[start..] {
                    for secret in secrets {
                        ensure!(
                            !send.text.contains(secret.as_str()),
                            "[{host_name}] ONLINE SECRET LEAK VIOLATION at {step_label}: sentinel secret leaked into Herdr terminal {} input",
                            send.terminal
                        );
                    }
                }
                self.herdr_scanned
                    .insert(host_name.clone(), (sent_inputs.len(), secret_count));
                if !sent_inputs[start..].is_empty() {
                    scanned_any = true;
                }
            }
        }

        let mut outbox_files = BTreeSet::new();
        collect_outbox_files_recursive(&world.client_data_dir, &mut outbox_files);
        for c in world.clients.values() {
            collect_outbox_files_recursive(&c.data_dir, &mut outbox_files);
        }
        for path in outbox_files {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let fp = (bytes.len(), fnv1a_64(&bytes), secret_count);
            if self.outbox_fingerprints.get(&path) != Some(&fp) {
                let raw = String::from_utf8_lossy(&bytes);
                for secret in secrets {
                    ensure!(
                        !raw.contains(secret.as_str()),
                        "ONLINE SECRET LEAK VIOLATION at {step_label}: sentinel secret leaked in client outbox {}",
                        path.display()
                    );
                }
                self.outbox_fingerprints.insert(path, fp);
                scanned_any = true;
            }
        }

        Ok(scanned_any)
    }
}

/// Fast O(delta) online `at_most_once` operation-receipt and side-effect uniqueness checker.
///
/// Verifies on every live server:
/// 1. Zero duplicate `operations.id` (`request_key`) rows and immutable `fingerprint` per
///    `(host_name, request_key)` across steps.
/// 2. Zero duplicate non-empty `reports` `request_key` rows.
/// 3. Zero duplicate materialized entities (`Card`, `Note`, `WorkflowRun`, `TerminalEntry`,
///    `QueuedWorkflowTrigger`, and single-card `CardDelivery.request_key`) in live snapshots.
#[derive(Default)]
pub struct OnlineReceiptUniquenessTracker {
    /// Memoized `host_name -> state_revision_for_sim` so unchanged servers skip redundant SQLite scans.
    server_revisions: BTreeMap<String, serde_json::Value>,
    /// Observed `(host_name, request_key) -> fingerprint` from SQLite `operations`.
    seen_operation_fingerprints: BTreeMap<(String, String), String>,
}

impl OnlineReceiptUniquenessTracker {
    /// Returns `Ok(true)` when at least one live server's receipts/entities were checked.
    pub(crate) fn check_step(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
        step_label: &str,
    ) -> Result<bool> {
        let mut checked_any = false;

        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                self.server_revisions.remove(host_name);
                continue;
            };
            let Some(snap) = cache.server(host_name) else {
                continue;
            };

            // 1. Live snapshot materialized side-effect uniqueness.
            let mut seen_cards = BTreeSet::new();
            let mut seen_single_delivery_keys = BTreeSet::new();
            for card in &snap.cards {
                ensure!(
                    seen_cards.insert(card.id.as_str()),
                    "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate materialized Card ID '{}'",
                    card.id
                );
                if let Some(d) = card.delivery.as_ref()
                    && d.batch_id.is_none()
                    && !d.request_key.trim().is_empty()
                {
                    ensure!(
                        seen_single_delivery_keys.insert(d.request_key.as_str()),
                        "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate single-card delivery request_key '{}' on Card '{}'",
                        d.request_key,
                        card.id
                    );
                }
            }
            let mut seen_notes = BTreeSet::new();
            for note in &snap.notes {
                ensure!(
                    seen_notes.insert(note.id.as_str()),
                    "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate materialized Note ID '{}'",
                    note.id
                );
            }
            let mut seen_runs = BTreeSet::new();
            for run in &snap.workflow_runs {
                ensure!(
                    seen_runs.insert(run.id.as_str()),
                    "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate materialized WorkflowRun ID '{}'",
                    run.id
                );
            }
            let mut seen_terms = BTreeSet::new();
            for term in &snap.terminals {
                ensure!(
                    seen_terms.insert(term.id.as_str()),
                    "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate materialized Terminal ID '{}'",
                    term.id
                );
            }
            let mut seen_qw_threads = BTreeSet::new();
            let mut seen_qw_keys = BTreeSet::new();
            for qw in &snap.queued_workflows {
                ensure!(
                    seen_qw_threads.insert(qw.thread_id.as_str()),
                    "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate queued workflow for thread '{}'",
                    qw.thread_id
                );
                if !qw.request_key.trim().is_empty() {
                    ensure!(
                        seen_qw_keys.insert(qw.request_key.as_str()),
                        "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate queued workflow request_key '{}'",
                        qw.request_key
                    );
                }
            }
            checked_any = true;

            // 2. O(delta) SQLite `operations` and `reports` receipt uniqueness + fingerprint immutability.
            let rev = server.state_revision_for_sim();
            if self.server_revisions.get(host_name) == Some(&rev) {
                continue;
            }
            let seen_ops = &mut self.seen_operation_fingerprints;
            cache.with_server_ro_conn(host_name, |conn| {
                let mut op_stmt =
                    conn.prepare_cached("SELECT id, fingerprint FROM operations ORDER BY id")?;
                let op_rows = op_stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut seen_ids = BTreeSet::new();
                for (req_key, fingerprint) in op_rows {
                    ensure!(
                        seen_ids.insert(req_key.clone()),
                        "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate operations row for request_key='{req_key}'"
                    );
                    let map_key = (host_name.clone(), req_key);
                    if let Some(prev_fp) = seen_ops.get(&map_key) {
                        if prev_fp != &fingerprint {
                            bail!(
                                "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: operations request_key='{}' fingerprint mutated from {:?} to {:?}",
                                map_key.1,
                                prev_fp,
                                fingerprint
                            );
                        }
                    } else {
                        seen_ops.insert(map_key, fingerprint);
                    }
                }

                let mut rep_stmt = conn.prepare_cached(
                    "SELECT json_extract(data, '$.request_key') AS rk, COUNT(*) \
                     FROM reports \
                     WHERE json_extract(data, '$.request_key') IS NOT NULL \
                       AND json_extract(data, '$.request_key') != '' \
                     GROUP BY rk \
                     HAVING COUNT(*) > 1",
                )?;
                let dup_reports = rep_stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if let Some((rk, cnt)) = dup_reports.first() {
                    bail!(
                        "[{host_name}] ONLINE RECEIPT UNIQUENESS VIOLATION at {step_label}: duplicate reports rows ({cnt}) for request_key='{rk}'"
                    );
                }
                Ok(())
            })?;
            self.server_revisions.insert(host_name.clone(), rev);
        }

        Ok(checked_any)
    }
}
