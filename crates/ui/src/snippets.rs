//! Shared Prompt Snippets projection, filtering, formatting, and optimistic RPC dispatch.
//!
//! Used by both Desktop NSH (`chats/composer_view.rs`, `settings.rs`) and Mobile WebUI
//! (`mobile/chat_composer.rs`, `mobile/settings.rs`).

use crate::presenter::{InFlightMutationKind, Ui, dispatch_complete};
use canban_types::{
    AUTO_CHIP_MIN_USE_COUNT, PromptSnippet, PromptSnippetScope, STARTER_MINE_HISTORY_SNIPPET_ID,
    Snapshot, ThreadOwner,
};
use serde_json::json;

/// Maximum number of pinned 1-click snippet chips displayed in the Composer strip.
pub const MAX_PINNED_CHIPS: usize = 3;

/// Deterministic ordering shared across Desktop, Mobile, and Settings views:
/// `pinned DESC, sort_order ASC, updated_at DESC, id ASC`.
pub fn sort_snippets(snippets: &mut [PromptSnippet]) {
    snippets.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| a.sort_order.cmp(&b.sort_order))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Resolves the active project ID for a chat thread (Card thread, Project conversation, or Project bot).
pub fn active_thread_project_id(snap: &Snapshot, thread_id: &str) -> Option<String> {
    let thread = snap.chat_threads.iter().find(|t| t.id == thread_id)?;
    if let Some(pid) = thread.scope_id.as_deref().filter(|s| !s.is_empty())
        && snap.projects.iter().any(|p| p.id == pid)
    {
        return Some(pid.to_owned());
    }
    if let ThreadOwner::Resource(r) = &thread.owner {
        if r.kind == "card" {
            if let Some(card) = snap.cards.iter().find(|c| c.id == r.id)
                && !card.project_id.is_empty()
            {
                return Some(card.project_id.clone());
            }
        } else if r.kind == "project" && snap.projects.iter().any(|p| p.id == r.id) {
            return Some(r.id.clone());
        }
    }
    None
}

/// Returns `(project_snippets, global_snippets)` visible in the current context, filtered by
/// case-insensitive substring match against title or plain-text body, deterministically sorted.
pub fn visible_snippets_for_context(
    snippets: &[PromptSnippet],
    active_project_id: Option<&str>,
    query: &str,
) -> (Vec<PromptSnippet>, Vec<PromptSnippet>) {
    let needle = query.trim().to_ascii_lowercase();
    let matches_query = |s: &PromptSnippet| {
        needle.is_empty()
            || s.title.to_ascii_lowercase().contains(&needle)
            || s.body.to_ascii_lowercase().contains(&needle)
    };

    let mut project = Vec::new();
    let mut global = Vec::new();
    for s in snippets {
        if !matches_query(s) {
            continue;
        }
        match s.scope {
            PromptSnippetScope::Global => global.push(s.clone()),
            PromptSnippetScope::Project => {
                if active_project_id.is_some_and(|pid| s.project_id.as_deref() == Some(pid)) {
                    project.push(s.clone());
                }
            }
        }
    }
    sort_snippets(&mut project);
    sort_snippets(&mut global);
    (project, global)
}

