//! Offline mutation outbox, optimistic snapshot projection, field-level
//! conflict merging, replay engine, and bounded read cache shared across
//! remote-host clients.

/// `true` only when `canban-sync` is built with the `dst-assert` feature (enabled by `canban-sim`).
pub const DST_ASSERT: bool = cfg!(feature = "dst-assert");

/// Always-on invariant assertion for deterministic simulation: compiles to a dead branch (and is
/// eliminated) in production builds, panics with the formatted message under `dst-assert`.
/// The feature gate is evaluated inside `canban-sync`, so dependents need no feature of their own.
#[macro_export]
macro_rules! dst_assert {
    ($cond:expr, $($arg:tt)+) => {
        if $crate::DST_ASSERT && !($cond) {
            panic!("DST invariant violated: {}", format_args!($($arg)+));
        }
    };
}

pub mod merge;
pub mod outbox;
pub mod project;
pub mod reads;
pub mod replay;

pub use merge::{FieldMergeOutcome, classify_card_update, conflict_details};
pub use outbox::{MAX_OUTBOX_OPS, Mutation, MutationKind, MutationState, Outbox, UpdateBase};
pub use project::{
    apply, augment_chat_messages_with_pending, augment_timeline_with_pending, compute_pending_sync,
    offline_resolve_preview, pending_chat_messages, pending_comment_events, synthetic_receipt,
};
pub use reads::{
    DEFAULT_READ_CACHE_BUDGET_BYTES, MAX_CACHED_CHAT_MESSAGES_PER_THREAD, ReadCache,
    merge_chat_message_monotonic,
};
pub use replay::{DrainReport, Transport, drain};

use canban_types::Snapshot;
use serde_json::Value;

/// Classification for an outgoing remote RPC when offline or encountering a connection failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueDecision {
    Queue(MutationKind),
    RejectOffline(&'static str),
    NotQueueable,
}

/// Returns `true` when `sequence` is a real server sequence (excluding synthetic `u64::MAX`
/// placeholder sequences and values that overflow SQLite signed 64-bit integers).
pub fn is_valid_chat_sequence(sequence: u64) -> bool {
    sequence <= i64::MAX as u64
}

/// Classify whether `method` with `params` can be queued for offline replay.
pub fn classify_remote_mutation(method: &str, params: &Value) -> QueueDecision {
    match method {
        "card.create" => QueueDecision::Queue(MutationKind::CreateCard),
        "card.update" => {
            let Some(obj) = params.as_object() else {
                return QueueDecision::RejectOffline("Requires a connection to the remote host");
            };
            let allowed = obj.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "card_id"
                        | "revision"
                        | "title"
                        | "body"
                        | "view"
                        | "fields"
                        | "request_key"
                        | "host_id"
                )
            });
            if allowed {
                QueueDecision::Queue(MutationKind::UpdateCard)
            } else {
                QueueDecision::RejectOffline("Requires a connection to the remote host")
            }
        }
        "card.move" => QueueDecision::Queue(MutationKind::MoveCard),
        "comment.add" => QueueDecision::Queue(MutationKind::AddComment),
        "card.resolve" => QueueDecision::Queue(MutationKind::ResolveCard),
        "card.archive" => {
            if params.get("execution").is_some_and(|v| !v.is_null()) {
                QueueDecision::RejectOffline("Archiving requires an explicit user decision")
            } else {
                QueueDecision::Queue(MutationKind::ArchiveCard)
            }
        }
        "card.restore" => QueueDecision::Queue(MutationKind::RestoreCard),
        "card.reopen" => {
            if params.get("execution").is_some_and(|v| !v.is_null()) {
                QueueDecision::RejectOffline("Reopening a Card requires an explicit user decision")
            } else {
                QueueDecision::Queue(MutationKind::ReopenCard)
            }
        }
        "notifications.read" => {
            if params.get("execution").is_some_and(|v| !v.is_null()) {
                QueueDecision::RejectOffline("Read positions require a user action")
            } else if params.get("sequence").and_then(Value::as_u64).is_none() {
                QueueDecision::RejectOffline("Notification read sequence is required")
            } else {
                QueueDecision::Queue(MutationKind::NotificationsRead)
            }
        }
        "chat.send" => QueueDecision::Queue(MutationKind::ChatSend),
        "chat.steer" => QueueDecision::Queue(MutationKind::ChatSteer),
        "chat.cancel" => QueueDecision::Queue(MutationKind::ChatCancel),
        "chat.new_context" => QueueDecision::Queue(MutationKind::ChatNewContext),
        "chat.mark_read" => {
            if params
                .get("sequence")
                .and_then(Value::as_u64)
                .is_some_and(|seq| !is_valid_chat_sequence(seq))
            {
                QueueDecision::RejectOffline("Invalid chat read sequence")
            } else {
                QueueDecision::Queue(MutationKind::ChatMarkRead)
            }
        }
        "chat.thread.create" => QueueDecision::Queue(MutationKind::ChatThreadCreate),
        "chat.thread.update" => QueueDecision::Queue(MutationKind::ChatThreadUpdate),
        "chat.thread.delete" => QueueDecision::Queue(MutationKind::ChatThreadDelete),
        "action.resolve" => QueueDecision::Queue(MutationKind::ActionResolve),
        "review.draft.set" => QueueDecision::Queue(MutationKind::ReviewDraftSet),
        "review.draft.clear" => QueueDecision::Queue(MutationKind::ReviewDraftClear),
        _ => QueueDecision::NotQueueable,
    }
}

