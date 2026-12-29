//! Shared Manual Workflow Trigger & Queued Workflow projection and RPC dispatch.
//!
//! Used by both Desktop NSH (`chats/composer_view.rs`) and Mobile WebUI
//! (`mobile/chat_composer.rs`, `mobile/workflow_trigger.rs`).

use crate::presenter::{InFlightMutationKind, Ui, dispatch_complete};
use canban_types::{
    GLOBAL_PROJECT_ID, ManualWorkflowOption, QueuedWorkflowTrigger, Snapshot, ThreadOwner,
};
use serde_json::json;

/// Eligible thread context for `[Workflow]` trigger controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowTriggerContext {
    pub project_id: String,
    pub is_conversation: bool,
    pub entries: Vec<ManualWorkflowOption>,
}

/// Resolves whether `thread_id` is eligible for manual workflow triggering (Card threads and
/// Project-bound Conversations only; Bot threads and non-project Conversations return `None`)
/// together with its enabled `manual` workflow entries.
pub fn workflow_trigger_context_for_thread(
    snap: &Snapshot,
    thread_id: &str,
) -> Option<WorkflowTriggerContext> {
    if thread_id.is_empty() {
        return None;
    }
    if let Some(card_id) = thread_id.strip_prefix("thread:card:") {
        let card = snap.cards.iter().find(|c| c.id == card_id)?;
        if card.project_id.is_empty() || card.removed_at.is_some() || !card.active() {
            return None;
        }
        let entries = manual_workflows_for_project(snap, &card.project_id);
        return Some(WorkflowTriggerContext {
            project_id: card.project_id.clone(),
            is_conversation: false,
            entries,
        });
    }
    let thread = snap.chat_threads.iter().find(|t| t.id == thread_id)?;
    let is_conversation = matches!(
        &thread.owner,
        ThreadOwner::Resource(r) if r.kind == "conversation"
    );
    if !is_conversation {
        return None;
    }
    let project_id = thread
        .scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != GLOBAL_PROJECT_ID)?;
    if !snap.projects.iter().any(|p| p.id == project_id) {
        return None;
    }
    let entries = manual_workflows_for_project(snap, project_id);
    Some(WorkflowTriggerContext {
        project_id: project_id.to_owned(),
        is_conversation: true,
        entries,
    })
}

/// Returns enabled `event == "manual"` workflow options for `project_id` (plus global entries).
pub fn manual_workflows_for_project(
    snap: &Snapshot,
    project_id: &str,
) -> Vec<ManualWorkflowOption> {
    let mut out: Vec<ManualWorkflowOption> = snap
        .manual_workflows
        .iter()
        .filter(|m| m.project_id == project_id || m.project_id == GLOBAL_PROJECT_ID)
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        a.workflow_name
            .cmp(&b.workflow_name)
            .then_with(|| a.entry.cmp(&b.entry))
    });
    out
}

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

/// Compact 1-line step summary (`step1 → step2 → step3`).
pub fn format_step_summary(steps: &[String]) -> String {
    steps.join(" → ")
}

/// Compact label for a queued workflow strip (`Workflow Name` or `Workflow Name · entry`).
pub fn queued_workflow_label(qw: &QueuedWorkflowTrigger) -> String {
    if qw.entry.is_empty() || qw.entry.eq_ignore_ascii_case("manual") {
        qw.workflow_name.clone()
    } else {
        format!("{} · {}", qw.workflow_name, qw.entry)
    }
}

/// Triggers or queues a manual workflow via `workflow.trigger`.
/// Passes `Ok(Some(card_thread_id))` when a Project-bound Conversation was promoted to a Card
/// and started immediately so the caller can navigate directly to the new Card thread.
pub fn trigger_workflow(
    ui: Ui,
    thread_id: String,
    workflow_id: String,
    entry: String,
    on_done: impl FnOnce(Result<Option<String>, String>) + 'static,
) {
    if thread_id.is_empty() || workflow_id.is_empty() || entry.is_empty() {
        on_done(Err("Invalid workflow trigger target".into()));
        return;
    }
    let req_key = ui.chats.next_request_key("wf-trig", ui.now_ms());
    let params = json!({
        "thread_id": thread_id,
        "workflow_id": workflow_id,
        "entry": entry,
        "request_key": req_key,
    });
    dispatch_complete(ui, "workflow.trigger", params, move |res| match res {
        Ok(val) => {
            let promoted_tid = (val["status"].as_str() == Some("started")
                && val["promoted"].as_bool() == Some(true))
            .then(|| val["card_thread_id"].as_str().map(str::to_owned))
            .flatten();
            on_done(Ok(promoted_tid));
        }
        Err(err) => on_done(Err(err.to_string())),
    });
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