/// Returns up to `max_chips` quick-trigger snippets for the active Composer context:
/// 1. Pinned snippets first (Project-scoped pinned before Global pinned).
/// 2. Any remaining slots (`max_chips - pinned.len()`) are auto-filled by the most frequently used
///    unpinned visible snippets with `use_count >= AUTO_CHIP_MIN_USE_COUNT` (excluding the seeded
///    starter snippet), ordered deterministically by `use_count DESC, last_used_at DESC, id ASC`.
pub fn pinned_chips_for_context(
    snippets: &[PromptSnippet],
    active_project_id: Option<&str>,
    max_chips: usize,
) -> Vec<PromptSnippet> {
    let (project, global) = visible_snippets_for_context(snippets, active_project_id, "");
    let mut chips: Vec<PromptSnippet> = project
        .iter()
        .filter(|s| s.pinned)
        .chain(global.iter().filter(|s| s.pinned))
        .take(max_chips)
        .cloned()
        .collect();
    if chips.len() < max_chips {
        let mut frequent: Vec<PromptSnippet> = project
            .into_iter()
            .chain(global)
            .filter(|s| {
                !s.pinned
                    && s.use_count >= AUTO_CHIP_MIN_USE_COUNT
                    && s.id != STARTER_MINE_HISTORY_SNIPPET_ID
            })
            .collect();
        frequent.sort_by(|a, b| {
            b.use_count
                .cmp(&a.use_count)
                .then_with(|| b.last_used_at.cmp(&a.last_used_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        chips.extend(frequent.into_iter().take(max_chips - chips.len()));
    }
    chips
}

/// Fire-and-forget usage counter bump (`snippet.record_use`) when a user sends or inserts a snippet.
/// Non-blocking and does not bump snippet `revision`.
pub fn record_snippet_use(ui: Ui, id: String) {
    if id.is_empty() {
        return;
    }
    dispatch_complete(ui, "snippet.record_use", json!({ "id": id }), |_| {});
}

/// Collapses whitespace/newlines in a snippet body into a compact transparent preview string.
pub fn snippet_preview(body: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    let mut count = 0usize;
    for ch in body.trim().chars() {
        let is_ws = ch.is_whitespace();
        if is_ws {
            if !prev_ws && !out.is_empty() {
                if count + 1 >= max_chars {
                    out.push('…');
                    return out;
                }
                out.push(' ');
                count += 1;
            }
            prev_ws = true;
        } else {
            if count + 1 >= max_chars {
                out.push('…');
                return out;
            }
            out.push(ch);
            count += 1;
            prev_ws = false;
        }
    }
    out
}

/// Creates a new Global or Project prompt snippet via `snippet.create`.
pub fn create_snippet(
    ui: Ui,
    scope: PromptSnippetScope,
    project_id: Option<String>,
    title: String,
    body: String,
    pinned: bool,
    on_done: impl FnOnce(Result<PromptSnippet, String>) + 'static,
) {
    let trimmed_title = title.trim().to_owned();
    let trimmed_body = body.trim().to_owned();
    if trimmed_title.is_empty() {
        on_done(Err("Title is required".into()));
        return;
    }
    if trimmed_body.is_empty() {
        on_done(Err("Prompt text is required".into()));
        return;
    }
    let req_key = ui.chats.next_request_key("snip-create", ui.now_ms());
    let mut params = json!({
        "scope": scope.as_str(),
        "title": trimmed_title,
        "body": trimmed_body,
        "pinned": pinned,
        "request_key": req_key,
    });
    if scope == PromptSnippetScope::Project
        && let Some(pid) = project_id.as_deref().filter(|s| !s.is_empty())
    {
        params["project_id"] = json!(pid);
    }
    dispatch_complete(ui, "snippet.create", params, move |res| match res {
        Ok(val) => match serde_json::from_value::<PromptSnippet>(val["snippet"].clone()) {
            Ok(snippet) => on_done(Ok(snippet)),
            Err(err) => on_done(Err(format!("Invalid snippet response: {err}"))),
        },
        Err(err) => on_done(Err(err.to_string())),
    });
}

/// Optimistically toggles the `pinned` flag of a snippet via `snippet.update`.
pub fn toggle_pin_snippet(ui: Ui, snippet: &PromptSnippet) {
    if snippet.id.is_empty() || ui.is_entity_pending_untracked(&snippet.id) {
        return;
    }
    let next_pinned = !snippet.pinned;
    let id = snippet.id.clone();
    let op_id = ui.begin_in_flight(
        id.clone(),
        InFlightMutationKind::SnippetUpdate {
            title: None,
            body: None,
            scope: None,
            project_id: None,
            pinned: Some(next_pinned),
        },
    );
    let params = json!({
        "id": id,
        "pinned": next_pinned,
        "expected_revision": snippet.revision,
    });
    dispatch_complete(ui, "snippet.update", params, move |res| match res {
        Ok(_) => ui.finish_in_flight(op_id, true, None),
        Err(err) => ui.finish_in_flight(
            op_id,
            false,
            Some(format!("Failed to update snippet: {err}")),
        ),
    });
}

/// Fields for updating an existing prompt snippet via `snippet.update`.
#[derive(Clone, Debug)]
pub struct SnippetUpdateRequest {
    pub id: String,
    pub scope: PromptSnippetScope,
    pub project_id: Option<String>,
    pub title: String,
    pub body: String,
    pub pinned: bool,
    pub expected_revision: u64,
}

/// Optimistically updates a snippet's fields via `snippet.update`.
pub fn update_snippet(
    ui: Ui,
    req: SnippetUpdateRequest,
    on_done: impl FnOnce(Result<PromptSnippet, String>) + 'static,
) {
    let SnippetUpdateRequest {
        id,
        scope,
        project_id,
        title,
        body,
        pinned,
        expected_revision,
    } = req;
    let trimmed_title = title.trim().to_owned();
    let trimmed_body = body.trim().to_owned();
    if trimmed_title.is_empty() {
        on_done(Err("Title is required".into()));
        return;
    }
    if trimmed_body.is_empty() {
        on_done(Err("Prompt text is required".into()));
        return;
    }
    let normalized_pid = match scope {
        PromptSnippetScope::Global => None,
        PromptSnippetScope::Project => project_id.filter(|s| !s.is_empty()),
    };
    let op_id = ui.begin_in_flight(
        id.clone(),
        InFlightMutationKind::SnippetUpdate {
            title: Some(trimmed_title.clone()),
            body: Some(trimmed_body.clone()),
            scope: Some(scope),
            project_id: Some(normalized_pid.clone()),
            pinned: Some(pinned),
        },
    );
    let params = json!({
        "id": id,
        "scope": scope.as_str(),
        "project_id": normalized_pid,
        "title": trimmed_title,
        "body": trimmed_body,
        "pinned": pinned,
        "expected_revision": expected_revision,
    });
    dispatch_complete(ui, "snippet.update", params, move |res| match res {
        Ok(val) => {
            ui.finish_in_flight(op_id, true, None);
            match serde_json::from_value::<PromptSnippet>(val["snippet"].clone()) {
                Ok(snippet) => on_done(Ok(snippet)),
                Err(err) => on_done(Err(format!("Invalid snippet response: {err}"))),
            }
        }
        Err(err) => {
            let msg = err.to_string();
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to update snippet: {msg}")),
            );
            on_done(Err(msg));
        }
    });
}

/// Optimistically deletes a snippet via `snippet.delete`.
pub fn delete_snippet(ui: Ui, id: String) {
    if id.is_empty() || ui.is_entity_pending_untracked(&id) {
        return;
    }
    let op_id = ui.begin_in_flight(id.clone(), InFlightMutationKind::SnippetDelete);
    let params = json!({ "id": id });
    dispatch_complete(ui, "snippet.delete", params, move |res| match res {
        Ok(_) => ui.finish_in_flight(op_id, true, None),
        Err(err) => ui.finish_in_flight(
            op_id,
            false,
            Some(format!("Failed to delete snippet: {err}")),
        ),
    });
}