/// Extracts the primary entity identifier targeted by `kind` from `params`, when present.
pub fn mutation_entity_id(kind: MutationKind, params: &Value) -> Option<String> {
    let raw = match kind {
        MutationKind::SyncGlobalEnv => return None,
        MutationKind::CreateCard => params.get("id").and_then(Value::as_str),
        MutationKind::ChatSend
        | MutationKind::ChatSteer
        | MutationKind::ChatCancel
        | MutationKind::ChatNewContext
        | MutationKind::ChatMarkRead
        | MutationKind::ChatThreadCreate
        | MutationKind::ChatThreadUpdate
        | MutationKind::ChatThreadDelete => params
            .get("thread_id")
            .or_else(|| params.get("id"))
            .and_then(Value::as_str),
        MutationKind::ActionResolve => params
            .get("action_id")
            .or_else(|| params.get("id"))
            .and_then(Value::as_str),
        _ => params
            .get("card_id")
            .or_else(|| params.get("id"))
            .and_then(Value::as_str),
    };
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Attaches stable idempotency keys (`request_key`, `client_request_key`,
/// `resolution_request_key`) and client-generated entity IDs (`id` / `thread:conv-*`)
/// using caller-provided ID generators.
pub fn prepare_online_mutation_params_with_ids(
    method: &str,
    mut params: Value,
    mut next_request_key: impl FnMut() -> String,
    mut next_entity_id: impl FnMut() -> String,
) -> Value {
    let QueueDecision::Queue(kind) = classify_remote_mutation(method, &params) else {
        return params;
    };
    let request_key = match kind {
        MutationKind::ChatSend | MutationKind::ChatSteer => params
            .get("client_request_key")
            .or_else(|| params.get("request_key"))
            .and_then(Value::as_str),
        MutationKind::ActionResolve => params
            .get("resolution_request_key")
            .or_else(|| params.get("request_key"))
            .and_then(Value::as_str),
        _ => params.get("request_key").and_then(Value::as_str),
    }
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(str::to_owned)
    .unwrap_or_else(&mut next_request_key);

    if let Some(obj) = params.as_object_mut() {
        obj.insert("request_key".into(), Value::String(request_key.clone()));
        if matches!(kind, MutationKind::ChatSend | MutationKind::ChatSteer) {
            obj.insert(
                "client_request_key".into(),
                Value::String(request_key.clone()),
            );
        } else if kind == MutationKind::ActionResolve {
            obj.insert("resolution_request_key".into(), Value::String(request_key));
        }
        if matches!(kind, MutationKind::CreateCard | MutationKind::AddComment)
            && obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            obj.insert("id".into(), Value::String(next_entity_id()));
        }
        if kind == MutationKind::ChatThreadCreate
            && obj
                .get("thread_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            obj.insert(
                "thread_id".into(),
                Value::String(format!("thread:conv-{}", next_entity_id())),
            );
        }
    }
    params
}

