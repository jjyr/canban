//! FIFO outbox replay against a live remote host.
use crate::{
    merge::{FieldMergeOutcome, classify_card_update},
    outbox::{Mutation, MutationKind, MutationState, Outbox},
};
use anyhow::Result;
use canban_types::{Card, CardRead, ChatThread, ChatThreadSummary, Snapshot};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum immediate `revision_conflict` refresh-and-rebuild retries for a single mutation
/// within one drain pass before deferring the remaining `Queued` op to a subsequent drain.
pub const MAX_REVISION_REBUILDS_PER_DRAIN: u32 = 3;

/// Returns true when a server rejection indicates an offline `card.move` targeted a
/// `before_card_id` peer that has since moved columns, been resolved, or been archived.
pub fn is_drop_target_changed_error(msg: &str) -> bool {
    msg.contains("Drop target changed")
}

/// Returns true when a server rejection indicates transient agent turn overlap or
/// host agent concurrency budget exhaustion that should stay `Queued` and retry with
/// backoff rather than permanently failing the FIFO outbox.
pub fn is_transient_busy_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("already has an active agent turn")
        || lower.contains("already has an active acp turn")
        || lower.contains("concurrent turn stole steer slot")
        || lower.contains("agent concurrency budget reached")
}

/// Returns true when a server rejection indicates transient SQLite lock contention or
/// disk I/O faults that should defer and retry queued outbox mutations rather than
/// permanently failing the FIFO queue.
pub fn is_transient_storage_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("sqlite_busy")
        || lower.contains("sqlite_locked")
        || lower.contains("database is locked")
        || lower.contains("database file is locked")
        || lower.contains("database table is locked")
        || lower.contains("database schema is locked")
        || lower.contains("sqlite_ioerr")
        || lower.contains("disk i/o error")
}

/// Pure bounded exponential backoff (`100ms..=2000ms`) for deferred outbox retries after
/// transient server storage or busy errors.
pub fn transient_retry_delay_ms(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(5);
    100u64.saturating_mul(1u64 << shift).min(2_000)
}

fn is_stale_uncommitted_error(kind: MutationKind, msg: &str) -> bool {
    msg.contains("revision_conflict")
        || (kind == MutationKind::MoveCard && is_drop_target_changed_error(msg))
}

/// Returns true when a server rejection indicates a `409 Conflict` on `action.resolve`
/// (the pending action was already resolved concurrently by another client or request key).
pub fn is_action_conflict_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("409")
        || lower.contains("action_already_resolved")
        || (lower.contains("conflict") && lower.contains("action"))
        || lower.contains("already resolved")
}

/// Returns true when a non-connection replay error requires fetching a fresh host snapshot
/// before deciding whether to rebuild, retry, or fail the mutation.
pub fn needs_snapshot_refresh_on_error(msg: &str) -> bool {
    msg.contains("revision_conflict")
        || msg.contains("request_key_conflict")
        || is_drop_target_changed_error(msg)
}

