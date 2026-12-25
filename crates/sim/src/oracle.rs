//! Universal Invariant Oracle checking data correctness, durability, SQLite integrity,
//! workflow/Herdr safety, and canonical state digests across all Canban DST domains.
use crate::world::SimWorld;
use anyhow::{Context, Result, bail, ensure};
use canban_types::{
    Card, Clock, DeliveryMode, EnvEntryMeta, ExecutionTrigger, HostConnectionState, HostSummary,
    HumanGate, Snapshot, SyncItemState, TerminalEntry, WorkflowRun, WorkflowStep,
};
use rusqlite::{Connection, OpenFlags};
use std::{
    cmp::Ordering as CmpOrdering,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    rc::Rc,
    sync::atomic::Ordering,
};

/// Durable expectation recorded after a server/client write commits.
#[derive(Clone, Debug)]
pub struct CommittedCardExpectation {
    pub project_id: String,
    pub min_revision: u64,
}

/// Durable expectation recorded after a `WorkflowRun` commits on a server.
#[derive(Clone, Debug)]
pub struct CommittedWorkflowRunExpectation {
    pub project_id: String,
    pub workflow_id: String,
    pub min_visit: u32,
}

/// Durable expectation recorded after a Project `Note` commits on a server.
#[derive(Clone, Debug)]
pub struct CommittedNoteExpectation {
    pub project_id: String,
    pub min_revision: u64,
}

/// Idempotency intent tracked for a mutating RPC `request_key` (at-most-once model).
#[derive(Clone, Debug)]
pub struct RequestKeyAttempt {
    pub host: String,
    pub request_key: String,
    pub kind: String,
    pub attempts: u64,
    pub acknowledged: bool,
    /// Optional unique domain marker (e.g. Card title, Comment body, Note title) used to assert
    /// `<= 1` (and `== 1` once acknowledged) materialized domain side effects in addition to SQLite `operations`.
    pub effect_marker: Option<String>,
}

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