/// Deterministic helper shared across desktop/native and WebUI sync engines that populates
/// `request_key`, `client_request_key` / `resolution_request_key`, and client-generated
/// create IDs (`id` / `thread:conv-*`) from `(now_ms, seq)`.
pub fn prepare_online_mutation_params(method: &str, params: Value, now_ms: u64, seq: u64) -> Value {
    let mut sub_seq: u64 = 0;
    prepare_online_mutation_params_with_ids(
        method,
        params,
        || format!("mut-{now_ms}-{seq}"),
        || {
            sub_seq = sub_seq.wrapping_add(1);
            if sub_seq == 1 {
                format!("ent-{now_ms}-{seq}")
            } else {
                format!("ent-{now_ms}-{seq}-{sub_seq}")
            }
        },
    )
}

/// Returns `true` when `outbox` already contains a pending or blocked mutation for the same
/// entity (`block_key`), requiring new queueable mutations on that entity to enqueue behind it
/// to preserve strict per-entity FIFO ordering.
pub fn has_pending_ops_for_entity(outbox: &Outbox, method: &str, params: &Value) -> bool {
    if outbox.is_empty() {
        return false;
    }
    match classify_remote_mutation(method, params) {
        QueueDecision::Queue(MutationKind::SyncGlobalEnv) => {
            outbox.blocked_cards().contains("__global_env__")
        }
        QueueDecision::Queue(
            MutationKind::ChatSend
            | MutationKind::ChatSteer
            | MutationKind::ChatCancel
            | MutationKind::ChatNewContext
            | MutationKind::ChatMarkRead
            | MutationKind::ChatThreadUpdate
            | MutationKind::ChatThreadDelete,
        ) => {
            let tid = params
                .get("thread_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if tid.is_empty() {
                return false;
            }
            let key = format!("chat_thread:{tid}");
            outbox.blocked_cards().contains(&key) || outbox.ops.iter().any(|m| m.block_key() == key)
        }
        QueueDecision::Queue(MutationKind::ChatThreadCreate | MutationKind::CreateCard) => false,
        QueueDecision::Queue(MutationKind::ActionResolve) => {
            let aid = params
                .get("action_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if aid.is_empty() {
                return false;
            }
            let key = format!("pending_action:{aid}");
            outbox.blocked_cards().contains(&key)
                || outbox
                    .ops
                    .iter()
                    .any(|m| m.kind == MutationKind::ActionResolve && m.block_key() == key)
        }
        QueueDecision::Queue(_) => {
            let cid = params
                .get("card_id")
                .or_else(|| params.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if cid.is_empty() {
                return false;
            }
            outbox.blocked_cards().contains(cid)
                || outbox
                    .ops
                    .iter()
                    .any(|m| m.card_id == cid || m.block_key() == cid)
        }
        _ => false,
    }
}

/// Captures the pre-edit field baseline from `snapshot` for field-level 3-way merge of an
/// offline `card.update` mutation.
pub fn build_update_base(snapshot: &Snapshot, card_id: &str, params: &Value) -> UpdateBase {
    let card = snapshot.cards.iter().find(|c| c.id == card_id);
    let title = if params.get("title").and_then(Value::as_str).is_some() {
        card.map(|c| c.title.clone())
    } else {
        None
    };
    let body = if params.get("body").and_then(Value::as_str).is_some() {
        card.map(|c| c.body.clone())
    } else {
        None
    };
    UpdateBase { title, body }
}

/// Whether `method` responses are stored in and served from the per-host bounded read cache.
pub fn is_read_cacheable_method(method: &str) -> bool {
    canban_types::RpcPolicy::for_method(method).cacheable_read
}