/// Host RPC + snapshot transport used by [`drain`].
pub trait Transport {
    fn call(&self, method: &str, params: Value) -> Result<Value>;
    fn refresh_snapshot(&self) -> Result<Snapshot>;
    fn is_connection_error(&self, err: &anyhow::Error) -> bool;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainReport {
    pub applied: usize,
    pub conflicts: usize,
    pub failed: usize,
    pub deferred: usize,
    pub aborted_by_connection: bool,
    pub deferred_retry_ms: Option<u64>,
}

impl DrainReport {
    fn record_deferral(&mut self, delay_ms: u64) {
        self.deferred += 1;
        self.deferred_retry_ms = Some(
            self.deferred_retry_ms
                .map_or(delay_ms, |prev| prev.max(delay_ms)),
        );
    }
}

enum PrepareResult {
    Send(Value),
    AlreadySatisfied,
    Conflict(Vec<String>),
    Failed(String),
}

fn with_full_card_view(kind: MutationKind, mut p: Value) -> Value {
    if matches!(
        kind,
        MutationKind::CreateCard
            | MutationKind::UpdateCard
            | MutationKind::MoveCard
            | MutationKind::ResolveCard
            | MutationKind::ArchiveCard
            | MutationKind::RestoreCard
            | MutationKind::ReopenCard
    ) && let Some(obj) = p.as_object_mut()
    {
        // Presentation fields (`view`/`fields`) are stripped before server `request_key`
        // fingerprinting, so requesting `view: "full"` stays idempotent even on retries
        // and guarantees `upsert_card_into_snapshot` receives the full authoritative `Card`.
        obj.remove("fields");
        obj.insert("view".into(), Value::String("full".into()));
    }
    p
}

fn prepare_params(op: &Mutation, snapshot: &Snapshot) -> PrepareResult {
    if op.retry_same_params && !op.sent_params.is_null() {
        canban_types::dst_mark!("outbox.idempotent_retry_reuses_key");
        return PrepareResult::Send(with_full_card_view(op.kind, op.sent_params.clone()));
    }
    let strip_host_and_force = |mut p: Value| {
        if let Some(obj) = p.as_object_mut() {
            obj.remove("host_id");
            obj.remove("force");
            obj.insert("request_key".into(), Value::String(op.id.clone()));
        }
        with_full_card_view(op.kind, p)
    };
    match op.kind {
        MutationKind::CreateCard => PrepareResult::Send(strip_host_and_force(op.params.clone())),
        MutationKind::AddComment => PrepareResult::Send(strip_host_and_force(op.params.clone())),
        MutationKind::SyncGlobalEnv => PrepareResult::Send(op.params.clone()),
        MutationKind::ChatSend | MutationKind::ChatSteer => {
            let mut p = strip_host_and_force(op.params.clone());
            if let Some(obj) = p.as_object_mut() {
                let req_key = obj
                    .get("client_request_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| op.id.clone());
                obj.insert("client_request_key".into(), Value::String(req_key));
            }
            PrepareResult::Send(p)
        }
        MutationKind::ChatCancel
        | MutationKind::ChatNewContext
        | MutationKind::ChatThreadCreate
        | MutationKind::ChatThreadUpdate
        | MutationKind::ChatThreadDelete => {
            PrepareResult::Send(strip_host_and_force(op.params.clone()))
        }
        MutationKind::ChatMarkRead => {
            let tid = op
                .params
                .get("thread_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(op.card_id.as_str());
            if !tid.is_empty()
                && let Some(req_seq) = op.params.get("sequence").and_then(Value::as_u64)
                && let Some(existing) = snapshot.chat_threads.iter().find(|t| t.id == tid)
                && existing.last_read_sequence >= req_seq
            {
                return PrepareResult::AlreadySatisfied;
            }
            PrepareResult::Send(strip_host_and_force(op.params.clone()))
        }
        MutationKind::ReviewDraftSet | MutationKind::ReviewDraftClear => {
            PrepareResult::Send(strip_host_and_force(op.params.clone()))
        }
        MutationKind::ActionResolve => {
            let action_id = op
                .params
                .get("action_id")
                .or_else(|| op.params.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(op.card_id.as_str());
            let req_key = op
                .params
                .get("resolution_request_key")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(op.id.as_str());
            if !action_id.is_empty()
                && let Some(existing) = snapshot
                    .pending_actions
                    .iter()
                    .find(|pa| pa.id == action_id)
                && !existing.status.is_open()
            {
                if existing.resolution_request_key.as_deref() == Some(req_key) {
                    return PrepareResult::AlreadySatisfied;
                }
                return PrepareResult::Conflict(vec!["status".into()]);
            }
            let mut p = strip_host_and_force(op.params.clone());
            if let Some(obj) = p.as_object_mut() {
                obj.insert(
                    "resolution_request_key".into(),
                    Value::String(req_key.to_owned()),
                );
            }
            PrepareResult::Send(p)
        }
        MutationKind::UpdateCard => {
            let Some(server) = snapshot.cards.iter().find(|c| c.id == op.card_id) else {
                return PrepareResult::Failed("Card no longer exists on host".into());
            };
            if !server.active() {
                return PrepareResult::Failed(
                    "Card is archived or removed; restore it before syncing edits".into(),
                );
            }
            let force = op.params["force"] == true;
            let mine_title = op.params.get("title").and_then(Value::as_str);
            let mine_body = op.params.get("body").and_then(Value::as_str);
            let (apply_title, apply_body) = if force {
                (mine_title.map(str::to_owned), mine_body.map(str::to_owned))
            } else {
                match classify_card_update(&op.base, mine_title, mine_body, server) {
                    FieldMergeOutcome::NoOp => return PrepareResult::AlreadySatisfied,
                    FieldMergeOutcome::Conflict { fields, .. } => {
                        return PrepareResult::Conflict(fields);
                    }
                    FieldMergeOutcome::Apply { title, body } => (title, body),
                }
            };
            let mut p = json!({
                "card_id": op.card_id,
                "revision": server.revision,
                "request_key": op.id,
                "view": "full",
            });
            if let Some(t) = apply_title {
                p["title"] = Value::String(t);
            }
            if let Some(b) = apply_body {
                p["body"] = Value::String(b);
            }
            PrepareResult::Send(p)
        }
        MutationKind::MoveCard => {
            let Some(server) = snapshot.cards.iter().find(|c| c.id == op.card_id) else {
                return PrepareResult::Failed("Card no longer exists on host".into());
            };
            if !server.active() {
                return PrepareResult::Failed("Card is archived or removed".into());
            }
            let Some(target) = op.params.get("stage").and_then(Value::as_str) else {
                return PrepareResult::Failed("Missing target stage".into());
            };
            if server.stage == target {
                return PrepareResult::AlreadySatisfied;
            }
            let mut p = strip_host_and_force(op.params.clone());
            p["revision"] = json!(server.revision);
            // If an offline ranked move referenced a `before_card_id` peer that is no longer
            // an active, unresolved card in the target column, fall back to appending to the
            // column rather than permanently failing the stage move.
            if let Some(before_id) = p.get("before_card_id").and_then(Value::as_str) {
                let target_peer_valid = snapshot.cards.iter().any(|c| {
                    c.id == before_id
                        && c.project_id == server.project_id
                        && c.active()
                        && !c.resolved()
                        && c.stage == target
                        && c.id != server.id
                });
                if !target_peer_valid && let Some(obj) = p.as_object_mut() {
                    obj.remove("before_card_id");
                }
            }
            PrepareResult::Send(p)
        }
        MutationKind::ResolveCard => {
            let Some(server) = snapshot.cards.iter().find(|c| c.id == op.card_id) else {
                return PrepareResult::Failed("Card no longer exists on host".into());
            };
            if !server.active() {
                return PrepareResult::Failed("Card is archived or removed".into());
            }
            if server.resolved() {
                return PrepareResult::AlreadySatisfied;
            }
            let mut p = strip_host_and_force(op.params.clone());
            if let Some(obj) = p.as_object_mut() {
                // `card.resolve` checks revision only when supplied; omitting avoids stale-rev rejection.
                obj.remove("revision");
            }
            PrepareResult::Send(p)
        }
        MutationKind::ArchiveCard => {
            let Some(server) = snapshot.cards.iter().find(|c| c.id == op.card_id) else {
                return PrepareResult::Failed("Card no longer exists on host".into());
            };
            if !server.active() {
                return PrepareResult::AlreadySatisfied;
            }
            let mut p = strip_host_and_force(op.params.clone());
            p["revision"] = json!(server.revision);
            PrepareResult::Send(p)
        }
        MutationKind::RestoreCard => {
            let Some(server) = snapshot.cards.iter().find(|c| c.id == op.card_id) else {
                return PrepareResult::Failed("Card no longer exists on host".into());
            };
            if server.active() {
                return PrepareResult::AlreadySatisfied;
            }
            let mut p = strip_host_and_force(op.params.clone());
            p["revision"] = json!(server.revision);
            PrepareResult::Send(p)
        }
        MutationKind::ReopenCard => {
            let Some(server) = snapshot.cards.iter().find(|c| c.id == op.card_id) else {
                return PrepareResult::Failed("Card no longer exists on host".into());
            };
            if !server.active() {
                return PrepareResult::Failed("Card is archived or removed".into());
            }
            if !server.resolved() {
                return PrepareResult::AlreadySatisfied;
            }
            let mut p = strip_host_and_force(op.params.clone());
            if let Some(obj) = p.as_object_mut() {
                // `card.reopen` checks revision only when supplied; omitting avoids stale-rev rejection.
                obj.remove("revision");
            }
            PrepareResult::Send(p)
        }
        MutationKind::NotificationsRead => {
            if let Some(req_seq) = op.params.get("sequence").and_then(Value::as_u64)
                && snapshot
                    .card_reads
                    .iter()
                    .any(|r| r.card_id == op.card_id && r.sequence >= req_seq)
            {
                return PrepareResult::AlreadySatisfied;
            }
            PrepareResult::Send(strip_host_and_force(op.params.clone()))
        }
    }
}

fn card_already_matches_after_key_conflict(op: &Mutation, snapshot: &Snapshot) -> bool {
    if op.kind == MutationKind::ActionResolve {
        let action_id = op
            .params
            .get("action_id")
            .or_else(|| op.params.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(op.card_id.as_str());
        let req_key = op
            .params
            .get("resolution_request_key")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(op.id.as_str());
        return snapshot.pending_actions.iter().any(|pa| {
            pa.id == action_id
                && !pa.status.is_open()
                && pa.resolution_request_key.as_deref() == Some(req_key)
        });
    }
    let Some(card) = snapshot.cards.iter().find(|c| c.id == op.card_id) else {
        return false;
    };
    match op.kind {
        MutationKind::CreateCard => true,
        MutationKind::UpdateCard => {
            let title_ok = op
                .params
                .get("title")
                .and_then(Value::as_str)
                .is_none_or(|t| card.title == t.trim());
            let body_ok = op
                .params
                .get("body")
                .and_then(Value::as_str)
                .is_none_or(|b| card.body == b);
            title_ok && body_ok
        }
        MutationKind::MoveCard => op
            .params
            .get("stage")
            .and_then(Value::as_str)
            .is_some_and(|s| card.stage == s),
        MutationKind::ResolveCard => card.resolved(),
        MutationKind::ArchiveCard => !card.active(),
        MutationKind::RestoreCard => card.active(),
        MutationKind::ReopenCard => !card.resolved(),
        MutationKind::NotificationsRead
        | MutationKind::AddComment
        | MutationKind::SyncGlobalEnv
        | MutationKind::ChatSend
        | MutationKind::ChatSteer
        | MutationKind::ChatCancel
        | MutationKind::ChatNewContext
        | MutationKind::ChatMarkRead
        | MutationKind::ChatThreadCreate
        | MutationKind::ChatThreadUpdate
        | MutationKind::ChatThreadDelete
        | MutationKind::ActionResolve
        | MutationKind::ReviewDraftSet
        | MutationKind::ReviewDraftClear => false,
    }
}

fn apply_chat_reply_to_snapshot(snapshot: &mut Snapshot, op: &Mutation, reply: &Value) {
    let tid = op
        .params
        .get("thread_id")
        .or_else(|| op.params.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(op.card_id.as_str());
    match op.kind {
        MutationKind::ChatThreadCreate | MutationKind::ChatThreadUpdate => {
            if let Some(thread_val) = reply.get("thread")
                && let Ok(th) = serde_json::from_value::<ChatThread>(thread_val.clone())
            {
                if let Some(existing) = snapshot.chat_threads.iter_mut().find(|t| t.id == th.id) {
                    existing.title = th.title;
                    existing.acp_agent = th.acp_agent;
                    existing.acp_model = th.acp_model;
                    existing.reasoning_effort = th.reasoning_effort;
                    existing.orchestrator = th.orchestrator;
                    existing.selected_worktree_path = th.selected_worktree_path;
                    existing.pinned = th.pinned;
                    existing.archived = th.archived;
                    existing.last_message_at = existing.last_message_at.max(th.last_message_at);
                    existing.last_sequence = existing.last_sequence.max(th.last_sequence);
                } else {
                    snapshot.chat_threads.push(ChatThreadSummary {
                        id: th.id,
                        owner: th.owner,
                        scope_id: th.scope_id,
                        bot_id: th.bot_id,
                        title: th.title,
                        acp_agent: th.acp_agent,
                        acp_model: th.acp_model,
                        reasoning_effort: th.reasoning_effort,
                        orchestrator: th.orchestrator,
                        pinned: th.pinned,
                        last_message_at: th.last_message_at,
                        last_sequence: th.last_sequence,
                        last_read_sequence: 0,
                        unread_count: 0,
                        has_unread_error: false,
                        last_error: None,
                        last_preview: None,
                        active_acp_state: None,
                        active_orchestration: None,
                        archived: th.archived,
                        external_channel: th.external_channel,
                        selected_worktree_path: th.selected_worktree_path,
                        created_at: th.created_at,
                    });
                }
            }
        }
        MutationKind::ChatThreadDelete => {
            if !tid.is_empty() {
                snapshot.chat_threads.retain(|t| t.id != tid);
            }
        }
        MutationKind::ChatMarkRead => {
            if !tid.is_empty()
                && let Some(existing) = snapshot.chat_threads.iter_mut().find(|t| t.id == tid)
            {
                let seq = reply
                    .get("read_cursor")
                    .and_then(|c| c.get("last_read_sequence"))
                    .and_then(Value::as_u64)
                    .or_else(|| {
                        op.params
                            .get("sequence")
                            .and_then(Value::as_u64)
                            .filter(|&s| crate::is_valid_chat_sequence(s))
                    })
                    .unwrap_or(existing.last_sequence);
                existing.last_read_sequence = existing.last_read_sequence.max(seq);
                if existing.last_read_sequence >= existing.last_sequence {
                    existing.unread_count = 0;
                    existing.has_unread_error = false;
                    existing.last_error = None;
                }
            }
        }
        MutationKind::ChatCancel | MutationKind::ChatNewContext => {
            if !tid.is_empty()
                && let Some(existing) = snapshot.chat_threads.iter_mut().find(|t| t.id == tid)
                && existing.active_acp_state.is_some_and(|s| s.is_active())
            {
                existing.active_acp_state = None;
            }
        }
        _ => {}
    }
}

fn upsert_card_into_snapshot(snapshot: &mut Snapshot, op: &Mutation, reply: &Value) {
    if let Ok(card) = serde_json::from_value::<Card>(reply.clone()) {
        if let Some(existing) = snapshot.cards.iter_mut().find(|c| c.id == card.id) {
            *existing = card;
        } else {
            snapshot.cards.push(card);
        }
        return;
    }
    // Fallback for compact write receipts (`id`, `number`, `title`, `stage`, `revision`) so
    // subsequent queued FIFO mutations on the same Card see the updated revision & fields.
    let Some(id) = reply.get("id").and_then(Value::as_str) else {
        return;
    };
    if let Some(existing) = snapshot.cards.iter_mut().find(|c| c.id == id) {
        if let Some(rev) = reply.get("revision").and_then(Value::as_u64) {
            existing.revision = rev;
        }
        if let Some(title) = reply.get("title").and_then(Value::as_str) {
            existing.title = title.to_owned();
        }
        if let Some(stage) = reply.get("stage").and_then(Value::as_str) {
            existing.stage = stage.to_owned();
        }
        if let Some(body) = reply
            .get("body")
            .and_then(Value::as_str)
            .or_else(|| op.params.get("body").and_then(Value::as_str))
        {
            existing.body = body.to_owned();
        }
    } else if op.kind == MutationKind::CreateCard {
        let project_id = reply
            .get("project_id")
            .and_then(Value::as_str)
            .or_else(|| op.params.get("project_id").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        let title = reply
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| op.params.get("title").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        let body = reply
            .get("body")
            .and_then(Value::as_str)
            .or_else(|| op.params.get("body").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        let stage = reply
            .get("stage")
            .and_then(Value::as_str)
            .or_else(|| op.params.get("stage").and_then(Value::as_str))
            .unwrap_or("backlog")
            .to_owned();
        let revision = reply.get("revision").and_then(Value::as_u64).unwrap_or(1);
        let number = reply.get("number").and_then(Value::as_u64).unwrap_or(0);
        let fallback_card = json!({
            "id": id,
            "project_id": project_id,
            "number": number,
            "title": title,
            "body": body,
            "stage": stage,
            "revision": revision,
            "created_at": op.created_at,
            "created_by": "user",
        });
        if let Ok(card) = serde_json::from_value::<Card>(fallback_card) {
            snapshot.cards.push(card);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum StepAction {
    Idle,
    Send {
        mutation_id: String,
        method: &'static str,
        sent_params: Value,
        was_retry_same_params: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishOutcome {
    Continue,
    RetryImmediate,
    Deferred,
    /// Step was deferred due to a host-wide transient storage condition; stop the
    /// current drain pass and retry after `DrainReport::deferred_retry_ms`.
    StopDeferred,
    StopConnection,
}

/// Result of delivering a prepared outbox step over the host transport.
///
/// Encoding the transport outcome as a typed enum makes invalid combinations
/// (such as a successful reply with `is_conn_err = true` or a revision rebuild
/// without a refreshed snapshot) unrepresentable.
#[derive(Debug)]
pub enum StepDelivery {
    /// Host accepted the mutation and returned its JSON reply.
    Reply(Value),
    /// Transport dropped during the RPC or follow-up snapshot refresh.
    ConnectionError(anyhow::Error),
    /// Host returned an application-level rejection without a refreshed snapshot.
    Rejected(anyhow::Error),
    /// Host returned an application-level rejection and a fresh snapshot was fetched
    /// to reconcile revision, drop-target, or request-key conflicts.
    RejectedWithSnapshot {
        error: anyhow::Error,
        snapshot: Box<Snapshot>,
        allow_revision_rebuild: bool,
    },
    /// Host or storage hit a transient SQLite lock/IO fault during the RPC or follow-up
    /// snapshot refresh, deferring the mutation and stopping the current drain pass.
    TransientStorageError(anyhow::Error),
}

impl StepDelivery {
    /// Builds [`Self::RejectedWithSnapshot`] when a refreshed snapshot was fetched,
    /// or [`Self::Rejected`] otherwise.
    pub fn rejected(
        error: anyhow::Error,
        refreshed_snapshot: Option<Snapshot>,
        allow_revision_rebuild: bool,
    ) -> Self {
        match refreshed_snapshot {
            Some(snapshot) => Self::RejectedWithSnapshot {
                error,
                snapshot: Box::new(snapshot),
                allow_revision_rebuild,
            },
            None => Self::Rejected(error),
        }
    }
}

/// Inspect `outbox` and prepare the next non-blocked operation without holding locks across I/O.
pub fn prepare_next_step(
    outbox: &mut Outbox,
    snapshot: &Snapshot,
    blocked: &mut BTreeSet<String>,
    report: &mut DrainReport,
) -> StepAction {
    let mut idx = 0;
    while let Some(op) = outbox.ops.get(idx) {
        let block_key = op.block_key();
        if blocked.contains(&block_key) {
            canban_types::dst_mark!("outbox.blocked_card_skipped_fifo");
            idx += 1;
            continue;
        }
        match &outbox.ops[idx].state {
            MutationState::Conflict { .. } | MutationState::Failed { .. } => {
                blocked.insert(block_key);
                idx += 1;
                continue;
            }
            MutationState::Queued | MutationState::InFlight => {}
        }

        match prepare_params(&outbox.ops[idx], snapshot) {
            PrepareResult::AlreadySatisfied => {
                outbox.ops.remove(idx);
                let _ = outbox.save();
                report.applied += 1;
            }
            PrepareResult::Conflict(fields) => {
                canban_types::dst_mark!("outbox.conflict_blocks_card_fifo");
                crate::outbox::set_state(&mut outbox.ops[idx], MutationState::Conflict { fields });
                let _ = outbox.save();
                blocked.insert(block_key);
                report.conflicts += 1;
                idx += 1;
            }
            PrepareResult::Failed(message) => {
                crate::outbox::set_state(&mut outbox.ops[idx], MutationState::Failed { message });
                let _ = outbox.save();
                blocked.insert(block_key);
                report.failed += 1;
                idx += 1;
            }
            PrepareResult::Send(sent_params) => {
                let prev = outbox.ops[idx].clone();
                let mutation_id = prev.id.clone();
                let method = prev.kind.as_method();
                let was_retry_same_params = prev.retry_same_params;
                outbox.ops[idx].sent_params = sent_params.clone();
                outbox.ops[idx].retry_same_params = false;
                crate::dst_assert!(
                    !outbox.ops.iter().enumerate().any(|(i, o)| {
                        i != idx
                            && matches!(o.state, MutationState::InFlight)
                            && o.block_key() == block_key
                    }),
                    "outbox FIFO violated: mutation {mutation_id} sent while a sibling on block_key {block_key} is InFlight"
                );
                crate::outbox::set_state(&mut outbox.ops[idx], MutationState::InFlight);
                outbox.ops[idx].attempts = outbox.ops[idx].attempts.saturating_add(1);
                if outbox.save().is_err() {
                    outbox.ops[idx] = prev;
                    return StepAction::Idle;
                }
                return StepAction::Send {
                    mutation_id,
                    method,
                    sent_params,
                    was_retry_same_params,
                };
            }
        }
    }
    StepAction::Idle
}

/// Apply the result of executing `mutation_id` (outside the outbox lock) back into `outbox`.
pub fn finish_step(
    outbox: &mut Outbox,
    snapshot: &mut Snapshot,
    mutation_id: &str,
    delivery: StepDelivery,
    blocked: &mut BTreeSet<String>,
    report: &mut DrainReport,
) -> FinishOutcome {
    let Some(pos) = outbox.ops.iter().position(|m| m.id == mutation_id) else {
        return FinishOutcome::Continue;
    };
    crate::outbox::assert_in_flight_at_finish(&outbox.ops[pos]);
    match delivery {
        StepDelivery::Reply(reply) => {
            if outbox.ops[pos].kind == MutationKind::ActionResolve {
                let action_id = outbox.ops[pos]
                    .params
                    .get("action_id")
                    .or_else(|| outbox.ops[pos].params.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(outbox.ops[pos].card_id.as_str())
                    .to_owned();
                let req_key = outbox.ops[pos]
                    .params
                    .get("resolution_request_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(outbox.ops[pos].id.as_str())
                    .to_owned();
                if let Some(pa) = snapshot
                    .pending_actions
                    .iter_mut()
                    .find(|pa| pa.id == action_id)
                {
                    pa.status = canban_types::PendingActionStatus::Resolved;
                    pa.resolution_request_key = Some(req_key);
                }
            } else if outbox.ops[pos].kind == MutationKind::NotificationsRead {
                if let Ok(read) = serde_json::from_value::<CardRead>(reply.clone()) {
                    if let Some(existing) = snapshot
                        .card_reads
                        .iter_mut()
                        .find(|r| r.card_id == read.card_id)
                    {
                        existing.sequence = existing.sequence.max(read.sequence);
                    } else {
                        snapshot.card_reads.push(read);
                    }
                }
            } else if matches!(
                outbox.ops[pos].kind,
                MutationKind::ChatSend
                    | MutationKind::ChatSteer
                    | MutationKind::ChatCancel
                    | MutationKind::ChatNewContext
                    | MutationKind::ChatMarkRead
                    | MutationKind::ChatThreadCreate
                    | MutationKind::ChatThreadUpdate
                    | MutationKind::ChatThreadDelete
            ) {
                apply_chat_reply_to_snapshot(snapshot, &outbox.ops[pos], &reply);
            } else {
                upsert_card_into_snapshot(snapshot, &outbox.ops[pos], &reply);
            }
            outbox.ops.remove(pos);
            let _ = outbox.save();
            report.applied += 1;
            FinishOutcome::Continue
        }
        StepDelivery::ConnectionError(err) => {
            canban_types::dst_mark!("outbox.retry_transient_connection_error");
            let msg = format!("{err:#}");
            crate::outbox::set_state(&mut outbox.ops[pos], MutationState::Queued);
            // A `revision_conflict` or `Drop target changed` proves the server rejected our
            // stale request without committing `request_key`, so when the follow-up `app.state`
            // refresh fails with a transport error we must NOT preserve the stale `sent_params`
            // across reconnect; let the next drain re-classify against the fresh snapshot.
            let stale_uncommitted = is_stale_uncommitted_error(outbox.ops[pos].kind, &msg);
            outbox.ops[pos].retry_same_params = !stale_uncommitted;
            let _ = outbox.save();
            report.aborted_by_connection = true;
            FinishOutcome::StopConnection
        }
        StepDelivery::TransientStorageError(error) => {
            let mut ctx = StepFinishCtx {
                outbox,
                snapshot,
                blocked,
                report,
            };
            ctx.defer_transient(pos, &format!("{error:#}"), true)
        }
        StepDelivery::Rejected(err) => {
            let mut ctx = StepFinishCtx {
                outbox,
                snapshot,
                blocked,
                report,
            };
            ctx.finish_rejected(pos, err, None)
        }
        StepDelivery::RejectedWithSnapshot {
            error,
            snapshot: fresh,
            allow_revision_rebuild,
        } => {
            let mut ctx = StepFinishCtx {
                outbox,
                snapshot,
                blocked,
                report,
            };
            ctx.finish_rejected(pos, error, Some((*fresh, allow_revision_rebuild)))
        }
    }
}

struct StepFinishCtx<'a> {
    outbox: &'a mut Outbox,
    snapshot: &'a mut Snapshot,
    blocked: &'a mut BTreeSet<String>,
    report: &'a mut DrainReport,
}

impl StepFinishCtx<'_> {
    fn defer_transient(&mut self, pos: usize, msg: &str, stop_pass: bool) -> FinishOutcome {
        let block_key = self.outbox.ops[pos].block_key();
        crate::outbox::set_state(&mut self.outbox.ops[pos], MutationState::Queued);
        self.outbox.ops[pos].retry_same_params =
            !is_stale_uncommitted_error(self.outbox.ops[pos].kind, msg);
        let delay_ms = transient_retry_delay_ms(self.outbox.ops[pos].attempts);
        let _ = self.outbox.save();
        self.blocked.insert(block_key);
        self.report.record_deferral(delay_ms);
        if stop_pass {
            FinishOutcome::StopDeferred
        } else {
            FinishOutcome::Deferred
        }
    }

    fn finish_rejected(
        &mut self,
        pos: usize,
        err: anyhow::Error,
        refreshed: Option<(Snapshot, bool)>,
    ) -> FinishOutcome {
        crate::outbox::assert_in_flight_at_finish(&self.outbox.ops[pos]);
        let block_key = self.outbox.ops[pos].block_key();
        let msg = format!("{err:#}");
        if let Some((fresh, allow_revision_rebuild)) = refreshed {
            *self.snapshot = fresh;
            let stale_drop_target = self.outbox.ops[pos].kind == MutationKind::MoveCard
                && is_drop_target_changed_error(&msg);
            if msg.contains("revision_conflict") || stale_drop_target {
                // A `revision_conflict` or `Drop target changed` proves the server never committed
                // `request_key`, so refreshing and re-classifying / rebuilding is safe.
                self.outbox.ops[pos].retry_same_params = false;
                if stale_drop_target && let Some(obj) = self.outbox.ops[pos].params.as_object_mut()
                {
                    obj.remove("before_card_id");
                }
                if allow_revision_rebuild {
                    crate::outbox::set_state(&mut self.outbox.ops[pos], MutationState::Queued);
                    let _ = self.outbox.save();
                    return FinishOutcome::RetryImmediate;
                }
                // Immediate rebuild budget for this drain pass is exhausted; re-evaluate against the
                // freshly fetched snapshot so genuine conflicts, no-ops, or archived/deleted cards
                // resolve immediately instead of becoming a spurious `Failed("revision_conflict")`,
                // while still-valid edits stay `Queued` and defer to the next drain pass.
                match prepare_params(&self.outbox.ops[pos], self.snapshot) {
                    PrepareResult::AlreadySatisfied => {
                        self.outbox.ops.remove(pos);
                        let _ = self.outbox.save();
                        self.report.applied += 1;
                        return FinishOutcome::Continue;
                    }
                    PrepareResult::Conflict(fields) => {
                        canban_types::dst_mark!("outbox.conflict_blocks_card_fifo");
                        crate::outbox::set_state(
                            &mut self.outbox.ops[pos],
                            MutationState::Conflict { fields },
                        );
                        let _ = self.outbox.save();
                        self.blocked.insert(block_key);
                        self.report.conflicts += 1;
                        return FinishOutcome::Continue;
                    }
                    PrepareResult::Failed(message) => {
                        crate::outbox::set_state(
                            &mut self.outbox.ops[pos],
                            MutationState::Failed { message },
                        );
                        let _ = self.outbox.save();
                        self.blocked.insert(block_key);
                        self.report.failed += 1;
                        return FinishOutcome::Continue;
                    }
                    PrepareResult::Send(_) => {
                        crate::outbox::set_state(&mut self.outbox.ops[pos], MutationState::Queued);
                        let _ = self.outbox.save();
                        self.blocked.insert(block_key);
                        self.report.record_deferral(100);
                        return FinishOutcome::Deferred;
                    }
                }
            }
            if msg.contains("request_key_conflict")
                && card_already_matches_after_key_conflict(&self.outbox.ops[pos], self.snapshot)
            {
                self.outbox.ops.remove(pos);
                let _ = self.outbox.save();
                self.report.applied += 1;
                return FinishOutcome::Continue;
            }
        }
        if matches!(
            self.outbox.ops[pos].kind,
            MutationKind::ChatMarkRead | MutationKind::ChatCancel | MutationKind::ChatNewContext
        ) && msg.contains("Chat thread not found")
        {
            self.outbox.ops.remove(pos);
            let _ = self.outbox.save();
            self.report.applied += 1;
            return FinishOutcome::Continue;
        }
        if self.outbox.ops[pos].kind == MutationKind::NotificationsRead
            && msg.to_ascii_lowercase().contains("not found")
        {
            self.outbox.ops.remove(pos);
            let _ = self.outbox.save();
            self.report.applied += 1;
            return FinishOutcome::Continue;
        }
        if self.outbox.ops[pos].kind == MutationKind::ActionResolve
            && is_action_conflict_error(&msg)
        {
            crate::outbox::set_state(
                &mut self.outbox.ops[pos],
                MutationState::Conflict {
                    fields: vec!["status".into()],
                },
            );
            let _ = self.outbox.save();
            self.blocked.insert(block_key);
            self.report.conflicts += 1;
            return FinishOutcome::Continue;
        }
        if is_transient_storage_error(&msg) {
            return self.defer_transient(pos, &msg, true);
        }
        if is_transient_busy_error(&msg) {
            return self.defer_transient(pos, &msg, false);
        }
        crate::outbox::set_state(
            &mut self.outbox.ops[pos],
            MutationState::Failed { message: msg },
        );
        let _ = self.outbox.save();
        self.blocked.insert(block_key);
        self.report.failed += 1;
        FinishOutcome::Continue
    }
}

/// Replay queued mutations in FIFO order; blocked cards do not stall other cards.
pub fn drain(
    outbox: &mut Outbox,
    snapshot: &mut Snapshot,
    transport: &dyn Transport,
) -> DrainReport {
    let mut report = DrainReport::default();
    let mut blocked = BTreeSet::new();
    let mut rebuild_counts: BTreeMap<String, u32> = BTreeMap::new();

    while let StepAction::Send {
        mutation_id,
        method,
        sent_params,
        ..
    } = prepare_next_step(outbox, snapshot, &mut blocked, &mut report)
    {
        let allow_rebuild = rebuild_counts.get(&mutation_id).copied().unwrap_or(0)
            < MAX_REVISION_REBUILDS_PER_DRAIN;
        let delivery = match transport.call(method, sent_params) {
            Ok(reply) => StepDelivery::Reply(reply),
            Err(err) => {
                let mut conn = transport.is_connection_error(&err);
                let msg = format!("{err:#}");
                let need_refresh = !conn && needs_snapshot_refresh_on_error(&msg);
                let snap = if need_refresh {
                    match transport.refresh_snapshot() {
                        Ok(s) => Some(s),
                        Err(refresh_err) => {
                            if transport.is_connection_error(&refresh_err) {
                                conn = true;
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                if conn {
                    StepDelivery::ConnectionError(err)
                } else {
                    StepDelivery::rejected(err, snap, allow_rebuild)
                }
            }
        };
        let outcome = finish_step(
            outbox,
            snapshot,
            &mutation_id,
            delivery,
            &mut blocked,
            &mut report,
        );
        match outcome {
            FinishOutcome::Continue | FinishOutcome::Deferred => {}
            FinishOutcome::RetryImmediate => {
                *rebuild_counts.entry(mutation_id).or_insert(0) += 1;
            }
            FinishOutcome::StopDeferred | FinishOutcome::StopConnection => break,
        }
    }
    report
}
