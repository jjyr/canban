//! Shared Queued Workflow projection and cancel RPC dispatch.
//!
//! Used by both Desktop NSH (`chats/composer_view.rs`) and Mobile WebUI
//! (`mobile/chat_composer.rs`) to display and cancel workflows queued via MCP/RPC.

use crate::presenter::{InFlightMutationKind, Ui, dispatch_complete};
use canban_types::{QueuedWorkflowTrigger, Snapshot};
use serde_json::json;

/// Returns the persisted queued workflow for `thread_id`, if any.
pub fn queued_workflow_for_thread(
    snap: &Snapshot,
    thread_id: &str,
) -> Option<QueuedWorkflowTrigger> {
    snap.queued_workflows
        .iter()
        .find(|q| q.thread_id == thread_id)
        .cloned()
}

/// Compact label for a queued workflow strip (`Workflow Name` or `Workflow Name · entry`).
pub fn queued_workflow_label(qw: &QueuedWorkflowTrigger) -> String {
    if qw.entry.is_empty() || qw.entry.eq_ignore_ascii_case("manual") {
        qw.workflow_name.clone()
    } else {
        format!("{} · {}", qw.workflow_name, qw.entry)
    }
}

/// Optimistically cancels a persisted queued workflow via `workflow.queue.cancel`.
pub fn cancel_queued_workflow(ui: Ui, thread_id: String) {
    if thread_id.is_empty() || ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let op_id = ui.begin_in_flight(thread_id.clone(), InFlightMutationKind::WorkflowQueueCancel);
    let params = json!({ "thread_id": thread_id });
    dispatch_complete(ui, "workflow.queue.cancel", params, move |res| match res {
        Ok(_) => ui.finish_in_flight(op_id, true, None),
        Err(err) => ui.finish_in_flight(
            op_id,
            false,
            Some(format!("Failed to cancel queued workflow: {err}")),
        ),
    });
}
