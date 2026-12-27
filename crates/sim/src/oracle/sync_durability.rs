//! Domain-owned Sync, Read-Your-Writes, At-Most-Once, Durability, Secret-Leak,
//! Auth-Failed Zero-Dial, SQLite Integrity, Wire-Dedup, and Column-Rank oracle.

use anyhow::{Context, Result, bail, ensure};
use canban_types::{Card, EnvEntryMeta, HostConnectionState, Snapshot, SyncItemState};
use rusqlite::{Connection, OpenFlags};
use std::{
    cmp::Ordering as CmpOrdering,
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use super::{
    StepSnapshotCache, normalize_client_host_id, normalize_server_host_name, strip_host_prefix,
};
use crate::world::SimWorld;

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

/// Owns sync monotonicity, RYW/archive-epoch tracking, idempotent `request_key` accounting,
/// committed durability expectations, outbox secret-leak tracking, and `AuthFailed` dial baselines.
#[derive(Default)]
pub struct SyncDurabilityOracle {
    /// Highest observed `Card.revision` per `(host_name, raw_card_id)`.
    max_card_revision: BTreeMap<(String, String), u64>,
    /// Read-Your-Writes / monotonic-read floor per `(client_id, host_id, raw_card_id) -> min_seen_rev`
    /// (includes non-blocking write receipts that converge into client `merged_snapshot` asynchronously).
    min_seen_rev: BTreeMap<(String, String, String), i64>,
    /// Monotonic client-rendered snapshot floor per `(client_id, host_id, raw_card_id) -> min_snap_rev`,
    /// tracking the highest `Card.revision` actually observed in `client.merged_snapshot()` so
    /// mid-step checks immediately catch snapshot regressions/disappearances without false-positiving
    /// on in-flight async refreshes after non-blocking write receipts (`card.move`/`card.create`).
    min_snapshot_rev: BTreeMap<(String, String, String), i64>,
    /// Highest observed `CardRead.sequence` per `(host_name, raw_card_id)`.
    max_card_read_seq: BTreeMap<(String, String), u64>,
    /// Highest observed `WorkflowRun.visit` per `(host_name, raw_run_id)`.
    max_workflow_visit: BTreeMap<(String, String), u32>,
    /// Secret plaintext strings generated during the run that must NEVER leak to disk, snapshots, or PTYs.
    tracked_secrets: Vec<String>,
    /// Opt-in assertion flag: when true, quiescence requires at least one `.outbox.json` scan.
    secrets_queued_offline: bool,
    /// Number of `.outbox.json` files scanned across all checks during this run.
    outbox_files_scanned: usize,
    /// Notification IDs explicitly marked read (must never resurrect as unread).
    read_notice_ids: BTreeMap<String, BTreeSet<String>>,
    /// Explicit opt-in mutation IDs allowed to remain in `SyncItemState::Failed` (for intentional failure tests).
    allow_failed_ids: BTreeSet<String>,
    /// Committed cards that must never vanish or regress below `min_revision` across restarts.
    committed_cards: BTreeMap<(String, String), CommittedCardExpectation>,
    /// Committed comment bodies per `(host_name, raw_card_id)` that must survive restarts.
    committed_comments: BTreeMap<(String, String), BTreeSet<String>>,
    /// Committed global env entries per `(host_name, key)` that must survive restarts.
    committed_env: BTreeMap<(String, String), EnvEntryMeta>,
    /// Committed `WorkflowRun`s that must survive crashes/bounces with monotonic `visit`.
    committed_workflow_runs: BTreeMap<(String, String), CommittedWorkflowRunExpectation>,
    /// Committed persistent `MergeBatch`es per `(host_name, raw_batch_id)` -> `raw_project_id`.
    committed_merge_batches: BTreeMap<(String, String), String>,
    /// Committed `ScheduledRun`s per `(host_name, raw_run_id)` -> `(raw_project_id, rule_id)`.
    committed_scheduled_runs: BTreeMap<(String, String), (String, String)>,
    /// Committed Project `Note`s per `(host_name, raw_note_id)` that must survive restarts.
    committed_notes: BTreeMap<(String, String), CommittedNoteExpectation>,
    /// Tracked `request_key` mutating RPC intents per `(server_host_name, request_key)`.
    request_key_attempts: BTreeMap<(String, String), RequestKeyAttempt>,
    /// Baseline `(dial_count, reconnect_count)` observed when a remote host enters `AuthFailed`,
    /// used to verify zero background reconnect dials while halted.
    auth_failed_baselines: BTreeMap<(String, String), (u64, u32)>,
    /// Observed `(norm_host, raw_card_id) -> raw_project_id` index so `clear_committed_project`
    /// and mid-step archive-epoch transitions can identify every card belonging to an archived
    /// project even if it was only observed via client snapshots.
    card_projects: BTreeMap<(String, String), String>,
    /// Projects currently archived on `(norm_host, raw_project_id)` (tracked across temporary
    /// server bounces so stale pre-archive client snapshots never re-seed `min_snapshot_rev`).
    archived_projects: BTreeSet<(String, String)>,
    /// Monotonic archive count per `(norm_host, raw_project_id)` incremented on each
    /// `clear_committed_project` call.
    archive_epoch: BTreeMap<(String, String), u64>,
    /// Latest archive epoch already observed (as an absent project) by `(client_id, norm_host, raw_project_id)`.
    client_seen_archive_epoch: BTreeMap<(String, String, String), u64>,
}

impl SyncDurabilityOracle {
    /// Returns the number of `.outbox.json` files scanned across all checks during this run.
    pub fn outbox_files_scanned(&self) -> usize {
        self.outbox_files_scanned
    }

    /// Returns the list of tracked plaintext secrets that must never leak.
    pub fn tracked_secrets(&self) -> &[String] {
        &self.tracked_secrets
    }

    /// Clears a cached `AuthFailed` dial baseline for `(client_id, host_id)` (e.g. after client bounce).
    pub fn clear_auth_failed_baseline(&mut self, client_id: &str, host_id: &str) {
        self.auth_failed_baselines
            .remove(&(client_id.to_owned(), host_id.to_owned()));
    }

    pub(super) fn is_project_archived(&self, norm_host: &str, raw_pid: &str) -> bool {
        self.archived_projects
            .contains(&(norm_host.to_owned(), raw_pid.to_owned()))
    }

    pub(super) fn card_project_id(&self, norm_host: &str, raw_cid: &str) -> Option<&str> {
        self.card_projects
            .get(&(norm_host.to_owned(), raw_cid.to_owned()))
            .map(String::as_str)
    }

    pub(super) fn allow_failed_ids(&self) -> &BTreeSet<String> {
        &self.allow_failed_ids
    }

    /// Runs step-level RYW, `AuthFailed` zero-dial, and wire-dedup checks in deterministic order.
    pub(super) fn check_step_ryw_auth_and_wire_cached(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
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

    /// Runs quiescent RYW, at-most-once, offline secret-scan coverage, and outbox-drained checks.
    pub(super) fn check_quiescent_ryw_amo_and_outbox_cached(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
        if !self.min_seen_rev.is_empty() {
            self.check_read_your_writes_inner(world, true, cache)?;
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
        Ok(())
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
    pub(super) fn clear_committed_project(
        &mut self,
        host_name: &str,
        project_id: &str,
    ) -> BTreeSet<String> {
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
        let proj_key = (norm_host, raw_proj);
        self.archived_projects.insert(proj_key.clone());
        let epoch = self.archive_epoch.entry(proj_key).or_insert(0);
        *epoch = epoch.saturating_add(1);
        removed_cards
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

    pub(super) fn check_read_your_writes_inner(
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
                    .client
                    .host_for(&proj.id)
                    .or_else(|| canban_types::split_qualified_host_id(&proj.id).map(|(h, _)| h))
                    .unwrap_or("local");
                let norm_host = normalize_client_host_id(host_id);
                let raw_pid = strip_host_prefix(&proj.id);
                client_projects.insert((norm_host, raw_pid));
            }

            let mut client_cards: BTreeMap<(String, String), i64> = BTreeMap::new();
            for card in &merged.cards {
                let host_id = merged
                    .client
                    .host_for(&card.id)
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

    /// #1 & #6: Monotonic Card revisions, monotonic `CardRead` sequences, unique IDs,
    /// `reminders_from_events` consistency, zero reminders for archived/removed cards,
    /// unique `sound_event_ids`, and no resurrected read notices on every live server.
    pub(super) fn check_server_monotonicity_and_notifications(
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
    pub(super) fn check_no_plaintext_secrets_in_outbox(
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

    /// Verifies that all recorded committed writes (cards, comments, global env, workflow runs,
    /// persistent merge batches, scheduled runs, and notes) remain durable on every live server
    /// (including after crashes and bounces).
    pub fn check_committed_durability(&self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_committed_durability_cached(world, &cache)
    }

    pub(super) fn check_committed_durability_cached(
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

    pub(super) fn check_sqlite_integrity_cached(
        world: &SimWorld,
        cache: &StepSnapshotCache,
    ) -> Result<()> {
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
        // Compute the TigerBeetle `StorageChecker`-style canonical logical digest over core durable
        // tables (`projects`, `cards`, `comments`, `notes`, `global_env`) to verify deterministic
        // logical readability on every integrity pass.
        let _ = storage_canonical_digest_conn(conn).with_context(|| {
            format!(
                "[{host_name}] failed to compute SQLite canonical logical digest on {}",
                db_path.display()
            )
        })?;
        world.hit("oracle.storage_canonical_digest_checked");
        world.hit("oracle.sqlite_integrity_checked");
        if world.config.fs_durability == crate::world::FsDurability::Full
            && !world.config.sqlite_synchronous_off
        {
            world.hit("oracle.full_durability_checked");
        }
        Ok(())
    }

    /// Computes the deterministic FNV-1a canonical logical digest over core durable rows
    /// (`projects`, `cards`, `comments`, `notes`, `global_env`) in `db_path`.
    pub fn storage_canonical_digest(db_path: &Path) -> Result<u64> {
        storage_canonical_digest(db_path)
    }

    /// Verifies that `host_name`'s SQLite database preserves the exact `expected_digest`
    /// across a crash/bounce with zero intervening writes (`StorageChecker`-style verification).
    pub fn verify_storage_canonical_digest_preserved(
        &self,
        world: &SimWorld,
        host_name: &str,
        expected_digest: u64,
        context: &str,
    ) -> Result<u64> {
        let resolved = world.resolve_server_host_name(host_name);
        let handle = world
            .servers
            .get(resolved)
            .with_context(|| format!("Unknown server host '{host_name}'"))?;
        let db_path = handle.home.join("canban.sqlite");
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("open {} read-only for canonical digest", db_path.display()))?;
        let (actual, sections) = storage_canonical_digest_with_sections(&conn)?;
        world.hit("oracle.storage_canonical_digest_checked");
        ensure!(
            actual == expected_digest,
            "[{resolved}] STORAGE CANONICAL DIGEST MISMATCH ({context}): expected 0x{expected_digest:016x}, got 0x{actual:016x} (sections: projects=0x{:016x}, cards=0x{:016x}, comments=0x{:016x}, notes=0x{:016x}, global_env=0x{:016x})",
            sections[0],
            sections[1],
            sections[2],
            sections[3],
            sections[4],
        );
        Ok(actual)
    }

    /// #2 (P0 #2): At quiescence, no outbox items remain `Queued`, `InFlight`, OR unexpected `Failed`
    /// on ANY live simulated client.
    pub(super) fn check_outbox_drained(&self, world: &SimWorld) -> Result<()> {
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

    /// Quiescence resource-leak gate (TigerBeetle `detectLeaks` analogue): after heal + drain no
    /// client may retain in-flight/queued outbox entries (including internal env-sync pointers
    /// hidden from `sync_items`), a live drain, unexpected dead entries, unbounded read caches, or
    /// parked stream wakers.
    pub(super) fn check_resource_leak_gate(&self, world: &SimWorld) -> Result<()> {
        const MAX_RESIDENT_READ_PAYLOADS: usize = 64;
        let mut failed_total = 0usize;
        for client_name in world.client_names() {
            for p in world.client_leak_probe_on(&client_name) {
                if p.outbox_in_flight != 0 || p.outbox_queued != 0 || p.draining {
                    bail!(
                        "[{client_name}] resource leak at quiescence on host {}: {p:?}",
                        p.host_id
                    );
                }
                if p.outbox_len != p.outbox_conflict + p.outbox_failed {
                    bail!(
                        "[{client_name}] outbox accounting mismatch on host {}: {p:?}",
                        p.host_id
                    );
                }
                if p.read_cache_bytes > p.read_cache_budget
                    || p.read_cache_resident > MAX_RESIDENT_READ_PAYLOADS.max(p.read_cache_entries)
                {
                    bail!(
                        "[{client_name}] read cache unbounded on host {}: {p:?}",
                        p.host_id
                    );
                }
                failed_total += p.outbox_failed;
            }
        }
        if failed_total > self.allow_failed_ids.len() {
            bail!(
                "outbox dead entries ({failed_total}) exceed expected Failed-with-notice allowances ({})",
                self.allow_failed_ids.len()
            );
        }
        let parked = world.stream_fault_policy().parked_waker_count();
        if parked != 0 {
            bail!("{parked} stream waker(s) still parked at quiescence (baseline 0)");
        }
        world.hit("oracle.resource_leak_gate_checked");
        Ok(())
    }

    /// Verifies per-column `Card::board_cmp` strict total ordering, unresolved-before-resolved
    /// partitioning, resolved descending timestamps, and non-overflowing `board_order` ranks
    /// across every live server and every live client `merged_snapshot`.
    pub fn check_column_ranks_ordered(&self, world: &SimWorld) -> Result<()> {
        let cache = StepSnapshotCache::capture(world)?;
        self.check_column_ranks_ordered_cached(world, &cache)
    }

    pub(super) fn check_column_ranks_ordered_cached(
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

/// Computes a deterministic FNV-1a logical digest over ordered core durable SQLite rows
/// (`projects`, `cards`, `comments`, `notes`, `global_env`) in `db_path`, inspired by
/// TigerBeetle's `StorageChecker`.
pub fn storage_canonical_digest(db_path: &Path) -> Result<u64> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {} read-only for canonical digest", db_path.display()))?;
    storage_canonical_digest_conn(&conn)
}

fn fnv1a_mix_bytes(h: &mut u64, bytes: &[u8]) {
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(FNV_PRIME);
    }
}

fn fnv1a_mix_field(h: &mut u64, bytes: &[u8]) {
    fnv1a_mix_bytes(h, &(bytes.len() as u64).to_le_bytes());
    fnv1a_mix_bytes(h, bytes);
}

fn fnv1a_mix_i64(h: &mut u64, value: i64) {
    fnv1a_mix_bytes(h, &value.to_le_bytes());
}

fn storage_canonical_digest_conn(conn: &Connection) -> Result<u64> {
    Ok(storage_canonical_digest_with_sections(conn)?.0)
}

fn storage_canonical_digest_with_sections(conn: &Connection) -> Result<(u64, [u64; 5])> {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h: u64 = FNV_OFFSET_BASIS;
    let mut sections = [FNV_OFFSET_BASIS; 5];

    // 1. projects (normalize the 5 legacy workflow stage execution fields scrubbed by
    //    `AppServer::open_with_env` on first boot so a zero-write bounce preserves exact digest)
    fnv1a_mix_field(&mut h, b"section:projects");
    {
        let mut stmt =
            conn.prepare_cached("SELECT id, state, number, data FROM projects ORDER BY id ASC")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let raw_data = row.get_ref(3)?.as_str()?;
            let canonical_data = match serde_json::from_str::<canban_types::Project>(raw_data) {
                Ok(mut proj) => {
                    for stage in &mut proj.workflow.stages {
                        stage.execute = false;
                        stage.profile = None;
                        stage.instruction.clear();
                        stage.on_completed = None;
                        stage.require_human_review = false;
                    }
                    serde_json::to_string(&proj)?
                }
                Err(_) => raw_data.to_owned(),
            };
            let s = &mut sections[0];
            for target in [&mut h, s] {
                fnv1a_mix_field(target, row.get_ref(0)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(1)?.as_str()?.as_bytes());
                fnv1a_mix_i64(target, row.get::<_, i64>(2)?);
                fnv1a_mix_field(target, canonical_data.as_bytes());
            }
        }
    }

    // 2. cards
    fnv1a_mix_field(&mut h, b"section:cards");
    {
        let mut stmt = conn.prepare_cached(
            "SELECT id, COALESCE(project_id, ''), state, number, data FROM cards ORDER BY id ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let s = &mut sections[1];
            for target in [&mut h, s] {
                fnv1a_mix_field(target, row.get_ref(0)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(1)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(2)?.as_str()?.as_bytes());
                fnv1a_mix_i64(target, row.get::<_, i64>(3)?);
                fnv1a_mix_field(target, row.get_ref(4)?.as_str()?.as_bytes());
            }
        }
    }

    // 3. comments (stored as `comment.created` / `comment.replied` rows in `events`)
    fnv1a_mix_field(&mut h, b"section:comments");
    {
        let mut stmt = conn.prepare_cached(
            "SELECT id, COALESCE(project_id, ''), COALESCE(card_id, ''), state, number, data \
             FROM events \
             WHERE json_extract(data, '$.kind') IN ('comment.created', 'comment.replied') \
             ORDER BY id ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let s = &mut sections[2];
            for target in [&mut h, s] {
                fnv1a_mix_field(target, row.get_ref(0)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(1)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(2)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(3)?.as_str()?.as_bytes());
                fnv1a_mix_i64(target, row.get::<_, i64>(4)?);
                fnv1a_mix_field(target, row.get_ref(5)?.as_str()?.as_bytes());
            }
        }
    }

    // 4. notes
    fnv1a_mix_field(&mut h, b"section:notes");
    {
        let mut stmt = conn.prepare_cached(
            "SELECT id, COALESCE(project_id, ''), state, number, data FROM notes ORDER BY id ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let s = &mut sections[3];
            for target in [&mut h, s] {
                fnv1a_mix_field(target, row.get_ref(0)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(1)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(2)?.as_str()?.as_bytes());
                fnv1a_mix_i64(target, row.get::<_, i64>(3)?);
                fnv1a_mix_field(target, row.get_ref(4)?.as_str()?.as_bytes());
            }
        }
    }

    // 5. global_env (global-scoped entries in `env_entries`)
    fnv1a_mix_field(&mut h, b"section:global_env");
    {
        let mut stmt = conn.prepare_cached(
            "SELECT key, kind, COALESCE(value, ''), updated_at, deleted \
             FROM env_entries \
             WHERE scope = 'global' AND target_id = '' \
             ORDER BY key ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let s = &mut sections[4];
            for target in [&mut h, s] {
                fnv1a_mix_field(target, row.get_ref(0)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(1)?.as_str()?.as_bytes());
                fnv1a_mix_field(target, row.get_ref(2)?.as_str()?.as_bytes());
                fnv1a_mix_i64(target, row.get::<_, i64>(3)?);
                fnv1a_mix_i64(target, row.get::<_, i64>(4)?);
            }
        }
    }

    Ok((h, sections))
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

#[cfg(test)]
mod tests {
    use super::super::{InvariantOracle, strip_host_prefix};
    use crate::world::{PRIMARY_CLIENT, SimWorld, SimWorldConfig, StorageFaultKind};
    use canban_types::HostConnectionState;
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
        assert!(oracle.sync.min_snapshot_rev.contains_key(&(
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
            !oracle.sync.min_snapshot_rev.contains_key(&(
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
        oracle.sync.min_snapshot_rev.insert(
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
        oracle.sync.min_snapshot_rev.insert(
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
            .sync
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