/// Tracks historical observations across simulation steps to detect regressions
/// (e.g., revision rollback, `CardRead` regression, lost durable writes, resurrected read
/// notifications, plaintext secret leaks, or unsafe idle reclamation).
#[derive(Default)]
pub struct InvariantOracle {
    /// Highest observed `Card.revision` per `(host_name, raw_card_id)`.
    pub max_card_revision: BTreeMap<(String, String), u64>,
    /// Read-Your-Writes / monotonic-read floor per `(client_id, host_id, raw_card_id) -> min_seen_rev`
    /// (includes non-blocking write receipts that converge into client `merged_snapshot` asynchronously).
    pub min_seen_rev: BTreeMap<(String, String, String), i64>,
    /// Monotonic client-rendered snapshot floor per `(client_id, host_id, raw_card_id) -> min_snap_rev`,
    /// tracking the highest `Card.revision` actually observed in `client.merged_snapshot()` so
    /// mid-step checks immediately catch snapshot regressions/disappearances without false-positiving
    /// on in-flight async refreshes after non-blocking write receipts (`card.move`/`card.create`).
    pub min_snapshot_rev: BTreeMap<(String, String, String), i64>,
    /// Highest observed `CardRead.sequence` per `(host_name, raw_card_id)`.
    pub max_card_read_seq: BTreeMap<(String, String), u64>,
    /// Highest observed `WorkflowRun.visit` per `(host_name, raw_run_id)`.
    pub max_workflow_visit: BTreeMap<(String, String), u32>,
    /// Secret plaintext strings generated during the run that must NEVER leak to disk, snapshots, or PTYs.
    pub tracked_secrets: Vec<String>,
    /// Opt-in assertion flag: when true, quiescence requires at least one `.outbox.json` scan.
    pub secrets_queued_offline: bool,
    /// Number of `.outbox.json` files scanned across all checks during this run.
    pub outbox_files_scanned: usize,
    /// Notification IDs explicitly marked read (must never resurrect as unread).
    pub read_notice_ids: BTreeMap<String, BTreeSet<String>>,
    /// Terminals currently marked as protected (viewer active / working / human gate).
    /// Maps `(host_name, herdr_terminal_addr)` -> expected max `sent_inputs` count while protected.
    pub protected_terminals: BTreeMap<(String, String), usize>,
    /// Explicit opt-in mutation IDs allowed to remain in `SyncItemState::Failed` (for intentional failure tests).
    pub allow_failed_ids: BTreeSet<String>,
    /// Committed cards that must never vanish or regress below `min_revision` across restarts.
    pub committed_cards: BTreeMap<(String, String), CommittedCardExpectation>,
    /// Committed comment bodies per `(host_name, raw_card_id)` that must survive restarts.
    pub committed_comments: BTreeMap<(String, String), BTreeSet<String>>,
    /// Committed global env entries per `(host_name, key)` that must survive restarts.
    pub committed_env: BTreeMap<(String, String), EnvEntryMeta>,
    /// Committed `WorkflowRun`s that must survive crashes/bounces with monotonic `visit`.
    pub committed_workflow_runs: BTreeMap<(String, String), CommittedWorkflowRunExpectation>,
    /// Committed persistent `MergeBatch`es per `(host_name, raw_batch_id)` -> `raw_project_id`.
    pub committed_merge_batches: BTreeMap<(String, String), String>,
    /// Committed `ScheduledRun`s per `(host_name, raw_run_id)` -> `(raw_project_id, rule_id)`.
    pub committed_scheduled_runs: BTreeMap<(String, String), (String, String)>,
    /// Committed Project `Note`s per `(host_name, raw_note_id)` that must survive restarts.
    pub committed_notes: BTreeMap<(String, String), CommittedNoteExpectation>,
    /// Tracked `request_key` mutating RPC intents per `(server_host_name, request_key)`.
    pub request_key_attempts: BTreeMap<(String, String), RequestKeyAttempt>,
    /// Baseline `(dial_count, reconnect_count)` observed when a remote host enters `AuthFailed`,
    /// used to verify zero background reconnect dials while halted.
    pub auth_failed_baselines: BTreeMap<(String, String), (u64, u32)>,
    /// Bound `(host_name, terminal_id, attempt_number)` agent runs observed with a verified
    /// slot-releasing status (`"idle" | "done" | "blocked" | "error"`). Once an attempt releases
    /// its scheduler admission slot, the scheduler may legitimately admit new runs up to
    /// `max_agents`; if that same attempt later flips to `"unknown"` (Herdr offline/stale) or
    /// resumes `"working"`/`"closing"`, `active_count_at` counts it to pause *further* admissions
    /// without indicating scheduler over-admission. Keying by `attempt_number` ensures any later
    /// re-admission on the same `TerminalEntry` (`promote_pending` / `continue_assignment`) is
    /// still strictly checked against `max_agents`.
    pub slot_released_terminals: BTreeSet<(String, String, u32)>,
    /// Cardless `(host_name, scheduled_run_id)` runs observed in a slot-releasing `"blocked"`
    /// state. Mirrors `slot_released_terminals` for cardless `ScheduledRun`s (`!creates_card`),
    /// which release their admission slot while `"blocked"` and conservatively recount if Herdr
    /// later reports `"working"` again.
    pub slot_released_scheduled_runs: BTreeSet<(String, String)>,
    /// Observed `(norm_host, raw_card_id) -> raw_project_id` index so `clear_committed_project`
    /// and mid-step archive-epoch transitions can identify every card belonging to an archived
    /// project even if it was only observed via client snapshots.
    pub card_projects: BTreeMap<(String, String), String>,
    /// Projects currently archived on `(norm_host, raw_project_id)` (tracked across temporary
    /// server bounces so stale pre-archive client snapshots never re-seed `min_snapshot_rev`).
    pub archived_projects: BTreeSet<(String, String)>,
    /// Monotonic archive count per `(norm_host, raw_project_id)` incremented on each
    /// `clear_committed_project` call.
    pub archive_epoch: BTreeMap<(String, String), u64>,
    /// Latest archive epoch already observed (as an absent project) by `(client_id, norm_host, raw_project_id)`.
    pub client_seen_archive_epoch: BTreeMap<(String, String, String), u64>,
    /// Shadow per-client real `canban_ui::presenter::CommittedWrites` overlay tracking acknowledged
    /// UI write receipts and asserting monotonic projection + clean quiescence reconciliation.
    pub shadow_ui_writes: BTreeMap<String, canban_ui::presenter::CommittedWrites>,
    /// Monotonic floor per `(client_id, qualified_card_id)` observed in the UI-projected snapshot
    /// or recorded from an acknowledged UI write receipt.
    pub shadow_ui_card_rev: BTreeMap<(String, String), u64>,
    /// Per-client cached `Rc<SnapshotIndex>` verifying `SnapshotIndex::reuse_or_build` generation
    /// reuse vs rebuild parity against raw `merged_snapshot`.
    pub shadow_ui_index: BTreeMap<String, Rc<canban_ui::index::SnapshotIndex>>,
    /// Per-client `(prev_summaries, host_connect_epochs)` verifying `apply_host_summaries`.
    pub shadow_ui_hosts: BTreeMap<String, (Vec<HostSummary>, BTreeMap<String, u64>)>,
    /// Total real acknowledged write receipts fed into `shadow_ui_writes`.
    pub shadow_ui_receipt_count: u64,
    /// Observed `(blocked_until_ms, host_request_count)` per server host while GitHub
    /// `RateLimitState` is actively backing off, verifying zero requests during backoff.
    pub gh_blocked_baseline: BTreeMap<String, (u64, u64)>,
    /// Observed `(repo, pr_number) -> baseline reviews+comments request count` after a PR
    /// is observed closed, verifying closed PRs are never repeatedly polled for reviews/comments.
    pub gh_closed_pr_baselines: BTreeMap<(String, u64), u64>,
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
        self.tracked_secrets.push(secret.into());
    }

    /// Marks that at least one tracked secret was queued while offline, requiring the recursive
    /// secret scanner to observe at least one `.outbox.json` file before quiescence completes.
    pub fn mark_secret_queued_offline(&mut self) {
        self.secrets_queued_offline = true;
    }

    /// Explicitly allows `mutation_id` to remain `SyncItemState::Failed` at quiescence.
    pub fn allow_failed_mutation(&mut self, mutation_id: impl Into<String>) {
        self.allow_failed_ids.insert(mutation_id.into());
    }

    pub fn record_notice_read(&mut self, host_id: &str, notice_id: impl Into<String>) {
        let raw = strip_host_prefix(&notice_id.into());
        self.read_notice_ids
            .entry(host_id.to_owned())
            .or_default()
            .insert(raw);
    }

    /// Registers a Herdr terminal as protected against unsolicited inputs or kills, snapshotting
    /// its current `sent_inputs` count on `host_name`.
    pub fn protect_terminal(
        &mut self,
        world: &SimWorld,
        host_name: &str,
        herdr_addr: impl Into<String>,
    ) {
        let addr = herdr_addr.into();
        let current_sends = world
            .herdr(host_name)
            .map(|h| {
                h.sent_inputs()
                    .iter()
                    .filter(|s| s.terminal == addr)
                    .count()
            })
            .unwrap_or(0);
        self.protected_terminals
            .insert((host_name.to_owned(), addr), current_sends);
    }

    pub fn unprotect_terminal(&mut self, host_name: &str, herdr_addr: &str) {
        self.protected_terminals
            .remove(&(host_name.to_owned(), herdr_addr.to_owned()));
    }

    /// Records a committed Card write that must remain durable across server bounces.
    pub fn record_committed_card(
        &mut self,
        host_name: &str,
        card_id: &str,
        project_id: &str,
        revision: u64,
    ) {
        let raw_card = strip_host_prefix(card_id);
        let raw_proj = strip_host_prefix(project_id);
        let norm_host = normalize_client_host_id(host_name);
        if !raw_proj.is_empty() {
            self.card_projects
                .insert((norm_host.clone(), raw_card.clone()), raw_proj.clone());
            self.archived_projects
                .remove(&(norm_host, raw_proj.clone()));
        }
        let key = (host_name.to_owned(), raw_card);
        self.committed_cards
            .entry(key)
            .and_modify(|e| {
                e.min_revision = e.min_revision.max(revision);
                if e.project_id.is_empty() {
                    e.project_id = raw_proj.clone();
                }
            })
            .or_insert(CommittedCardExpectation {
                project_id: raw_proj,
                min_revision: revision,
            });
    }

    /// Records a committed comment body that must remain durable across server bounces.
    pub fn record_committed_comment(
        &mut self,
        host_name: &str,
        card_id: &str,
        comment_body: impl Into<String>,
    ) {
        let raw_card = strip_host_prefix(card_id);
        self.committed_comments
            .entry((host_name.to_owned(), raw_card))
            .or_default()
            .insert(comment_body.into());
    }

    /// Records a committed global env entry that must remain durable across server bounces.
    pub fn record_committed_env(
        &mut self,
        host_name: &str,
        key: impl Into<String>,
        meta: EnvEntryMeta,
    ) {
        self.committed_env
            .insert((host_name.to_owned(), key.into()), meta);
    }

    pub fn remove_committed_env(&mut self, host_name: &str, key: &str) {
        self.committed_env
            .remove(&(host_name.to_owned(), key.to_owned()));
    }

    /// Records a committed `WorkflowRun` that must remain durable across server bounces.
    pub fn record_committed_workflow_run(
        &mut self,
        host_name: &str,
        run_id: &str,
        project_id: &str,
        workflow_id: &str,
        visit: u32,
    ) {
        let raw_run = strip_host_prefix(run_id);
        let raw_proj = strip_host_prefix(project_id);
        self.committed_workflow_runs
            .entry((host_name.to_owned(), raw_run))
            .and_modify(|e| {
                e.min_visit = e.min_visit.max(visit);
                if e.project_id.is_empty() {
                    e.project_id = raw_proj.clone();
                }
            })
            .or_insert(CommittedWorkflowRunExpectation {
                project_id: raw_proj,
                workflow_id: workflow_id.to_owned(),
                min_visit: visit,
            });
    }

    /// Records a committed persistent `MergeBatch` that must survive bounces.
    pub fn record_committed_merge_batch(
        &mut self,
        host_name: &str,
        batch_id: &str,
        project_id: &str,
    ) {
        let raw_batch = strip_host_prefix(batch_id);
        let raw_proj = strip_host_prefix(project_id);
        self.committed_merge_batches
            .insert((host_name.to_owned(), raw_batch), raw_proj);
    }

    /// Records a committed `ScheduledRun` that must survive bounces.
    pub fn record_committed_scheduled_run(
        &mut self,
        host_name: &str,
        run_id: &str,
        project_id: &str,
        rule_id: &str,
    ) {
        let raw_run = strip_host_prefix(run_id);
        let raw_proj = strip_host_prefix(project_id);
        self.committed_scheduled_runs.insert(
            (host_name.to_owned(), raw_run),
            (raw_proj, rule_id.to_owned()),
        );
    }

    /// Records a committed Project `Note` that must remain durable across bounces.
    pub fn record_committed_note(
        &mut self,
        host_name: &str,
        note_id: &str,
        project_id: &str,
        revision: u64,
    ) {
        let raw_note = strip_host_prefix(note_id);
        let raw_proj = strip_host_prefix(project_id);
        self.committed_notes
            .entry((host_name.to_owned(), raw_note))
            .and_modify(|e| {
                e.min_revision = e.min_revision.max(revision);
                if e.project_id.is_empty() {
                    e.project_id = raw_proj.clone();
                }
            })
            .or_insert(CommittedNoteExpectation {
                project_id: raw_proj,
                min_revision: revision,
            });
    }

    /// Clears committed durability expectations belonging to a project intentionally archived via `project.archive`.
    pub fn clear_committed_project(&mut self, host_name: &str, project_id: &str) {
        let raw_proj = strip_host_prefix(project_id);
        let norm_host = normalize_client_host_id(host_name);
        let mut removed_cards: BTreeSet<String> = self
            .committed_cards
            .iter()
            .filter(|((h, _), exp)| h == host_name && exp.project_id == raw_proj)
            .map(|((_, cid), _)| cid.clone())
            .collect();
        for ((h, cid), pid) in &self.card_projects {
            if h == &norm_host && pid == &raw_proj {
                removed_cards.insert(cid.clone());
            }
        }
        self.committed_cards
            .retain(|(h, _), exp| !(h == host_name && exp.project_id == raw_proj));
        self.committed_comments
            .retain(|(h, cid), _| !(h == host_name && removed_cards.contains(cid)));
        self.committed_workflow_runs
            .retain(|(h, _), exp| !(h == host_name && exp.project_id == raw_proj));
        self.committed_merge_batches
            .retain(|(h, _), pid| !(h == host_name && *pid == raw_proj));
        self.committed_scheduled_runs
            .retain(|(h, _), (pid, _)| !(h == host_name && *pid == raw_proj));
        self.committed_notes
            .retain(|(h, _), exp| !(h == host_name && exp.project_id == raw_proj));
        self.min_seen_rev
            .retain(|(_, h, cid), _| !(h == &norm_host && removed_cards.contains(cid)));
        self.min_snapshot_rev
            .retain(|(_, h, cid), _| !(h == &norm_host && removed_cards.contains(cid)));
        self.shadow_ui_card_rev.retain(|(_, q_cid), _| {
            let raw = strip_host_prefix(q_cid);
            !removed_cards.contains(&raw)
        });
        let proj_key = (norm_host, raw_proj);
        self.archived_projects.insert(proj_key.clone());
        let epoch = self.archive_epoch.entry(proj_key).or_insert(0);
        *epoch = epoch.saturating_add(1);
    }

    /// Resets per-client in-memory shadow UI state when that client process crashes and bounces.
    pub fn reset_ui_shadow_client(&mut self, client_id: &str) {
        self.shadow_ui_writes.remove(client_id);
        self.shadow_ui_index.remove(client_id);
        self.shadow_ui_hosts.remove(client_id);
        self.shadow_ui_card_rev.retain(|(c, _), _| c != client_id);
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
        let norm_host = normalize_client_host_id(host_id);
        self.shadow_ui_writes
            .entry(client_id.to_owned())
            .or_default()
            .record(method, receipt, &norm_host);
        self.shadow_ui_receipt_count = self.shadow_ui_receipt_count.saturating_add(1);

        if method == "card.remove" && receipt["removed"] == true {
            if let Some(cid) = receipt["card_id"].as_str() {
                self.shadow_ui_card_rev
                    .remove(&(client_id.to_owned(), cid.to_owned()));
            }
            return;
        }
        let card_id = receipt
            .get("card_record")
            .and_then(|v| v.get("id"))
            .or_else(|| receipt.get("card_id"))
            .or_else(|| {
                matches!(
                    method,
                    "card.create"
                        | "card.update"
                        | "card.move"
                        | "card.archive"
                        | "card.restore"
                        | "card.resolve"
                        | "card.reopen"
                        | "card.hold_auto_merge"
                        | "worktree.promote"
                )
                .then(|| receipt.get("id"))
                .flatten()
            })
            .and_then(serde_json::Value::as_str);
        let rev = receipt
            .get("card_record")
            .and_then(|v| v.get("revision"))
            .or_else(|| receipt.get("card_revision"))
            .or_else(|| {
                matches!(
                    method,
                    "card.create"
                        | "card.update"
                        | "card.move"
                        | "card.archive"
                        | "card.restore"
                        | "card.resolve"
                        | "card.reopen"
                        | "card.hold_auto_merge"
                        | "worktree.promote"
                        | "comment.delete"
                )
                .then(|| receipt.get("revision"))
                .flatten()
            })
            .and_then(serde_json::Value::as_u64);
        if let (Some(cid), Some(r)) = (card_id, rev) {
            self.shadow_ui_card_rev
                .entry((client_id.to_owned(), cid.to_owned()))
                .and_modify(|cur| *cur = (*cur).max(r))
                .or_insert(r);
        }
    }

    /// Marks an archived project as restored via `project.restore`.
    pub fn mark_project_restored(&mut self, host_name: &str, project_id: &str) {
        let norm_host = normalize_client_host_id(host_name);
        let raw_proj = strip_host_prefix(project_id);
        self.archived_projects.remove(&(norm_host, raw_proj));
    }

    /// Records an observed `Card.revision` for `(client, host, card_id)` and immediately fails
    /// on any monotonic-read regression (`rev < prev`).
    pub fn observe_card_revision(
        &mut self,
        client: &str,
        host: &str,
        card_id: &str,
        rev: i64,
    ) -> Result<()> {
        let norm_host = normalize_client_host_id(host);
        let raw_card = strip_host_prefix(card_id);
        let key = (client.to_owned(), norm_host.clone(), raw_card.clone());
        if let Some(&prev) = self.min_seen_rev.get(&key) {
            ensure!(
                rev >= prev,
                "[{client}][{norm_host}] MONOTONIC READ / RYW VIOLATION: Card {raw_card} revision regressed from {prev} to {rev}"
            );
            if rev > prev {
                self.min_seen_rev.insert(key, rev);
            }
        } else {
            self.min_seen_rev.insert(key, rev);
        }
        Ok(())
    }

    /// Extracts a card ID and revision from an RPC write receipt (top-level `id`/`card_id` +
    /// `revision`, or nested `card`/`card_record`) and records it in the Read-Your-Writes model.
    pub fn observe_write_receipt(
        &mut self,
        client: &str,
        host: &str,
        receipt: &serde_json::Value,
    ) -> Result<()> {
        let candidate_obj = receipt
            .get("card")
            .filter(|v| v.is_object())
            .or_else(|| receipt.get("card_record").filter(|v| v.is_object()))
            .unwrap_or(receipt);
        let card_id = candidate_obj
            .get("id")
            .or_else(|| candidate_obj.get("card_id"))
            .or_else(|| receipt.get("card_id"))
            .or_else(|| receipt.get("id"))
            .and_then(serde_json::Value::as_str);
        let rev = candidate_obj
            .get("revision")
            .or_else(|| receipt.get("revision"))
            .and_then(serde_json::Value::as_i64);
        if let (Some(cid), Some(r)) = (card_id, rev) {
            self.observe_card_revision(client, host, cid, r)?;
        }
        Ok(())
    }

    /// Verifies Read-Your-Writes and monotonic-read invariants across every live simulated client
    /// `merged_snapshot` and every live server `snapshot`.
    ///
    /// At quiescence (`enforce_receipt_catchup = true`), every client's `merged_snapshot` must
    /// also reflect every previously acknowledged write receipt (`min_seen_rev`). Mid-step
    /// (`check_read_your_writes_step`), client snapshots are checked monotonically against
    /// `min_snapshot_rev` while authoritative live servers are immediately checked against all
    /// receipts in `min_seen_rev`, avoiding false positives while non-blocking remote write
    /// refreshes (`wake_host`) are still in-flight over lossy/laggy links.
    pub fn check_read_your_writes(&mut self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_read_your_writes_inner(world, true, &cache)
    }

    /// Step-level RYW / monotonic-read check safe to run after every chaos op even while
    /// non-blocking remote mutation refreshes are still in-flight.
    pub fn check_read_your_writes_step(&mut self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_read_your_writes_inner(world, false, &cache)
    }

    fn check_read_your_writes_inner(
        &mut self,
        world: &SimWorld,
        enforce_receipt_catchup: bool,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        world.hit("oracle.read_your_writes_checked");

        // Snapshot every live authoritative server once so client scans and server checks observe
        // a consistent ground truth (including whether a card's project is currently archived).
        let mut live_servers: BTreeMap<String, (String, &Snapshot)> = BTreeMap::new();
        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let norm_host = normalize_client_host_id(host_name);
            for card in &snap.cards {
                if !card.project_id.is_empty() {
                    self.card_projects.insert(
                        (norm_host.clone(), card.id.clone()),
                        card.project_id.clone(),
                    );
                }
            }
            live_servers.insert(norm_host, (host_name.clone(), snap));
        }

        // 1. Scan every live client's merged_snapshot for monotonic Card revisions and RYW visibility.
        for client_name in world.client_names() {
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let summaries = world.client_host_summaries_on(&client_name);
            let sync_items = world.client_sync_items_on(&client_name);

            let conflict_cards: BTreeSet<(String, String)> = sync_items
                .iter()
                .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
                .map(|it| {
                    (
                        normalize_client_host_id(&it.host_id),
                        strip_host_prefix(&it.card_id),
                    )
                })
                .collect();

            let mut client_projects: BTreeSet<(String, String)> = BTreeSet::new();
            for proj in &merged.projects {
                let host_id = merged
                    .entity_hosts
                    .get(&proj.id)
                    .map(String::as_str)
                    .or_else(|| canban_types::split_qualified_host_id(&proj.id).map(|(h, _)| h))
                    .unwrap_or("local");
                let norm_host = normalize_client_host_id(host_id);
                let raw_pid = strip_host_prefix(&proj.id);
                client_projects.insert((norm_host, raw_pid));
            }

            let mut client_cards: BTreeMap<(String, String), i64> = BTreeMap::new();
            for card in &merged.cards {
                let host_id = merged
                    .entity_hosts
                    .get(&card.id)
                    .map(String::as_str)
                    .or_else(|| canban_types::split_qualified_host_id(&card.id).map(|(h, _)| h))
                    .unwrap_or("local");
                let norm_host = normalize_client_host_id(host_id);
                let raw_cid = strip_host_prefix(&card.id);
                let raw_pid = strip_host_prefix(&card.project_id);
                let rev = card.revision as i64;
                if !raw_pid.is_empty() {
                    client_projects.insert((norm_host.clone(), raw_pid.clone()));
                    self.card_projects
                        .insert((norm_host.clone(), raw_cid.clone()), raw_pid.clone());
                }
                let project_archived_or_missing = if raw_pid.is_empty() {
                    false
                } else if let Some((_, srv_snap)) = live_servers.get(&norm_host) {
                    if srv_snap.projects.iter().any(|p| p.id == raw_pid) {
                        self.archived_projects
                            .remove(&(norm_host.clone(), raw_pid.clone()));
                        false
                    } else {
                        true
                    }
                } else {
                    self.archived_projects
                        .contains(&(norm_host.clone(), raw_pid.clone()))
                };

                let key = (client_name.clone(), norm_host.clone(), raw_cid.clone());
                if project_archived_or_missing {
                    // Do not seed/re-insert cards belonging to a project that is currently archived
                    // (or missing/deleted) on the authoritative server from a client's still-cached
                    // pre-archive `merged_snapshot`. Still catch any revision rollback if tracked.
                    if let Some(&prev_snap) = self.min_snapshot_rev.get(&key) {
                        ensure!(
                            rev >= prev_snap,
                            "[{client_name}][{norm_host}] MONOTONIC READ VIOLATION: Card {raw_cid} merged_snapshot revision regressed from {prev_snap} to {rev}"
                        );
                    }
                } else {
                    if let Some(&prev_snap) = self.min_snapshot_rev.get(&key) {
                        ensure!(
                            rev >= prev_snap,
                            "[{client_name}][{norm_host}] MONOTONIC READ VIOLATION: Card {raw_cid} merged_snapshot revision regressed from {prev_snap} to {rev}"
                        );
                        if rev > prev_snap {
                            self.min_snapshot_rev.insert(key.clone(), rev);
                        }
                    } else {
                        self.min_snapshot_rev.insert(key.clone(), rev);
                    }
                    if enforce_receipt_catchup {
                        self.observe_card_revision(&client_name, &norm_host, &raw_cid, rev)?;
                    } else {
                        self.min_seen_rev
                            .entry(key)
                            .and_modify(|prev| *prev = (*prev).max(rev))
                            .or_insert(rev);
                    }
                }
                client_cards.insert((norm_host, raw_cid), rev);
            }

            // Mid-step only: if a project underwent `project.archive` (epoch > client's seen epoch)
            // and this client's snapshot no longer contains that project (either during the archive
            // window or when a delayed in-flight archive snapshot lands right after `project.restore`),
            // advance the client's seen archive epoch and clear stale pre-archive `min_snapshot_rev`
            // entries for that project so we only require post-restore visibility once the client
            // observes the restored card or at quiescence.
            if !enforce_receipt_catchup {
                for ((arch_host, arch_pid), &epoch) in &self.archive_epoch {
                    if client_projects.contains(&(arch_host.clone(), arch_pid.clone())) {
                        continue;
                    }
                    let ckey = (client_name.clone(), arch_host.clone(), arch_pid.clone());
                    let seen_epoch = self
                        .client_seen_archive_epoch
                        .get(&ckey)
                        .copied()
                        .unwrap_or(0);
                    if seen_epoch < epoch {
                        self.client_seen_archive_epoch.insert(ckey, epoch);
                        let card_projects = &self.card_projects;
                        self.min_snapshot_rev.retain(|(c, h, cid), _| {
                            !(c == &client_name
                                && h == arch_host
                                && card_projects
                                    .get(&(h.clone(), cid.clone()))
                                    .is_some_and(|pid| pid == arch_pid))
                        });
                    }
                }
            }

            // Ensure every card previously observed/written by this client on a connected live host
            // has not disappeared or regressed below its recorded floor.
            let floor_map = if enforce_receipt_catchup {
                &self.min_seen_rev
            } else {
                &self.min_snapshot_rev
            };
            let expected_for_client: Vec<(String, String, i64)> = floor_map
                .iter()
                .filter(|((c, _, _), _)| c == &client_name)
                .map(|((_, h, cid), &min_rev)| (h.clone(), cid.clone(), min_rev))
                .collect();
            for (norm_host, raw_cid, min_rev) in expected_for_client {
                if conflict_cards.contains(&(norm_host.clone(), raw_cid.clone())) {
                    continue;
                }
                if let Some(&seen_rev) = client_cards.get(&(norm_host.clone(), raw_cid.clone())) {
                    ensure!(
                        seen_rev >= min_rev,
                        "[{client_name}][{norm_host}] RYW VIOLATION: Card {raw_cid} regressed to rev {seen_rev} < {min_rev}"
                    );
                    continue;
                }
                let host_connected = if norm_host == "local" {
                    world.server("local-server").is_some()
                } else {
                    summaries
                        .iter()
                        .find(|s| s.id == norm_host)
                        .is_some_and(|s| {
                            matches!(s.connection, HostConnectionState::Connected { .. })
                        })
                };
                if !host_connected {
                    continue;
                }
                if let Some((_, srv_snap)) = live_servers.get(&norm_host)
                    && srv_snap.cards.iter().any(|c| c.id == raw_cid)
                {
                    bail!(
                        "[{client_name}][{norm_host}] RYW VIOLATION: Card {raw_cid} (min_rev={min_rev}) exists on live connected server but vanished from client merged_snapshot"
                    );
                }
            }
        }

        // 2. Scan every live server snapshot to verify authoritative revisions never drop below
        //    any revision previously observed or acknowledged to any client.
        for (norm_host, (host_name, snap)) in &live_servers {
            let srv_revs: BTreeMap<&str, i64> = snap
                .cards
                .iter()
                .map(|c| (c.id.as_str(), c.revision as i64))
                .collect();
            for ((client_name, tracked_host, raw_cid), &min_rev) in &self.min_seen_rev {
                if tracked_host != norm_host {
                    continue;
                }
                if let Some(&srv_rev) = srv_revs.get(raw_cid.as_str()) {
                    ensure!(
                        srv_rev >= min_rev,
                        "[{host_name}] SERVER RYW VIOLATION: Card {raw_cid} server rev {srv_rev} < floor {min_rev} seen by client '{client_name}'"
                    );
                }
            }
        }

        if enforce_receipt_catchup {
            for client_name in world.client_names() {
                for ((arch_host, arch_pid), &epoch) in &self.archive_epoch {
                    self.client_seen_archive_epoch.insert(
                        (client_name.clone(), arch_host.clone(), arch_pid.clone()),
                        epoch,
                    );
                }
            }
        }
        Ok(())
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
        let srv_host = normalize_server_host_name(host);
        self.request_key_attempts
            .entry((srv_host.clone(), request_key.to_owned()))
            .and_modify(|rec| {
                rec.attempts = rec.attempts.saturating_add(1);
                rec.acknowledged |= acknowledged;
                if rec.kind.is_empty() && !kind.is_empty() {
                    rec.kind = kind.to_owned();
                }
            })
            .or_insert_with(|| RequestKeyAttempt {
                host: srv_host,
                request_key: request_key.to_owned(),
                kind: kind.to_owned(),
                attempts: 1,
                acknowledged,
                effect_marker: None,
            });
    }

    /// Records a mutating RPC `request_key` attempt with an optional unique domain marker (such as
    /// a unique Card title or Comment body) so [`Self::check_at_most_once`] also asserts exact
    /// domain-level cardinality in addition to SQLite `operations` deduplication.
    pub fn record_request_key_attempt_with_marker(
        &mut self,
        host: &str,
        request_key: &str,
        kind: &str,
        acknowledged: bool,
        effect_marker: impl Into<String>,
    ) {
        self.record_request_key_attempt(host, request_key, kind, acknowledged);
        let srv_host = normalize_server_host_name(host);
        if let Some(rec) = self
            .request_key_attempts
            .get_mut(&(srv_host, request_key.to_owned()))
        {
            rec.effect_marker = Some(effect_marker.into());
        }
    }

    /// Verifies At-Most-Once (idempotency) invariants for every tracked `request_key`:
    /// `<= 1` SQLite `operations` row and materialized domain effect always, and `== 1` once
    /// the write was acknowledged.
    pub fn check_at_most_once(&self, world: &SimWorld) -> Result<()> {
        world.hit("oracle.at_most_once_checked");
        if self.request_key_attempts.is_empty() {
            return Ok(());
        }

        let mut by_host: BTreeMap<&str, Vec<&RequestKeyAttempt>> = BTreeMap::new();
        for rec in self.request_key_attempts.values() {
            by_host.entry(rec.host.as_str()).or_default().push(rec);
        }

        for (host_name, records) in by_host {
            let Some(handle) = world.servers.get(host_name) else {
                bail!("At-most-once oracle references unknown server host '{host_name}'");
            };
            let db_path = handle.home.join("canban.sqlite");
            if !db_path.exists() {
                continue;
            }
            let conn = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| {
                format!(
                    "[{host_name}] failed to open {} read-only for at-most-once check",
                    db_path.display()
                )
            })?;
            let snap_opt = handle.server().map(|s| s.snapshot()).transpose()?;
            let events_opt = handle.server().map(|s| s.events()).transpose()?;

            for rec in records {
                let mut stmt = conn.prepare("SELECT result FROM operations WHERE id=?1")?;
                let results: Vec<String> = stmt
                    .query_map([rec.request_key.as_str()], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                ensure!(
                    results.len() <= 1,
                    "[{host_name}] AT-MOST-ONCE VIOLATION: request_key={} ({}) has {} operations rows",
                    rec.request_key,
                    rec.kind,
                    results.len()
                );

                // `batch.report` persists its idempotency record in the `reports` table
                // (via `report_keys` unique index on `json_extract(data, '$.request_key')`) rather
                // than `operations`; `execution.report` / `schedule.report` persist in both.
                let report_rows: Vec<String> = if matches!(
                    rec.kind.as_str(),
                    "batch.report" | "execution.report" | "schedule.report"
                ) {
                    let mut rstmt = conn.prepare(
                        "SELECT data FROM reports WHERE json_extract(data, '$.request_key')=?1",
                    )?;
                    let rows = rstmt
                        .query_map([rec.request_key.as_str()], |row| row.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    ensure!(
                        rows.len() <= 1,
                        "[{host_name}] AT-MOST-ONCE VIOLATION: request_key={} ({}) has {} reports rows",
                        rec.request_key,
                        rec.kind,
                        rows.len()
                    );
                    rows
                } else {
                    Vec::new()
                };

                if rec.acknowledged {
                    if rec.kind == "batch.report" {
                        ensure!(
                            report_rows.len() == 1,
                            "[{host_name}] DURABILITY / AT-MOST-ONCE VIOLATION: acknowledged request_key={} ({}) missing from SQLite reports table",
                            rec.request_key,
                            rec.kind
                        );
                    } else {
                        ensure!(
                            results.len() == 1,
                            "[{host_name}] DURABILITY / AT-MOST-ONCE VIOLATION: acknowledged request_key={} ({}) missing from SQLite operations table",
                            rec.request_key,
                            rec.kind
                        );
                        if matches!(rec.kind.as_str(), "execution.report" | "schedule.report") {
                            ensure!(
                                report_rows.len() == 1,
                                "[{host_name}] DURABILITY / AT-MOST-ONCE VIOLATION: acknowledged request_key={} ({}) missing from SQLite reports table",
                                rec.request_key,
                                rec.kind
                            );
                        }
                    }
                }

                let parsed_result: Option<serde_json::Value> = results
                    .first()
                    .and_then(|raw| serde_json::from_str(raw).ok());
                if let Some(snap) = snap_opt.as_ref() {
                    if let Some(res) = parsed_result.as_ref() {
                        match rec.kind.as_str() {
                            "card.create" => {
                                if let Some(cid) = res.get("id").and_then(serde_json::Value::as_str)
                                {
                                    let count = snap.cards.iter().filter(|c| c.id == cid).count();
                                    ensure!(
                                        count == 1,
                                        "[{host_name}] AT-MOST-ONCE VIOLATION: card.create request_key={} expected 1 card {cid}, found {count}",
                                        rec.request_key
                                    );
                                }
                            }
                            "note.create" => {
                                if let Some(nid) = res.get("id").and_then(serde_json::Value::as_str)
                                {
                                    let count = snap.notes.iter().filter(|n| n.id == nid).count();
                                    ensure!(
                                        count == 1,
                                        "[{host_name}] AT-MOST-ONCE VIOLATION: note.create request_key={} expected 1 note {nid}, found {count}",
                                        rec.request_key
                                    );
                                }
                            }
                            "workflow.start" => {
                                if let Some(rid) = res
                                    .get("id")
                                    .or_else(|| res.get("run_id"))
                                    .and_then(serde_json::Value::as_str)
                                {
                                    let count =
                                        snap.workflow_runs.iter().filter(|r| r.id == rid).count();
                                    ensure!(
                                        count == 1,
                                        "[{host_name}] AT-MOST-ONCE VIOLATION: workflow.start request_key={} expected 1 run {rid}, found {count}",
                                        rec.request_key
                                    );
                                }
                            }
                            "terminal.create" | "agent.open" => {
                                if let Some(tid) = res
                                    .get("terminal_id")
                                    .or_else(|| res.get("id"))
                                    .and_then(serde_json::Value::as_str)
                                {
                                    let raw_tid = strip_host_prefix(tid);
                                    let count =
                                        snap.terminals.iter().filter(|t| t.id == raw_tid).count();
                                    ensure!(
                                        count <= 1,
                                        "[{host_name}] AT-MOST-ONCE VIOLATION: {} request_key={} duplicated terminal {raw_tid} ({count} entries)",
                                        rec.kind,
                                        rec.request_key
                                    );
                                }
                            }
                            _ => {}
                        }
                    }

                    if let Some(marker) = rec.effect_marker.as_deref() {
                        let parsed_id = parsed_result
                            .as_ref()
                            .and_then(|r| r.get("id"))
                            .and_then(serde_json::Value::as_str);
                        let materialized_count = match rec.kind.as_str() {
                            "card.create" => snap
                                .cards
                                .iter()
                                .filter(|c| c.title == marker || parsed_id == Some(c.id.as_str()))
                                .count(),
                            "note.create" => snap
                                .notes
                                .iter()
                                .filter(|n| n.title == marker || parsed_id == Some(n.id.as_str()))
                                .count(),
                            "comment.add" => events_opt
                                .as_ref()
                                .map(|evs| {
                                    evs.iter()
                                        .filter(|e| {
                                            e.kind == "comment.created"
                                                && (e.data["body"].as_str() == Some(marker)
                                                    || e.message == marker)
                                        })
                                        .count()
                                })
                                .unwrap_or(0),
                            "terminal.create" | "agent.open" => snap
                                .terminals
                                .iter()
                                .filter(|t| t.name.as_deref() == Some(marker) || t.id == marker)
                                .count(),
                            "batch.report" => report_rows.len(),
                            _ => results.len(),
                        };
                        ensure!(
                            materialized_count <= 1,
                            "[{host_name}] AT-MOST-ONCE VIOLATION: request_key={} ({}) materialized {materialized_count} effects for marker={marker:?}",
                            rec.request_key,
                            rec.kind
                        );
                        if rec.acknowledged {
                            ensure!(
                                materialized_count == 1,
                                "[{host_name}] AT-MOST-ONCE VIOLATION: acknowledged request_key={} ({}) expected 1 effect for marker={marker:?}, found {materialized_count}",
                                rec.request_key,
                                rec.kind
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Verifies that every remote host slot currently in `HostConnectionState::AuthFailed`
    /// issues 0 background reconnect attempts (`client_dial_count` and `reconnect_count` stay flat)
    /// while halted. Records the baseline on first observation and clears it once a host leaves
    /// `AuthFailed` (e.g. after re-pairing).
    pub fn check_auth_failed_zero_dials(&mut self, world: &SimWorld) -> Result<()> {
        world.hit("oracle.auth_failed_zero_dials_checked");
        for client_name in world.client_names() {
            let summaries = world.client_host_summaries_on(&client_name);
            for summary in summaries {
                let key = (client_name.clone(), summary.id.clone());
                if matches!(
                    summary.connection,
                    HostConnectionState::AuthFailed { .. }
                        | HostConnectionState::KeyMismatch { .. }
                ) {
                    ensure!(
                        summary.next_retry_at.is_none(),
                        "[{client_name}][{}] AUTH_FAILED LIVENESS VIOLATION: halted {:?} slot exposed next_retry_at={:?} (must be None)",
                        summary.id,
                        summary.connection,
                        summary.next_retry_at
                    );
                    let cur_dials = world.client_dial_count(&client_name, &summary.id);
                    let cur_reconn = summary.reconnect_count;
                    if let Some(&(base_dials, base_reconn)) = self.auth_failed_baselines.get(&key) {
                        ensure!(
                            cur_dials == base_dials,
                            "[{client_name}][{}] AUTH_FAILED LIVENESS VIOLATION: halted AuthFailed slot issued {} background dial attempts (base={base_dials}, now={cur_dials})",
                            summary.id,
                            cur_dials.saturating_sub(base_dials)
                        );
                        ensure!(
                            cur_reconn == base_reconn,
                            "[{client_name}][{}] AUTH_FAILED LIVENESS VIOLATION: halted AuthFailed slot incremented reconnect_count (base={base_reconn}, now={cur_reconn})",
                            summary.id
                        );
                    } else {
                        self.auth_failed_baselines
                            .insert(key, (cur_dials, cur_reconn));
                    }
                } else {
                    self.auth_failed_baselines.remove(&key);
                }
            }
        }
        Ok(())
    }

    /// Targeted check asserting that `(client_id, host_id)` is currently in `AuthFailed` and issued
    /// 0 new dials and 0 new reconnects relative to `(baseline_dials, baseline_reconnects)`.
    pub fn assert_auth_failed_zero_dials_for(
        &mut self,
        world: &SimWorld,
        client_id: &str,
        host_id: &str,
        baseline_dials: u64,
        baseline_reconnects: u32,
    ) -> Result<()> {
        world.hit("oracle.auth_failed_zero_dials_checked");
        let summary = world
            .client_host_summaries_on(client_id)
            .into_iter()
            .find(|s| s.id == host_id)
            .with_context(|| {
                format!("[{client_id}][{host_id}] missing from client host_summaries")
            })?;
        ensure!(
            matches!(
                summary.connection,
                HostConnectionState::AuthFailed { .. } | HostConnectionState::KeyMismatch { .. }
            ),
            "[{client_id}][{host_id}] expected HostConnectionState::AuthFailed or KeyMismatch, got {:?}",
            summary.connection
        );
        ensure!(
            summary.next_retry_at.is_none(),
            "[{client_id}][{host_id}] halted {:?} slot exposed next_retry_at={:?} (must be None)",
            summary.connection,
            summary.next_retry_at
        );
        let cur_dials = world.client_dial_count(client_id, host_id);
        ensure!(
            cur_dials == baseline_dials,
            "[{client_id}][{host_id}] AuthFailed slot issued {} background dial attempts (base={baseline_dials}, now={cur_dials})",
            cur_dials.saturating_sub(baseline_dials)
        );
        ensure!(
            summary.reconnect_count == baseline_reconnects,
            "[{client_id}][{host_id}] AuthFailed slot incremented reconnect_count (base={baseline_reconnects}, now={})",
            summary.reconnect_count
        );
        self.auth_failed_baselines.insert(
            (client_id.to_owned(), host_id.to_owned()),
            (cur_dials, summary.reconnect_count),
        );
        Ok(())
    }

    /// Snapshots the baseline PR + `reviews` + `comments` request count for a closed PR so
    /// `check_github_polling_invariants` can assert zero repeated background polling.
    pub fn record_closed_pr(&mut self, world: &SimWorld, repo: &str, number: u64) {
        let stats = world.github.stats();
        let baseline = stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}"))
            + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/reviews"))
            + stats.requests_for_path(&format!("/repos/{repo}/issues/{number}/comments"))
            + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/comments"));
        self.gh_closed_pr_baselines
            .insert((repo.to_owned(), number), baseline);
    }

    /// Universal GitHub polling efficiency & rate-limit backoff oracle:
    /// 1. Zero GitHub requests from a host while its `RateLimitState` is actively backing off.
    /// 2. Bounded non-304 and total GitHub requests per simulated minute (catches tight-loop overruns).
    /// 3. Zero repeated `/pulls/{n}` / `reviews` / `comments` polling on tracked closed PRs.
    pub fn check_github_polling_invariants(&mut self, world: &SimWorld) -> Result<()> {
        world.hit("oracle.github_polling_checked");
        let stats = world.github.stats();

        // 1. Rate-limit backoff invariant.
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                self.gh_blocked_baseline.remove(host_name);
                continue;
            };
            let now_ms = server.now_ms();
            if let Some(until) = server.github_rate_limit_blocked_until(now_ms) {
                let cur_reqs = stats.requests_for_host(host_name);
                if let Some(&(prev_until, prev_reqs)) = self.gh_blocked_baseline.get(host_name) {
                    if cur_reqs < prev_reqs {
                        // `reset_stats()` was called; re-anchor baseline cleanly.
                        self.gh_blocked_baseline
                            .insert(host_name.clone(), (until, cur_reqs));
                    } else if now_ms < prev_until {
                        // Still inside the previously observed backoff window: ZERO requests allowed,
                        // even if `until` would have been extended by another 429/403!
                        ensure!(
                            cur_reqs == prev_reqs,
                            "[{host_name}] GITHUB RATE-LIMIT BACKOFF VIOLATION: sent {} request(s) while blocked (now_ms={now_ms} < prev_until={prev_until}, cur_until={until})",
                            cur_reqs - prev_reqs
                        );
                        if until > prev_until {
                            self.gh_blocked_baseline
                                .insert(host_name.clone(), (until, cur_reqs));
                        }
                    } else {
                        self.gh_blocked_baseline
                            .insert(host_name.clone(), (until, cur_reqs));
                    }
                } else {
                    self.gh_blocked_baseline
                        .insert(host_name.clone(), (until, cur_reqs));
                }
            } else {
                self.gh_blocked_baseline.remove(host_name);
            }
        }

        // 2. Request budget / efficiency invariant (catches both non-304 and 304 tight-loop storms).
        let elapsed_mins = world.elapsed_ms() / 60_000;
        let non_304 = stats.non_304_requests();
        let max_non_304 = 150_u64.saturating_add(elapsed_mins.saturating_mul(30));
        ensure!(
            non_304 <= max_non_304,
            "GITHUB REQUEST BUDGET VIOLATION: non-304 requests ({non_304}) exceeded budget ({max_non_304}) over {elapsed_mins} simulated min(s): {:?}",
            stats.requests_by_prefix
        );
        let max_total = 350_u64.saturating_add(elapsed_mins.saturating_mul(30));
        ensure!(
            stats.total_requests <= max_total,
            "GITHUB TOTAL REQUEST BUDGET VIOLATION: total requests ({}) exceeded budget ({max_total}) over {elapsed_mins} simulated min(s): {:?}",
            stats.total_requests,
            stats.requests_by_prefix
        );

        // 3. Closed-PR polling invariant (PR endpoint + reviews/comments).
        for ((repo, number), &baseline) in &self.gh_closed_pr_baselines {
            let cur = stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}"))
                + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/reviews"))
                + stats.requests_for_path(&format!("/repos/{repo}/issues/{number}/comments"))
                + stats.requests_for_path(&format!("/repos/{repo}/pulls/{number}/comments"));
            ensure!(
                cur <= baseline,
                "CLOSED PR POLLING VIOLATION: closed PR {repo}#{number} fetched {} extra PR/reviews/comments request(s) after closure (baseline={baseline}, cur={cur})",
                cur - baseline
            );
        }

        Ok(())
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
        self.check_github_polling_invariants(world)?;
        self.check_server_monotonicity_and_notifications(world, cache)?;
        self.check_no_plaintext_secrets_in_outbox(world, cache)?;
        self.check_client_merged_view_invariants(world, cache)?;
        self.check_herdr_runtime_parity_cached(world, cache)?;
        self.check_workflow_invariants(world, cache)?;
        crate::oracle_bots::check_bots_invariants_cached(world, cache)?;
        check_acp_payload_invariants(world)?;
        check_channel_protocol_invariants(world)?;
        self.check_snapshot_boundedness(world, cache)?;
        self.check_committed_durability_cached(world, cache)?;
        self.check_column_ranks_ordered_cached(world, cache)?;
        self.check_ui_host_connect_epochs(world)?;
        self.check_ui_index_oracle_cached(world, cache)?;
        self.check_ui_overview_oracle_cached(world, cache)?;
        self.check_ui_quick_merge_oracle_cached(world, false, cache)?;
        if !self.shadow_ui_writes.is_empty() || self.shadow_ui_receipt_count > 0 {
            self.check_ui_committed_writes_cached(world, false, cache)?;
        }
        if !self.min_seen_rev.is_empty()
            || !self.min_snapshot_rev.is_empty()
            || !self.archive_epoch.is_empty()
        {
            self.check_read_your_writes_inner(world, false, cache)?;
        }
        if !self.auth_failed_baselines.is_empty()
            || world.client_names().iter().any(|client_name| {
                world.client_host_summaries_on(client_name).iter().any(|s| {
                    matches!(
                        s.connection,
                        HostConnectionState::AuthFailed { .. }
                            | HostConnectionState::KeyMismatch { .. }
                    )
                })
            })
        {
            self.check_auth_failed_zero_dials(world)?;
        }
        world
            .wire_dedup_audit()
            .assert_all_clean()
            .map_err(|msg| anyhow::anyhow!("{msg}"))?;
        Ok(())
    }

    /// Verifies the universal wire-level zero-duplicate transmission oracle (`WireDedupAudit`)
    /// across all `MultiHostClient` and WebUI wire streams, recording coverage when any wire
    /// frames or audited RPCs were observed.
    pub fn check_wire_dedup_invariants(world: &SimWorld) -> Result<()> {
        let audit = world.wire_dedup_audit();
        audit
            .assert_all_clean()
            .map_err(|msg| anyhow::anyhow!("{msg}"))?;
        let summary = audit.summary();
        if summary.chat_delta_frames > 0
            || summary.list_rpc_responses > 0
            || summary.app_state_transfers > 0
            || summary.state_changed_frames > 0
        {
            world.hit("wire_dedup.audit_clean_verified");
        }
        Ok(())
    }

    /// Runs convergence, durability, recovery, wire-dedup, and SQLite integrity invariants that
    /// MUST hold once network faults are healed and drained.
    pub fn check_quiescent_invariants(&mut self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_step_invariants_cached(world, &cache)?;
        if !self.min_seen_rev.is_empty() {
            self.check_read_your_writes_inner(world, true, &cache)?;
        }
        if !self.request_key_attempts.is_empty() {
            self.check_at_most_once(world)?;
        }
        if self.secrets_queued_offline {
            ensure!(
                self.outbox_files_scanned > 0,
                "Secret-leak check coverage violation: secrets were queued offline but 0 .outbox.json files were scanned"
            );
        }
        self.check_outbox_drained(world)?;
        self.check_client_server_convergence_cached(world, &cache, |_| false)?;
        crate::oracle_bots::check_bots_client_server_parity_cached(world, &cache)?;
        Self::check_task_timeline_parity_cached(world, &cache)?;
        self.interactive_latency.verify_all(world)?;
        self.check_ui_quick_merge_oracle_cached(world, true, &cache)?;
        if !self.shadow_ui_writes.is_empty() || self.shadow_ui_receipt_count > 0 {
            self.check_ui_committed_writes_cached(world, true, &cache)?;
        }
        Self::check_no_zombie_replaced_schedules(world, &cache)?;
        crate::oracle_bots::check_bots_quiescent_reboot_invariants_cached(world, &cache)?;
        Self::check_quiescent_reboot_invariants_cached(world, &cache)?;
        Self::check_wire_dedup_invariants(world)?;
        Self::check_sqlite_integrity_cached(world, &cache)?;
        Self::check_post_bounce_recovery_all(world, &cache)?;
        world.hit("oracle.quiescent_invariants_checked");
        Ok(())
    }

    /// Alias for end-of-scenario universal invariants (convergence + durability + wire-dedup + SQLite).
    pub fn check_final_invariants(&mut self, world: &SimWorld) -> Result<()> {
        self.check_quiescent_invariants(world)
    }

    /// Universal quiescence reboot invariants for Herdr terminals and `max_agents` scheduler slots:
    /// 1. Zero `TerminalEntry` with `connection == "connected"` whose `core_id != current_herdr_core_id`.
    /// 2. Zero `max_agents` slot leak (`canban_scheduler::active_count_at == 0`) when no active
    ///    ACP prompt, open permission action, or live Herdr slot PTY exists at quiescence.
    fn check_quiescent_reboot_invariants_cached(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        let mut checked_terminals = false;
        let mut checked_slots = false;
        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let current_core_id = handle.herdr.core_id();
            for term in &snap.terminals {
                if let Some(rt) = term.runtime.as_ref()
                    && rt.connection == "connected"
                    && let Some(cid) = rt.core_id.as_deref()
                    && !cid.is_empty()
                {
                    ensure!(
                        cid == current_core_id,
                        "[{host_name}] STALE CONNECTED TERMINAL AT QUIESCENCE: terminal '{}' has connection='connected' with stale core_id='{}' != current herdr core_id='{}'",
                        term.id,
                        cid,
                        current_core_id
                    );
                }
            }
            checked_terminals = true;

            let active_prompts: usize = handle
                .acp
                .state()
                .lock()
                .unwrap()
                .active_prompts_by_thread
                .values()
                .sum();
            let has_open_permission = snap
                .pending_actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission");
            let live_herdr_addrs: BTreeSet<String> =
                handle.herdr.terminal_addresses().into_iter().collect();
            let has_live_herdr_slot = snap.terminals.iter().any(|t| {
                t.runtime
                    .as_ref()
                    .and_then(|r| r.terminal.as_deref())
                    .is_some_and(|addr| live_herdr_addrs.contains(addr))
                    && (snap.configuration_sessions.iter().any(|s| s.id == t.id)
                        || snap.merge_batches.iter().any(|b| b.id == t.id)
                        || snap
                            .scheduled_runs
                            .iter()
                            .any(|r| r.terminal_id.as_deref() == Some(t.id.as_str())))
            });
            if active_prompts == 0 && !has_open_permission && !has_live_herdr_slot {
                let active_slots = canban_scheduler::active_count_at(snap, handle.clock.now_ms());
                ensure!(
                    active_slots == 0,
                    "[{host_name}] MAX_AGENTS SLOT LEAK AT QUIESCENCE: active_count_at={active_slots} with 0 active ACP prompts, 0 open permissions, and 0 live Herdr slot PTYs (active_acp={}, config_sessions={:?}, merge_batches={:?}, scheduled_runs={:?})",
                    snap.acp_sessions
                        .iter()
                        .filter(|s| s.state.is_active())
                        .count(),
                    snap.configuration_sessions
                        .iter()
                        .map(|s| (&s.id, &s.state))
                        .collect::<Vec<_>>(),
                    snap.merge_batches
                        .iter()
                        .map(|b| (&b.id, &b.state, &b.thread_id))
                        .collect::<Vec<_>>(),
                    snap.scheduled_runs
                        .iter()
                        .map(|r| (&r.id, &r.state, &r.terminal_id))
                        .collect::<Vec<_>>(),
                );
                checked_slots = true;
            }
        }
        if checked_terminals {
            world.hit("oracle.reboot_terminal_core_id_checked");
        }
        if checked_slots {
            world.hit("oracle.reboot_zero_slot_leak_checked");
        }
        Ok(())
    }

    /// Zero-network quiescent Comments & `TimelineEvent` integrity + `ReadCache` parity check:
    /// 1. Asserts every live server's SQLite event journal has zero duplicate `(card_id, id)` or
    ///    `(card_id, sequence)` rows and strictly increasing per-card sequences.
    /// 2. For every client and connected remote host, checks any cached `timeline.list` response
    ///    in `ReadCache` against Server DB for zero duplicate/ghost rows and exact `(id, sequence,
    ///    kind, message)` content parity (and full parity when cache reaches server `highwater`).
    fn check_task_timeline_parity_cached(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        let mut checked_any = false;
        let mut server_events_by_host: BTreeMap<
            String,
            BTreeMap<String, Vec<canban_types::Event>>,
        > = BTreeMap::new();

        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let Ok(all_events) = server.events() else {
                continue;
            };
            let mut by_card: BTreeMap<String, Vec<canban_types::Event>> = BTreeMap::new();
            for ev in all_events {
                if ev.card_id.is_empty() {
                    continue;
                }
                by_card.entry(ev.card_id.clone()).or_default().push(ev);
            }
            for (cid, evs) in &mut by_card {
                evs.sort_by_key(|e| e.sequence);
                let mut seen_ids = BTreeSet::new();
                let mut seen_seqs = BTreeSet::new();
                for (idx, ev) in evs.iter().enumerate() {
                    ensure!(
                        seen_ids.insert(ev.id.as_str()),
                        "[{host_name}][card:{cid}] SERVER TIMELINE DUPLICATE EVENT ID: '{}'",
                        ev.id
                    );
                    ensure!(
                        seen_seqs.insert(ev.sequence),
                        "[{host_name}][card:{cid}] SERVER TIMELINE DUPLICATE SEQUENCE: {}",
                        ev.sequence
                    );
                    if idx > 0 {
                        ensure!(
                            ev.sequence > evs[idx - 1].sequence,
                            "[{host_name}][card:{cid}] SERVER TIMELINE OUT OF ORDER: {} -> {}",
                            evs[idx - 1].sequence,
                            ev.sequence
                        );
                    }
                }
                checked_any = true;
            }
            server_events_by_host.insert(host_name.clone(), by_card);
        }

        for client_name in world.client_names() {
            let Some(client) = world.client_named(&client_name) else {
                continue;
            };
            let Some(merged) = cache.client(&client_name) else {
                continue;
            };
            let summaries = world.client_host_summaries_on(&client_name);
            let sync_items = world.client_sync_items_on(&client_name);
            let conflict_cards: BTreeSet<(String, String)> = sync_items
                .iter()
                .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
                .map(|it| {
                    (
                        normalize_client_host_id(&it.host_id),
                        strip_host_prefix(&it.card_id),
                    )
                })
                .collect();

            for (host_name, by_card) in &server_events_by_host {
                let client_host_id = if host_name == "local-server" {
                    "local"
                } else {
                    host_name.as_str()
                };
                if client_host_id == "local" {
                    continue;
                }
                if let Some(summary) = summaries.iter().find(|s| s.id == client_host_id)
                    && !matches!(summary.connection, HostConnectionState::Connected { .. })
                {
                    continue;
                }
                for c in &merged.cards {
                    if !entity_belongs_to_host(merged, &c.id, client_host_id) {
                        continue;
                    }
                    let raw_cid = strip_host_prefix(&c.id);
                    if conflict_cards.contains(&(client_host_id.to_owned(), raw_cid.clone())) {
                        continue;
                    }
                    let Some(cached_val) = client.read_cached_response(
                        "timeline.list",
                        &serde_json::json!({ "card_id": c.id }),
                        Some(c.project_id.as_str()),
                    ) else {
                        continue;
                    };
                    let cached_events: Vec<canban_types::Event> = serde_json::from_value(
                        cached_val
                            .get("events")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!([])),
                    )
                    .with_context(|| {
                        format!(
                            "[{client_name}][{host_name}] failed to parse ReadCache timeline.list for card '{raw_cid}'"
                        )
                    })?;
                    let srv_events = by_card.get(&raw_cid).map(Vec::as_slice).unwrap_or(&[]);
                    let ctx =
                        format!("{client_name}][{host_name}][read_cache][timeline][card:{raw_cid}");

                    // Always enforce zero duplicates & monotonic order in ReadCache timeline.
                    let mut seen_ids = BTreeSet::new();
                    let mut seen_seqs = BTreeSet::new();
                    for (idx, ce) in cached_events.iter().enumerate() {
                        ensure!(
                            seen_ids.insert(strip_host_prefix(&ce.id)),
                            "[{ctx}] READ_CACHE DUPLICATE TIMELINE EVENT ID: '{}'",
                            ce.id
                        );
                        ensure!(
                            seen_seqs.insert(ce.sequence),
                            "[{ctx}] READ_CACHE DUPLICATE TIMELINE SEQUENCE: {}",
                            ce.sequence
                        );
                        if idx > 0 {
                            ensure!(
                                ce.sequence > cached_events[idx - 1].sequence,
                                "[{ctx}] READ_CACHE TIMELINE OUT OF ORDER: {} -> {}",
                                cached_events[idx - 1].sequence,
                                ce.sequence
                            );
                        }
                    }

                    let srv_highwater = srv_events.last().map(|e| e.sequence).unwrap_or(0);
                    let cli_highwater = cached_events.last().map(|e| e.sequence).unwrap_or(0);
                    if cli_highwater == srv_highwater {
                        let first_seq = cached_events.first().map(|e| e.sequence).unwrap_or(0);
                        let srv_tail: Vec<canban_types::Event> = srv_events
                            .iter()
                            .filter(|e| e.sequence >= first_seq)
                            .cloned()
                            .collect();
                        assert_task_timeline_events_parity(&srv_tail, &cached_events, &ctx)?;
                    } else {
                        let srv_by_seq: BTreeMap<u64, &canban_types::Event> =
                            srv_events.iter().map(|e| (e.sequence, e)).collect();
                        for ce in &cached_events {
                            let Some(se) = srv_by_seq.get(&ce.sequence) else {
                                bail!(
                                    "[{ctx}] READ_CACHE GHOST TIMELINE EVENT: id='{}' seq={} does not exist on server",
                                    ce.id,
                                    ce.sequence
                                );
                            };
                            ensure!(
                                strip_host_prefix(&ce.id) == strip_host_prefix(&se.id)
                                    && ce.kind == se.kind
                                    && ce.message == se.message,
                                "[{ctx}] READ_CACHE TIMELINE CONTENT MISMATCH at seq {}: server=({:?},{:?},{:?}) client=({:?},{:?},{:?})",
                                ce.sequence,
                                se.id,
                                se.kind,
                                se.message,
                                ce.id,
                                ce.kind,
                                ce.message
                            );
                        }
                    }
                    checked_any = true;
                }
            }
        }

        if checked_any {
            world.hit("oracle.task_timeline_parity_checked");
        }
        Ok(())
    }

    /// Ensures no cardless `ScheduledRun` remains zombied in `running`/`working`/`blocked`
    /// after its Herdr terminal was marked `connection == "replaced"` (Core identity changed),
    /// and that no replaced cardless scheduled terminal stays open in `state != "finished"`.
    fn check_no_zombie_replaced_schedules(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            for r in snap.scheduled_runs.iter().filter(|r| !r.creates_card) {
                let Some(tid) = r.terminal_id.as_deref() else {
                    ensure!(
                        r.state != "blocked",
                        "[{host_name}] ZOMBIE SCHEDULED RUN: cardless run {} remained blocked without a terminal",
                        r.id
                    );
                    continue;
                };
                let rt_opt = snap
                    .terminals
                    .iter()
                    .find(|t| t.id == tid)
                    .and_then(|t| t.runtime.as_ref());
                let Some(rt) = rt_opt else {
                    ensure!(
                        !matches!(r.state.as_str(), "running" | "working" | "blocked"),
                        "[{host_name}] ZOMBIE SCHEDULED RUN: cardless run {} remained {:?} after terminal {} disappeared",
                        r.id,
                        r.state,
                        tid
                    );
                    continue;
                };
                if rt.connection == "replaced" {
                    ensure!(
                        !matches!(r.state.as_str(), "running" | "working" | "blocked"),
                        "[{host_name}] ZOMBIE SCHEDULED RUN: cardless run {} remained in state {:?} after terminal {} entered connection=\"replaced\"",
                        r.id,
                        r.state,
                        tid
                    );
                    ensure!(
                        rt.state == "finished",
                        "[{host_name}] ZOMBIE SCHEDULED TERMINAL: terminal {} for replaced scheduled run {} remained in runtime.state={:?}",
                        tid,
                        r.id,
                        rt.state
                    );
                }
                if r.state == "blocked" {
                    ensure!(
                        rt.state != "finished",
                        "[{host_name}] ZOMBIE BLOCKED SCHEDULED RUN: cardless run {} remained blocked after terminal {} finished",
                        r.id,
                        tid
                    );
                }
            }
        }
        world.hit("oracle.no_zombie_replaced_schedules_checked");
        Ok(())
    }

    /// #1 & #6: Monotonic Card revisions, monotonic `CardRead` sequences, unique IDs,
    /// `reminders_from_events` consistency, zero reminders for archived/removed cards,
    /// unique `sound_event_ids`, and no resurrected read notices on every live server.
    fn check_server_monotonicity_and_notifications(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let Some(snap) = cache.server(host_name) else {
                continue;
            };

            // Monotonic Card.revision + no duplicate Card IDs.
            let mut seen_cards = BTreeSet::new();
            let mut active_cards = BTreeSet::new();
            for card in &snap.cards {
                ensure!(
                    seen_cards.insert(card.id.clone()),
                    "[{host_name}] duplicate Card ID {} in snapshot",
                    card.id
                );
                if card.active() {
                    active_cards.insert(card.id.clone());
                }
                let key = (host_name.clone(), card.id.clone());
                let prev = self.max_card_revision.get(&key).copied().unwrap_or(0);
                ensure!(
                    card.revision >= prev,
                    "[{host_name}] Card {} revision regressed from {prev} to {}",
                    card.id,
                    card.revision
                );
                self.max_card_revision.insert(key, card.revision);
            }

            // Monotonic CardRead.sequence across restarts and reconnects.
            let mut seen_reads = BTreeSet::new();
            for cr in &snap.card_reads {
                ensure!(
                    seen_reads.insert(cr.card_id.clone()),
                    "[{host_name}] duplicate CardRead entry for card {}",
                    cr.card_id
                );
                let key = (host_name.clone(), cr.card_id.clone());
                let prev = self.max_card_read_seq.get(&key).copied().unwrap_or(0);
                ensure!(
                    cr.sequence >= prev,
                    "[{host_name}] CardRead sequence for card {} regressed from {prev} to {}",
                    cr.card_id,
                    cr.sequence
                );
                self.max_card_read_seq.insert(key, cr.sequence);
            }

            // Notice deduplication & read-persistence check.
            let mut seen_notices = BTreeSet::new();
            for n in &snap.notices {
                ensure!(
                    seen_notices.insert(n.id.clone()),
                    "[{host_name}] duplicate Notice ID {} in server snapshot",
                    n.id
                );
                if let Some(read_ids) = self.read_notice_ids.get(host_name)
                    && read_ids.contains(&n.id)
                {
                    ensure!(
                        n.read,
                        "[{host_name}] read Notice {} resurrected as unread!",
                        n.id
                    );
                }
            }

            // Reminder consistency against `canban_notifications::reminders_from_events_at`.
            let mut events = server.events()?;
            events.retain(|e| seen_cards.contains(&e.card_id));
            let expected_reminders =
                canban_notifications::reminders_from_events_at(snap, &events, server.now_ms());
            let mut seen_snap_rem = BTreeSet::new();
            let mut snap_rem_map: BTreeMap<String, (String, bool, bool)> = BTreeMap::new();
            for r in &snap.reminders {
                ensure!(
                    seen_snap_rem.insert(r.id.clone()),
                    "[{host_name}] duplicate Reminder ID {} in server snapshot.reminders",
                    r.id
                );
                ensure!(
                    active_cards.contains(&r.card_id),
                    "[{host_name}] stale Reminder {} references non-active/missing card {}",
                    r.id,
                    r.card_id
                );
                snap_rem_map.insert(r.id.clone(), (r.card_id.clone(), r.unread, r.pending));
            }
            let expected_map: BTreeMap<String, (String, bool, bool)> = expected_reminders
                .iter()
                .map(|r| (r.id.clone(), (r.card_id.clone(), r.unread, r.pending)))
                .collect();
            ensure!(
                snap_rem_map == expected_map,
                "[{host_name}] snapshot.reminders diverged from reminders_from_events: snap={snap_rem_map:?} expected={expected_map:?}"
            );

            let reminders = canban_notifications::reminders(snap);
            let mut seen_rem = BTreeSet::new();
            for r in &reminders {
                ensure!(
                    seen_rem.insert(r.id.clone()),
                    "[{host_name}] duplicate reminder ID {} in notification center",
                    r.id
                );
                ensure!(
                    active_cards.contains(&r.card_id),
                    "[{host_name}] notification center returned reminder {} for archived/removed card {}",
                    r.id,
                    r.card_id
                );
                if r.unread && r.sequence > 0 {
                    let read_seq = canban_notifications::read_sequence(snap, &r.card_id);
                    ensure!(
                        r.sequence > read_seq,
                        "[{host_name}] reminder {} (seq={}) remained unread despite card_read seq={read_seq}",
                        r.id,
                        r.sequence
                    );
                }
            }

            // Unique `sound_event_ids`.
            let mut seen_sounds = BTreeSet::new();
            for sid in &snap.sound_event_ids {
                ensure!(
                    seen_sounds.insert(sid.clone()),
                    "[{host_name}] duplicate sound_event_id {sid} in server snapshot"
                );
            }

            // Monotonic WorkflowRun.visit + unique WorkflowRun / MergeBatch / ScheduledRun / Note IDs.
            let mut seen_runs = BTreeSet::new();
            for run in &snap.workflow_runs {
                ensure!(
                    seen_runs.insert(run.id.clone()),
                    "[{host_name}] duplicate WorkflowRun ID {} in server snapshot",
                    run.id
                );
                let key = (host_name.clone(), run.id.clone());
                let prev = self.max_workflow_visit.get(&key).copied().unwrap_or(0);
                ensure!(
                    run.visit >= prev,
                    "[{host_name}] WorkflowRun {} visit regressed from {prev} to {}",
                    run.id,
                    run.visit
                );
                self.max_workflow_visit.insert(key, run.visit);
            }

            let mut seen_batches = BTreeSet::new();
            for batch in &snap.merge_batches {
                ensure!(
                    seen_batches.insert(batch.id.clone()),
                    "[{host_name}] duplicate MergeBatch ID {} in server snapshot",
                    batch.id
                );
            }

            let mut seen_sched_runs = BTreeSet::new();
            for sr in &snap.scheduled_runs {
                ensure!(
                    seen_sched_runs.insert(sr.id.clone()),
                    "[{host_name}] duplicate ScheduledRun ID {} in server snapshot",
                    sr.id
                );
            }

            let mut seen_notes = BTreeSet::new();
            for note in &snap.notes {
                ensure!(
                    seen_notes.insert(note.id.clone()),
                    "[{host_name}] duplicate Note ID {} in server snapshot",
                    note.id
                );
            }
        }
        Ok(())
    }

    /// #5 (P0 #1): Recursively scans ALL client data dirs (including `cache/hosts/*.outbox.json`,
    /// `cache/hosts/*.json`, read caches, `hosts.json`), every live server `Snapshot` JSON, and
    /// every `SimHerdr::sent_inputs()` payload for plaintext tracked secrets.
    fn check_no_plaintext_secrets_in_outbox(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        // Walk all client data dirs (primary + any secondary clients) recursively.
        let mut scan_roots = BTreeSet::new();
        scan_roots.insert(world.client_data_dir.clone());
        for c in world.clients.values() {
            scan_roots.insert(c.data_dir.clone());
        }

        let mut files = Vec::new();
        for root in &scan_roots {
            collect_files_recursive(root, &mut files);
        }

        for path in &files {
            let is_outbox = path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".outbox.json"));
            if is_outbox {
                self.outbox_files_scanned += 1;
                world.hit("oracle.outbox_file_scanned");
            }
            if self.tracked_secrets.is_empty() {
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let raw = String::from_utf8_lossy(&bytes);
            for secret in &self.tracked_secrets {
                ensure!(
                    !raw.contains(secret.as_str()),
                    "SECURITY VIOLATION: plaintext secret leaked on disk in {}",
                    path.display()
                );
            }
        }

        if self.tracked_secrets.is_empty() {
            return Ok(());
        }

        // Scan serialized server snapshots and Herdr terminal inputs as well.
        for (host_name, handle) in &world.servers {
            if let Some(raw_bytes) = cache.server_snapshot_json(host_name)? {
                let serialized = std::str::from_utf8(&raw_bytes).with_context(|| {
                    format!("[{host_name}] serialized server Snapshot JSON was not valid UTF-8")
                })?;
                for secret in &self.tracked_secrets {
                    ensure!(
                        !serialized.contains(secret.as_str()),
                        "SECURITY VIOLATION: plaintext secret leaked in [{host_name}] server Snapshot JSON"
                    );
                }
            }
            for send in handle.herdr.sent_inputs() {
                for secret in &self.tracked_secrets {
                    ensure!(
                        !send.text.contains(secret.as_str()),
                        "SECURITY VIOLATION: plaintext secret leaked into [{host_name}] Herdr terminal {} input",
                        send.terminal
                    );
                }
            }
            // Scan orchestration SQLite tables (`agent_runs`, `agent_run_items`, `swarm_groups`,
            // `swarm_board_messages`) for any leaked plaintext tracked secrets.
            let _ = cache.with_server_ro_conn(host_name, |conn| {
                let queries = [
                    (
                        "agent_runs",
                        "SELECT COALESCE(task,'') || ' ' || COALESCE(latest_activity,'') || ' ' || COALESCE(summary,'') || ' ' || COALESCE(error,'') FROM agent_runs",
                    ),
                    (
                        "agent_run_items",
                        "SELECT COALESCE(text,'') || ' ' || COALESCE(detail,'') || ' ' || COALESCE(payload_json,'') FROM agent_run_items",
                    ),
                    (
                        "swarm_groups",
                        "SELECT COALESCE(title,'') || ' ' || COALESCE(plan_json,'') FROM swarm_groups",
                    ),
                    (
                        "swarm_board_messages",
                        "SELECT COALESCE(sender,'') || ' ' || COALESCE(text,'') FROM swarm_board_messages",
                    ),
                ];
                for (table, sql) in queries {
                    let mut stmt = conn.prepare_cached(sql).with_context(|| {
                        format!("[{host_name}] failed to prepare secret hygiene scan for {table}")
                    })?;
                    let rows =
                        stmt.query_map([], |r| r.get::<_, String>(0))
                            .with_context(|| {
                                format!(
                                    "[{host_name}] failed to query {table} for secret hygiene scan"
                                )
                            })?;
                    for row in rows {
                        let text = row.with_context(|| {
                            format!(
                                "[{host_name}] failed to decode {table} row in secret hygiene scan"
                            )
                        })?;
                        for secret in &self.tracked_secrets {
                            ensure!(
                                !text.contains(secret.as_str()),
                                "SECURITY VIOLATION: plaintext secret leaked in [{host_name}] SQLite table {table}"
                            );
                        }
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// #4 & #6: Merged UI snapshot, `entity_hosts` integrity, reminders, and `sound_event_ids`
    /// invariants at the `canban-client` boundary across ALL live simulated clients.
    fn check_client_merged_view_invariants(
        &self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        let mut known_hosts: BTreeSet<&str> = BTreeSet::new();
        known_hosts.insert("local");
        for h in &world.config.remote_hosts {
            known_hosts.insert(h.as_str());
        }

        for client_name in world.client_names() {
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;

            // Every project and card in merged snapshot must have unique IDs (multi-host qualification).
            let mut seen_projects = BTreeSet::new();
            for p in &merged.projects {
                ensure!(
                    seen_projects.insert(p.id.clone()),
                    "[{client_name}] duplicate Project ID {} in merged_snapshot",
                    p.id
                );
                if let Some(owner) = merged.entity_hosts.get(&p.id) {
                    ensure!(
                        known_hosts.contains(owner.as_str()),
                        "[{client_name}] Project {} has unknown entity_hosts owner {owner:?}",
                        p.id
                    );
                }
            }
            let mut seen_cards = BTreeSet::new();
            let mut active_cards = BTreeSet::new();
            for c in &merged.cards {
                ensure!(
                    seen_cards.insert(c.id.clone()),
                    "[{client_name}] duplicate Card ID {} in merged_snapshot",
                    c.id
                );
                if c.active() {
                    active_cards.insert(c.id.clone());
                }
                ensure!(
                    !c.id.trim().is_empty()
                        && !c.project_id.trim().is_empty()
                        && !c.title.trim().is_empty()
                        && !c.stage.trim().is_empty(),
                    "[{client_name}] Incomplete Card in merged_snapshot: id={:?} project_id={:?} title={:?} stage={:?}",
                    c.id,
                    c.project_id,
                    c.title,
                    c.stage
                );
                ensure!(
                    seen_projects.contains(&c.project_id)
                        || canban_types::is_global_project_id(canban_types::unqualified_entity_id(
                            &c.project_id
                        )),
                    "[{client_name}] Card {} references missing project_id {} in merged_snapshot",
                    c.id,
                    c.project_id
                );
                if let Some(owner) = merged.entity_hosts.get(&c.id) {
                    ensure!(
                        known_hosts.contains(owner.as_str()),
                        "[{client_name}] Card {} has unknown entity_hosts owner {owner:?}",
                        c.id
                    );
                    if let Some(proj_owner) = merged.entity_hosts.get(&c.project_id) {
                        ensure!(
                            owner == proj_owner,
                            "[{client_name}] Card {} owner ({owner}) disagrees with its Project {} owner ({proj_owner})",
                            c.id,
                            c.project_id
                        );
                    }
                }
            }

            let mut seen_terms = BTreeSet::new();
            for t in &merged.terminals {
                ensure!(
                    seen_terms.insert(t.id.as_str()),
                    "[{client_name}] duplicate Terminal ID {} in merged snapshot",
                    t.id
                );
                if let Some(owner) = merged.entity_hosts.get(&t.id) {
                    ensure!(
                        known_hosts.contains(owner.as_str()),
                        "[{client_name}] Terminal {} has unknown entity_hosts owner {owner:?}",
                        t.id
                    );
                }
            }
            let mut seen_runs = BTreeSet::new();
            for r in &merged.workflow_runs {
                ensure!(
                    seen_runs.insert(r.id.as_str()),
                    "[{client_name}] duplicate WorkflowRun ID {} in merged snapshot",
                    r.id
                );
                if let Some(owner) = merged.entity_hosts.get(&r.id) {
                    ensure!(
                        known_hosts.contains(owner.as_str()),
                        "[{client_name}] WorkflowRun {} has unknown entity_hosts owner {owner:?}",
                        r.id
                    );
                }
            }

            // Reminders at the merged client boundary must have unique IDs and never reference archived/removed cards.
            let reminders = canban_notifications::reminders(merged);
            let mut seen_rem = BTreeSet::new();
            for r in &reminders {
                ensure!(
                    seen_rem.insert(r.id.clone()),
                    "[{client_name}] duplicate Reminder ID {} in merged UI notification center",
                    r.id
                );
                ensure!(
                    active_cards.contains(&r.card_id),
                    "[{client_name}] merged UI notification center returned reminder {} for non-active card {}",
                    r.id,
                    r.card_id
                );
            }

            let mut seen_sounds = BTreeSet::new();
            for sid in &merged.sound_event_ids {
                ensure!(
                    seen_sounds.insert(sid.clone()),
                    "[{client_name}] duplicate sound_event_id {sid} in merged_snapshot"
                );
            }
        }
        Ok(())
    }

    /// #7: Active agent counts in `merged_runtime_state()` match `canban_scheduler::active_count_at`
    /// identically for both local and remote hosts across the UNION of computed & reported host keys
    /// on ALL live clients, cross-checked against `scheduler.max_agents`, Herdr terminal binding
    /// exclusivity, and `protected_terminals` safety!
    fn check_herdr_runtime_parity_cached(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        let local_now_ms = world
            .server("local-server")
            .map(|s| s.now_ms())
            .unwrap_or_else(|| world.now_ms());
        let client_now_ms = world.now_ms();
        for client_name in world.client_names() {
            let rt = world.client_merged_runtime_on(&client_name)?;
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let mut per_host: BTreeMap<String, Snapshot> = BTreeMap::new();
            for t in &rt.terminals {
                let host = rt
                    .terminal_hosts
                    .get(&t.id)
                    .cloned()
                    .unwrap_or_else(|| "local".into());
                per_host.entry(host).or_default().terminals.push(t.clone());
            }
            for cs in &merged.configuration_sessions {
                let host = merged
                    .entity_hosts
                    .get(&cs.id)
                    .cloned()
                    .unwrap_or_else(|| "local".into());
                per_host
                    .entry(host)
                    .or_default()
                    .configuration_sessions
                    .push(cs.clone());
            }
            for mb in &merged.merge_batches {
                let host = merged
                    .entity_hosts
                    .get(&mb.id)
                    .cloned()
                    .unwrap_or_else(|| "local".into());
                per_host
                    .entry(host)
                    .or_default()
                    .merge_batches
                    .push(mb.clone());
            }
            for sr in &merged.scheduled_runs {
                let host = if !sr.host_id.is_empty() {
                    sr.host_id.clone()
                } else {
                    merged
                        .entity_hosts
                        .get(&sr.id)
                        .cloned()
                        .unwrap_or_else(|| "local".into())
                };
                per_host
                    .entry(host)
                    .or_default()
                    .scheduled_runs
                    .push(sr.clone());
            }

            for s in &merged.acp_sessions {
                let host = merged
                    .entity_hosts
                    .get(&s.id)
                    .cloned()
                    .or_else(|| {
                        canban_types::split_qualified_host_id(&s.id).map(|(h, _)| h.to_owned())
                    })
                    .unwrap_or_else(|| "local".into());
                per_host
                    .entry(host)
                    .or_default()
                    .acp_sessions
                    .push(s.clone());
            }

            let mut computed: BTreeMap<String, usize> = BTreeMap::new();
            for (host, host_snap) in &per_host {
                let host_now = if host == "local" {
                    local_now_ms
                } else {
                    client_now_ms
                };
                let count = canban_scheduler::active_count_at(host_snap, host_now);
                if count > 0 {
                    computed.insert(host.clone(), count);
                }
            }

            // Check UNION of computed and reported host keys (so stale non-zero reported counts are caught!).
            let all_hosts: BTreeSet<String> = computed
                .keys()
                .chain(rt.host_active_agents.keys())
                .cloned()
                .collect();
            for host in all_hosts {
                let expected = computed.get(&host).copied().unwrap_or(0);
                let reported = rt.host_active_agents.get(&host).copied().unwrap_or(0);
                ensure!(
                    reported == expected,
                    "[{client_name}][{host}] merged_runtime_state active_agents mismatch: reported={reported}, computed={expected}"
                );
            }
        }

        // Cross-check scheduler `active_count_at`, `max_agents`, and Herdr binding exclusivity per server.
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let Some(srv_snap) = cache.server(host_name) else {
                continue;
            };
            let srv_now = server.now_ms();
            let srv_active = canban_scheduler::active_count_at(srv_snap, srv_now);
            let max_agents = server.config().scheduler.max_agents;
            // Per `crates/scheduler/src/lib.rs:123`: `max_agents` is an automatic admission
            // budget, not a hard cap on retained/previously-idle or user-adopted interactive PTYs:
            // 1. When a bound Agent PTY releases its admission slot via a verified
            //    `"idle" | "done" | "blocked" | "error"` status, the scheduler may legitimately
            //    admit up to `max_agents` new runs. If that previously slot-released PTY later
            //    flips to `"unknown"` (Herdr offline / stale observation) or resumes
            //    `"working"`/`"closing"`, `active_count_at` conservatively recounts it to pause
            //    *further* admissions without implying the scheduler over-admitted.
            // 2. `card.adopt` (`crates/app-server/src/adoption.rs`) intentionally binds an
            //    already-running standalone interactive PTY (`ExecutionTrigger::Interactive`,
            //    empty `input_path`/`instruction`, or attached to an adopted `WorkflowRun`)
            //    without checking `max_agents`, while `active_count_at` counts it to pause
            //    *further* automatic admissions. Automatic Workflow / StageEntry / Cron / Merge /
            //    `agent.open` admissions remain strictly bounded by `max_agents`.
            let mut slot_released_recounted = 0usize;
            let mut adopted_interactive_active = 0usize;
            for t in &srv_snap.terminals {
                let Some(a) = t.agent.as_ref() else {
                    continue;
                };
                let key = (host_name.clone(), t.id.clone(), a.number);
                if a.finished() {
                    self.slot_released_terminals.remove(&key);
                    continue;
                }
                if a.terminal.is_none() {
                    continue;
                }
                let runtime_status = a.runtime_status_at(srv_now);
                let observed_status = a
                    .observed
                    .as_ref()
                    .and_then(|v| v["status"]["state"].as_str());
                let is_slot_releasing =
                    matches!(runtime_status, "blocked" | "idle" | "done" | "error")
                        || observed_status
                            .is_some_and(|s| matches!(s, "blocked" | "idle" | "done" | "error"));
                if is_slot_releasing {
                    self.slot_released_terminals.insert(key.clone());
                }
                let counts_as_bound_active = a.close_state == "closing"
                    || !matches!(
                        runtime_status,
                        "closed" | "blocked" | "idle" | "done" | "error"
                    );
                if !counts_as_bound_active {
                    continue;
                }
                let is_adopted_interactive = a.trigger == ExecutionTrigger::Interactive
                    && ((a.input_path.is_empty() && a.instruction.is_empty())
                        || a.workflow_run_id.as_deref().is_some_and(|wf_id| {
                            srv_snap.workflow_runs.iter().any(|r| {
                                r.id == wf_id
                                    && r.inputs.get("adopted").and_then(serde_json::Value::as_bool)
                                        == Some(true)
                                    && r.terminal_id.as_deref() == Some(t.id.as_str())
                            })
                        }));
                if is_adopted_interactive {
                    adopted_interactive_active += 1;
                } else if matches!(a.state.as_str(), "completed" | "backlog")
                    || self.slot_released_terminals.contains(&key)
                {
                    slot_released_recounted += 1;
                }
            }
            for r in &srv_snap.scheduled_runs {
                if r.creates_card {
                    continue;
                }
                let key = (host_name.clone(), r.id.clone());
                let finished = matches!(
                    r.state.as_str(),
                    "completed" | "failed" | "cancelled" | "skipped"
                );
                if finished || r.terminal_id.is_none() {
                    self.slot_released_scheduled_runs.remove(&key);
                    continue;
                }
                let runtime_blocked = r
                    .terminal_id
                    .as_deref()
                    .and_then(|tid| srv_snap.terminals.iter().find(|t| t.id == tid))
                    .and_then(|t| t.runtime.as_ref())
                    .and_then(|rt| rt.agent_status.as_deref())
                    == Some("blocked");
                if r.state == "blocked" || runtime_blocked {
                    self.slot_released_scheduled_runs.insert(key.clone());
                }
                let counts_as_active = matches!(
                    r.state.as_str(),
                    "starting" | "unknown" | "running" | "working"
                );
                if counts_as_active && self.slot_released_scheduled_runs.contains(&key) {
                    slot_released_recounted += 1;
                }
            }
            let admitted_active = srv_active
                .saturating_sub(slot_released_recounted)
                .saturating_sub(adopted_interactive_active);
            ensure!(
                admitted_active <= max_agents,
                "[{host_name}] scheduler admitted active count ({admitted_active}, total active_count_at={srv_active}, slot_released_recounted={slot_released_recounted}, adopted_interactive_active={adopted_interactive_active}) exceeded max_agents ({max_agents})"
            );

            // Terminal binding exclusivity: at most 1 live non-finished AgentRun per (core_id, herdr_addr).
            let mut live_bindings: BTreeMap<(String, String), String> = BTreeMap::new();
            let current_core = handle.herdr.core_id();
            for t in &srv_snap.terminals {
                let Some(agent) = t.agent.as_ref() else {
                    continue;
                };
                if agent.finished() {
                    continue;
                }
                if let Some(addr) = agent.terminal.as_deref() {
                    let core = agent.core_id.clone().unwrap_or_default();
                    let key = (core.clone(), addr.to_owned());
                    if let Some(existing_tid) = live_bindings.insert(key, t.id.clone()) {
                        bail!(
                            "[{host_name}] Herdr terminal binding exclusivity violated: ({core}, {addr}) bound to both {existing_tid} and {}",
                            t.id
                        );
                    }
                    if agent.connection_state == "connected" && core == current_core {
                        ensure!(
                            handle.herdr.terminal_record(addr).is_some(),
                            "[{host_name}] connected AgentRun {} references missing Herdr terminal {addr} on core {current_core}",
                            t.id
                        );
                    }
                }
            }
        }

        // Enforce `protected_terminals`: zero unsolicited sent_inputs beyond snapshot & zero kills!
        for ((host_name, herdr_addr), &max_sends) in &self.protected_terminals {
            let Some(handle) = world.servers.get(host_name) else {
                continue;
            };
            let actual_sends = handle
                .herdr
                .sent_inputs()
                .iter()
                .filter(|s| s.terminal == *herdr_addr)
                .count();
            ensure!(
                actual_sends <= max_sends,
                "[{host_name}] SAFETY VIOLATION: protected terminal {herdr_addr} received unsolicited input (sends={actual_sends} > allowed={max_sends})"
            );
            ensure!(
                !handle.herdr.killed_terminals().contains(herdr_addr),
                "[{host_name}] SAFETY VIOLATION: protected terminal {herdr_addr} was killed!"
            );
        }
        Ok(())
    }

    /// Workflow state-machine invariants across all live servers.
    fn check_workflow_invariants(&self, world: &SimWorld, cache: &StepSnapshotCache) -> Result<()> {
        const VALID_WF_STATES: &[&str] = &[
            "running",
            "waiting_agent",
            "waiting_approval",
            "waiting_admit",
            "waiting_capacity",
            "waiting_delivery",
            "waiting_batch",
            "waiting_script",
            "waiting_bot_ask",
            "blocked",
            "stale",
            "completed",
            "failed",
            "cancelled",
            "superseded",
        ];

        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let cards_by_id: BTreeMap<&str, &Card> =
                snap.cards.iter().map(|c| (c.id.as_str(), c)).collect();
            let terms_by_id: BTreeMap<&str, &TerminalEntry> =
                snap.terminals.iter().map(|t| (t.id.as_str(), t)).collect();
            let mut active_runs_per_card: BTreeMap<&str, &WorkflowRun> = BTreeMap::new();

            for run in &snap.workflow_runs {
                ensure!(
                    VALID_WF_STATES.contains(&run.state.as_str()),
                    "[{host_name}] WorkflowRun {} has invalid state {:?}",
                    run.id,
                    run.state
                );
                if run.active()
                    && let Some(step) = run.step.as_deref()
                {
                    ensure!(
                        run.definition.steps.contains_key(step),
                        "[{host_name}] active WorkflowRun {} points to unknown step {:?} not in definition.steps",
                        run.id,
                        step
                    );
                }
                if run.definition.max_steps > 0 && run.state != "failed" {
                    ensure!(
                        run.visit <= run.definition.max_steps,
                        "[{host_name}] WorkflowRun {} visit={} exceeded max_steps={} without failing (state={})",
                        run.id,
                        run.visit,
                        run.definition.max_steps,
                        run.state
                    );
                }
                if let Some(cid) = run.card_id.as_deref() {
                    if run.active()
                        && let Some(prev) = active_runs_per_card.insert(cid, run)
                    {
                        bail!(
                            "[{host_name}] Card {cid} has multiple active WorkflowRuns: {} ({}) and {} ({})",
                            prev.id,
                            prev.state,
                            run.id,
                            run.state
                        );
                    }
                    if run.state == "waiting_approval" {
                        let card = cards_by_id.get(cid).with_context(|| {
                            format!(
                                "[{host_name}] waiting_approval WorkflowRun {} references missing Card {cid}",
                                run.id
                            )
                        })?;
                        ensure!(
                            card.human_gate.is_some(),
                            "[{host_name}] WorkflowRun {} is waiting_approval but Card {cid} has human_gate=None",
                            run.id
                        );
                    }
                }
                if run.state == "waiting_agent"
                    && let Some(tid) = run.terminal_id.as_deref()
                {
                    let term = terms_by_id.get(tid).copied().with_context(|| {
                        format!(
                            "[{host_name}] waiting_agent WorkflowRun {} references missing terminal_id {tid}",
                            run.id
                        )
                    })?;
                    if let Some(WorkflowStep::Agent { bot, runtime, .. }) = run
                        .step
                        .as_deref()
                        .and_then(|s| run.definition.steps.get(s))
                        && let Some(agent) = term.agent.as_ref()
                    {
                        if let Some(expected_bot) = bot.as_deref() {
                            let clean_expected = expected_bot.trim().trim_start_matches('@');
                            let bot_matches = agent.profile.id == clean_expected
                                || snap.bots.iter().any(|b| {
                                    (b.id == clean_expected || b.slug == clean_expected)
                                        && (agent.profile.id == b.id || agent.profile.id == b.slug)
                                });
                            ensure!(
                                bot_matches,
                                "[{host_name}] WorkflowRun {} waiting_agent on bot={expected_bot} step bound terminal {tid} with profile={:?}",
                                run.id,
                                agent.profile.id
                            );
                        } else if let Some(rt) = runtime.as_deref() {
                            ensure!(
                                agent.profile.id == rt,
                                "[{host_name}] WorkflowRun {} waiting_agent on runtime={rt} step bound terminal {tid} with profile={:?}",
                                run.id,
                                agent.profile.id
                            );
                        }
                    }
                }
            }

            const VALID_BATCH_STATES: &[&str] = &[
                "integrating",
                "testing",
                "queued",
                "running",
                "completed",
                "blocked",
                "failed",
                "cancelled",
            ];
            const VALID_SCHED_STATES: &[&str] = &[
                "queued",
                "starting",
                "unknown",
                "running",
                "working",
                "waiting_bot_ask",
                "completed",
                "blocked",
                "failed",
                "skipped",
                "cancelled",
            ];
            let proj_ids: BTreeSet<&str> = snap.projects.iter().map(|p| p.id.as_str()).collect();
            for batch in &snap.merge_batches {
                ensure!(
                    VALID_BATCH_STATES.contains(&batch.state.as_str()),
                    "[{host_name}] MergeBatch {} has invalid state {:?}",
                    batch.id,
                    batch.state
                );
                ensure!(
                    proj_ids.contains(batch.project_id.as_str()),
                    "[{host_name}] MergeBatch {} references missing project {}",
                    batch.id,
                    batch.project_id
                );
            }
            for sr in &snap.scheduled_runs {
                ensure!(
                    VALID_SCHED_STATES.contains(&sr.state.as_str()),
                    "[{host_name}] ScheduledRun {} has invalid state {:?}",
                    sr.id,
                    sr.state
                );
                ensure!(
                    proj_ids.contains(sr.project_id.as_str())
                        || sr.project_id == "__global"
                        || canban_types::is_global_project_id(&sr.project_id),
                    "[{host_name}] ScheduledRun {} references missing project {}",
                    sr.id,
                    sr.project_id
                );
            }
        }
        Ok(())
    }

    /// Snapshot boundedness invariants across all live servers.
    fn check_snapshot_boundedness(
        &self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let term_by_id: BTreeMap<&str, &canban_types::TerminalEntry> =
                snap.terminals.iter().map(|t| (t.id.as_str(), t)).collect();
            let card_ids: BTreeSet<&str> = snap.cards.iter().map(|c| c.id.as_str()).collect();

            for rs in &snap.reclaim_status {
                let Some(term) = term_by_id.get(rs.terminal_id.as_str()) else {
                    bail!(
                        "[{host_name}] reclaim_status entry references missing terminal {}",
                        rs.terminal_id
                    );
                };
                if let Some(agent) = term.agent.as_ref() {
                    ensure!(
                        !agent.finished(),
                        "[{host_name}] reclaim_status retained finished agent terminal {} (state={})",
                        rs.terminal_id,
                        agent.state
                    );
                }
            }

            for ctx in &snap.terminal_contexts {
                ensure!(
                    term_by_id.contains_key(ctx.terminal_id.as_str()),
                    "[{host_name}] terminal_contexts retained orphan entry for missing terminal {}",
                    ctx.terminal_id
                );
            }

            for cid in snap.card_summaries.keys() {
                ensure!(
                    card_ids.contains(cid.as_str()),
                    "[{host_name}] card_summaries retained orphan summary for missing card {cid}"
                );
            }

            let proj_ids: BTreeSet<&str> = snap.projects.iter().map(|p| p.id.as_str()).collect();
            let mut seen_gh_issues = BTreeSet::new();
            for gi in &snap.github_issues {
                ensure!(
                    seen_gh_issues.insert(gi.id.clone()),
                    "[{host_name}] duplicate github_issues entry {} in server Snapshot",
                    gi.id
                );
                ensure!(
                    proj_ids.contains(gi.project_id.as_str()),
                    "[{host_name}] github_issues entry {} references missing project {}",
                    gi.id,
                    gi.project_id
                );
            }
            ensure!(
                snap.github_issues.len() <= snap.cards.len(),
                "[{host_name}] server Snapshot github_issues ({}) exceeded card count ({})",
                snap.github_issues.len(),
                snap.cards.len()
            );

            const MAX_SIM_SNAPSHOT_JSON_BYTES: usize = 512 * 1024;
            let raw_bytes = cache
                .server_snapshot_json(host_name)?
                .with_context(|| format!("[{host_name}] missing cached server Snapshot JSON"))?;
            const FORBIDDEN_SNAPSHOT_KEYS: &[&str] = &[
                "agent_runs",
                "agent_run_items",
                "swarm_groups",
                "swarm_board_messages",
            ];
            if let Some(forbidden) =
                json_object_has_forbidden_top_level_key(&raw_bytes, FORBIDDEN_SNAPSHOT_KEYS)
            {
                bail!(
                    "[{host_name}] BOUNDED SNAPSHOT VIOLATION: Snapshot must never embed '{forbidden}'"
                );
            }
            if raw_bytes.len() > MAX_SIM_SNAPSHOT_JSON_BYTES {
                let snap_val: serde_json::Value =
                    serde_json::from_slice(&raw_bytes).unwrap_or(serde_json::Value::Null);
                let mut fields: Vec<(String, usize)> =
                    crate::wire_telemetry::measure_snapshot_fields(&snap_val)
                        .into_iter()
                        .collect();
                fields.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let top_fields: Vec<String> = fields
                    .into_iter()
                    .take(8)
                    .map(|(k, v)| format!("{k}={v}B"))
                    .collect();
                bail!(
                    "[{host_name}] server Snapshot serialized JSON size {}B exceeded ceiling {}B (top fields: {})",
                    raw_bytes.len(),
                    MAX_SIM_SNAPSHOT_JSON_BYTES,
                    top_fields.join(", ")
                );
            }
        }
        Ok(())
    }

    /// Verifies that all recorded committed writes (cards, comments, global env, workflow runs,
    /// persistent merge batches, scheduled runs, and notes) remain durable on every live server
    /// (including after crashes and bounces).
    pub fn check_committed_durability(&self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_committed_durability_cached(world, &cache)
    }

    fn check_committed_durability_cached(
        &self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        if self.committed_cards.is_empty()
            && self.committed_comments.is_empty()
            && self.committed_env.is_empty()
            && self.committed_workflow_runs.is_empty()
            && self.committed_merge_batches.is_empty()
            && self.committed_scheduled_runs.is_empty()
            && self.committed_notes.is_empty()
        {
            return Ok(());
        }
        world.hit("oracle.committed_durability_checked");
        for (host_name, handle) in &world.servers {
            let Some(server) = handle.server() else {
                continue;
            };
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            for ((h, cid), exp) in &self.committed_cards {
                if h != host_name {
                    continue;
                }
                let card = snap.cards.iter().find(|c| c.id == *cid).with_context(|| {
                    format!("[{host_name}] DURABILITY VIOLATION: committed Card {cid} vanished!")
                })?;
                ensure!(
                    card.revision >= exp.min_revision,
                    "[{host_name}] DURABILITY VIOLATION: committed Card {cid} regressed to rev {} < {}",
                    card.revision,
                    exp.min_revision
                );
                if !exp.project_id.is_empty() {
                    ensure!(
                        card.project_id == exp.project_id,
                        "[{host_name}] committed Card {cid} project_id changed from {} to {}",
                        exp.project_id,
                        card.project_id
                    );
                }
            }

            let has_comments = self.committed_comments.keys().any(|(h, _)| h == host_name);
            if has_comments {
                let events = server.events()?;
                for ((h, cid), expected_bodies) in &self.committed_comments {
                    if h != host_name {
                        continue;
                    }
                    let present: BTreeSet<String> = events
                        .iter()
                        .filter(|e| e.card_id == *cid && e.kind == "comment.created")
                        .filter_map(|e| {
                            e.data["body"]
                                .as_str()
                                .or((!e.message.is_empty()).then_some(e.message.as_str()))
                                .map(str::to_owned)
                        })
                        .collect();
                    for body in expected_bodies {
                        ensure!(
                            present.contains(body),
                            "[{host_name}] DURABILITY VIOLATION: committed comment {body:?} on Card {cid} vanished (present={present:?})"
                        );
                    }
                }
            }

            for ((h, key), exp_meta) in &self.committed_env {
                if h != host_name {
                    continue;
                }
                let got = snap.global_env.get(key);
                ensure!(
                    got == Some(exp_meta),
                    "[{host_name}] DURABILITY VIOLATION: committed global_env[{key}] expected={exp_meta:?} got={got:?}"
                );
            }

            for ((h, rid), exp) in &self.committed_workflow_runs {
                if h != host_name {
                    continue;
                }
                let run = snap
                    .workflow_runs
                    .iter()
                    .find(|r| r.id == *rid)
                    .with_context(|| {
                        format!(
                            "[{host_name}] DURABILITY VIOLATION: committed WorkflowRun {rid} vanished!"
                        )
                    })?;
                ensure!(
                    run.visit >= exp.min_visit,
                    "[{host_name}] DURABILITY VIOLATION: committed WorkflowRun {rid} regressed to visit {} < {}",
                    run.visit,
                    exp.min_visit
                );
                if !exp.project_id.is_empty() {
                    ensure!(
                        run.project_id == exp.project_id,
                        "[{host_name}] committed WorkflowRun {rid} project_id changed from {} to {}",
                        exp.project_id,
                        run.project_id
                    );
                }
                if !exp.workflow_id.is_empty() {
                    ensure!(
                        run.workflow_id == exp.workflow_id,
                        "[{host_name}] committed WorkflowRun {rid} workflow_id changed from {} to {}",
                        exp.workflow_id,
                        run.workflow_id
                    );
                }
            }

            for ((h, bid), exp_pid) in &self.committed_merge_batches {
                if h != host_name {
                    continue;
                }
                world.hit("oracle.committed_merge_batch_checked");
                let batch = snap
                    .merge_batches
                    .iter()
                    .find(|b| b.id == *bid)
                    .with_context(|| {
                        format!(
                            "[{host_name}] DURABILITY VIOLATION: committed MergeBatch {bid} vanished!"
                        )
                    })?;
                if !exp_pid.is_empty() {
                    ensure!(
                        batch.project_id == *exp_pid,
                        "[{host_name}] committed MergeBatch {bid} project_id changed from {exp_pid} to {}",
                        batch.project_id
                    );
                }
            }

            for ((h, srid), (exp_pid, exp_rule)) in &self.committed_scheduled_runs {
                if h != host_name {
                    continue;
                }
                let sr = snap
                    .scheduled_runs
                    .iter()
                    .find(|r| r.id == *srid)
                    .with_context(|| {
                        format!(
                            "[{host_name}] DURABILITY VIOLATION: committed ScheduledRun {srid} vanished!"
                        )
                    })?;
                if !exp_pid.is_empty() {
                    ensure!(
                        sr.project_id == *exp_pid,
                        "[{host_name}] committed ScheduledRun {srid} project_id changed from {exp_pid} to {}",
                        sr.project_id
                    );
                }
                if !exp_rule.is_empty() {
                    ensure!(
                        sr.rule_id == *exp_rule,
                        "[{host_name}] committed ScheduledRun {srid} rule_id changed from {exp_rule} to {}",
                        sr.rule_id
                    );
                }
            }

            for ((h, nid), exp) in &self.committed_notes {
                if h != host_name {
                    continue;
                }
                let note = snap.notes.iter().find(|n| n.id == *nid).with_context(|| {
                    format!("[{host_name}] DURABILITY VIOLATION: committed Note {nid} vanished!")
                })?;
                ensure!(
                    note.revision >= exp.min_revision,
                    "[{host_name}] DURABILITY VIOLATION: committed Note {nid} regressed to rev {} < {}",
                    note.revision,
                    exp.min_revision
                );
                if !exp.project_id.is_empty() {
                    ensure!(
                        note.project_id == exp.project_id,
                        "[{host_name}] committed Note {nid} project_id changed from {} to {}",
                        exp.project_id,
                        note.project_id
                    );
                }
            }
        }
        Ok(())
    }

    /// Runs SQLite `PRAGMA foreign_key_check` and `PRAGMA quick_check` read-only on every
    /// simulated server's `canban.sqlite` database.
    pub fn check_sqlite_integrity(world: &SimWorld) -> Result<()> {
        for (host_name, handle) in &world.servers {
            let db_path = handle.home.join("canban.sqlite");
            if !db_path.exists() {
                continue;
            }
            let conn = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| {
                format!(
                    "[{host_name}] failed to open {} read-only for SQLite integrity check",
                    db_path.display()
                )
            })?;
            Self::check_sqlite_integrity_conn(world, host_name, &db_path, &conn)?;
        }
        Ok(())
    }

    fn check_sqlite_integrity_cached(world: &SimWorld, cache: &StepSnapshotCache) -> Result<()> {
        for (host_name, handle) in &world.servers {
            let db_path = handle.home.join("canban.sqlite");
            cache.with_server_ro_conn(host_name, |conn| {
                Self::check_sqlite_integrity_conn(world, host_name, &db_path, conn)
            })?;
        }
        Ok(())
    }

    fn check_sqlite_integrity_conn(
        world: &SimWorld,
        host_name: &str,
        db_path: &Path,
        conn: &Connection,
    ) -> Result<()> {
        let mut fk_stmt = conn.prepare_cached("PRAGMA foreign_key_check")?;
        let fk_rows: Vec<(String, i64, String, i64)> = fk_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ensure!(
            fk_rows.is_empty(),
            "[{host_name}] SQLite PRAGMA foreign_key_check failed on {}: {fk_rows:?}",
            db_path.display()
        );

        let mut qc_stmt = conn.prepare_cached("PRAGMA quick_check")?;
        let qc_rows: Vec<String> = qc_stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ensure!(
            qc_rows == vec!["ok".to_owned()],
            "[{host_name}] SQLite PRAGMA quick_check failed on {}: {qc_rows:?}",
            db_path.display()
        );

        // GitHub source bodies must stay in disposable cache, never persisted into SQLite `github_issues`.
        let gh_rows: i64 =
            conn.query_row("SELECT COUNT(*) FROM github_issues", [], |row| row.get(0))?;
        ensure!(
            gh_rows == 0,
            "[{host_name}] SQLite table github_issues must remain empty, found {gh_rows} rows"
        );
        world.hit("oracle.sqlite_integrity_checked");
        if world.config.fs_durability == crate::world::FsDurability::Full
            && !world.config.sqlite_synchronous_off
        {
            world.hit("oracle.full_durability_checked");
        }
        Ok(())
    }

    /// Post-bounce startup recovery check on a single server host: asserts zero `AgentRun`s stuck
    /// in `"starting"` and zero `Question`s stuck in `"delivering"`.
    pub fn check_post_bounce_recovery(world: &SimWorld, host_name: &str) -> Result<()> {
        let Some(handle) = world.servers.get(host_name) else {
            bail!("Unknown server host '{host_name}'");
        };
        let Some(server) = handle.server() else {
            bail!("Server '{host_name}' is not running for post-bounce recovery check");
        };
        let snap = server.snapshot()?;
        let db_path = handle.home.join("canban.sqlite");
        let conn = if db_path.exists() {
            Some(rusqlite::Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?)
        } else {
            None
        };
        Self::check_post_bounce_recovery_inner(world, host_name, &server, &snap, conn.as_ref())
    }

    fn check_post_bounce_recovery_inner(
        world: &SimWorld,
        host_name: &str,
        server: &canban_app_server::AppServer,
        snap: &Snapshot,
        conn: Option<&Connection>,
    ) -> Result<()> {
        for t in &snap.terminals {
            if let Some(agent) = t.agent.as_ref() {
                ensure!(
                    agent.state != "starting",
                    "[{host_name}] post-bounce recovery failed: AgentRun {} stuck in state=\"starting\"",
                    t.id
                );
            }
        }
        for q in &snap.questions {
            ensure!(
                q.state != "delivering",
                "[{host_name}] post-bounce recovery failed: Question {} stuck in state=\"delivering\"",
                q.id
            );
        }
        // Post-bounce recovery: 0 active `agent_runs` on dead/missing ACP sessions + clean FK check.
        // Live warm persistent `Idle` ACP sessions (present with `phase.can_reuse_warm()`, i.e.
        // `AgentSessionPhase::Idle { invalidated: false, .. }` in
        // `server.live_acp_session_snapshots()`) legitimately host multi-turn async orchestration
        // (`swarm_worker`, `child_session`, `bot_delegation`, and active `swarm_groups`) after a
        // host has recovered from an earlier bounce. Immediately post-bounce/reboot
        // `live_acp_session_snapshots()` is empty, and synchronous turn-scoped `subagent_tool`
        // runs (`swarm_id IS NULL`) must still settle whenever their ACP session goes `Idle`.
        if let Some(conn) = conn {
            let mut fk_stmt = conn.prepare_cached("PRAGMA foreign_key_check")?;
            let fk_rows: Vec<(String, i64, String, i64)> = fk_stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(
                fk_rows.is_empty(),
                "[{host_name}] post-bounce PRAGMA foreign_key_check failed: {fk_rows:?}"
            );

            let live_sessions = server.live_acp_session_snapshots();
            let live_thread_sessions: BTreeSet<(&str, &str)> = live_sessions
                .iter()
                .filter(|(_, _, _, phase)| phase.can_reuse_warm())
                .map(|(tid, _, sid, _)| (tid.as_str(), sid.as_str()))
                .collect();

            struct ActiveRunCandidate {
                thread_id: String,
                swarm_id: Option<String>,
                origin: String,
                sess_id: Option<String>,
                sess_state: Option<String>,
            }
            let mut run_stmt = conn.prepare_cached(
                "SELECT r.thread_id, r.swarm_id, r.origin, s.id, s.state
                 FROM agent_runs r
                 LEFT JOIN acp_sessions s ON s.id = r.acp_session_id
                 WHERE r.status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')
                   AND (r.acp_session_id IS NULL
                        OR s.id IS NULL
                        OR s.state NOT IN ('starting', 'running', 'waiting_permission'))",
            )?;
            let run_candidates: Vec<ActiveRunCandidate> = run_stmt
                .query_map([], |r| {
                    Ok(ActiveRunCandidate {
                        thread_id: r.get(0)?,
                        swarm_id: r.get(1)?,
                        origin: r.get(2)?,
                        sess_id: r.get(3)?,
                        sess_state: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut orphan_active_runs: i64 = 0;
            for cand in run_candidates {
                let live_warm_async_run = cand.sess_state.as_deref() == Some("idle")
                    && cand.sess_id.as_deref().is_some_and(|sid| {
                        live_thread_sessions.contains(&(cand.thread_id.as_str(), sid))
                    })
                    && !(cand.origin == "subagent_tool" && cand.swarm_id.is_none());
                if !live_warm_async_run {
                    orphan_active_runs += 1;
                }
            }
            ensure!(
                orphan_active_runs == 0,
                "[{host_name}] post-bounce recovery failed: {orphan_active_runs} active agent_runs remain on dead/missing ACP sessions"
            );

            let mut swarm_stmt = conn.prepare_cached(
                "SELECT g.thread_id
                 FROM swarm_groups g
                 WHERE g.status IN ('active', 'waiting')
                   AND NOT EXISTS (
                       SELECT 1 FROM acp_sessions s
                       WHERE s.thread_id = g.thread_id
                         AND s.state IN ('starting', 'running', 'waiting_permission')
                   )",
            )?;
            let swarm_threads: Vec<String> = swarm_stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut idle_sess_stmt = conn.prepare_cached(
                "SELECT id FROM acp_sessions WHERE thread_id = ?1 AND state = 'idle'",
            )?;
            let mut orphan_active_swarms: i64 = 0;
            for thread_id in swarm_threads {
                let idle_sids: Vec<String> = idle_sess_stmt
                    .query_map([thread_id.as_str()], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let has_live_warm_idle = idle_sids
                    .iter()
                    .any(|sid| live_thread_sessions.contains(&(thread_id.as_str(), sid.as_str())));
                if !has_live_warm_idle {
                    orphan_active_swarms += 1;
                }
            }
            ensure!(
                orphan_active_swarms == 0,
                "[{host_name}] post-bounce recovery failed: {orphan_active_swarms} active swarm_groups remain on threads without active ACP sessions"
            );
        }
        world.hit("oracle.post_bounce_recovery_checked");
        Ok(())
    }

    fn check_post_bounce_recovery_all(world: &SimWorld, cache: &StepSnapshotCache) -> Result<()> {
        for (host_name, handle) in &world.servers {
            if let Some(server) = handle.server()
                && handle.ever_bounced.load(Ordering::SeqCst)
                && let Some(snap) = cache.server(host_name)
            {
                let mut ran = false;
                cache.with_server_ro_conn(host_name, |conn| {
                    ran = true;
                    Self::check_post_bounce_recovery_inner(
                        world,
                        host_name,
                        &server,
                        snap,
                        Some(conn),
                    )
                })?;
                if !ran {
                    Self::check_post_bounce_recovery_inner(world, host_name, &server, snap, None)?;
                }
            }
        }
        Ok(())
    }

    /// #2 (P0 #2): At quiescence, no outbox items remain `Queued`, `InFlight`, OR unexpected `Failed`
    /// on ANY live simulated client.
    fn check_outbox_drained(&self, world: &SimWorld) -> Result<()> {
        for client_name in world.client_names() {
            let items = world.client_sync_items_on(&client_name);
            for it in &items {
                match it.state {
                    SyncItemState::Queued | SyncItemState::InFlight => {
                        bail!(
                            "[{client_name}] Outbox item {} ({}) for host {} still {:?} at quiescence; host_summaries={:?}",
                            it.mutation_id,
                            it.card_title,
                            it.host_id,
                            it.state,
                            world.client_host_summaries_on(&client_name)
                        );
                    }
                    SyncItemState::Failed if !self.allow_failed_ids.contains(&it.mutation_id) => {
                        bail!(
                            "[{client_name}] Unexpected SyncItemState::Failed outbox item {} ({}) for host {} at quiescence: msg={:?}",
                            it.mutation_id,
                            it.card_title,
                            it.host_id,
                            it.message
                        );
                    }
                    SyncItemState::Conflict | SyncItemState::Failed => {}
                }
            }
        }
        Ok(())
    }

    /// Verifies that a visible Card is completely readable via `MultiHostClient`
    /// (`card.get` returns a complete deserializable `Card` + `timeline.list` returns a valid events array).
    pub fn assert_card_complete_and_readable(
        world: &mut SimWorld,
        card_id: &str,
        project_id: &str,
    ) -> Result<Card> {
        let raw_card = world.client_call(
            "card.get",
            serde_json::json!({ "card_id": card_id, "view": "full" }),
            Some(project_id),
        )?;
        let card: Card = serde_json::from_value(raw_card.clone()).map_err(|e| {
            anyhow::anyhow!(
                "card.get({card_id}) returned incomplete/unparseable Card payload: {e}; raw={raw_card}"
            )
        })?;
        ensure!(
            card.id == card_id
                && !card.project_id.trim().is_empty()
                && !card.title.trim().is_empty()
                && !card.stage.trim().is_empty(),
            "card.get({card_id}) returned incomplete Card fields: {card:?}"
        );
        let timeline = world.client_call(
            "timeline.list",
            serde_json::json!({
                "card_id": card_id,
                "tail": true,
                "limit": 50,
                "view": "full",
            }),
            Some(project_id),
        )?;
        ensure!(
            timeline.get("events").and_then(|v| v.as_array()).is_some(),
            "timeline.list({card_id}) returned malformed payload without events array: {timeline}"
        );
        Ok(card)
    }

    /// Verifies that a newly created project terminal is IMMEDIATELY placed under its Project
    /// in the pure UI terminal projection (`canban_ui::terminals::entries` + `worktrees::entry_scope`)
    /// via its seeded `cwd` / `terminal_contexts` entry — never transiently falling into
    /// `"Other"` / `WorktreeScope::Unassigned`.
    pub fn assert_terminal_in_project(
        world: &SimWorld,
        terminal_id: &str,
        expected_project_id: &str,
    ) -> Result<()> {
        let merged = world.client_merged_snapshot()?;
        let rows = canban_ui::terminals::entries(&merged);
        let entry = rows
            .iter()
            .find(|e| e.saved.id == terminal_id)
            .ok_or_else(|| {
                anyhow::anyhow!("terminal {terminal_id} missing from merged_snapshot entries")
            })?;
        let scope = canban_ui::terminals::worktrees::entry_scope(&merged, entry);
        ensure!(
            entry.project_id.as_deref() == Some(expected_project_id)
                && entry.project_name != "Other"
                && !matches!(
                    scope,
                    canban_ui::terminals::worktrees::WorktreeScope::Unassigned(_)
                )
                && scope.project_id(&merged).as_deref() == Some(expected_project_id),
            "terminal {terminal_id} landed outside project {expected_project_id}: project_id={:?}, project_name={:?}, scope={:?}",
            entry.project_id,
            entry.project_name,
            scope
        );

        // Single-source-of-truth invariant: independent terminals get immediate Project placement
        // from their seeded/observed `terminal_contexts` (`cwd` + `project_id`), not a durable
        // `origin_project_id` field.
        if entry.agent.is_none() && !entry.saved.is_special_session() {
            let ctx = merged
                .terminal_contexts
                .iter()
                .find(|c| c.terminal_id == terminal_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "independent terminal {terminal_id} missing seeded terminal_context for project {expected_project_id}"
                    )
                })?;
            ensure!(
                ctx.cwd.is_some() && ctx.project_id.as_deref() == Some(expected_project_id),
                "independent terminal {terminal_id} has incomplete seeded context: {ctx:?}"
            );
        }
        Ok(())
    }

    /// Verifies that `canban_ui::terminals::fallback_after_close` strictly obeys the 4-tier
    /// priority order: `same worktree -> same project -> same host -> cross host`, and never
    /// selects a closed, closing, or missing terminal.
    pub fn assert_close_fallback_priority(
        snapshot: &Snapshot,
        rows: &[canban_ui::terminals::Entry],
        closing: &BTreeSet<String>,
        closed_id: &str,
    ) -> Result<Option<String>> {
        let Some(closed) = rows.iter().find(|e| e.saved.id == closed_id) else {
            bail!("closed terminal {closed_id} missing from rows");
        };
        let actual = canban_ui::terminals::fallback_after_close(snapshot, rows, closing, closed_id);
        let others: Vec<&canban_ui::terminals::Entry> = rows
            .iter()
            .filter(|e| e.saved.id != closed_id && e.listed() && !closing.contains(&e.saved.id))
            .collect();
        if others.is_empty() {
            ensure!(
                actual.is_none(),
                "expected None when no live terminals remain after closing {closed_id}, got {actual:?}"
            );
            return Ok(None);
        }
        let chosen_id = actual.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "fallback_after_close returned None while {} live terminals remained after closing {closed_id}",
                others.len()
            )
        })?;
        let chosen = others
            .iter()
            .copied()
            .find(|e| e.saved.id == chosen_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "fallback_after_close picked non-live/missing/closing terminal {chosen_id} after closing {closed_id}"
                )
            })?;

        let closed_loc = canban_ui::terminals::worktrees::location_key(closed);
        let chosen_loc = canban_ui::terminals::worktrees::location_key(chosen);
        let closed_pid =
            canban_ui::terminals::worktrees::entry_scope(snapshot, closed).project_id(snapshot);
        let chosen_pid =
            canban_ui::terminals::worktrees::entry_scope(snapshot, chosen).project_id(snapshot);

        let has_same_worktree = others
            .iter()
            .any(|e| canban_ui::terminals::worktrees::location_key(e) == closed_loc);
        let has_same_project = closed_pid.is_some()
            && others.iter().any(|e| {
                canban_ui::terminals::worktrees::entry_scope(snapshot, e).project_id(snapshot)
                    == closed_pid
            });
        let has_same_host = others.iter().any(|e| e.host_id == closed.host_id);

        if has_same_worktree {
            ensure!(
                chosen_loc == closed_loc,
                "closing {closed_id} violated Tier 1 (same worktree {closed_loc}): picked {chosen_id} in {chosen_loc}"
            );
        } else if has_same_project {
            ensure!(
                chosen_pid == closed_pid,
                "closing {closed_id} violated Tier 2 (same project {closed_pid:?}): picked {chosen_id} in {chosen_pid:?}"
            );
        } else if has_same_host {
            ensure!(
                chosen.host_id == closed.host_id,
                "closing {closed_id} violated Tier 3 (same host {}): picked {chosen_id} on host {}",
                closed.host_id,
                chosen.host_id
            );
        }

        Ok(Some(chosen_id.to_owned()))
    }

    /// #2 & #4 (P0 #2 + P1 full convergence): At quiescence, `client.merged_snapshot()` on EVERY
    /// live simulated client matches every enabled live server across normalized Cards, Projects,
    /// WorkflowRuns, Terminals, CardReads, Reminders, GlobalEnv, and empty `pending_sync` —
    /// exempting ONLY the exact `(host_id, raw_card_id)` pairs with an active
    /// `SyncItemState::Conflict`, and FAILING if any live enabled host is still disconnected!
    pub(crate) fn check_client_server_convergence_with(
        &self,
        world: &SimWorld,
        allow_failed: impl Fn(&canban_types::SyncItemView) -> bool,
    ) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_client_server_convergence_cached(world, &cache, allow_failed)
    }

    fn check_client_server_convergence_cached(
        &self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
        allow_failed: impl Fn(&canban_types::SyncItemView) -> bool,
    ) -> Result<()> {
        let local_global_env = cache.server("local-server").map(|s| &s.global_env);

        for client_name in world.client_names() {
            let has_local = world
                .client_named(&client_name)
                .is_some_and(|c| c.capabilities().local_host);
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let summaries = world.client_host_summaries_on(&client_name);
            let sync_items = world.client_sync_items_on(&client_name);

            let mut conflict_cards: BTreeSet<(String, String)> = BTreeSet::new();
            for item in &sync_items {
                match item.state {
                    SyncItemState::Conflict => {
                        let raw_cid = strip_host_prefix(&item.card_id);
                        conflict_cards.insert((item.host_id.clone(), raw_cid));
                    }
                    SyncItemState::Failed => {
                        if !self.allow_failed_ids.contains(&item.mutation_id) && !allow_failed(item)
                        {
                            bail!(
                                "[{client_name}] Unexpected Failed sync item {} on host {} during convergence check: {:?}",
                                item.mutation_id,
                                item.host_id,
                                item.message
                            );
                        }
                        let raw_cid = strip_host_prefix(&item.card_id);
                        conflict_cards.insert((item.host_id.clone(), raw_cid));
                    }
                    SyncItemState::Queued | SyncItemState::InFlight => {}
                }
            }

            let env_status = world.client_global_env_status_on(&client_name);

            for (host_name, handle) in &world.servers {
                if handle.server().is_none() {
                    continue;
                }
                let client_host_id = if host_name == "local-server" {
                    "local"
                } else {
                    host_name.as_str()
                };
                if client_host_id == "local" && !has_local {
                    continue;
                }
                if let Some(summary) = summaries.iter().find(|s| s.id == client_host_id) {
                    let is_disabled = matches!(
                        &summary.connection,
                        HostConnectionState::Offline { error, .. }
                            if error.eq_ignore_ascii_case("disabled")
                    );
                    if is_disabled {
                        continue;
                    }
                    ensure!(
                        matches!(summary.connection, HostConnectionState::Connected { .. }),
                        "[{client_name}][{client_host_id}] enabled server is NOT Connected at quiescence (state={:?})",
                        summary.connection
                    );
                } else if client_host_id != "local" {
                    bail!(
                        "[{client_name}][{client_host_id}] live remote host missing from client host_summaries at quiescence"
                    );
                }

                let Some(srv_snap) = cache.server(host_name) else {
                    continue;
                };
                assert_host_converged(client_host_id, srv_snap, merged, &conflict_cards)
                    .with_context(|| format!("client '{client_name}' convergence check failed"))?;

                if has_local
                    && client_host_id != "local"
                    && env_status.synced_hosts.iter().any(|h| h == client_host_id)
                    && let Some(local_env) = local_global_env
                {
                    ensure!(
                        &srv_snap.global_env == local_env,
                        "[{client_name}][{client_host_id}] global_env diverged from local-server despite synced_hosts membership: server={:?} local={:?}",
                        srv_snap.global_env,
                        local_env
                    );
                }
            }
        }
        Ok(())
    }

    /// Shadow UI `CommittedWrites` write-receipt overlay oracle:
    /// runs REAL `canban_ui::presenter::CommittedWrites` (`reconcile_runtime` + `reconcile`) over
    /// every client's `merged_snapshot`, asserting monotonic card revisions across lagging/faulted
    /// snapshots, zero duplicate entities, and clean overlay drain at quiescence matching servers.
    pub fn check_ui_committed_writes(
        &mut self,
        world: &SimWorld,
        at_quiescence: bool,
    ) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_ui_committed_writes_cached(world, at_quiescence, &cache)
    }

    fn check_ui_committed_writes_cached(
        &mut self,
        world: &SimWorld,
        at_quiescence: bool,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        world.hit("oracle.ui_committed_writes_checked");

        let mut live_servers: BTreeMap<String, (String, &Snapshot)> = BTreeMap::new();
        for (host_name, handle) in &world.servers {
            if handle.server().is_some()
                && let Some(snap) = cache.server(host_name)
            {
                let norm_host = normalize_client_host_id(host_name);
                live_servers.insert(norm_host, (host_name.clone(), snap));
            }
        }

        for client_name in world.client_names() {
            let Some(writes) = self.shadow_ui_writes.get_mut(&client_name) else {
                continue;
            };
            let raw_merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let sync_items = world.client_sync_items_on(&client_name);
            let conflict_cards: BTreeSet<(String, String)> = sync_items
                .iter()
                .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
                .map(|it| {
                    (
                        normalize_client_host_id(&it.host_id),
                        strip_host_prefix(&it.card_id),
                    )
                })
                .collect();

            // 1. Runtime-only reconcile must NEVER evict durable card receipts.
            let pending_cards_before = writes.pending_card_count();
            let mut rt_probe = raw_merged.clone();
            writes.reconcile_runtime(&mut rt_probe);
            ensure!(
                writes.pending_card_count() == pending_cards_before,
                "[{client_name}] UI CommittedWrites::reconcile_runtime unexpectedly evicted durable card receipts ({} -> {})",
                pending_cards_before,
                writes.pending_card_count()
            );

            // 2. Full UI projection reconcile over the live merged_snapshot.
            let mut projected = raw_merged.clone();
            writes.reconcile(&mut projected);

            // Verify no duplicate cards, terminals, worktrees, or schedule_states were introduced.
            let mut seen_cards = BTreeSet::new();
            let mut proj_card_revs: BTreeMap<String, u64> = BTreeMap::new();
            for c in &projected.cards {
                ensure!(
                    seen_cards.insert(c.id.clone()),
                    "[{client_name}] UI CommittedWrites overlay introduced duplicate Card ID {}",
                    c.id
                );
                proj_card_revs.insert(c.id.clone(), c.revision);
            }
            let mut seen_terms = BTreeSet::new();
            for t in &projected.terminals {
                ensure!(
                    seen_terms.insert(t.id.clone()),
                    "[{client_name}] UI CommittedWrites overlay introduced duplicate Terminal ID {}",
                    t.id
                );
            }
            let mut seen_wts = BTreeSet::new();
            for wt in &projected.worktrees {
                ensure!(
                    seen_wts.insert(wt.id.clone()),
                    "[{client_name}] UI CommittedWrites overlay introduced duplicate Worktree ID {}",
                    wt.id
                );
            }
            let mut seen_scheds = BTreeSet::new();
            for st in &projected.schedule_states {
                ensure!(
                    seen_scheds.insert(st.id.clone()),
                    "[{client_name}] UI CommittedWrites overlay introduced duplicate ScheduleState ID {}",
                    st.id
                );
            }

            // 3. Monotonic revision assertion against all recorded UI write receipts.
            for c in &projected.cards {
                let host_id = projected
                    .entity_hosts
                    .get(&c.id)
                    .map(String::as_str)
                    .or_else(|| canban_types::split_qualified_host_id(&c.id).map(|(h, _)| h))
                    .unwrap_or("local");
                let norm_host = normalize_client_host_id(host_id);
                let raw_cid = strip_host_prefix(&c.id);
                if conflict_cards.contains(&(norm_host.clone(), raw_cid)) {
                    continue;
                }
                let raw_pid = strip_host_prefix(&c.project_id);
                let project_archived = !raw_pid.is_empty()
                    && (self
                        .archived_projects
                        .contains(&(norm_host.clone(), raw_pid.clone()))
                        || live_servers
                            .get(&norm_host)
                            .is_some_and(|(_, s)| !s.projects.iter().any(|p| p.id == raw_pid)));
                if project_archived {
                    continue;
                }
                let key = (client_name.clone(), c.id.clone());
                if let Some(&floor) = self.shadow_ui_card_rev.get(&key) {
                    ensure!(
                        c.revision >= floor,
                        "[{client_name}] UI COMMITTED_WRITES MONOTONICITY VIOLATION: projected Card {} regressed to rev {} < recorded floor {floor}",
                        c.id,
                        c.revision
                    );
                    if c.revision > floor {
                        self.shadow_ui_card_rev.insert(key, c.revision);
                    }
                }
            }

            let tracked_floors: Vec<(String, u64)> = self
                .shadow_ui_card_rev
                .iter()
                .filter(|((c, _), _)| c == &client_name)
                .map(|((_, cid), &rev)| (cid.clone(), rev))
                .collect();
            for (cid, min_rev) in tracked_floors {
                let host_id = projected
                    .entity_hosts
                    .get(&cid)
                    .map(String::as_str)
                    .or_else(|| canban_types::split_qualified_host_id(&cid).map(|(h, _)| h))
                    .unwrap_or("local");
                let norm_host = normalize_client_host_id(host_id);
                let raw_cid = strip_host_prefix(&cid);
                if conflict_cards.contains(&(norm_host.clone(), raw_cid.clone())) {
                    continue;
                }
                let proj_archived = self
                    .card_projects
                    .get(&(norm_host.clone(), raw_cid.clone()))
                    .is_some_and(|raw_pid| {
                        self.archived_projects
                            .contains(&(norm_host.clone(), raw_pid.clone()))
                            || live_servers
                                .get(&norm_host)
                                .is_some_and(|(_, s)| !s.projects.iter().any(|p| p.id == *raw_pid))
                    });
                if proj_archived {
                    continue;
                }
                if let Some(&proj_rev) = proj_card_revs.get(&cid) {
                    ensure!(
                        proj_rev >= min_rev,
                        "[{client_name}] UI COMMITTED_WRITES VIOLATION: Card {cid} projected rev {proj_rev} < recorded receipt rev {min_rev}"
                    );
                } else if live_servers
                    .get(&norm_host)
                    .is_some_and(|(_, s)| s.cards.iter().any(|c| c.id == raw_cid))
                {
                    bail!(
                        "[{client_name}] UI COMMITTED_WRITES VIOLATION: Card {cid} (min_rev={min_rev}) vanished from UI-projected snapshot despite existing on live server [{norm_host}]"
                    );
                }
            }

            // 4. At quiescence, reconcile any pending comment overlays against authoritative server
            //    events and assert all pending overlays drained cleanly (for conflict-free clients).
            if at_quiescence {
                let pending_comment_cards = writes.pending_comment_card_ids();
                for cid in pending_comment_cards {
                    let host_id = projected
                        .entity_hosts
                        .get(&cid)
                        .map(String::as_str)
                        .or_else(|| canban_types::split_qualified_host_id(&cid).map(|(h, _)| h))
                        .unwrap_or("local");
                    let srv_name = normalize_server_host_name(host_id);
                    let raw_cid = strip_host_prefix(&cid);
                    if let Some(srv) = world.server(&srv_name)
                        && let Ok(all_events) = srv.events()
                    {
                        let mut card_evs: Vec<canban_types::Event> = all_events
                            .into_iter()
                            .filter(|e| e.card_id == raw_cid)
                            .collect();
                        for ev in &mut card_evs {
                            ev.card_id = cid.clone();
                        }
                        writes.reconcile_card_events(&cid, &card_evs);
                    }
                }

                if sync_items.is_empty() {
                    ensure!(
                        writes.pending_card_count() == 0
                            && writes.pending_card_revisions().is_empty()
                            && writes.pending_comment_count() == 0
                            && writes.pending_deleted_comment_count() == 0
                            && writes.pending_terminal_count() == 0
                            && writes.pending_card_read_count() == 0
                            && writes.pending_schedule_state_count() == 0
                            && writes.pending_review_draft_count() == 0
                            && writes.pending_worktree_count() == 0
                            && writes.pending_env_update_count() == 0
                            && writes.pending_chat_thread_count() == 0
                            && writes.pending_bot_count() == 0
                            && writes.pending_bot_schedule_count() == 0
                            && writes.pending_action_count() == 0
                            && writes.pending_channel_count() == 0,
                        "[{client_name}] UI CommittedWrites did not drain cleanly at quiescence: cards={} ({:?}) card_revs={:?} comments={} deleted_comments={} terminals={} card_reads={} schedules={} drafts={} worktrees={} env={} chat_threads={} bots={} bot_schedules={} actions={} channels={}",
                        writes.pending_card_count(),
                        writes.pending_card_ids(),
                        writes.pending_card_revisions(),
                        writes.pending_comment_count(),
                        writes.pending_deleted_comment_count(),
                        writes.pending_terminal_count(),
                        writes.pending_card_read_count(),
                        writes.pending_schedule_state_count(),
                        writes.pending_review_draft_count(),
                        writes.pending_worktree_count(),
                        writes.pending_env_update_count(),
                        writes.pending_chat_thread_count(),
                        writes.pending_bot_count(),
                        writes.pending_bot_schedule_count(),
                        writes.pending_action_count(),
                        writes.pending_channel_count(),
                    );
                    // Also verify projected snapshot equals authoritative server state on every live host.
                    for (norm_host, (_, srv_snap)) in &live_servers {
                        if norm_host == "local"
                            && !world
                                .client_named(&client_name)
                                .is_some_and(|c| c.capabilities().local_host)
                        {
                            continue;
                        }
                        assert_host_converged(norm_host, srv_snap, &projected, &conflict_cards)
                            .with_context(|| {
                                format!(
                                    "[{client_name}] UI CommittedWrites-projected snapshot diverged from authoritative server [{norm_host}] at quiescence"
                                )
                            })?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Shadow UI `SnapshotIndex` / `build_card_status` (QueueIndex) / `LinkLookup` / `KnownTagsIndex`
    /// parity oracle over every live client's `merged_snapshot`.
    pub fn check_ui_index_oracle(&mut self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_ui_index_oracle_cached(world, &cache)
    }

    fn check_ui_index_oracle_cached(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        world.hit("oracle.ui_index_checked");

        for client_name in world.client_names() {
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let prev = self.shadow_ui_index.get(&client_name);
            let prev_matched = prev.is_some_and(|p| p.matches_workspace(merged));
            let reused = canban_ui::index::SnapshotIndex::reuse_or_build(prev, merged);

            if let Some(prev_rc) = prev
                && prev_matched
            {
                ensure!(
                    Rc::ptr_eq(prev_rc, &reused) && prev_rc.generation == reused.generation,
                    "[{client_name}] SnapshotIndex::reuse_or_build rebuilt unnecessarily despite matching workspace"
                );
            }
            ensure!(
                reused.matches_workspace(merged),
                "[{client_name}] SnapshotIndex::matches_workspace returned false for its own snapshot"
            );

            // Structural parity against a fresh `SnapshotIndex::build(&merged)`.
            let fresh = canban_ui::index::SnapshotIndex::build(merged);
            ensure!(
                reused.projects == fresh.projects
                    && reused.project_order == merged.projects
                    && reused.cards == fresh.cards
                    && reused.cards.len() == merged.cards.len()
                    && reused.card_summaries == merged.card_summaries
                    && reused.last_event_by_card == fresh.last_event_by_card
                    && reused.reply_counts == fresh.reply_counts
                    && reused.artifacts == merged.artifacts
                    && reused.artifact_counts == fresh.artifact_counts
                    && reused.github_issues == fresh.github_issues
                    && reused.project_has_deliver == fresh.project_has_deliver
                    && reused.project_has_github_cards == fresh.project_has_github_cards
                    && reused.explicit_body_tags == fresh.explicit_body_tags
                    && reused.review_drafts == fresh.review_drafts,
                "[{client_name}] SnapshotIndex::reuse_or_build diverged from fresh SnapshotIndex::build"
            );

            // Runtime-only mutations (`merging_cards`, `terminals`, `terminal_contexts`) must
            // preserve the exact `Rc<SnapshotIndex>` generation without rebuilding.
            let mut rt_only = merged.clone();
            rt_only.merging_cards.push("__sim_runtime_probe__".into());
            let rt_reused =
                canban_ui::index::SnapshotIndex::reuse_or_build(Some(&reused), &rt_only);
            ensure!(
                Rc::ptr_eq(&reused, &rt_reused) && reused == rt_reused,
                "[{client_name}] SnapshotIndex::reuse_or_build failed to reuse Rc across runtime-only update"
            );

            // QueueIndex (`build_card_status`) parity against direct `is_merging` / `card_status_specs`.
            let status_map = canban_ui::index::build_card_status(merged);
            let active_count = merged.cards.iter().filter(|c| c.active()).count();
            ensure!(
                status_map.len() == active_count,
                "[{client_name}] build_card_status returned {} entries for {active_count} active cards",
                status_map.len()
            );
            for card in merged.cards.iter().filter(|c| c.active()) {
                let digest = status_map.get(&card.id).with_context(|| {
                    format!(
                        "[{client_name}] active Card {} missing from build_card_status",
                        card.id
                    )
                })?;
                ensure!(
                    digest.is_merging == canban_ui::components::activity::is_merging(merged, card),
                    "[{client_name}] QueueIndex is_merging mismatch for Card {}: indexed={} direct={}",
                    card.id,
                    digest.is_merging,
                    canban_ui::components::activity::is_merging(merged, card)
                );
                let direct_normal =
                    canban_ui::components::activity::card_status_specs(merged, card, false);
                ensure!(
                    digest.specs_normal == direct_normal,
                    "[{client_name}] QueueIndex specs_normal mismatch for Card {}: indexed={:?} direct={:?}",
                    card.id,
                    digest.specs_normal,
                    direct_normal
                );
                let direct_ui_merging =
                    canban_ui::components::activity::card_status_specs(merged, card, true);
                ensure!(
                    digest.specs_ui_merging == direct_ui_merging,
                    "[{client_name}] QueueIndex specs_ui_merging mismatch for Card {}: indexed={:?} direct={:?}",
                    card.id,
                    digest.specs_ui_merging,
                    direct_ui_merging
                );
            }

            // `LinkLookup` & `KnownTagsIndex` parity against raw snapshot.
            // Multiple offline-queued `card.create` drafts can share provisional `number == 0`;
            // `LinkLookup::build` iterates `SnapshotIndex::cards` in deterministic `card.id` order.
            let link_lookup = canban_ui::index::LinkLookup::build(&reused);
            let known_tags = canban_ui::index::KnownTagsIndex::build(&reused, &BTreeSet::new());
            let mut non_removed: Vec<&Card> = merged
                .cards
                .iter()
                .filter(|c| c.removed_at.is_none())
                .collect();
            non_removed.sort_by(|a, b| a.id.cmp(&b.id));
            let mut seen_num: BTreeSet<(String, u64)> = BTreeSet::new();
            for card in non_removed {
                let proj_has_gh = merged
                    .projects
                    .iter()
                    .any(|p| p.id == card.project_id && p.github.is_some());
                if seen_num.insert((card.project_id.clone(), card.number)) {
                    let expected_ref = (!proj_has_gh).then_some(card.id.as_str());
                    let actual_ref = link_lookup.resolve_card_number(&card.project_id, card.number);
                    ensure!(
                        actual_ref == expected_ref,
                        "[{client_name}] LinkLookup::resolve_card_number({}, {}) expected {:?}, got {:?}",
                        card.project_id,
                        card.number,
                        expected_ref,
                        actual_ref
                    );
                }
                let expected_tags = canban_ui::tags::card_tags(
                    card,
                    &known_tags.for_project(Some(&card.project_id)),
                );
                ensure!(
                    known_tags.tags_for_card(&card.id) == expected_tags,
                    "[{client_name}] KnownTagsIndex mismatch for Card {}",
                    card.id
                );
            }

            // Bot-only `@` completion invariants: `@` autocomplete candidates contain
            // enabled Bots on the target host only (never runtimes or legacy role identities).
            {
                let default_runtimes = canban_types::Config::default().runtimes;
                let local_tags = BTreeSet::new();
                for proj in &merged.projects {
                    let target_host = merged.project_host(&proj.id);
                    let expected_enabled_bot_slugs: BTreeSet<&str> = merged
                        .bots
                        .iter()
                        .filter(|b| {
                            b.enabled
                                && merged.host_of(&b.id) == target_host
                                && !b.slug.trim().is_empty()
                        })
                        .map(|b| b.slug.trim())
                        .collect();
                    let cands = canban_ui::references::local_candidates_with_format(
                        merged,
                        &default_runtimes,
                        &local_tags,
                        &proj.id,
                        '@',
                        "",
                        nsh_base::EditorRange::new(
                            nsh_base::EditorPosition::new(0, 0),
                            nsh_base::EditorPosition::new(0, 0),
                        ),
                        canban_ui::references::ReferenceFormat::Markdown,
                    );
                    let mut seen_slugs = BTreeSet::new();
                    for item in &cands {
                        let slug = item.label.trim_start_matches('@');
                        ensure!(
                            expected_enabled_bot_slugs.contains(slug),
                            "[{client_name}] '@' completion leaked non-bot or disabled candidate {:?} for project {}",
                            item.label,
                            proj.id
                        );
                        ensure!(
                            seen_slugs.insert(slug.to_owned()),
                            "[{client_name}] duplicate '@' completion candidate {:?}",
                            item.label
                        );
                    }
                    ensure!(
                        seen_slugs.len() == expected_enabled_bot_slugs.len(),
                        "[{client_name}] '@' completion missing enabled bots for {}: got={seen_slugs:?} expected={expected_enabled_bot_slugs:?}",
                        proj.id
                    );
                }
            }

            self.shadow_ui_index.insert(client_name, reused);
        }
        Ok(())
    }

    /// Shadow UI `overview` row/attention/unread/standalone-terminal classification oracle over
    /// every live client's `merged_snapshot`.
    pub fn check_ui_overview_oracle(&self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_ui_overview_oracle_cached(world, &cache)
    }

    fn check_ui_overview_oracle_cached(
        &self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        use canban_ui::overview::{
            Icon, Tone, describe_row_at, describe_standalone_terminal, describe_unread_update,
            running_agents_count_from, standalone_terminal_is_running,
            standalone_terminal_needs_you,
        };

        world.hit("oracle.ui_overview_checked");
        let now_ms = world.now_ms();
        const MACHINE_PREFIXES: &[&str] = &[
            "completed: ",
            "blocked: ",
            "failed: ",
            "backlog: ",
            "Returned to Backlog: ",
        ];

        for client_name in world.client_names() {
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let card_ids: BTreeSet<&str> = merged.cards.iter().map(|c| c.id.as_str()).collect();
            let rows = canban_notifications::overview_at(merged, now_ms);
            let reminders = canban_notifications::reminders(merged);
            let entries = canban_ui::terminals::entries(merged);

            // 1. Overview rows & `describe_row_at` classification invariants.
            for row in &rows {
                ensure!(
                    card_ids.contains(row.card.id.as_str()),
                    "[{client_name}] overview() emitted row {} for missing Card {}",
                    row.id,
                    row.card.id
                );
                if row.card.archived_at.is_some() {
                    ensure!(
                        !row.reasons
                            .iter()
                            .any(|r| matches!(r.source.as_str(), "review" | "task")),
                        "[{client_name}] overview() emitted review/task gate on archived Card {}: {:?}",
                        row.card.id,
                        row.reasons
                    );
                }
                let ev = describe_row_at(merged, row, now_ms);
                ensure!(
                    !ev.headline.trim().is_empty(),
                    "[{client_name}] overview::describe_row returned empty headline for row {}",
                    row.id
                );
                if row.actionable() {
                    ensure!(
                        !row.reasons.is_empty() && !ev.live,
                        "[{client_name}] actionable overview row {} must have reasons and live=false (reasons={}, live={})",
                        row.id,
                        row.reasons.len(),
                        ev.live
                    );
                    if row.reasons.len() == 1 {
                        let reason = &row.reasons[0];
                        if reason.source == "runtime"
                            && row.agent().map(|a| a.runtime_status_at(now_ms)) == Some("blocked")
                            && row
                                .agent()
                                .and_then(|a| a.lifecycle.waiting.as_ref())
                                .is_some_and(|w| w.kind == "permission")
                        {
                            ensure!(
                                ev.icon == Icon::ShieldAlert
                                    && ev.tone == Tone::Attention
                                    && ev.headline == "Permission required",
                                "[{client_name}] permission-blocked row {} misclassified: {ev:?}",
                                row.id
                            );
                        }
                        if reason.source == "review" {
                            let lower = reason.message.to_lowercase();
                            let is_merge = (row.card.hold_auto_merge && !row.card.resolved())
                                || lower.contains("merge")
                                || lower.contains("conflict")
                                || lower.contains("upstream")
                                || lower.contains("fast-forward")
                                || lower.contains("diverged");
                            if is_merge {
                                ensure!(
                                    ev.icon == Icon::GitMerge && ev.tone == Tone::Attention,
                                    "[{client_name}] merge-gate review row {} misclassified: {ev:?}",
                                    row.id
                                );
                            } else {
                                ensure!(
                                    ev.icon == Icon::Eye
                                        && ev.tone == Tone::Attention
                                        && ev.headline == "Ready for review",
                                    "[{client_name}] normal review row {} misclassified: {ev:?}",
                                    row.id
                                );
                            }
                        }
                    }
                    if let Some(detail) = ev.detail.as_deref() {
                        for prefix in MACHINE_PREFIXES {
                            ensure!(
                                !detail.starts_with(prefix),
                                "[{client_name}] overview::describe_row leaked raw machine prefix {prefix:?} in detail {detail:?}"
                            );
                        }
                    }
                } else if row.group == "Working"
                    && row
                        .agent()
                        .is_some_and(|a| !a.finished() && a.connection_state == "connected")
                {
                    ensure!(
                        ev.live && ev.tone == Tone::Info && ev.headline == "Working",
                        "[{client_name}] working row {} misclassified: {ev:?}",
                        row.id
                    );
                } else if row.group == "Idle"
                    && row
                        .agent()
                        .is_none_or(|a| !a.finished() && a.connection_state == "connected")
                {
                    ensure!(
                        !ev.live && ev.tone == Tone::Neutral && ev.headline == "Idle",
                        "[{client_name}] idle row {} misclassified: {ev:?}",
                        row.id
                    );
                }
            }

            // 2. Unread updates (`describe_unread_update`) prefix-stripping & semantic icon checks.
            for rem in &reminders {
                let uev = describe_unread_update(Some(rem));
                ensure!(
                    !uev.headline.trim().is_empty() && !uev.live,
                    "[{client_name}] describe_unread_update invalid for reminder {}: {uev:?}",
                    rem.id
                );
                if let Some(detail) = uev.detail.as_deref() {
                    for prefix in MACHINE_PREFIXES {
                        ensure!(
                            !detail.starts_with(prefix),
                            "[{client_name}] describe_unread_update leaked raw machine prefix {prefix:?} in detail {detail:?}"
                        );
                    }
                }
                if let Some(ev) = rem.event.as_ref() {
                    match ev.kind.as_str() {
                        "comment.replied" => ensure!(
                            uev.icon == Icon::MessageSquare && uev.tone == Tone::Info,
                            "[{client_name}] comment.replied reminder misclassified: {uev:?}"
                        ),
                        "execution.reported" => match ev.state.as_deref().unwrap_or("completed") {
                            "backlog" => ensure!(
                                uev.icon == Icon::Undo
                                    && uev.tone == Tone::Neutral
                                    && uev.headline == "Returned to Backlog",
                                "[{client_name}] backlog execution.reported misclassified: {uev:?}"
                            ),
                            "blocked" => ensure!(
                                uev.icon == Icon::CirclePause && uev.tone == Tone::Attention,
                                "[{client_name}] blocked execution.reported misclassified: {uev:?}"
                            ),
                            "failed" => ensure!(
                                uev.icon == Icon::TriangleAlert && uev.tone == Tone::Danger,
                                "[{client_name}] failed execution.reported misclassified: {uev:?}"
                            ),
                            _ => ensure!(
                                uev.icon == Icon::Check && uev.tone == Tone::Success,
                                "[{client_name}] completed execution.reported misclassified: {uev:?}"
                            ),
                        },
                        _ => {}
                    }
                }
            }

            // 3. Standalone terminal routing (`needs_you` vs `is_running` mutual exclusion) & counts.
            let mut expected_standalone_running = 0usize;
            for entry in &entries {
                let needs_you = standalone_terminal_needs_you(merged, entry);
                let is_running = standalone_terminal_is_running(merged, entry);
                ensure!(
                    !(needs_you && is_running),
                    "[{client_name}] standalone terminal {} classified as BOTH needs_you and running",
                    entry.saved.id
                );
                if entry.agent.is_some() {
                    ensure!(
                        !needs_you && !is_running,
                        "[{client_name}] card-bound agent terminal {} leaked into standalone classification",
                        entry.saved.id
                    );
                }
                if is_running {
                    expected_standalone_running += 1;
                }
                if needs_you || is_running {
                    let is_cfg = merged.configuration_sessions.iter().any(|c| {
                        c.id == entry.saved.id
                            && !matches!(c.state.as_str(), "finished" | "cancelled")
                    });
                    let batch = merged.merge_batches.iter().find(|b| b.id == entry.saved.id);
                    let sched = merged
                        .scheduled_runs
                        .iter()
                        .find(|r| r.id == entry.saved.id);
                    let sev = describe_standalone_terminal(entry, is_cfg, batch, sched);
                    ensure!(
                        !sev.headline.trim().is_empty(),
                        "[{client_name}] describe_standalone_terminal returned empty headline for {}",
                        entry.saved.id
                    );
                    if needs_you {
                        ensure!(
                            !sev.live,
                            "[{client_name}] needs_you standalone terminal {} must not set live=true: {sev:?}",
                            entry.saved.id
                        );
                    }
                }
            }
            let expected_card_running = rows
                .iter()
                .filter(|r| r.group == "Working" && !r.actionable())
                .count();
            let actual_running = running_agents_count_from(merged, &rows, &entries, None);
            ensure!(
                actual_running == expected_card_running + expected_standalone_running,
                "[{client_name}] running_agents_count_from mismatch: actual={actual_running} expected={}",
                expected_card_running + expected_standalone_running
            );
        }
        Ok(())
    }

    /// Shadow UI `quick_merge` eligibility & commit-message parity oracle over every live client
    /// `merged_snapshot` and (at quiescence) authoritative live server state.
    pub fn check_ui_quick_merge_oracle(&self, world: &SimWorld, at_quiescence: bool) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_ui_quick_merge_oracle_cached(world, at_quiescence, &cache)
    }

    fn check_ui_quick_merge_oracle_cached(
        &self,
        world: &SimWorld,
        at_quiescence: bool,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        world.hit("oracle.ui_quick_merge_checked");

        let mut server_eligibility: BTreeMap<(String, String), bool> = BTreeMap::new();
        if at_quiescence {
            for (host_name, handle) in &world.servers {
                if handle.server().is_none() {
                    continue;
                }
                let Some(srv_snap) = cache.server(host_name) else {
                    continue;
                };
                let norm_host = normalize_client_host_id(host_name);
                let srv_projs: BTreeMap<&str, &canban_types::Project> = srv_snap
                    .projects
                    .iter()
                    .map(|p| (p.id.as_str(), p))
                    .collect();
                for card in &srv_snap.cards {
                    let proj = srv_projs.get(card.project_id.as_str()).copied();
                    server_eligibility.insert(
                        (norm_host.clone(), card.id.clone()),
                        canban_ui::card::quick_merge::eligible(card, proj),
                    );
                }
            }
        }

        for client_name in world.client_names() {
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            let sync_items = world.client_sync_items_on(&client_name);
            let conflict_cards: BTreeSet<(String, String)> = sync_items
                .iter()
                .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
                .map(|it| {
                    (
                        normalize_client_host_id(&it.host_id),
                        strip_host_prefix(&it.card_id),
                    )
                })
                .collect();
            let projects: BTreeMap<&str, &canban_types::Project> =
                merged.projects.iter().map(|p| (p.id.as_str(), p)).collect();

            for card in &merged.cards {
                let proj = projects.get(card.project_id.as_str()).copied();
                let actual = canban_ui::card::quick_merge::eligible(card, proj);
                let effective_mode = card
                    .delivery_mode
                    .clone()
                    .or_else(|| proj.map(|p| p.delivery_mode.clone()))
                    .unwrap_or_default();
                let expected = card.active()
                    && card.worktree.is_some()
                    && effective_mode != DeliveryMode::GitHubPr
                    && !card.is_github_pr()
                    && card.delivery.is_none()
                    && card.pull_request.is_none();
                ensure!(
                    actual == expected,
                    "[{client_name}] quick_merge::eligible mismatch for Card {}: actual={actual} expected={expected}",
                    card.id
                );
                let msg = canban_ui::card::quick_merge::message(card);
                ensure!(
                    msg == format!("Canban #{}: {}", card.number, card.title),
                    "[{client_name}] quick_merge::message mismatch for Card {}: got {msg:?}",
                    card.id
                );

                if at_quiescence {
                    let host_id = merged
                        .entity_hosts
                        .get(&card.id)
                        .map(String::as_str)
                        .or_else(|| canban_types::split_qualified_host_id(&card.id).map(|(h, _)| h))
                        .unwrap_or("local");
                    let norm_host = normalize_client_host_id(host_id);
                    let raw_cid = strip_host_prefix(&card.id);
                    if !conflict_cards.contains(&(norm_host.clone(), raw_cid.clone()))
                        && let Some(&srv_elig) =
                            server_eligibility.get(&(norm_host.clone(), raw_cid))
                    {
                        ensure!(
                            actual == srv_elig,
                            "[{client_name}][{norm_host}] quick_merge::eligible diverged from server for Card {}: client={actual} server={srv_elig}",
                            card.id
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Shadow UI `apply_host_summaries` (`HostSummary.reconnect_count -> host_connect_epochs`)
    /// invariant check across live client host transitions.
    pub fn check_ui_host_connect_epochs(&mut self, world: &SimWorld) -> Result<()> {
        for client_name in world.client_names() {
            let summaries = world.client_host_summaries_on(&client_name);
            let (prev, epochs) = self.shadow_ui_hosts.entry(client_name.clone()).or_default();
            let prev_snapshot = prev.clone();
            let bumped =
                canban_ui::presenter::apply_host_summaries(&prev_snapshot, &summaries, epochs);

            ensure!(
                !bumped.iter().any(|id| id == "local")
                    && epochs.get("local").copied().unwrap_or(0) == 0,
                "[{client_name}] apply_host_summaries must never bump local host connect_epoch (bumped={bumped:?})"
            );
            for hid in &bumped {
                let cur = summaries.iter().find(|h| &h.id == hid).with_context(|| {
                    format!("[{client_name}] bumped host {hid} missing from summaries")
                })?;
                ensure!(
                    !cur.is_local && cur.connection.is_connected(),
                    "[{client_name}] bumped host {hid} is not a connected remote host: {cur:?}"
                );
                let prev_h = prev_snapshot.iter().find(|h| &h.id == hid);
                let valid_reason = prev_h.is_none_or(|old| {
                    !old.connection.is_connected() || old.reconnect_count != cur.reconnect_count
                });
                ensure!(
                    valid_reason,
                    "[{client_name}] host {hid} connect_epoch bumped without reconnect transition: prev={prev_h:?} cur={cur:?}"
                );
            }
            // Idempotency: re-applying unchanged summaries must produce zero bumps.
            let mut epochs_probe = epochs.clone();
            let noop = canban_ui::presenter::apply_host_summaries(
                &summaries,
                &summaries,
                &mut epochs_probe,
            );
            ensure!(
                noop.is_empty() && epochs_probe == *epochs,
                "[{client_name}] apply_host_summaries was not idempotent on identical summaries: {noop:?}"
            );
            *prev = summaries;
        }
        Ok(())
    }

    /// Verifies per-column `Card::board_cmp` strict total ordering, unresolved-before-resolved
    /// partitioning, resolved descending timestamps, and non-overflowing `board_order` ranks
    /// across every live server and every live client `merged_snapshot`.
    pub fn check_column_ranks_ordered(&self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_column_ranks_ordered_cached(world, &cache)
    }

    fn check_column_ranks_ordered_cached(
        &self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        world.hit("oracle.column_ranks_ordered_checked");

        let validate_snapshot = |label: &str, snap: &Snapshot| -> Result<()> {
            let mut by_col: BTreeMap<(&str, &str), Vec<&Card>> = BTreeMap::new();
            for c in &snap.cards {
                if !c.active() {
                    continue;
                }
                if let Some(order) = c.board_order {
                    ensure!(
                        order > i64::MIN / 2 && order < i64::MAX / 2,
                        "[{label}] Card {} board_order={order} approached i64 overflow bounds",
                        c.id
                    );
                }
                by_col
                    .entry((c.project_id.as_str(), c.stage.as_str()))
                    .or_default()
                    .push(c);
            }
            for ((pid, stage), mut col) in by_col {
                col.sort_by(|a, b| a.board_cmp(b));
                let mut saw_resolved = false;
                let mut prev_unresolved_rank: Option<i64> = None;
                let mut prev_resolved_at: Option<Option<u64>> = None;
                for (idx, card) in col.iter().enumerate() {
                    ensure!(
                        card.board_cmp(card) == CmpOrdering::Equal,
                        "[{label}] Card::board_cmp not reflexive for {}",
                        card.id
                    );
                    if idx > 0 {
                        let prev = col[idx - 1];
                        ensure!(
                            prev.board_cmp(card) == CmpOrdering::Less
                                && card.board_cmp(prev) == CmpOrdering::Greater,
                            "[{label}] column ({pid}, {stage}) Card::board_cmp violated strict total order between {} and {}",
                            prev.id,
                            card.id
                        );
                    }
                    if card.resolved() {
                        saw_resolved = true;
                        if let Some(prev_ts) = prev_resolved_at {
                            ensure!(
                                prev_ts >= card.resolved_at(),
                                "[{label}] column ({pid}, {stage}) resolved cards not sorted descending by resolved_at: prev={prev_ts:?} cur={:?}",
                                card.resolved_at()
                            );
                        }
                        prev_resolved_at = Some(card.resolved_at());
                    } else {
                        ensure!(
                            !saw_resolved,
                            "[{label}] column ({pid}, {stage}) unresolved Card {} appeared after a resolved Card",
                            card.id
                        );
                        let rank = card.board_rank();
                        if let Some(prev_r) = prev_unresolved_rank {
                            ensure!(
                                prev_r <= rank,
                                "[{label}] column ({pid}, {stage}) unresolved board_rank decreased: {prev_r} > {rank} (card={})",
                                card.id
                            );
                        }
                        prev_unresolved_rank = Some(rank);
                    }
                }
            }
            Ok(())
        };

        for (host_name, handle) in &world.servers {
            if handle.server().is_some()
                && let Some(snap) = cache.server(host_name)
            {
                validate_snapshot(host_name, snap)?;
            }
        }
        for client_name in world.client_names() {
            let merged = cache
                .client(&client_name)
                .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
            validate_snapshot(&client_name, merged)?;
        }
        Ok(())
    }
}

/// Scans raw UTF-8 JSON object bytes for any matching top-level key without building a DOM.
/// Assumes unescaped ASCII keys as emitted by `serde_json::to_vec(&snap)`.
fn json_object_has_forbidden_top_level_key(
    raw: &[u8],
    forbidden: &[&'static str],
) -> Option<&'static str> {
    let n = raw.len();
    let mut i = 0usize;
    let skip_ws = |idx: &mut usize| {
        while *idx < n && matches!(raw[*idx], b' ' | b'\t' | b'\r' | b'\n') {
            *idx += 1;
        }
    };
    let skip_string = |idx: &mut usize| -> Option<(usize, usize)> {
        if raw.get(*idx) != Some(&b'"') {
            return None;
        }
        *idx += 1;
        let start = *idx;
        while *idx < n {
            match raw[*idx] {
                b'\\' => *idx += 2,
                b'"' => {
                    let end = *idx;
                    *idx += 1;
                    return Some((start, end));
                }
                _ => *idx += 1,
            }
        }
        None
    };
    skip_ws(&mut i);
    if raw.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        skip_ws(&mut i);
        if raw.get(i) == Some(&b'}') {
            return None;
        }
        let (ks, ke) = skip_string(&mut i)?;
        let key = &raw[ks..ke];
        for &target in forbidden {
            if key == target.as_bytes() {
                return Some(target);
            }
        }
        skip_ws(&mut i);
        if raw.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_ws(&mut i);
        let mut depth = 0usize;
        while i < n {
            match raw[i] {
                b'"' => {
                    skip_string(&mut i)?;
                    if depth == 0 {
                        break;
                    }
                }
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                }
                b',' if depth == 0 => break,
                _ => i += 1,
            }
        }
        skip_ws(&mut i);
        match raw.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => return None,
            _ => return None,
        }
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

fn strip_host_prefix(id: &str) -> String {
    canban_types::split_qualified_host_id(id)
        .map(|(_, raw)| raw.to_owned())
        .unwrap_or_else(|| id.to_owned())
}

fn normalize_client_host_id(host: &str) -> String {
    if host == "local-server" {
        "local".to_owned()
    } else {
        host.to_owned()
    }
}

fn normalize_server_host_name(host: &str) -> String {
    if host == "local" {
        "local-server".to_owned()
    } else {
        host.to_owned()
    }
}

fn normalize_human_gate(
    gate: &Option<HumanGate>,
) -> Option<(String, Option<String>, Option<String>)> {
    gate.as_ref().map(|g| {
        (
            g.reason.clone(),
            g.terminal_id.as_deref().map(strip_host_prefix),
            g.next_stage.clone(),
        )
    })
}

fn normalize_workflow_history_entry(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for key in [
                "step", "visit", "event", "decision", "outcome", "status", "error", "feedback",
                "outputs",
            ] {
                if let Some(v) = map.get(key) {
                    out.insert(key.to_owned(), v.clone());
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

fn entity_belongs_to_host(snap: &Snapshot, id: &str, host_id: &str) -> bool {
    let target = normalize_client_host_id(host_id);
    if let Some((h, _)) = canban_types::split_qualified_host_id(id) {
        return normalize_client_host_id(h) == target;
    }
    if snap.entity_hosts.is_empty() {
        return true;
    }
    snap.entity_hosts
        .get(id)
        .map(|h| normalize_client_host_id(h) == target)
        .unwrap_or(target == "local")
}

fn assert_card_substantive_parity(ctx: &str, raw_id: &str, sc: &Card, mc: &Card) -> Result<()> {
    let sc_proj = strip_host_prefix(&sc.project_id);
    let mc_proj = strip_host_prefix(&mc.project_id);
    ensure!(
        mc_proj == sc_proj
            && mc.title == sc.title
            && mc.body == sc.body
            && mc.stage == sc.stage
            && mc.revision == sc.revision
            && mc.archived_at == sc.archived_at
            && mc.removed_at == sc.removed_at
            && mc.resolution == sc.resolution
            && mc.attention == sc.attention
            && normalize_human_gate(&mc.human_gate) == normalize_human_gate(&sc.human_gate)
            && mc.delivery == sc.delivery
            && mc.pull_request == sc.pull_request
            && mc.board_order == sc.board_order
            && mc.hold_auto_merge == sc.hold_auto_merge
            && mc.content == sc.content
            && mc.workspace == sc.workspace
            && mc.worktree == sc.worktree
            && mc.branch == sc.branch
            && mc.base_commit == sc.base_commit
            && mc.delivery_mode == sc.delivery_mode
            && mc.pull_request_history == sc.pull_request_history
            && mc.github_links == sc.github_links
            && mc.context_notes == sc.context_notes
            && mc.archive_error == sc.archive_error,
        "[{ctx}] Card {raw_id} diverged at quiescence:\n  server: proj={:?} title={:?} body_len={} stage={:?} rev={} archived={:?} removed={:?} res={:?} attn={:?} gate={:?} delivery={:?} mode={:?} pr={:?} pr_hist={} gh_links={} notes={:?} content={:?} ws={:?} wt={:?} branch={:?} base={:?} archive_err={:?} order={:?} hold={}\n  client: proj={:?} title={:?} body_len={} stage={:?} rev={} archived={:?} removed={:?} res={:?} attn={:?} gate={:?} delivery={:?} mode={:?} pr={:?} pr_hist={} gh_links={} notes={:?} content={:?} ws={:?} wt={:?} branch={:?} base={:?} archive_err={:?} order={:?} hold={}",
        sc_proj,
        sc.title,
        sc.body.len(),
        sc.stage,
        sc.revision,
        sc.archived_at,
        sc.removed_at,
        sc.resolution,
        sc.attention,
        sc.human_gate,
        sc.delivery,
        sc.delivery_mode,
        sc.pull_request,
        sc.pull_request_history.len(),
        sc.github_links.len(),
        sc.context_notes,
        sc.content,
        sc.workspace,
        sc.worktree,
        sc.branch,
        sc.base_commit,
        sc.archive_error,
        sc.board_order,
        sc.hold_auto_merge,
        mc_proj,
        mc.title,
        mc.body.len(),
        mc.stage,
        mc.revision,
        mc.archived_at,
        mc.removed_at,
        mc.resolution,
        mc.attention,
        mc.human_gate,
        mc.delivery,
        mc.delivery_mode,
        mc.pull_request,
        mc.pull_request_history.len(),
        mc.github_links.len(),
        mc.context_notes,
        mc.content,
        mc.workspace,
        mc.worktree,
        mc.branch,
        mc.base_commit,
        mc.archive_error,
        mc.board_order,
        mc.hold_auto_merge,
    );
    Ok(())
}

fn assert_workflow_run_substantive_parity(
    ctx: &str,
    raw_id: &str,
    sr: &WorkflowRun,
    mr: &WorkflowRun,
) -> Result<()> {
    let srv_card = sr.card_id.as_deref().map(strip_host_prefix);
    let cli_card = mr.card_id.as_deref().map(strip_host_prefix);
    ensure!(
        mr.state == sr.state
            && mr.step == sr.step
            && mr.visit == sr.visit
            && cli_card == srv_card
            && mr.outputs == sr.outputs
            && mr.error == sr.error
            && mr.history.len() == sr.history.len(),
        "[{ctx}] WorkflowRun {raw_id} diverged:\n  server=(state={}, step={:?}, visit={}, card={:?}, error={:?}, outputs={:?}, history_len={})\n  client=(state={}, step={:?}, visit={}, card={:?}, error={:?}, outputs={:?}, history_len={})",
        sr.state,
        sr.step,
        sr.visit,
        srv_card,
        sr.error,
        sr.outputs,
        sr.history.len(),
        mr.state,
        mr.step,
        mr.visit,
        cli_card,
        mr.error,
        mr.outputs,
        mr.history.len(),
    );
    for (idx, (sh, mh)) in sr.history.iter().zip(mr.history.iter()).enumerate() {
        let norm_s = normalize_workflow_history_entry(sh);
        let norm_m = normalize_workflow_history_entry(mh);
        ensure!(
            norm_s == norm_m,
            "[{ctx}] WorkflowRun {raw_id} history[{idx}] step outcome diverged:\n  server={norm_s}\n  client={norm_m}",
        );
    }
    Ok(())
}

/// Verifies committed card comments / timeline events (`id`, `sequence`, `kind`, `body`/`message`)
/// between authoritative Server DB and a client/WebUI view with zero missing, ghost, or duplicate rows.
pub fn assert_task_timeline_events_parity(
    server_events: &[canban_types::Event],
    client_events: &[canban_types::Event],
    ctx: &str,
) -> Result<()> {
    let mut srv_ids = BTreeSet::new();
    let mut srv_seqs = BTreeSet::new();
    for (idx, se) in server_events.iter().enumerate() {
        let raw_id = strip_host_prefix(&se.id);
        ensure!(
            srv_ids.insert(raw_id),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate server event id='{}'",
            se.id
        );
        ensure!(
            srv_seqs.insert(se.sequence),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate server event sequence={}",
            se.sequence
        );
        if idx > 0 {
            ensure!(
                se.sequence > server_events[idx - 1].sequence,
                "[{ctx}] TIMELINE PARITY VIOLATION: server events out of order ({} -> {})",
                server_events[idx - 1].sequence,
                se.sequence
            );
        }
    }

    let mut cli_ids = BTreeSet::new();
    let mut cli_seqs = BTreeSet::new();
    for (idx, ce) in client_events.iter().enumerate() {
        let raw_id = strip_host_prefix(&ce.id);
        ensure!(
            cli_ids.insert(raw_id),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate client event id='{}'",
            ce.id
        );
        ensure!(
            cli_seqs.insert(ce.sequence),
            "[{ctx}] TIMELINE PARITY VIOLATION: duplicate client event sequence={}",
            ce.sequence
        );
        if idx > 0 {
            ensure!(
                ce.sequence > client_events[idx - 1].sequence,
                "[{ctx}] TIMELINE PARITY VIOLATION: client events out of order ({} -> {})",
                client_events[idx - 1].sequence,
                ce.sequence
            );
        }
    }

    ensure!(
        srv_ids == cli_ids && server_events.len() == client_events.len(),
        "[{ctx}] TIMELINE PARITY VIOLATION: event set mismatch (server_count={}, client_count={}, missing={:?}, ghost={:?})",
        server_events.len(),
        client_events.len(),
        srv_ids.difference(&cli_ids).collect::<Vec<_>>(),
        cli_ids.difference(&srv_ids).collect::<Vec<_>>(),
    );

    for (se, ce) in server_events.iter().zip(client_events.iter()) {
        ensure!(
            strip_host_prefix(&ce.id) == strip_host_prefix(&se.id)
                && ce.sequence == se.sequence
                && ce.kind == se.kind
                && ce.message == se.message,
            "[{ctx}] TIMELINE EVENT CONTENT MISMATCH at seq {}:\n  server=(id={:?}, seq={}, kind={:?}, body={:?})\n  client=(id={:?}, seq={}, kind={:?}, body={:?})",
            se.sequence,
            se.id,
            se.sequence,
            se.kind,
            se.message,
            ce.id,
            ce.sequence,
            ce.kind,
            ce.message,
        );
    }
    Ok(())
}

/// Active quiescent verification fetching `timeline.list` via each live client for every
/// non-conflict card with committed timeline events on every connected live server, asserting
/// 100% content parity (`id`, `sequence`, `kind`, `body`/`message`) with zero missing or
/// duplicate rows.
pub fn check_task_timeline_parity(world: &mut SimWorld) -> Result<()> {
    let client_names = world.client_names();
    let host_names: Vec<String> = world.servers.keys().cloned().collect();
    let mut checked_any = false;

    for client_name in client_names {
        let Some(client) = world.client_named(&client_name) else {
            continue;
        };
        let has_local = client.capabilities().local_host;
        let merged = world.client_merged_snapshot_on(&client_name)?;
        let summaries = world.client_host_summaries_on(&client_name);
        let sync_items = world.client_sync_items_on(&client_name);
        let conflict_cards: BTreeSet<(String, String)> = sync_items
            .iter()
            .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
            .map(|it| {
                (
                    normalize_client_host_id(&it.host_id),
                    strip_host_prefix(&it.card_id),
                )
            })
            .collect();

        for host_name in &host_names {
            let client_host_id = if host_name == "local-server" {
                "local"
            } else {
                host_name.as_str()
            };
            if client_host_id == "local" && !has_local {
                continue;
            }
            if let Some(summary) = summaries.iter().find(|s| s.id == client_host_id)
                && !matches!(summary.connection, HostConnectionState::Connected { .. })
            {
                continue;
            }
            let Some(all_server_events) = world.server(host_name).and_then(|s| s.events().ok())
            else {
                continue;
            };
            let mut srv_by_card: BTreeMap<String, Vec<canban_types::Event>> = BTreeMap::new();
            for ev in all_server_events {
                if ev.card_id.is_empty() {
                    continue;
                }
                srv_by_card.entry(ev.card_id.clone()).or_default().push(ev);
            }
            let cli_cards_by_raw: BTreeMap<String, (String, String)> = merged
                .cards
                .iter()
                .filter(|c| entity_belongs_to_host(&merged, &c.id, client_host_id))
                .map(|c| {
                    (
                        strip_host_prefix(&c.id),
                        (c.id.clone(), c.project_id.clone()),
                    )
                })
                .collect();

            for (raw_cid, mut srv_events) in srv_by_card {
                if conflict_cards.contains(&(client_host_id.to_owned(), raw_cid.clone())) {
                    continue;
                }
                let Some((cli_cid, cli_pid)) = cli_cards_by_raw.get(&raw_cid) else {
                    continue;
                };
                srv_events.sort_by_key(|e| e.sequence);
                let cli_resp = world.client_call_on(
                    &client_name,
                    "timeline.list",
                    serde_json::json!({
                        "card_id": cli_cid,
                        "limit": 1000,
                    }),
                    Some(cli_pid.as_str()),
                )?;
                let cli_events: Vec<canban_types::Event> = serde_json::from_value(
                    cli_resp
                        .get("events")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!([])),
                )?;
                let ctx = format!("{client_name}][{host_name}][timeline][card:{raw_cid}");
                assert_task_timeline_events_parity(&srv_events, &cli_events, &ctx)?;
                checked_any = true;
            }
        }
    }

    if checked_any {
        world.hit("oracle.task_timeline_parity_checked");
    }
    Ok(())
}

/// Reusable quiescent Server <-> WebUI (`WebUiSimSession` / `WebSyncEngine`) convergence oracle.
///
/// Compares substantive Tasks (`projects`, `cards`, `workflow_runs`) + Conversations & Bots
/// (`chat_threads`, `bots`, `bot_schedules`, `pending_actions`, `acp_sessions`,
/// `channel_accounts`, `channel_bindings`, `channel_pairings`) with bidirectional set equality —
/// catching BOTH missing items AND ghost deleted items AND duplicate rows on WebUI!
pub fn assert_webui_snapshot_converged(
    server_snap: &Snapshot,
    webui_snap: &Snapshot,
    host_id: &str,
) -> Result<()> {
    let ctx = format!("webui][{host_id}");

    // 1. Projects bidirectional parity.
    let srv_projects: BTreeMap<String, &canban_types::Project> = server_snap
        .projects
        .iter()
        .map(|p| (strip_host_prefix(&p.id), p))
        .collect();
    let mut web_projects: BTreeMap<String, &canban_types::Project> = BTreeMap::new();
    for p in &webui_snap.projects {
        if !entity_belongs_to_host(webui_snap, &p.id, host_id) {
            continue;
        }
        let raw_id = strip_host_prefix(&p.id);
        ensure!(
            web_projects.insert(raw_id.clone(), p).is_none(),
            "[{ctx}] WEBUI DUPLICATE PROJECT ID: '{raw_id}'"
        );
    }
    let srv_proj_ids: BTreeSet<&str> = srv_projects.keys().map(String::as_str).collect();
    let web_proj_ids: BTreeSet<&str> = web_projects.keys().map(String::as_str).collect();
    ensure!(
        srv_proj_ids == web_proj_ids,
        "[{ctx}] WEBUI PROJECT SET MISMATCH (missing={:?}, ghost={:?})",
        srv_proj_ids.difference(&web_proj_ids).collect::<Vec<_>>(),
        web_proj_ids.difference(&srv_proj_ids).collect::<Vec<_>>(),
    );
    for (raw_id, sp) in &srv_projects {
        let wp = web_projects[raw_id];
        ensure!(
            wp.name == sp.name && wp.directory == sp.directory,
            "[{ctx}] WEBUI PROJECT '{raw_id}' DIVERGED: server=({:?},{:?}) webui=({:?},{:?})",
            sp.name,
            sp.directory,
            wp.name,
            wp.directory
        );
    }

    // 2. Cards bidirectional set equality + full substantive content parity.
    let srv_cards: BTreeMap<String, &Card> = server_snap
        .cards
        .iter()
        .map(|c| (strip_host_prefix(&c.id), c))
        .collect();
    let mut web_cards: BTreeMap<String, &Card> = BTreeMap::new();
    for c in &webui_snap.cards {
        if !entity_belongs_to_host(webui_snap, &c.id, host_id) {
            continue;
        }
        let raw_id = strip_host_prefix(&c.id);
        ensure!(
            web_cards.insert(raw_id.clone(), c).is_none(),
            "[{ctx}] WEBUI DUPLICATE CARD ID: '{raw_id}'"
        );
    }
    let srv_card_ids: BTreeSet<&str> = srv_cards.keys().map(String::as_str).collect();
    let web_card_ids: BTreeSet<&str> = web_cards.keys().map(String::as_str).collect();
    ensure!(
        srv_card_ids == web_card_ids,
        "[{ctx}] WEBUI CARD SET MISMATCH (missing={:?}, ghost={:?})",
        srv_card_ids.difference(&web_card_ids).collect::<Vec<_>>(),
        web_card_ids.difference(&srv_card_ids).collect::<Vec<_>>(),
    );
    for (raw_id, sc) in &srv_cards {
        let wc = web_cards[raw_id];
        assert_card_substantive_parity(&ctx, raw_id, sc, wc)?;
    }

    // 3. WorkflowRuns bidirectional set equality + substantive content parity.
    let srv_runs: BTreeMap<String, &WorkflowRun> = server_snap
        .workflow_runs
        .iter()
        .map(|r| (strip_host_prefix(&r.id), r))
        .collect();
    let mut web_runs: BTreeMap<String, &WorkflowRun> = BTreeMap::new();
    for r in &webui_snap.workflow_runs {
        if !entity_belongs_to_host(webui_snap, &r.id, host_id) {
            continue;
        }
        let raw_id = strip_host_prefix(&r.id);
        ensure!(
            web_runs.insert(raw_id.clone(), r).is_none(),
            "[{ctx}] WEBUI DUPLICATE WORKFLOW_RUN ID: '{raw_id}'"
        );
    }
    let srv_run_ids: BTreeSet<&str> = srv_runs.keys().map(String::as_str).collect();
    let web_run_ids: BTreeSet<&str> = web_runs.keys().map(String::as_str).collect();
    ensure!(
        srv_run_ids == web_run_ids,
        "[{ctx}] WEBUI WORKFLOW_RUN SET MISMATCH (missing={:?}, ghost={:?})",
        srv_run_ids.difference(&web_run_ids).collect::<Vec<_>>(),
        web_run_ids.difference(&srv_run_ids).collect::<Vec<_>>(),
    );
    for (raw_id, sr) in &srv_runs {
        let wr = web_runs[raw_id];
        assert_workflow_run_substantive_parity(&ctx, raw_id, sr, wr)?;
    }

    // 4. Conversations & Bots bidirectional set equality + substantive content parity.
    crate::oracle_bots::assert_bots_snapshot_parity(server_snap, webui_snap, host_id, "webui")?;

    Ok(())
}

pub fn assert_host_converged(
    host_id: &str,
    server_snap: &Snapshot,
    merged: &Snapshot,
    conflict_cards: &BTreeSet<(String, String)>,
) -> Result<()> {
    let owner_of = |entity_id: &str| -> &str {
        merged
            .entity_hosts
            .get(entity_id)
            .map(String::as_str)
            .unwrap_or("local")
    };

    // 1. Projects convergence.
    let srv_projects: BTreeMap<&str, &canban_types::Project> = server_snap
        .projects
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let mut merged_projects: BTreeMap<String, &canban_types::Project> = BTreeMap::new();
    for p in &merged.projects {
        if owner_of(&p.id) == host_id {
            merged_projects.insert(strip_host_prefix(&p.id), p);
        }
    }
    ensure!(
        srv_projects.len() == merged_projects.len(),
        "[{host_id}] project count mismatch at quiescence: server={} client_merged={}",
        srv_projects.len(),
        merged_projects.len()
    );
    for (raw_id, sp) in &srv_projects {
        let Some(mp) = merged_projects.get(*raw_id) else {
            bail!("[{host_id}] Project {raw_id} missing from client merged_snapshot at quiescence");
        };
        ensure!(
            mp.name == sp.name && mp.directory == sp.directory,
            "[{host_id}] Project {raw_id} diverged: server=({:?},{:?}) client=({:?},{:?})",
            sp.name,
            sp.directory,
            mp.name,
            mp.directory
        );
    }

    // 2. Full normalized Card fields convergence (exempting only specific conflict cards).
    let srv_cards: BTreeMap<&str, &Card> = server_snap
        .cards
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();
    let mut merged_cards: BTreeMap<String, &Card> = BTreeMap::new();
    for c in &merged.cards {
        if owner_of(&c.id) == host_id {
            let raw_id = strip_host_prefix(&c.id);
            ensure!(
                merged_cards.insert(raw_id.clone(), c).is_none(),
                "[{host_id}] duplicate Card ID '{raw_id}' in client merged_snapshot at quiescence"
            );
        }
    }
    let non_conflict_srv: BTreeSet<&str> = srv_cards
        .keys()
        .copied()
        .filter(|cid| !conflict_cards.contains(&(host_id.to_owned(), (*cid).to_owned())))
        .collect();
    let non_conflict_merged: BTreeSet<&str> = merged_cards
        .keys()
        .map(String::as_str)
        .filter(|cid| !conflict_cards.contains(&(host_id.to_owned(), (*cid).to_owned())))
        .collect();
    ensure!(
        non_conflict_srv == non_conflict_merged,
        "[{host_id}] non-conflict card ID set mismatch at quiescence: server={non_conflict_srv:?} client_merged={non_conflict_merged:?}"
    );
    for raw_id in non_conflict_srv {
        let sc = srv_cards[raw_id];
        let mc = merged_cards[raw_id];
        assert_card_substantive_parity(host_id, raw_id, sc, mc)?;
    }

    // Per-column board_cmp ordering convergence for non-conflict cards.
    let mut srv_cols: BTreeMap<(&str, &str), Vec<&Card>> = BTreeMap::new();
    for c in &server_snap.cards {
        if c.active() && !conflict_cards.contains(&(host_id.to_owned(), c.id.clone())) {
            srv_cols
                .entry((c.project_id.as_str(), c.stage.as_str()))
                .or_default()
                .push(c);
        }
    }
    let mut cli_cols: BTreeMap<(String, String), Vec<(String, &Card)>> = BTreeMap::new();
    for c in &merged.cards {
        if owner_of(&c.id) != host_id || !c.active() {
            continue;
        }
        let raw_cid = strip_host_prefix(&c.id);
        if conflict_cards.contains(&(host_id.to_owned(), raw_cid.clone())) {
            continue;
        }
        cli_cols
            .entry((strip_host_prefix(&c.project_id), c.stage.clone()))
            .or_default()
            .push((raw_cid, c));
    }
    for ((pid, stage), mut scards) in srv_cols {
        scards.sort_by(|a, b| a.board_cmp(b));
        let srv_order: Vec<&str> = scards.iter().map(|c| c.id.as_str()).collect();
        let mut ccards = cli_cols
            .remove(&(pid.to_owned(), stage.to_owned()))
            .unwrap_or_default();
        ccards.sort_by(|a, b| a.1.board_cmp(b.1));
        let cli_order: Vec<&str> = ccards.iter().map(|(raw, _)| raw.as_str()).collect();
        ensure!(
            srv_order == cli_order,
            "[{host_id}] column ({pid}, {stage}) board_cmp order diverged at quiescence: server={srv_order:?} client={cli_order:?}"
        );
    }

    // 3. WorkflowRuns convergence.
    let srv_runs: BTreeMap<&str, &WorkflowRun> = server_snap
        .workflow_runs
        .iter()
        .map(|r| (r.id.as_str(), r))
        .collect();
    let mut merged_runs: BTreeMap<String, &WorkflowRun> = BTreeMap::new();
    for r in &merged.workflow_runs {
        if owner_of(&r.id) == host_id {
            let raw_id = strip_host_prefix(&r.id);
            ensure!(
                merged_runs.insert(raw_id, r).is_none(),
                "[{host_id}] duplicate WorkflowRun ID {} in client merged_snapshot",
                r.id
            );
        }
    }
    ensure!(
        srv_runs.len() == merged_runs.len(),
        "[{host_id}] workflow_runs count mismatch: server={} client={}",
        srv_runs.len(),
        merged_runs.len()
    );
    for (raw_id, sr) in &srv_runs {
        let Some(mr) = merged_runs.get(*raw_id) else {
            bail!("[{host_id}] WorkflowRun {raw_id} missing from client merged_snapshot");
        };
        assert_workflow_run_substantive_parity(host_id, raw_id, sr, mr)?;
    }

    // 4. Terminals convergence.
    let srv_terms: BTreeMap<&str, &canban_types::TerminalEntry> = server_snap
        .terminals
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let mut merged_terms: BTreeMap<String, &canban_types::TerminalEntry> = BTreeMap::new();
    for t in &merged.terminals {
        if owner_of(&t.id) == host_id {
            let raw_id = strip_host_prefix(&t.id);
            ensure!(
                merged_terms.insert(raw_id, t).is_none(),
                "[{host_id}] duplicate Terminal ID {} in client merged_snapshot",
                t.id
            );
        }
    }
    ensure!(
        srv_terms.len() == merged_terms.len(),
        "[{host_id}] terminals count mismatch: server={} client={}",
        srv_terms.len(),
        merged_terms.len()
    );
    for (raw_id, st) in &srv_terms {
        let Some(mt) = merged_terms.get(*raw_id) else {
            bail!("[{host_id}] Terminal {raw_id} missing from client merged_snapshot");
        };
        let srv_agent = st
            .agent
            .as_ref()
            .map(|a| (&a.state, &a.connection_state, &a.terminal));
        let cli_agent = mt
            .agent
            .as_ref()
            .map(|a| (&a.state, &a.connection_state, &a.terminal));
        ensure!(
            srv_agent == cli_agent,
            "[{host_id}] Terminal {raw_id} agent diverged: server={srv_agent:?} client={cli_agent:?}"
        );
    }

    // 5. CardReads convergence (for non-conflict cards).
    let mut merged_reads: BTreeMap<String, u64> = BTreeMap::new();
    for cr in &merged.card_reads {
        if owner_of(&cr.card_id) == host_id {
            merged_reads.insert(strip_host_prefix(&cr.card_id), cr.sequence);
        }
    }
    for sr in &server_snap.card_reads {
        if conflict_cards.contains(&(host_id.to_owned(), sr.card_id.clone())) {
            continue;
        }
        let cli_seq = merged_reads.get(&sr.card_id).copied().unwrap_or(0);
        ensure!(
            cli_seq == sr.sequence,
            "[{host_id}] CardRead for {} diverged: server={} client={}",
            sr.card_id,
            sr.sequence,
            cli_seq
        );
    }

    // 6. Reminders convergence (excluding conflict cards).
    let srv_rems: BTreeSet<(String, String, bool, bool)> =
        canban_notifications::reminders(server_snap)
            .into_iter()
            .filter(|r| !conflict_cards.contains(&(host_id.to_owned(), r.card_id.clone())))
            .map(|r| (r.id, r.card_id, r.unread, r.pending))
            .collect();
    let merged_rems: BTreeSet<(String, String, bool, bool)> =
        canban_notifications::reminders(merged)
            .into_iter()
            .filter(|r| owner_of(&r.card_id) == host_id)
            .map(|r| {
                (
                    strip_host_prefix(&r.id),
                    strip_host_prefix(&r.card_id),
                    r.unread,
                    r.pending,
                )
            })
            .filter(|(_, raw_cid, _, _)| {
                !conflict_cards.contains(&(host_id.to_owned(), raw_cid.clone()))
            })
            .collect();
    ensure!(
        srv_rems == merged_rems,
        "[{host_id}] reminders diverged at quiescence:\n  server={srv_rems:?}\n  client={merged_rems:?}"
    );

    // 7. Empty `pending_sync` for all non-conflict cards owned by `host_id`.
    for (cid, mark) in &merged.pending_sync {
        if owner_of(cid) != host_id {
            continue;
        }
        let raw_cid = strip_host_prefix(cid);
        if !conflict_cards.contains(&(host_id.to_owned(), raw_cid.clone())) {
            bail!(
                "[{host_id}] non-conflict Card {raw_cid} still has pending_sync={mark:?} at quiescence"
            );
        }
    }

    // 8. MergeBatches convergence.
    let srv_batches: BTreeMap<&str, &canban_types::MergeBatch> = server_snap
        .merge_batches
        .iter()
        .map(|b| (b.id.as_str(), b))
        .collect();
    let mut merged_batches: BTreeMap<String, &canban_types::MergeBatch> = BTreeMap::new();
    for b in &merged.merge_batches {
        if owner_of(&b.id) == host_id {
            merged_batches.insert(strip_host_prefix(&b.id), b);
        }
    }
    ensure!(
        srv_batches.len() == merged_batches.len(),
        "[{host_id}] merge_batches count mismatch: server={} client={}",
        srv_batches.len(),
        merged_batches.len()
    );
    for (raw_id, sb) in &srv_batches {
        let Some(mb) = merged_batches.get(*raw_id) else {
            bail!("[{host_id}] MergeBatch {raw_id} missing from client merged_snapshot");
        };
        ensure!(
            mb.state == sb.state
                && mb.failure_kind == sb.failure_kind
                && mb.items.len() == sb.items.len()
                && mb.thread_id.as_deref().map(strip_host_prefix)
                    == sb.thread_id.as_deref().map(str::to_owned),
            "[{host_id}] MergeBatch {raw_id} diverged: server=({},{:?},{},{:?}) client=({},{:?},{},{:?})",
            sb.state,
            sb.failure_kind,
            sb.items.len(),
            sb.thread_id,
            mb.state,
            mb.failure_kind,
            mb.items.len(),
            mb.thread_id
        );
    }

    // 9. ScheduledRuns convergence.
    let srv_scheds: BTreeMap<&str, &canban_types::ScheduledRun> = server_snap
        .scheduled_runs
        .iter()
        .map(|r| (r.id.as_str(), r))
        .collect();
    let mut merged_scheds: BTreeMap<String, &canban_types::ScheduledRun> = BTreeMap::new();
    for r in &merged.scheduled_runs {
        let owner = if !r.host_id.is_empty() {
            r.host_id.as_str()
        } else {
            owner_of(&r.id)
        };
        if owner == host_id {
            merged_scheds.insert(strip_host_prefix(&r.id), r);
        }
    }
    ensure!(
        srv_scheds.len() == merged_scheds.len(),
        "[{host_id}] scheduled_runs count mismatch: server={} client={}",
        srv_scheds.len(),
        merged_scheds.len()
    );
    for (raw_id, sr) in &srv_scheds {
        let Some(mr) = merged_scheds.get(*raw_id) else {
            bail!("[{host_id}] ScheduledRun {raw_id} missing from client merged_snapshot");
        };
        ensure!(
            mr.state == sr.state && mr.rule_id == sr.rule_id,
            "[{host_id}] ScheduledRun {raw_id} diverged: server=({},{}) client=({},{})",
            sr.state,
            sr.rule_id,
            mr.state,
            mr.rule_id
        );
    }

    // 10. Project Notes convergence.
    let srv_notes: BTreeMap<&str, &canban_types::Note> = server_snap
        .notes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    let mut merged_notes: BTreeMap<String, &canban_types::Note> = BTreeMap::new();
    for n in &merged.notes {
        if owner_of(&n.id) == host_id {
            merged_notes.insert(strip_host_prefix(&n.id), n);
        }
    }
    ensure!(
        srv_notes.len() == merged_notes.len(),
        "[{host_id}] notes count mismatch: server={} client={}",
        srv_notes.len(),
        merged_notes.len()
    );
    for (raw_id, sn) in &srv_notes {
        let Some(mn) = merged_notes.get(*raw_id) else {
            bail!("[{host_id}] Note {raw_id} missing from client merged_snapshot");
        };
        ensure!(
            mn.title == sn.title && mn.body == sn.body && mn.revision == sn.revision,
            "[{host_id}] Note {raw_id} diverged: server=({:?},rev={}) client=({:?},rev={})",
            sn.title,
            sn.revision,
            mn.title,
            mn.revision
        );
    }

    Ok(())
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<std::path::PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_files_recursive(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

/// Computes a UUID-normalized deterministic canonical state fingerprint across all live servers
/// in `world` (projects, cards, stages, revisions, workflows, terminals, reminders, `global_env`).
///
/// Strips random entity UUIDs and temporary directory prefixes so two deterministic runs with the
/// same seed produce the exact same 64-bit digest.
pub fn canonical_state_digest(world: &SimWorld) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix_u64 = |state: &mut u64, v: u64| {
        for b in v.to_le_bytes() {
            *state ^= u64::from(b);
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let mix_str = |state: &mut u64, s: &str| {
        mix_u64(state, s.len() as u64);
        for b in s.as_bytes() {
            *state ^= u64::from(*b);
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };

    for (host_name, handle) in &world.servers {
        mix_str(&mut h, host_name);
        let Some(server) = handle.server() else {
            mix_u64(&mut h, 0);
            continue;
        };
        mix_u64(&mut h, 1);
        let Ok(snap) = server.snapshot() else {
            continue;
        };

        let mut proj_list: Vec<(&str, &str, &str)> = snap
            .projects
            .iter()
            .map(|p| {
                let base = Path::new(&p.directory)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                (p.name.as_str(), base, p.id.as_str())
            })
            .collect();
        proj_list.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let mut proj_idx_map: BTreeMap<&str, usize> = BTreeMap::new();
        mix_u64(&mut h, proj_list.len() as u64);
        for (idx, (name, base, pid)) in proj_list.iter().enumerate() {
            proj_idx_map.insert(*pid, idx);
            mix_str(&mut h, name);
            mix_str(&mut h, base);
        }

        let mut cards_sorted: Vec<(usize, u64, &Card)> = snap
            .cards
            .iter()
            .map(|c| {
                let pidx = proj_idx_map
                    .get(c.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (pidx, c.number, c)
            })
            .collect();
        cards_sorted.sort_by_key(|a| (a.0, a.1));
        let mut card_key_map: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
        mix_u64(&mut h, cards_sorted.len() as u64);
        for (pidx, num, c) in &cards_sorted {
            card_key_map.insert(c.id.as_str(), (*pidx, *num));
            mix_u64(&mut h, *pidx as u64);
            mix_u64(&mut h, *num);
            mix_str(&mut h, &c.title);
            mix_str(&mut h, &c.body);
            mix_str(&mut h, &c.stage);
            mix_u64(&mut h, c.revision);
            mix_u64(&mut h, u64::from(c.archived_at.is_some()));
            mix_u64(&mut h, u64::from(c.removed_at.is_some()));
            mix_str(&mut h, c.attention.as_deref().unwrap_or(""));
            mix_str(
                &mut h,
                c.human_gate
                    .as_ref()
                    .map(|g| g.reason.as_str())
                    .unwrap_or(""),
            );
            mix_str(
                &mut h,
                c.resolution.as_ref().map(|r| r.kind.as_str()).unwrap_or(""),
            );
            if let Some(pr) = &c.pull_request {
                mix_u64(&mut h, pr.number);
                mix_str(&mut h, &pr.state);
                mix_u64(&mut h, u64::from(pr.merged));
            }
        }

        type CardKey = (usize, u64);
        type WfDigestRow<'a> = (CardKey, &'a str, u64, u32, &'a str, &'a str);
        let mut wf_rows: Vec<WfDigestRow<'_>> = snap
            .workflow_runs
            .iter()
            .map(|r| {
                let ckey = r
                    .card_id
                    .as_deref()
                    .and_then(|cid| card_key_map.get(cid).copied())
                    .unwrap_or((usize::MAX, 0));
                (
                    ckey,
                    r.workflow_id.as_str(),
                    r.definition_revision,
                    r.visit,
                    r.state.as_str(),
                    r.step.as_deref().unwrap_or(""),
                )
            })
            .collect();
        wf_rows.sort();
        mix_u64(&mut h, wf_rows.len() as u64);
        for ((pidx, num), wfid, drev, visit, state, step) in wf_rows {
            mix_u64(&mut h, pidx as u64);
            mix_u64(&mut h, num);
            mix_str(&mut h, wfid);
            mix_u64(&mut h, drev);
            mix_u64(&mut h, u64::from(visit));
            mix_str(&mut h, state);
            mix_str(&mut h, step);
        }

        let mut term_rows: Vec<(CardKey, &str, &str, &str)> = snap
            .terminals
            .iter()
            .map(|t| {
                if let Some(a) = &t.agent {
                    let ckey = card_key_map
                        .get(a.card_id.as_str())
                        .copied()
                        .unwrap_or((usize::MAX, 0));
                    (
                        ckey,
                        a.profile.id.as_str(),
                        a.state.as_str(),
                        a.connection_state.as_str(),
                    )
                } else {
                    let pidx = snap
                        .terminal_project_id(t)
                        .and_then(|p| proj_idx_map.get(p).copied())
                        .unwrap_or(usize::MAX);
                    ((pidx, 0), "shell", "shell", "")
                }
            })
            .collect();
        term_rows.sort();
        mix_u64(&mut h, term_rows.len() as u64);
        for ((pidx, num), prof, state, conn) in term_rows {
            mix_u64(&mut h, pidx as u64);
            mix_u64(&mut h, num);
            mix_str(&mut h, prof);
            mix_str(&mut h, state);
            mix_str(&mut h, conn);
        }

        type ReminderDigestRow = (CardKey, String, bool, bool, String);
        let mut events = server.events().unwrap_or_default();
        events.retain(|e| card_key_map.contains_key(e.card_id.as_str()));
        let mut rem_rows: Vec<ReminderDigestRow> =
            canban_notifications::reminders_from_events_at(&snap, &events, server.now_ms())
                .into_iter()
                .map(|r| {
                    let ckey = card_key_map
                        .get(r.card_id.as_str())
                        .copied()
                        .unwrap_or((usize::MAX, 0));
                    let prefix = r.id.split(':').next().unwrap_or("other").to_owned();
                    (ckey, prefix, r.unread, r.pending, r.message)
                })
                .collect();
        rem_rows.sort();
        mix_u64(&mut h, rem_rows.len() as u64);
        for ((pidx, num), prefix, unread, pending, msg) in rem_rows {
            mix_u64(&mut h, pidx as u64);
            mix_u64(&mut h, num);
            mix_str(&mut h, &prefix);
            mix_u64(&mut h, u64::from(unread));
            mix_u64(&mut h, u64::from(pending));
            mix_str(&mut h, &msg);
        }

        mix_u64(&mut h, snap.global_env.len() as u64);
        for (k, meta) in &snap.global_env {
            mix_str(&mut h, k);
            match meta {
                EnvEntryMeta::Plain { value } => {
                    mix_u64(&mut h, 1);
                    mix_str(&mut h, value);
                }
                EnvEntryMeta::Secret { configured, .. } => {
                    mix_u64(&mut h, 2);
                    mix_u64(&mut h, u64::from(*configured));
                }
                EnvEntryMeta::Unset => {
                    mix_u64(&mut h, 3);
                }
            }
        }

        let mut batch_rows: Vec<(usize, &str, &str, usize)> = snap
            .merge_batches
            .iter()
            .map(|b| {
                let pidx = proj_idx_map
                    .get(b.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (
                    pidx,
                    b.state.as_str(),
                    b.failure_kind.as_deref().unwrap_or(""),
                    b.items.len(),
                )
            })
            .collect();
        batch_rows.sort();
        mix_u64(&mut h, batch_rows.len() as u64);
        for (pidx, state, fail_kind, items_len) in batch_rows {
            mix_u64(&mut h, pidx as u64);
            mix_str(&mut h, state);
            mix_str(&mut h, fail_kind);
            mix_u64(&mut h, items_len as u64);
        }

        let mut sched_rows: Vec<(usize, &str, u64, &str)> = snap
            .scheduled_runs
            .iter()
            .map(|r| {
                let pidx = proj_idx_map
                    .get(r.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (pidx, r.rule_id.as_str(), r.number, r.state.as_str())
            })
            .collect();
        sched_rows.sort();
        mix_u64(&mut h, sched_rows.len() as u64);
        for (pidx, rule_id, num, state) in sched_rows {
            mix_u64(&mut h, pidx as u64);
            mix_str(&mut h, rule_id);
            mix_u64(&mut h, num);
            mix_str(&mut h, state);
        }

        let mut note_rows: Vec<(usize, &str, u64, &str)> = snap
            .notes
            .iter()
            .map(|n| {
                let pidx = proj_idx_map
                    .get(n.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (pidx, n.title.as_str(), n.revision, n.body.as_str())
            })
            .collect();
        note_rows.sort();
        mix_u64(&mut h, note_rows.len() as u64);
        for (pidx, title, rev, body) in note_rows {
            mix_u64(&mut h, pidx as u64);
            mix_str(&mut h, title);
            mix_u64(&mut h, rev);
            mix_str(&mut h, body);
        }
    }
    h
}

fn extract_recent_conversation_summary(text: &str) -> Option<&str> {
    let header = "# Recent Conversation Summary";
    let start = text.find(header)? + header.len();
    let rest = &text[start..];
    let end = rest.find("\n# ").unwrap_or(rest.len());
    Some(&rest[..end])
}

fn contains_bounded_marker(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let needle_starts_alnum = needle
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric);
    let needle_ends_alnum = needle
        .as_bytes()
        .last()
        .is_some_and(u8::is_ascii_alphanumeric);
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = !needle_starts_alnum
            || start == 0
            || !haystack.as_bytes()[start - 1].is_ascii_alphanumeric();
        let right_ok = !needle_ends_alnum
            || end == haystack.len()
            || !haystack.as_bytes()[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
        while offset < haystack.len() && !haystack.is_char_boundary(offset) {
            offset += 1;
        }
    }
    false
}

/// Verifies ACP wire payload deduplication and incremental warm-turn invariants across all
/// simulated hosts' [`crate::acp_fake::SimAcpTransport`] telemetry:
///
/// - **Invariant 1 (Incremental warm turns)**: For every turn with `turn_index >= 1` on the same
///   `session_id`, no prompt block may start with `"[System Context]"`, and if the current turn's
///   user block is distinct from earlier turns' user blocks, it must not contain prior turns'
///   distinct user prompt markers.
/// - **Invariant 2 (Zero fresh-session self-duplication)**: For every turn with `turn_index == 0`,
///   if the trimmed non-`"[System Context]"` user prompt is non-empty and `len >= 8`, neither
///   `system_prompt_text` (from `session/new` `_meta`) nor any leading `"[System Context]"` block
///   may contain that exact current user prompt text inside `# Recent Conversation Summary`.
pub fn check_acp_payload_invariants(world: &SimWorld) -> Result<()> {
    let mut checked_records = 0usize;
    for (host_name, handle) in &world.servers {
        let records = handle.acp.prompt_telemetry();
        if records.is_empty() {
            continue;
        }
        checked_records += records.len();

        let mut by_session: BTreeMap<&str, Vec<&crate::acp_fake::SimAcpPromptTelemetry>> =
            BTreeMap::new();
        for rec in &records {
            by_session
                .entry(rec.session_id.as_str())
                .or_default()
                .push(rec);
        }

        for (session_id, turns) in by_session {
            let mut prior_user_prompts: Vec<String> = Vec::new();
            let mut seen_trigger_ids: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            let mut seen_request_keys: std::collections::BTreeSet<&str> =
                std::collections::BTreeSet::new();
            for rec in turns {
                if let Some(trig) = rec.trigger_message_id.as_deref() {
                    ensure!(
                        seen_trigger_ids.insert(trig),
                        "[{host_name}] ACP DUPLICATE PROMPT DELIVERY (trigger_message_id): session={session_id} thread={:?} turn_index={} re-delivered trigger_message_id='{}'",
                        rec.thread_id,
                        rec.turn_index,
                        trig
                    );
                }
                if let Some(req_key) = rec.client_request_key.as_deref() {
                    ensure!(
                        seen_request_keys.insert(req_key),
                        "[{host_name}] ACP DUPLICATE PROMPT DELIVERY (client_request_key): session={session_id} thread={:?} turn_index={} re-delivered client_request_key='{}'",
                        rec.thread_id,
                        rec.turn_index,
                        req_key
                    );
                }
                let user_text = rec
                    .prompt_blocks
                    .iter()
                    .filter(|b| !b.trim_start().starts_with("[System Context]"))
                    .map(|b| b.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_owned();

                if rec.turn_index == 0 {
                    if user_text.len() >= 8 {
                        if let Some(sys) = rec.system_prompt_text.as_deref()
                            && let Some(summary) = extract_recent_conversation_summary(sys)
                        {
                            ensure!(
                                !contains_bounded_marker(summary, &user_text),
                                "[{host_name}] ACP FRESH-SESSION SELF-DUPLICATION (meta.systemPrompt): session={session_id} turn_index=0 duplicated current user prompt {:?} inside # Recent Conversation Summary",
                                user_text
                            );
                        }
                        for block in &rec.prompt_blocks {
                            if block.trim_start().starts_with("[System Context]")
                                && let Some(summary) = extract_recent_conversation_summary(block)
                            {
                                ensure!(
                                    !contains_bounded_marker(summary, &user_text),
                                    "[{host_name}] ACP FRESH-SESSION SELF-DUPLICATION ([System Context]): session={session_id} turn_index=0 duplicated current user prompt {:?} inside # Recent Conversation Summary",
                                    user_text
                                );
                            }
                        }
                    }
                } else {
                    for block in &rec.prompt_blocks {
                        ensure!(
                            !block.trim_start().starts_with("[System Context]"),
                            "[{host_name}] ACP WARM TURN SYSTEM CONTEXT LEAK: session={session_id} turn_index={} re-sent [System Context] block ({}B)",
                            rec.turn_index,
                            block.len()
                        );
                    }
                    let is_workflow_rework_or_retry_prompt = user_text.starts_with("Card #")
                        && (user_text.contains("\n\nHuman rework feedback for this visit:")
                            || user_text.contains("\n\nEarlier workflow step outputs:")
                            || (rec.thread_id.is_none()
                                && rec.trigger_message_id.is_none()
                                && rec.client_request_key.is_none()));
                    // Only allow identical user_text when distinct trigger/request keys prove it
                    // was a genuinely distinct user message (duplicate trigger/request keys were
                    // already rejected above).
                    let has_distinct_delivery_key =
                        rec.trigger_message_id.is_some() || rec.client_request_key.is_some();
                    if !user_text.is_empty()
                        && !is_workflow_rework_or_retry_prompt
                        && !(has_distinct_delivery_key
                            && prior_user_prompts.iter().any(|prior| prior == &user_text))
                    {
                        for prior in &prior_user_prompts {
                            if prior.len() >= 8 {
                                ensure!(
                                    !contains_bounded_marker(&user_text, prior),
                                    "[{host_name}] ACP WARM TURN PROMPT REPLAY VIOLATION: session={session_id} turn_index={} user prompt {:?} re-sent prior turn prompt marker {:?}",
                                    rec.turn_index,
                                    user_text,
                                    prior
                                );
                            }
                        }
                    }
                }

                if !user_text.is_empty() {
                    prior_user_prompts.push(user_text);
                }
            }
        }
    }

    if checked_records > 0 {
        world.hit("oracle.acp_payload_invariants_checked");
    }
    Ok(())
}

fn is_allowed_telegram_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "b" | "i" | "u" | "s" | "code" | "pre" | "a" | "blockquote"
    )
}

/// Deterministic stack-based validator for Telegram HTML outbound payloads.
///
/// Verifies:
/// - Only supported Telegram HTML tags (`b`, `i`, `u`, `s`, `code`, `pre`, `a`, `blockquote`) appear.
/// - Every opening tag is properly closed in LIFO order with no unclosed or mismatched tags.
/// - No raw unescaped `<` or `>` characters appear outside valid tags.
/// - Tag attribute quotes are balanced.
pub fn validate_telegram_html(html: &str) -> std::result::Result<(), String> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut stack: Vec<&str> = Vec::new();
    let mut i = 0;

    while i < len {
        match bytes[i] {
            b'<' => {
                let Some(gt_rel) = html[i + 1..].find('>') else {
                    return Err(format!("unclosed '<' (raw unescaped '<') at byte {i}"));
                };
                let gt_idx = i + 1 + gt_rel;
                let inner = &html[i + 1..gt_idx];
                if inner.is_empty() {
                    return Err(format!("empty HTML tag '<>' at byte {i}"));
                }
                if inner.contains('<') {
                    return Err(format!(
                        "raw unescaped '<' inside HTML tag '<{inner}>' at byte {i}"
                    ));
                }
                if let Some(close_name) = inner.strip_prefix('/') {
                    if !is_allowed_telegram_html_tag(close_name) {
                        return Err(format!(
                            "disallowed or malformed closing tag '</{close_name}>' at byte {i}"
                        ));
                    }
                    match stack.pop() {
                        Some(open_name) if open_name == close_name => {}
                        Some(open_name) => {
                            return Err(format!(
                                "mismatched closing tag '</{close_name}>' for open '<{open_name}>' at byte {i}"
                            ));
                        }
                        None => {
                            return Err(format!(
                                "unexpected closing tag '</{close_name}>' with empty tag stack at byte {i}"
                            ));
                        }
                    }
                } else {
                    let (tag_name, attrs) = match inner.find(char::is_whitespace) {
                        Some(ws) => (&inner[..ws], inner[ws..].trim()),
                        None => (inner, ""),
                    };
                    if !is_allowed_telegram_html_tag(tag_name) {
                        return Err(format!(
                            "disallowed or malformed opening tag '<{inner}>' at byte {i}"
                        ));
                    }
                    if !attrs.is_empty() {
                        if attrs.ends_with('/') {
                            return Err(format!(
                                "self-closing syntax not allowed in Telegram HTML tag '<{inner}>' at byte {i}"
                            ));
                        }
                        let quote_count = attrs.bytes().filter(|&b| b == b'"').count();
                        if quote_count % 2 != 0 {
                            return Err(format!(
                                "unbalanced attribute quotes in Telegram HTML tag '<{inner}>' at byte {i}"
                            ));
                        }
                    }
                    stack.push(tag_name);
                }
                i = gt_idx + 1;
            }
            b'>' => {
                return Err(format!("raw unescaped '>' outside HTML tag at byte {i}"));
            }
            _ => {
                i += 1;
            }
        }
    }

    if !stack.is_empty() {
        return Err(format!("unclosed Telegram HTML tag(s): {stack:?}"));
    }
    Ok(())
}

/// Universal Channel Protocol & Deduplication Oracle.
///
/// Inspects every [`crate::channel_fake::RecordedChannelOp`] across all simulated servers'
/// [`crate::channel_fake::SimChannelTransport`] instances and enforces:
/// 1. Non-empty wire fields (`chat_id.trim()` and `text`).
/// 2. Platform wire format compliance:
///    - `Telegram`: `utf16_len <= TELEGRAM_MAX_UTF16_UNITS` (4,096) and balanced Telegram HTML
///      when `parse_mode == Some("HTML") && !used_plain_fallback`.
///    - `Discord`: `parse_mode == None` and `chars().count() <= DISCORD_MAX_CHARS` (2,000).
///    - `Slack`: `parse_mode == None` and `chars().count() <= SLACK_MAX_CHARS` (3,900).
///    - `Feishu`: `parse_mode == None` and `chars().count() <= FEISHU_MAX_CHARS` (3,500).
/// 3. Zero secret leakage (`xoxb-`, `xapp-`, `secret-`, `bot-token-`, or any configured account
///    token/secret from `SimChannelTransport`).
/// 4. Zero duplicate outbound delivery for non-edit sends (`!is_edit`).
pub fn check_channel_protocol_invariants(world: &SimWorld) -> Result<()> {
    use canban_bot_connector::{
        DISCORD_MAX_CHARS, FEISHU_MAX_CHARS, SLACK_MAX_CHARS, TELEGRAM_MAX_UTF16_UNITS, utf16_len,
    };
    use canban_bots::ChannelPlatform;

    const FORBIDDEN_SECRET_PREFIXES: &[&str] = &["xoxb-", "xapp-", "secret-", "bot-token-"];

    let mut ops_checked = 0usize;

    for (host_name, handle) in &world.servers {
        let ops = handle.channel_transport.recorded();
        if ops.is_empty() {
            continue;
        }
        ops_checked += ops.len();

        let configured_secrets = handle.channel_transport.configured_secrets();

        // Track exact reply-targeted non-edit sends to catch any duplicate delivery for the same
        // inbound message, even if interleaved with other traffic or differing only in `parse_mode`.
        #[allow(clippy::type_complexity)]
        let mut seen_reply_sends: BTreeSet<(&str, u8, &str, Option<&str>, &str, &str)> =
            BTreeSet::new();

        // Track the immediately preceding non-edit send per `(account_id, platform, chat_id, topic_id)`
        // to catch consecutive duplicate deliveries (including when `parse_mode` differs).
        #[allow(clippy::type_complexity)]
        let mut last_non_edit_by_target: BTreeMap<
            (&str, u8, &str, Option<&str>),
            (Option<&str>, &str, usize),
        > = BTreeMap::new();

        for op in &ops {
            let platform_ord: u8 = match op.platform {
                ChannelPlatform::Telegram => 0,
                ChannelPlatform::Discord => 1,
                ChannelPlatform::Slack => 2,
                ChannelPlatform::Feishu => 3,
            };
            // (a) Non-empty wire fields.
            ensure!(
                !op.chat_id.trim().is_empty(),
                "[{host_name}] CHANNEL WIRE VIOLATION: op {} ({:?}) had empty/blank chat_id",
                op.message_id,
                op.platform
            );
            ensure!(
                !op.text.is_empty(),
                "[{host_name}] CHANNEL WIRE VIOLATION: op {} ({:?}) to chat '{}' had empty text",
                op.message_id,
                op.platform,
                op.chat_id
            );

            // Plain-text fallback must always clear `parse_mode`.
            ensure!(
                !(op.used_plain_fallback && op.parse_mode.is_some()),
                "[{host_name}] CHANNEL FALLBACK VIOLATION: op {} ({:?}) to chat '{}' had used_plain_fallback=true with non-None parse_mode={:?}",
                op.message_id,
                op.platform,
                op.chat_id,
                op.parse_mode
            );

            // (b) Platform wire format compliance.
            let actual_utf16 = utf16_len(&op.text);
            let char_len = op.text.chars().count();
            match op.platform {
                ChannelPlatform::Telegram => {
                    ensure!(
                        op.utf16_len == actual_utf16 && actual_utf16 <= TELEGRAM_MAX_UTF16_UNITS,
                        "[{host_name}] CHANNEL TELEGRAM UTF-16 VIOLATION: op {} to chat '{}' exceeded {} UTF-16 units (recorded={}, actual={})",
                        op.message_id,
                        op.chat_id,
                        TELEGRAM_MAX_UTF16_UNITS,
                        op.utf16_len,
                        actual_utf16
                    );
                    if op.parse_mode.as_deref() == Some("HTML")
                        && !op.used_plain_fallback
                        && let Err(err) = validate_telegram_html(&op.text)
                    {
                        bail!(
                            "[{host_name}] CHANNEL TELEGRAM HTML VIOLATION: op {} to chat '{}': {err}",
                            op.message_id,
                            op.chat_id
                        );
                    }
                }
                ChannelPlatform::Discord => {
                    ensure!(
                        op.parse_mode.is_none(),
                        "[{host_name}] CHANNEL DISCORD PARSE_MODE LEAK: op {} to chat '{}' had parse_mode={:?} (expected None)",
                        op.message_id,
                        op.chat_id,
                        op.parse_mode
                    );
                    ensure!(
                        char_len <= DISCORD_MAX_CHARS,
                        "[{host_name}] CHANNEL DISCORD LIMIT VIOLATION: op {} to chat '{}' had {} chars (limit {})",
                        op.message_id,
                        op.chat_id,
                        char_len,
                        DISCORD_MAX_CHARS
                    );
                }
                ChannelPlatform::Slack => {
                    ensure!(
                        op.parse_mode.is_none(),
                        "[{host_name}] CHANNEL SLACK PARSE_MODE LEAK: op {} to chat '{}' had parse_mode={:?} (expected None)",
                        op.message_id,
                        op.chat_id,
                        op.parse_mode
                    );
                    ensure!(
                        char_len <= SLACK_MAX_CHARS,
                        "[{host_name}] CHANNEL SLACK LIMIT VIOLATION: op {} to chat '{}' had {} chars (limit {})",
                        op.message_id,
                        op.chat_id,
                        char_len,
                        SLACK_MAX_CHARS
                    );
                }
                ChannelPlatform::Feishu => {
                    ensure!(
                        op.parse_mode.is_none(),
                        "[{host_name}] CHANNEL FEISHU PARSE_MODE LEAK: op {} to chat '{}' had parse_mode={:?} (expected None)",
                        op.message_id,
                        op.chat_id,
                        op.parse_mode
                    );
                    ensure!(
                        char_len <= FEISHU_MAX_CHARS,
                        "[{host_name}] CHANNEL FEISHU LIMIT VIOLATION: op {} to chat '{}' had {} chars (limit {})",
                        op.message_id,
                        op.chat_id,
                        char_len,
                        FEISHU_MAX_CHARS
                    );
                }
            }

            // (c) Zero secret leakage.
            for prefix in FORBIDDEN_SECRET_PREFIXES {
                ensure!(
                    !op.text.contains(prefix),
                    "[{host_name}] CHANNEL SECRET LEAK VIOLATION: op {} ({:?}) to chat '{}' leaked forbidden secret prefix '{prefix}'",
                    op.message_id,
                    op.platform,
                    op.chat_id
                );
            }
            for secret in &configured_secrets {
                ensure!(
                    !op.text.contains(secret.as_str()),
                    "[{host_name}] CHANNEL SECRET LEAK VIOLATION: op {} ({:?}) to chat '{}' leaked configured channel account secret",
                    op.message_id,
                    op.platform,
                    op.chat_id
                );
            }

            // (d) Zero duplicate outbound delivery for non-edit sends.
            if !op.is_edit {
                if let Some(reply_to) = op.reply_to_message_id.as_deref() {
                    let key = (
                        op.account_id.as_str(),
                        platform_ord,
                        op.chat_id.as_str(),
                        op.topic_id.as_deref(),
                        reply_to,
                        op.text.as_str(),
                    );
                    ensure!(
                        seen_reply_sends.insert(key),
                        "[{host_name}] CHANNEL DUPLICATE OUTBOUND DELIVERY: op {} ({:?}) duplicated reply_to='{}' to chat '{}' (topic={:?})",
                        op.message_id,
                        op.platform,
                        reply_to,
                        op.chat_id,
                        op.topic_id
                    );
                }

                let target_key = (
                    op.account_id.as_str(),
                    platform_ord,
                    op.chat_id.as_str(),
                    op.topic_id.as_deref(),
                );
                if let Some((prev_reply_to, prev_text, prev_chars)) =
                    last_non_edit_by_target.get(&target_key)
                    && *prev_reply_to == op.reply_to_message_id.as_deref()
                    && *prev_text == op.text.as_str()
                {
                    // Guard against synthetic identical multi-chunk continuations (`reply_to == None`
                    // with full-size chunks); any short/identical consecutive duplicate is a violation.
                    let is_continuation_chunk =
                        op.reply_to_message_id.is_none() && *prev_chars >= 1000;
                    ensure!(
                        is_continuation_chunk,
                        "[{host_name}] CHANNEL CONSECUTIVE DUPLICATE OUTBOUND DELIVERY: op {} ({:?}) repeated identical text to chat '{}' (topic={:?}, reply_to={:?})",
                        op.message_id,
                        op.platform,
                        op.chat_id,
                        op.topic_id,
                        op.reply_to_message_id
                    );
                }
                last_non_edit_by_target.insert(
                    target_key,
                    (
                        op.reply_to_message_id.as_deref(),
                        op.text.as_str(),
                        char_len,
                    ),
                );
            }
        }
    }

    if ops_checked > 0 {
        world.hit("oracle.channel_protocol_invariants_checked");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{PRIMARY_CLIENT, SimWorld, SimWorldConfig, StorageFaultKind};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn read_your_writes_detects_revision_regression_and_validates_monotonic_writes() {
        let mut oracle = InvariantOracle::default();
        oracle
            .observe_card_revision(PRIMARY_CLIENT, "remote-a", "remote-a::c1", 1)
            .unwrap();
        oracle
            .observe_card_revision(PRIMARY_CLIENT, "remote-a", "c1", 2)
            .unwrap();
        let err = oracle
            .observe_card_revision(PRIMARY_CLIENT, "remote-a", "c1", 1)
            .expect_err("revision regression must fail immediately");
        assert!(format!("{err:#}").contains("MONOTONIC READ / RYW VIOLATION"));

        let mut cfg = SimWorldConfig::desktop_default(889_001, "unit_oracle_ryw");
        cfg.remote_hosts = vec!["remote-a".into()];
        let mut world = SimWorld::new(cfg).expect("world init");
        let dir = world.project_dir("ryw-repo").expect("dir");
        let proj = world
            .client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "RYW", "directory": dir }),
                None,
            )
            .expect("project.create");
        let pid = proj["id"].as_str().unwrap().to_owned();
        let created = world
            .client_call(
                "card.create",
                json!({ "project_id": pid, "title": "RYW Card", "request_key": "ryw-create-1" }),
                Some(&pid),
            )
            .expect("card.create");
        let mut live_oracle = InvariantOracle::default();
        live_oracle
            .observe_write_receipt(PRIMARY_CLIENT, "remote-a", &created)
            .expect("observe create receipt");
        let updated = world
            .client_call(
                "card.update",
                json!({
                    "card_id": created["id"],
                    "revision": created["revision"],
                    "title": "RYW Card v2",
                    "request_key": "ryw-update-1",
                }),
                Some(&pid),
            )
            .expect("card.update");
        live_oracle
            .observe_write_receipt(PRIMARY_CLIENT, "remote-a", &updated)
            .expect("observe update receipt");
        world.heal_and_quiesce(10_000).expect("heal");
        live_oracle
            .check_read_your_writes(&world)
            .expect("RYW check must pass");
        assert!(
            world
                .coverage_counts()
                .get("oracle.read_your_writes_checked")
                .copied()
                .unwrap_or(0)
                >= 1
        );
    }

    #[test]
    fn at_most_once_verifies_idempotent_retries_across_ioerror_and_bounce() {
        let mut cfg = SimWorldConfig::desktop_default(889_002, "unit_oracle_at_most_once");
        cfg.remote_hosts = vec!["remote-a".into()];
        let mut world = SimWorld::new(cfg).expect("world init");
        let dir = world.project_dir("amo-repo").expect("dir");
        let proj = world
            .client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "AMO", "directory": dir }),
                None,
            )
            .expect("project.create");
        let pid = proj["id"].as_str().unwrap().to_owned();
        let mut oracle = InvariantOracle::default();

        // Inject SQLITE_IOERR on first attempt -> unacknowledged attempt -> retry succeeds once!
        let rkey = "amo-card-1";
        let fixed_id = "amo-fixed-card-1";
        let title = "Idempotent Card Under IOERR";
        let payload = json!({
            "id": fixed_id,
            "project_id": pid,
            "title": title,
            "request_key": rkey,
        });
        world
            .storage_faults("remote-a")
            .unwrap()
            .inject_next(StorageFaultKind::IoError);
        let first = world.client_call("card.create", payload.clone(), Some(&pid));
        assert!(
            first.is_err(),
            "first attempt must hit injected SQLITE_IOERR"
        );
        oracle.record_request_key_attempt_with_marker(
            "remote-a",
            rkey,
            "card.create",
            false,
            title,
        );
        oracle
            .check_at_most_once(&world)
            .expect("0 effects allowed while unacknowledged");

        let ack = world
            .client_call("card.create", payload.clone(), Some(&pid))
            .expect("retry succeeds");
        oracle.record_request_key_attempt_with_marker("remote-a", rkey, "card.create", true, title);

        // Duplicate replay after bounce must return exact same ID and keep 1 materialized effect!
        world.bounce_server("remote-a").expect("bounce");
        world.heal_and_quiesce(15_000).expect("heal");
        let replay = world
            .client_call("card.create", payload, Some(&pid))
            .expect("idempotent replay");
        assert_eq!(replay["id"], ack["id"]);
        oracle.record_request_key_attempt_with_marker("remote-a", rkey, "card.create", true, title);
        oracle
            .check_at_most_once(&world)
            .expect("acknowledged at-most-once must have exactly 1 effect");
        assert!(
            world
                .coverage_counts()
                .get("oracle.at_most_once_checked")
                .copied()
                .unwrap_or(0)
                >= 1
        );
    }

    #[test]
    fn auth_failed_zero_dials_verifies_halted_revoked_host() {
        let mut cfg = SimWorldConfig::desktop_default(889_003, "unit_oracle_auth_zero_dials");
        cfg.remote_hosts = vec!["remote-a".into()];
        let mut world = SimWorld::new(cfg).expect("world init");

        // Revoke the active device token on remote-a and wait for AuthFailed.
        let devs = world
            .server_call("remote-a", "device.list", json!({}))
            .expect("device.list");
        let dev_id = devs["devices"][0]["id"]
            .as_str()
            .expect("device id")
            .to_owned();
        let _ = world
            .server_call("remote-a", "device.revoke", json!({ "device_id": dev_id }))
            .expect("device.revoke");
        world
            .wait_until(10_000, |w| {
                Ok(w.client_host_summaries().iter().any(|s| {
                    s.id == "remote-a"
                        && matches!(s.connection, HostConnectionState::AuthFailed { .. })
                }))
            })
            .expect("wait for AuthFailed");

        let mut oracle = InvariantOracle::default();
        oracle
            .check_auth_failed_zero_dials(&world)
            .expect("capture AuthFailed baseline");
        let base_dials = world.client_dial_count(PRIMARY_CLIENT, "remote-a");
        let base_reconn = world
            .client_host_summaries()
            .into_iter()
            .find(|s| s.id == "remote-a")
            .unwrap()
            .reconnect_count;

        world.advance(Duration::from_secs(12)).expect("advance");
        world
            .client_run_on(PRIMARY_CLIENT, 10_000, |c| async move {
                c.wake_host("remote-a");
                c.wake_all();
                c.on_foreground();
                c.poll_remotes_once_async().await;
                Ok(())
            })
            .expect("background wakes");
        world.advance(Duration::from_secs(8)).expect("advance");

        oracle
            .check_auth_failed_zero_dials(&world)
            .expect("AuthFailed must issue 0 background dials");
        oracle
            .assert_auth_failed_zero_dials_for(
                &world,
                PRIMARY_CLIENT,
                "remote-a",
                base_dials,
                base_reconn,
            )
            .expect("targeted AuthFailed zero-dial assertion");
        assert!(
            world
                .coverage_counts()
                .get("oracle.auth_failed_zero_dials_checked")
                .copied()
                .unwrap_or(0)
                >= 2
        );
    }

    #[test]
    fn archive_restore_ryw_skips_stale_pre_archive_reseed_and_catches_genuine_disappearance() {
        let mut cfg = SimWorldConfig::desktop_default(889_008, "unit_oracle_archive_ryw");
        cfg.remote_hosts = vec!["remote-a".into()];
        cfg.extra_clients = vec!["ui-client-2".into()];
        let mut world = SimWorld::new(cfg).expect("world init");
        let dir = world.project_dir("arch-ryw-repo").expect("dir");
        let proj = world
            .client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "ArchRYW", "directory": dir }),
                None,
            )
            .expect("project.create");
        let pid = proj["id"].as_str().unwrap().to_owned();
        let raw_pid = strip_host_prefix(&pid);
        let card = world
            .client_call(
                "card.create",
                json!({ "project_id": pid, "title": "Archive RYW Card" }),
                Some(&pid),
            )
            .expect("card.create");
        let raw_cid = strip_host_prefix(card["id"].as_str().unwrap());

        world.heal_and_quiesce(10_000).expect("initial quiesce");
        let mut oracle = InvariantOracle::default();
        oracle.record_committed_card("remote-a", &raw_cid, &raw_pid, 1);
        oracle
            .check_read_your_writes_step(&world)
            .expect("both clients observe card pre-archive");
        assert!(oracle.min_snapshot_rev.contains_key(&(
            "ui-client-2".into(),
            "remote-a".into(),
            raw_cid.clone()
        )));

        // Pause remote-a push delivery to ui-client-2 by partitioning? Instead call server directly
        // and inspect before ui-client-2 refreshes:
        let _ = world
            .server_call(
                "remote-a",
                "project.archive",
                json!({ "project_id": raw_pid }),
            )
            .expect("project.archive");
        oracle.clear_committed_project("remote-a", &raw_pid);

        // Immediately check step RYW while clients still cache the pre-archive snapshot:
        // must NOT re-insert the archived card into `min_snapshot_rev`!
        oracle
            .check_read_your_writes_step(&world)
            .expect("stale pre-archive snapshot must not fail or re-seed");
        assert!(
            !oracle.min_snapshot_rev.contains_key(&(
                "ui-client-2".into(),
                "remote-a".into(),
                raw_cid.clone()
            )),
            "archived card must not be re-inserted into min_snapshot_rev"
        );

        // Let clients process the archive (dropping the card), then restore on server and
        // immediately check step RYW BEFORE clients refresh the restored card.
        world.heal_and_quiesce(10_000).expect("clients see archive");
        oracle
            .check_read_your_writes_step(&world)
            .expect("step check after clients drop archived card");
        let _ = world
            .server_call(
                "remote-a",
                "project.restore",
                json!({ "project_id": raw_pid }),
            )
            .expect("project.restore");
        oracle.mark_project_restored("remote-a", &raw_pid);
        oracle.record_committed_card("remote-a", &raw_cid, &raw_pid, 1);
        oracle
            .check_read_your_writes_step(&world)
            .expect("clients not yet refreshed post-restore must not false-positive");

        // After quiescence, clients see the restored card and strict RYW passes.
        world.heal_and_quiesce(10_000).expect("clients see restore");
        oracle
            .check_read_your_writes(&world)
            .expect("quiescent RYW passes post-restore");

        // Genuine revision regression below `min_snapshot_rev` must STILL fail immediately!
        oracle.min_snapshot_rev.insert(
            ("ui-client-2".into(), "remote-a".into(), raw_cid.clone()),
            99,
        );
        let err = oracle
            .check_read_your_writes_step(&world)
            .expect_err("revision regression below min_snapshot_rev must still fail immediately");
        assert!(
            format!("{err:#}").contains("MONOTONIC READ VIOLATION"),
            "unexpected error: {err:#}"
        );
        oracle.min_snapshot_rev.insert(
            ("ui-client-2".into(), "remote-a".into(), raw_cid.clone()),
            1,
        );

        // Genuine disappearance (live card on server already tracked in `min_snapshot_rev` after
        // archive epoch settled, absent from client `merged_snapshot`) must STILL fail immediately!
        let card2 = world
            .server_call(
                "remote-a",
                "card.create",
                json!({ "project_id": raw_pid, "title": "Vanished Card Check" }),
            )
            .expect("server card.create");
        let raw_cid2 = strip_host_prefix(card2["id"].as_str().unwrap());
        oracle
            .min_snapshot_rev
            .insert(("ui-client-2".into(), "remote-a".into(), raw_cid2), 1);
        let err = oracle
            .check_read_your_writes_step(&world)
            .expect_err("card missing from client after archive epoch settled must fail");
        assert!(
            format!("{err:#}").contains("vanished from client merged_snapshot"),
            "unexpected error: {err:#}"
        );
    }
}
