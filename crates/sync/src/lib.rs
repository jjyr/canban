//! Offline mutation outbox, optimistic snapshot projection, field-level
//! conflict merging, replay engine, and bounded read cache shared across
//! remote-host clients.

pub mod merge;
pub mod outbox;
pub mod project;
pub mod reads;
pub mod replay;

pub use merge::{FieldMergeOutcome, classify_card_update, conflict_details};
pub use outbox::{MAX_OUTBOX_OPS, Mutation, MutationKind, MutationState, Outbox, UpdateBase};
pub use project::{
    apply, compute_pending_sync, offline_resolve_preview, pending_chat_messages,
    pending_comment_events, synthetic_receipt,
};
pub use reads::{DEFAULT_READ_CACHE_BUDGET_BYTES, MAX_CACHED_CHAT_MESSAGES_PER_THREAD, ReadCache};
pub use replay::{DrainReport, Transport, drain};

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
                        | "assignee"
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
        "chat.send" => QueueDecision::Queue(MutationKind::ChatSend),
        "chat.steer" => QueueDecision::Queue(MutationKind::ChatSteer),
        "chat.cancel" => QueueDecision::Queue(MutationKind::ChatCancel),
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
        _ => QueueDecision::NotQueueable,
    }
}

/// Whether `method` responses are stored in and served from the per-host bounded read cache.
pub fn is_read_cacheable_method(method: &str) -> bool {
    matches!(
        method,
        "timeline.list"
            | "chat.messages.list"
            | "git.compare"
            | "git.refs"
            | "git.log"
            | "git.commit_detail"
            | "review.preview"
            | "git.file_lines"
    )
}
