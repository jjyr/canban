//! Unified Right Workbench annotations shared across `Diff` and `Files` tabs:
//! per-checkout in-memory pool, flat inline Files composer, Notes Drawer,
//! Copy for Agent, and Direct Send to Conversation.
use super::sidebar::{WorkbenchCheckoutTarget, WorkbenchTab};
use super::{Document, Key, Scope};
use crate::chats::state::DirectSendOutcome;
use crate::presenter::Ui;
use crate::review::model::{
    AnnotationSource, ConversationRankInput, ConversationTarget, ConversationTargetGroup,
    PendingInlineComment, ReviewDraftScope, format_agent_annotations, normalize_checkout_path,
    rank_conversation_targets, thread_send_guard_error,
};
use canban_ui_kit::{tokens::*, *};
use nsh_base::editor::{
    Editor, EditorApi, EditorBlock, EditorDecoration, EditorGutterMark, EditorGutterPlacement,
    EditorPosition, EditorRange,
};
use nsh_core::keymap::{OverFocused, When};
use nsh_core::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileAnnotationTarget {
    pub(crate) key: Key,
    pub rel_path: String,
    pub start_line: u64,
    pub end_line: Option<u64>,
    pub snippet: String,
    pub editing_id: Option<String>,
}

impl FileAnnotationTarget {
    pub fn location_display(&self) -> String {
        match self.end_line {
            Some(end) if end > self.start_line => {
                format!("{}:L{}-L{end}", self.rel_path, self.start_line)
            }
            _ => format!("{}:L{}", self.rel_path, self.start_line),
        }
    }
}

/// Resolves the canonical in-memory annotation bucket for `(host_id, project_id, cwd)`.
pub fn resolve_checkout_annotation_scope(
    snapshot: &canban_types::Snapshot,
    host_id: &str,
    project_id: &str,
    cwd: &str,
) -> ReviewDraftScope {
    let host = if host_id.trim().is_empty() {
        "local".to_owned()
    } else {
        host_id.to_owned()
    };
    let project_dir = snapshot
        .projects
        .iter()
        .find(|p| p.id == project_id)
        .map(|p| p.directory.as_str());
    let norm_cwd = normalize_checkout_path(cwd, project_dir);
    ReviewDraftScope::Checkout {
        host,
        project_id: project_id.to_owned(),
        cwd: norm_cwd,
    }
}

/// Resolves the canonical draft scope for a Right Workbench checkout.
/// Card worktrees bind to `ReviewDraftScope::Card` so Diff & Files annotations persist
/// in `review-draft:{cid}` and stay unified across Desktop, Mobile, and Ask Reviewer.
pub(crate) fn resolve_workbench_draft_scope(
    snapshot: &canban_types::Snapshot,
    checkout: Option<&WorkbenchCheckoutTarget>,
) -> ReviewDraftScope {
    let Some(target) = checkout else {
        return ReviewDraftScope::Checkout {
            host: "local".to_owned(),
            project_id: String::new(),
            cwd: String::new(),
        };
    };
    let host = if target.host_id.trim().is_empty() {
        "local".to_owned()
    } else {
        target.host_id.clone()
    };
    if target.using_card_worktree && target.worker_worktree.is_none() {
        let norm_cwd = super::sidebar::normalize_dir_for_cmp(&target.cwd);
        if let Some(wt) = target.card_worktree.as_ref()
            && super::sidebar::normalize_dir_for_cmp(&wt.worktree_path) == norm_cwd
        {
            return ReviewDraftScope::Card {
                host,
                project_id: target.project_id.clone(),
                card_id: wt.card_id.clone(),
            };
        }
        if !norm_cwd.is_empty()
            && !target.project_id.is_empty()
            && let Some(card) = snapshot
                .cards
                .iter()
                .filter(|card| {
                    card.project_id == target.project_id
                        && card.removed_at.is_none()
                        && card.archived_at.is_none()
                        && card
                            .worktree
                            .as_deref()
                            .map(str::trim)
                            .filter(|p| !p.is_empty())
                            .or_else(|| {
                                card.workspace
                                    .as_ref()
                                    .map(|w| w.path.trim())
                                    .filter(|p| !p.is_empty())
                            })
                            .is_some_and(|p| super::sidebar::normalize_dir_for_cmp(p) == norm_cwd)
                })
                .max_by_key(|card| (card.number, &card.id))
        {
            return ReviewDraftScope::Card {
                host,
                project_id: target.project_id.clone(),
                card_id: card.id.clone(),
            };
        }
    }
    resolve_checkout_annotation_scope(snapshot, &target.host_id, &target.project_id, &target.cwd)
}

pub(crate) fn sync_workbench_draft_to_server(ui: Ui) {
    let st = ui.files.workbench_review_state;
    if let Some(ReviewDraftScope::Card { card_id, .. }) = st.active_draft_scope.get_untracked() {
        crate::review::sync_state_draft_to_server(ui, st, &card_id);
    }
}

pub(crate) fn hydrate_workbench_card_draft(ui: Ui, card_id: &str, force: bool) {
    let st = ui.files.workbench_review_state;
    let draft_opt = ui
        .index
        .with_untracked(|idx| idx.review_draft(card_id).cloned());
    let active_scope = st.active_draft_scope.get_untracked();
    let loaded_key = st.loaded_draft_key.with(|v| v.clone());
    match crate::review::model::plan_server_draft_hydration(
        active_scope.as_ref(),
        &loaded_key,
        card_id,
        draft_opt.as_ref(),
        force,
    ) {
        crate::review::model::HydrateAction::Unchanged => {}
        crate::review::model::HydrateAction::ClearAnchorOnly => {
            batch(|| {
                st.loaded_draft_key.replace((card_id.to_owned(), 0));
                st.draft_anchor_sha.set(None);
                st.draft_drift_dismissed.set(false);
            });
        }
        crate::review::model::HydrateAction::Apply(snap) => {
            batch(|| {
                st.pending_comments.set(snap.pending_comments);
                st.submit_summary.set(snap.submit_summary);
                st.submit_gh_event.set(snap.submit_gh_event);
                st.draft_anchor_sha.set(snap.draft_anchor_sha);
                st.draft_drift_dismissed.set(snap.draft_drift_dismissed);
                st.loaded_draft_key.replace(snap.loaded_draft_key);
                st.draft_store_revision.update(|n| *n += 1);
            });
        }
    }
}

/// Synchronizes the shared Workbench annotation pool to `checkout`, saving the prior checkout's
/// notes and restoring the target checkout's notes. Returns `true` when switching between two
/// distinct checkouts.
pub(crate) fn sync_workbench_draft_scope(
    ui: Ui,
    checkout: Option<&WorkbenchCheckoutTarget>,
) -> bool {
    let next = ui
        .snapshot
        .with_untracked(|s| resolve_workbench_draft_scope(s, checkout));
    let switched = crate::review::sync_draft_scope_for_state(ui.files.workbench_review_state, next);
    if switched {
        batch(move || {
            let _ = ui.files.workbench_file_composer.try_set(None);
            let _ = ui
                .files
                .workbench_file_composer_draft
                .try_set(String::new());
            let _ = ui.files.workbench_notes_drawer_open.try_set(false);
            let _ = ui.files.workbench_send_picker_open.try_set(false);
        });
    }
    switched
}

pub(crate) fn sync_workbench_draft_scope_untracked(ui: Ui) -> bool {
    let checkout = super::sidebar::resolve_workbench_checkout_untracked(ui);
    sync_workbench_draft_scope(ui, checkout.as_ref())
}

pub(crate) fn workbench_context_label(checkout: Option<&WorkbenchCheckoutTarget>) -> String {
    let Some(target) = checkout else {
        return String::new();
    };
    if let Some(ref wt_lbl) = target.selected_worktree_label {
        if target.project_name.is_empty() {
            wt_lbl.clone()
        } else {
            format!("{} · {wt_lbl}", target.project_name)
        }
    } else if !target.project_name.is_empty() {
        target.project_name.clone()
    } else {
        target.cwd.clone()
    }
}

pub(crate) fn ranked_targets_for_workbench(
    ui: Ui,
    checkout: Option<&WorkbenchCheckoutTarget>,
) -> Vec<ConversationTarget> {
    let pane = ui.focused_pane();
    let focused_on_chats = pane.page.get_untracked() == "chats";
    let focused_tid = pane.chats.selected_thread.get_untracked();
    let active_card_id = checkout
        .and_then(|c| c.card_worktree.as_ref().map(|wt| wt.card_id.clone()))
        .or_else(|| {
            let drilled = ui.files.drilled_card.get_untracked();
            drilled.or_else(|| {
                let cid = pane.card.get_untracked();
                (!cid.is_empty()).then_some(cid)
            })
        });
    let active_host = checkout
        .map(|c| c.host_id.as_str())
        .filter(|h| !h.is_empty())
        .unwrap_or("local");
    let active_pid = checkout
        .map(|c| c.project_id.as_str())
        .filter(|p| !p.is_empty());
    let active_cwd = checkout.map(|c| c.cwd.as_str()).filter(|c| !c.is_empty());

    let input = ConversationRankInput {
        focused_on_chats,
        focused_thread_id: (!focused_tid.is_empty()).then_some(focused_tid.as_str()),
        active_host_id: active_host,
        active_project_id: active_pid,
        active_checkout_cwd: active_cwd,
        active_card_id: active_card_id.as_deref(),
    };
    ui.snapshot.with_untracked(|snap| {
        ui.hosts
            .with_untracked(|hosts| rank_conversation_targets(snap, hosts, &input))
    })
}

/// Opens or closes the Workbench Notes Drawer (used by UI snapshots and tests).
pub fn set_workbench_notes_drawer_open(ui: Ui, open: bool) {
    let _ = ui.files.workbench_notes_drawer_open.try_set(open);
}

/// Copies the current checkout's unified annotations as Agent-ready Markdown without clearing.
pub fn copy_workbench_annotations(ui: Ui) -> String {
    let checkout = super::sidebar::resolve_workbench_checkout_untracked(ui);
    sync_workbench_draft_scope(ui, checkout.as_ref());
    let st = ui.files.workbench_review_state;
    let ctx_label = workbench_context_label(checkout.as_ref());
    let summary = st.submit_summary.get_untracked();
    let comments = st.pending_comments.get_untracked();
    let md = format_agent_annotations(&ctx_label, &summary, &comments);
    if md.is_empty() {
        return md;
    }
    let _ = ui.files.workbench_last_copied.try_set(md.clone());
    drop(set_clipboard_text(&md));
    ui.notify("Copied notes for Agent");
    md
}

/// Clears the current checkout's unified annotations and closes any open drawers/composers.
pub fn clear_workbench_annotations(ui: Ui) {
    let checkout = super::sidebar::resolve_workbench_checkout_untracked(ui);
    sync_workbench_draft_scope(ui, checkout.as_ref());
    let scope = ui
        .snapshot
        .with_untracked(|s| resolve_workbench_draft_scope(s, checkout.as_ref()));
    crate::review::clear_draft_for_state_scope(ui.files.workbench_review_state, &scope);
    if let ReviewDraftScope::Card { card_id, .. } = &scope
        && ui.has_rpc_dispatcher()
    {
        let expected_rev = ui
            .index
            .with_untracked(|idx| idx.review_draft(card_id).map(|d| d.revision));
        let mut payload = serde_json::json!({"card_id": card_id});
        if let Some(rev) = expected_rev {
            payload["expected_revision"] = serde_json::json!(rev);
        }
        crate::presenter::dispatch_complete(ui, "review.draft.clear", payload, |_| {});
    }
    batch(move || {
        let _ = ui.files.workbench_notes_drawer_open.try_set(false);
        let _ = ui.files.workbench_send_picker_open.try_set(false);
        let _ = ui.files.workbench_file_composer.try_set(None);
        let _ = ui
            .files
            .workbench_file_composer_draft
            .try_set(String::new());
    });
}

fn blocked_reason_when_no_target(ui: Ui, checkout: Option<&WorkbenchCheckoutTarget>) -> String {
    let pane = ui.focused_pane();
    let focused_on_chats = pane.page.get_untracked() == "chats";
    let focused_tid = pane.chats.selected_thread.get_untracked();
    ui.snapshot.with_untracked(|snap| {
        ui.hosts.with_untracked(|hosts| {
            if focused_on_chats
                && !focused_tid.is_empty()
                && let Some(err) = thread_send_guard_error(snap, hosts, &focused_tid)
            {
                return err;
            }
            if let Some(target) = checkout {
                let host_id = if target.host_id.is_empty() {
                    "local"
                } else {
                    target.host_id.as_str()
                };
                if crate::chats::state::is_host_offline(snap, hosts, host_id) {
                    let display = hosts
                        .iter()
                        .find(|h| h.id == host_id)
                        .map(|h| h.name.trim())
                        .filter(|n| !n.is_empty())
                        .or_else(|| {
                            snap.client
                                .summary_for_host(host_id)
                                .map(|h| h.name.trim())
                                .filter(|n| !n.is_empty())
                        })
                        .unwrap_or(host_id);
                    return format!("Host '{display}' is currently offline");
                }
                let main_tid = crate::chats::state::find_main_thread_id_for_host(snap, host_id);
                if let Some(err) = thread_send_guard_error(snap, hosts, &main_tid) {
                    return err;
                }
            }
            "No available conversation".to_owned()
        })
    })
}

/// Directly sends the current checkout's unified annotations to `target_override` or the
/// smart-default ranked conversation. Clears annotations ONLY on successful dispatch/queue;
/// preserves annotations on offline host / disabled bot / empty target guards.
pub fn send_workbench_annotations(
    ui: Ui,
    target_override: Option<ConversationTarget>,
) -> DirectSendOutcome {
    let checkout = super::sidebar::resolve_workbench_checkout_untracked(ui);
    sync_workbench_draft_scope(ui, checkout.as_ref());
    let st = ui.files.workbench_review_state;
    let ctx_label = workbench_context_label(checkout.as_ref());
    let summary = st.submit_summary.get_untracked();
    let comments = st.pending_comments.get_untracked();
    let md = format_agent_annotations(&ctx_label, &summary, &comments);
    if md.trim().is_empty() {
        return DirectSendOutcome::Blocked("No notes to send".into());
    }

    let target = target_override.or_else(|| {
        ranked_targets_for_workbench(ui, checkout.as_ref())
            .into_iter()
            .next()
    });
    let Some(target) = target else {
        let reason = blocked_reason_when_no_target(ui, checkout.as_ref());
        ui.notify_error(reason.clone());
        return DirectSendOutcome::Blocked(reason);
    };

    let scope = ui
        .snapshot
        .with_untracked(|s| resolve_workbench_draft_scope(s, checkout.as_ref()));
    let saved_snapshot = crate::review::read_live_draft_snapshot_for_state(st);
    let rollback_scope = scope.clone();
    let rollback_snapshot = saved_snapshot;
    let on_error: Box<dyn FnOnce(String) + 'static> = Box::new(move |err: String| {
        crate::review::restore_draft_for_state_scope(st, &rollback_scope, rollback_snapshot);
        ui.notify_error(format!("Failed to send notes: {err}"));
    });

    let outcome = crate::chats::state::send_or_queue_text_with_rollback(
        ui.focused_pane(),
        target.thread_id.clone(),
        md,
        Some(on_error),
    );
    match &outcome {
        DirectSendOutcome::Sent => {
            clear_workbench_annotations(ui);
            ui.notify(format!("Sent notes to {}", target.label));
        }
        DirectSendOutcome::Queued => {
            clear_workbench_annotations(ui);
            ui.notify(format!("Queued notes for {}", target.label));
        }
        DirectSendOutcome::Blocked(reason) => {
            ui.notify_error(reason.clone());
        }
    }
    outcome
}

fn clamp_snippet(raw: &str) -> String {
    let trimmed = raw.trim_matches('\n');
    let mut lines: Vec<&str> = trimmed.lines().take(12).collect();
    if lines.is_empty() {
        return String::new();
    }
    let joined = lines.join("\n");
    if joined.len() <= 600 {
        return joined;
    }
    while lines.len() > 1 && lines.join("\n").len() > 600 {
        lines.pop();
    }
    let single = lines.join("\n");
    if single.len() <= 600 {
        single
    } else {
        single.chars().take(600).collect()
    }
}

pub(super) fn extract_doc_lines_snippet(doc: &Document, start_line: u32, end_line: u32) -> String {
    doc.text.with_untracked(|text| {
        let start_idx = start_line.saturating_sub(1) as usize;
        let end_idx = end_line.saturating_sub(1).max(start_line.saturating_sub(1)) as usize;
        let picked: Vec<&str> = text
            .lines()
            .skip(start_idx)
            .take(end_idx.saturating_sub(start_idx) + 1)
            .collect();
        clamp_snippet(&picked.join("\n"))
    })
}

pub(super) fn extract_doc_snippet(doc: &Document, start_line: u32, end_line: u32) -> String {
    if let Some(api) = doc.editor.api::<EditorApi>() {
        let selected = api.selected_text();
        if !selected.trim().is_empty() {
            return clamp_snippet(&selected);
        }
    }
    extract_doc_lines_snippet(doc, start_line, end_line)
}

pub(super) fn doc_relative_path(key: &Key, doc: &Document) -> String {
    key.path()
        .map(|p| super::menu::relative_display_path(p, &doc.scope))
        .unwrap_or_else(|| key.display_name())
}

/// Opens (or updates) the inline Files annotation composer for an explicit 1-based line range.
pub(super) fn open_file_annotation_composer_for_range(
    ui: Ui,
    key: &Key,
    doc: &Document,
    start_line: u32,
    end_line: u32,
    preserve_draft: bool,
) {
    if doc.uneditable.with_untracked(Option::is_some) || doc.preview.get_untracked() {
        return;
    }
    sync_workbench_draft_scope_untracked(ui);
    let start = start_line.max(1);
    let end = end_line.max(start);
    let rel_path = doc_relative_path(key, doc);
    let snippet = extract_doc_lines_snippet(doc, start, end);
    let editing_id = if preserve_draft {
        ui.files
            .workbench_file_composer
            .with_untracked(|cur| cur.as_ref().and_then(|t| t.editing_id.clone()))
    } else {
        None
    };
    let target = FileAnnotationTarget {
        key: key.clone(),
        rel_path,
        start_line: u64::from(start),
        end_line: (end > start).then_some(u64::from(end)),
        snippet,
        editing_id,
    };
    batch(move || {
        ui.files.workbench_file_composer.set(Some(target));
        if !preserve_draft {
            ui.files.workbench_file_composer_draft.set(String::new());
        }
    });
}

/// Handles a GitHub-style click on a line number or gutter `+` button in the Files editor.
/// - `Shift + Click` while a composer is open for this file extends the line range (`L{start}-L{end}`).
/// - Clicking a line inside an existing multi-line editor selection adopts that selection's range.
/// - Otherwise opens the inline composer directly below `line_1`.
pub(super) fn handle_file_gutter_line_press(
    ui: Ui,
    key: &Key,
    doc: &Document,
    line_1: u32,
    shift_held: bool,
) {
    let line_1 = line_1.max(1);
    if shift_held
        && let Some(cur) = ui.files.workbench_file_composer.get_untracked()
        && cur.key == *key
        && cur.start_line > 0
    {
        let anchor = cur.start_line as u32;
        let start = anchor.min(line_1);
        let end = anchor.max(line_1);
        open_file_annotation_composer_for_range(ui, key, doc, start, end, true);
        return;
    }
    let (sel_start, sel_end) = super::menu::selection_line_range(doc);
    if sel_end > sel_start && line_1 >= sel_start && line_1 <= sel_end {
        open_file_annotation_composer_for_range(ui, key, doc, sel_start, sel_end, false);
    } else {
        open_file_annotation_composer_for_range(ui, key, doc, line_1, line_1, false);
    }
}

/// Opens the flat inline Files annotation composer for the active editor selection or caret line.
pub(super) fn open_file_annotation_composer(ui: Ui, key: &Key, doc: &Document) {
    if doc.uneditable.with_untracked(Option::is_some) || doc.preview.get_untracked() {
        return;
    }
    sync_workbench_draft_scope_untracked(ui);
    let (start_line, end_line) = super::menu::selection_line_range(doc);
    let rel_path = doc_relative_path(key, doc);
    let snippet = extract_doc_snippet(doc, start_line, end_line);
    let target = FileAnnotationTarget {
        key: key.clone(),
        rel_path,
        start_line: u64::from(start_line),
        end_line: (end_line > start_line).then_some(u64::from(end_line)),
        snippet,
        editing_id: None,
    };
    batch(move || {
        ui.files.workbench_file_composer.set(Some(target));
        ui.files.workbench_file_composer_draft.set(String::new());
    });
}

pub(super) fn commit_file_annotation(ui: Ui) {
    let Some(target) = ui.files.workbench_file_composer.get_untracked() else {
        return;
    };
    let body = ui.files.workbench_file_composer_draft.get_untracked();
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return;
    }
    sync_workbench_draft_scope_untracked(ui);
    let trimmed_owned = trimmed.to_owned();
    let st = ui.files.workbench_review_state;
    st.pending_comments.update(|list| {
        if let Some(ref edit_id) = target.editing_id
            && let Some(existing) = list.iter_mut().find(|c| &c.id == edit_id)
        {
            existing.body = trimmed_owned.clone();
            existing.edited_by_user = existing.author.is_some();
            return;
        }
        list.push(PendingInlineComment {
            id: canban_types::id(),
            path: target.rel_path.clone(),
            section: String::new(),
            line: target.start_line,
            end_line: target.end_line,
            side: "RIGHT".into(),
            source: AnnotationSource::File,
            snippet: target.snippet.clone(),
            body: trimmed_owned,
            author: None,
            edited_by_user: false,
            ..Default::default()
        });
    });
    sync_workbench_draft_to_server(ui);
    batch(move || {
        ui.files.workbench_file_composer.set(None);
        ui.files.workbench_file_composer_draft.set(String::new());
    });
}

fn cancel_file_annotation(ui: Ui) {
    batch(move || {
        ui.files.workbench_file_composer.set(None);
        ui.files.workbench_file_composer_draft.set(String::new());
    });
}

fn line_range_decoration(
    start_line_1: u64,
    end_line_1: Option<u64>,
    highlight_line: bool,
) -> EditorDecoration {
    let start_0 = start_line_1.saturating_sub(1) as u32;
    let end_0 = end_line_1
        .unwrap_or(start_line_1)
        .max(start_line_1)
        .saturating_sub(1) as u32;
    let mut dec = EditorDecoration::default();
    dec.range = EditorRange::new(
        EditorPosition::new(start_0, 0),
        EditorPosition::new(end_0, 0),
    );
    let mut gutter = EditorGutterMark::default();
    gutter.placement = EditorGutterPlacement::Lines;
    gutter.style = Some(nsh_core::element::Style::from(
        nsh_core::element::StyleRefinement::default().bg(ACCENT),
    ));
    dec.gutter = Some(gutter);
    if highlight_line {
        dec.line_style = Some(nsh_core::element::Style::from(
            nsh_core::element::StyleRefinement::default().bg(SELECTED),
        ));
    }
    dec
}

/// Builds reactive `EditorDecoration`s for the Files source editor:
/// - Saved inline comments on this file receive an `ACCENT` gutter bar.
/// - Active composer range and active drag-selection range receive `SELECTED` line highlight + `ACCENT` gutter bar.
pub(super) fn file_editor_decorations(
    ui: Ui,
    key: &Key,
    rel_path: &str,
    drag_range: Option<(u32, u32)>,
) -> Vec<EditorDecoration> {
    let mut out = Vec::new();
    let st = ui.files.workbench_review_state;
    st.pending_comments.with(|list| {
        for c in list {
            if c.source == AnnotationSource::File && c.path == rel_path && c.line > 0 {
                out.push(line_range_decoration(c.line, c.end_line, false));
            }
        }
    });
    ui.files.workbench_file_composer.with(|active| {
        if let Some(target) = active
            && &target.key == key
            && target.start_line > 0
        {
            out.push(line_range_decoration(
                target.start_line,
                target.end_line,
                true,
            ));
        }
    });
    if let Some((a, b)) = drag_range {
        let start = u64::from(a.min(b).max(1));
        let end = u64::from(a.max(b).max(1));
        out.push(line_range_decoration(
            start,
            (end > start).then_some(end),
            true,
        ));
    }
    out
}

fn avail_block_width(viewport_w: f32, gutter_w: f32) -> Option<f32> {
    let gw = if gutter_w > 16.0 { gutter_w } else { 54.0 };
    (viewport_w > 120.0).then(|| (viewport_w - gw).max(200.0))
}

fn estimate_inline_comment_block_height(body: &str, viewport_w: f32, gutter_w: f32) -> f32 {
    let text_w = avail_block_width(viewport_w, gutter_w).unwrap_or(320.0) - 24.0;
    let chars_per_line = ((text_w / 7.2).floor() as usize).max(24);
    let mut visual_lines = 0usize;
    for raw in body.lines() {
        let chars = raw.chars().count();
        visual_lines += chars.div_ceil(chars_per_line).max(1);
    }
    let clamped = visual_lines.clamp(1, 8) as f32;
    // Header row (20px) + gap (4px) + body lines (18px each) + top/bottom padding & hairlines (14px)
    20.0 + 4.0 + clamped * 18.0 + 14.0
}

fn inline_composer_block_height(target: &FileAnnotationTarget) -> f32 {
    let has_range_preview = target.end_line.is_some() && !target.snippet.trim().is_empty();
    // Header (22) + optional range preview (20) + editor (62) + footer (24) + gaps/padding/borders (38)
    if has_range_preview { 166.0 } else { 146.0 }
}

/// Builds reactive `EditorBlock`s placed directly below their target lines in the Files source editor:
/// - Saved comments for this file (excluding the one currently being edited inline).
/// - Active inline composer for this file.
pub(super) fn file_editor_blocks(
    ui: Ui,
    key: &Key,
    rel_path: &str,
    viewport_w: f32,
    gutter_w: f32,
) -> Vec<EditorBlock> {
    let mut blocks = Vec::new();
    let active_target = ui
        .files
        .workbench_file_composer
        .with(|active| active.as_ref().filter(|t| &t.key == key).cloned());
    let editing_id = active_target.as_ref().and_then(|t| t.editing_id.as_deref());

    let st = ui.files.workbench_review_state;
    st.pending_comments.with(|list| {
        for c in list {
            if c.source == AnnotationSource::File && c.path == rel_path && c.line > 0 {
                if editing_id == Some(c.id.as_str()) {
                    continue;
                }
                let anchor_0 = c.end_line.unwrap_or(c.line).max(c.line).saturating_sub(1) as u32;
                let h = estimate_inline_comment_block_height(&c.body, viewport_w, gutter_w);
                blocks.push(EditorBlock::below(
                    format!("comment:{}", c.id),
                    anchor_0,
                    px(h),
                ));
            }
        }
    });

    if let Some(target) = active_target {
        let anchor_0 = target
            .end_line
            .unwrap_or(target.start_line)
            .max(target.start_line)
            .saturating_sub(1) as u32;
        let h = inline_composer_block_height(&target);
        blocks.push(EditorBlock::below("composer", anchor_0, px(h)));
    }

    blocks
}

fn render_inline_file_composer_body(
    ui: Ui,
    target: FileAnnotationTarget,
    viewport_w: Signal<f32>,
    gutter_w: Signal<f32>,
) -> AnyElement {
    let editor_ref: ComponentRef<Editor> = component_ref();
    let focused = signal(false);
    ui.spawn(async move {
        next_frame().await;
        if let Some(api) = editor_ref.api::<EditorApi>() {
            api.focus();
        }
    });
    effect(move || {
        if !focused.get() {
            return;
        }
        on_key_with(
            "mod+enter",
            KeyOptions {
                when: When::Always,
                over_focused: OverFocused::Always,
                ..Default::default()
            },
            move |_| commit_file_annotation(ui),
        );
        on_key_with(
            "escape",
            KeyOptions {
                when: When::Always,
                over_focused: OverFocused::Always,
                ..Default::default()
            },
            move |_| cancel_file_annotation(ui),
        );
    });

    let loc_display = target.location_display();
    let show_range_preview = target.end_line.is_some() && !target.snippet.trim().is_empty();
    let snippet_preview = target.snippet.trim().to_owned();
    let draft = ui.files.workbench_file_composer_draft;
    let is_editing = target.editing_id.is_some();
    let submit_shortcut = if cfg!(target_os = "macos") {
        "⌘↵"
    } else {
        "Ctrl+↵"
    };

    let mut col = view()
        .flex_1()
        .min_w(px(0.))
        .flex_col()
        .gap_1p5()
        .px_2p5()
        .py_2()
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .h(px(22.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .overflow_hidden()
                        .child(
                            icon_tinted(Icon::MessageSquare, ACCENT)
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(
                            label(loc_display)
                                .font_family(MONO_FONT)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate()
                                .min_w(px(0.))
                                .flex_1(),
                        ),
                )
                .child(chrome_button(
                    Icon::Close,
                    "Cancel file annotation",
                    move |_| cancel_file_annotation(ui),
                )),
        );

    if show_range_preview {
        let first_line = snippet_preview.lines().next().unwrap_or("").trim();
        let line_count = snippet_preview.lines().count();
        let preview_txt = if line_count > 1 {
            format!("{first_line} (+{} lines)", line_count - 1)
        } else {
            first_line.to_owned()
        };
        col = col.child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1p5()
                .pl_1()
                .child(view().w(px(2.)).h(px(12.)).flex_shrink_0().bg(BORDER))
                .child(
                    muted(preview_txt)
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .truncate()
                        .min_w(px(0.))
                        .flex_1(),
                ),
        );
    }

    col = col
        .child(
            view()
                .w_full()
                .h(px(62.))
                .min_w(px(0.))
                .rounded(px(RADIUS_SM))
                .bg(BACKGROUND)
                .border_1()
                .border_color(move || if focused.get() { ACCENT } else { BORDER })
                .overflow_hidden()
                .child(
                    nsh_base::editor()
                        .component_ref(&editor_ref)
                        .value(move || Some(draft.get().into()))
                        .on_change(move |v: &SharedString| {
                            let _ = draft.try_set(v.to_string());
                        })
                        .on_focus(move |_: &()| {
                            let _ = focused.try_set(true);
                            let _ = ui.files.sidebar_focused.try_set(true);
                        })
                        .on_blur(move |_: &()| {
                            let _ = focused.try_set(false);
                        })
                        .accessibility_label("File annotation comment")
                        .placeholder("Add a comment…")
                        .line_numbers(false)
                        .folding(false)
                        .soft_wrap(true)
                        .active_line(false)
                        .indent_guides(false)
                        .auto_close(false)
                        .auto_indent(false)
                        .font_size(px(12.5))
                        .line_height(px(18.))
                        .text_color(TEXT)
                        .px_2()
                        .py_1p5()
                        .size_full(),
                ),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(
                    muted(submit_shortcut)
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .flex_shrink_0(),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(
                            compact_action("Cancel", Variant::Quiet, move |_| {
                                cancel_file_annotation(ui);
                            })
                            .accessibility_label("Cancel file annotation"),
                        )
                        .child(
                            compact_action(
                                if is_editing { "Save" } else { "Add" },
                                Variant::Primary,
                                move |_| commit_file_annotation(ui),
                            )
                            .accessibility_label(if is_editing {
                                "Save file annotation"
                            } else {
                                "Add file annotation"
                            })
                            .disabled(move || draft.with(|s| s.trim().is_empty())),
                        ),
                ),
        );

    view()
        .h_full()
        .min_w(px(0.))
        .style_with(
            move |s| match avail_block_width(viewport_w.get(), gutter_w.get()) {
                Some(w) => s.w(px(w)).max_w(Percentage(1.0)),
                None => s.w_full(),
            },
        )
        .flex_row()
        .bg(SURFACE)
        .border_t_1()
        .border_b_1()
        .border_color(BORDER)
        .child(view().w(px(2.)).flex_shrink_0().bg(ACCENT))
        .child(col)
        .into_element()
}

fn render_inline_saved_comment(
    ui: Ui,
    key: Key,
    comment_id: String,
    viewport_w: Signal<f32>,
    gutter_w: Signal<f32>,
) -> AnyElement {
    let cid = comment_id;
    let st = ui.files.workbench_review_state;
    dynamic(move || {
        let Some(item) = st
            .pending_comments
            .with(|list| list.iter().find(|c| c.id == cid).cloned())
        else {
            return view().into_element();
        };
        let line_badge = match item.end_line {
            Some(end) if end > item.line => format!("L{}-L{end}", item.line),
            _ => format!("L{}", item.line),
        };
        let edit_label = format!("Edit inline file comment {line_badge}");
        let delete_label = format!("Delete inline file comment {line_badge}");
        let edit_item = item.clone();
        let edit_key = key.clone();
        let del_id = item.id.clone();

        view()
            .h_full()
            .min_w(px(0.))
            .style_with(
                move |s| match avail_block_width(viewport_w.get(), gutter_w.get()) {
                    Some(w) => s.w(px(w)).max_w(Percentage(1.0)),
                    None => s.w_full(),
                },
            )
            .child(
                accent_rail_row(Tone::Info)
                    .rail_color(ACCENT)
                    .bg(SURFACE)
                    .top_border()
                    .border_color(BORDER)
                    .padding(10.0, 6.0)
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .h(px(20.))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .flex_shrink_0()
                                    .child(
                                        icon_tinted(Icon::MessageSquare, ACCENT)
                                            .w(px(11.))
                                            .h(px(11.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        view()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(RADIUS_SM))
                                            .bg(SELECTED)
                                            .flex_shrink_0()
                                            .child(
                                                label(line_badge)
                                                    .font_family(MONO_FONT)
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(ACCENT),
                                            ),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_0p5()
                                    .flex_shrink_0()
                                    .child(chrome_button(Icon::Edit, edit_label, move |_| {
                                        let target = FileAnnotationTarget {
                                            key: edit_key.clone(),
                                            rel_path: edit_item.path.clone(),
                                            start_line: edit_item.line,
                                            end_line: edit_item.end_line,
                                            snippet: edit_item.snippet.clone(),
                                            editing_id: Some(edit_item.id.clone()),
                                        };
                                        let body = edit_item.body.clone();
                                        batch(move || {
                                            ui.files.workbench_file_composer.set(Some(target));
                                            ui.files.workbench_file_composer_draft.set(body);
                                        });
                                    }))
                                    .child(chrome_button(Icon::Close, delete_label, move |_| {
                                        st.pending_comments
                                            .update(|list| list.retain(|c| c.id != del_id));
                                        sync_workbench_draft_to_server(ui);
                                    })),
                            ),
                    )
                    .child(
                        label(item.body)
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(TEXT)
                            .min_w(px(0.)),
                    ),
            )
            .into_element()
    })
    .into_element()
}

/// Renders an `EditorBlock` inside the Files source editor (either the active inline composer
/// or a saved inline comment card directly below its target line).
pub(super) fn render_file_editor_block(
    ui: Ui,
    key: Key,
    block: &EditorBlock,
    viewport_w: Signal<f32>,
    gutter_w: Signal<f32>,
) -> AnyElement {
    let id = block.id.as_str();
    if id == "composer" {
        let key_match = key;
        return dynamic(move || {
            let Some(target) = ui
                .files
                .workbench_file_composer
                .get()
                .filter(|t| t.key == key_match)
            else {
                return view().into_element();
            };
            render_inline_file_composer_body(ui, target, viewport_w, gutter_w)
        })
        .into_element();
    }
    if let Some(comment_id) = id.strip_prefix("comment:") {
        return render_inline_saved_comment(ui, key, comment_id.to_owned(), viewport_w, gutter_w);
    }
    view().into_element()
}

/// Flat inline annotation composer strip rendered directly below the 28px Files breadcrumb strip.
/// Kept only as a fallback when a non-source view opens a composer; editable source files render
/// the composer inline below the target line via `EditorBlock`.
#[allow(dead_code)]
pub(super) fn file_composer_strip(ui: Ui, key: Key) -> impl IntoElement {
    let key_match = key;
    let active_target = computed(move || {
        ui.files
            .workbench_file_composer
            .get()
            .filter(|t| t.key == key_match)
    });
    dynamic(move || {
        let Some(target) = active_target.get() else {
            return view().into_element();
        };
        let editor_ref: ComponentRef<Editor> = component_ref();
        let focused = signal(false);
        ui.spawn(async move {
            next_frame().await;
            if let Some(api) = editor_ref.api::<EditorApi>() {
                api.focus();
            }
        });
        effect(move || {
            if !focused.get() {
                return;
            }
            on_key_with(
                "mod+enter",
                KeyOptions {
                    when: When::Always,
                    over_focused: OverFocused::Always,
                    ..Default::default()
                },
                move |_| commit_file_annotation(ui),
            );
            on_key_with(
                "escape",
                KeyOptions {
                    when: When::Always,
                    over_focused: OverFocused::Always,
                    ..Default::default()
                },
                move |_| cancel_file_annotation(ui),
            );
        });

        let loc_display = target.location_display();
        let snippet_preview = target.snippet.trim().to_owned();
        let draft = ui.files.workbench_file_composer_draft;
        let is_editing = target.editing_id.is_some();

        let mut col = view()
            .flex_1()
            .min_w(px(0.))
            .flex_col()
            .gap_1()
            .px_2()
            .py_1p5()
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .child(
                        label(loc_display)
                            .font_family(MONO_FONT)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .min_w(px(0.))
                            .flex_1(),
                    )
                    .child(chrome_button(
                        Icon::Close,
                        "Cancel file annotation",
                        move |_| cancel_file_annotation(ui),
                    )),
            );

        if !snippet_preview.is_empty() {
            let first_line = snippet_preview.lines().next().unwrap_or("").trim();
            let line_count = snippet_preview.lines().count();
            let preview_txt = if line_count > 1 {
                format!("{first_line} (+{} lines)", line_count - 1)
            } else {
                first_line.to_owned()
            };
            col = col.child(
                muted(preview_txt)
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .truncate()
                    .min_w(px(0.)),
            );
        }

        col = col
            .child(
                view()
                    .w_full()
                    .h(px(56.))
                    .min_w(px(0.))
                    .bg(BACKGROUND)
                    .border_b_1()
                    .border_color(move || if focused.get() { ACCENT } else { BORDER })
                    .overflow_hidden()
                    .child(
                        nsh_base::editor()
                            .component_ref(&editor_ref)
                            .value(move || Some(draft.get().into()))
                            .on_change(move |v: &SharedString| {
                                let _ = draft.try_set(v.to_string());
                            })
                            .on_focus(move |_: &()| {
                                let _ = focused.try_set(true);
                                let _ = ui.files.sidebar_focused.try_set(true);
                            })
                            .on_blur(move |_: &()| {
                                let _ = focused.try_set(false);
                            })
                            .accessibility_label("File annotation comment")
                            .placeholder("Add a comment…")
                            .line_numbers(false)
                            .folding(false)
                            .soft_wrap(true)
                            .active_line(false)
                            .indent_guides(false)
                            .auto_close(false)
                            .auto_indent(false)
                            .font_size(px(12.5))
                            .line_height(px(18.))
                            .text_color(TEXT)
                            .px_2()
                            .py_1()
                            .size_full(),
                    ),
            )
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        compact_action("Cancel", Variant::Quiet, move |_| {
                            cancel_file_annotation(ui);
                        })
                        .accessibility_label("Cancel file annotation"),
                    )
                    .child(
                        compact_action(
                            if is_editing { "Save" } else { "Add" },
                            Variant::Primary,
                            move |_| commit_file_annotation(ui),
                        )
                        .accessibility_label(if is_editing {
                            "Save file annotation"
                        } else {
                            "Add file annotation"
                        })
                        .disabled(move || draft.with(|s| s.trim().is_empty())),
                    ),
            );

        view()
            .w_full()
            .min_w(px(0.))
            .flex_shrink_0()
            .flex_row()
            .bg(INSET)
            .border_b_1()
            .border_color(BORDER)
            .child(view().w(px(2.)).flex_shrink_0().bg(ACCENT))
            .child(col)
            .into_element()
    })
}

fn jump_to_annotation(ui: Ui, item: &PendingInlineComment) {
    match item.source {
        AnnotationSource::Diff => {
            let key = crate::review::model::diff_key(&item.section, &item.path);
            super::sidebar::open_diff_file(ui, key);
        }
        AnnotationSource::File => {
            let checkout = super::sidebar::resolve_workbench_checkout_untracked(ui);
            let jump = (item.line > 0).then(|| (item.line.saturating_sub(1) as u32, 0));
            let target_host = checkout
                .as_ref()
                .map(|t| {
                    if t.host_id.is_empty() {
                        "local".to_owned()
                    } else {
                        t.host_id.clone()
                    }
                })
                .unwrap_or_else(|| super::active_scope(ui).host);
            let target_dir = checkout
                .as_ref()
                .map(|t| t.cwd.clone())
                .unwrap_or_else(|| super::active_scope(ui).directory);

            // Reuse an already-open document directly without issuing a `workspace.file.read` RPC.
            let open_match = ui.files.docs.with_untracked(|docs| {
                // 1. Exact untitled display name match.
                if let Some((k, doc)) = docs
                    .iter()
                    .find(|(k, _)| k.is_untitled() && k.display_name() == item.path)
                {
                    return Some((k.clone(), doc.clone()));
                }
                // 2. Open file match on same host by resolved absolute path or scope-relative path.
                let resolved_abs = super::resolve_display_path(&target_dir, &item.path);
                docs.iter()
                    .find(|(k, doc)| {
                        k.host == target_host
                            && k.path().is_some_and(|p| {
                                p == resolved_abs
                                    || p == item.path
                                    || super::menu::relative_display_path(p, &doc.scope)
                                        == item.path
                            })
                    })
                    .map(|(k, doc)| (k.clone(), doc.clone()))
            });
            if let Some((key, doc)) = open_match {
                if let Some(pos) = jump {
                    doc.jump.set(Some(pos));
                }
                super::select_tab(ui, key);
                return;
            }
            if item.path == "Untitled" || item.path.starts_with("Untitled-") {
                ui.notify("Untitled file is closed");
                return;
            }
            let scope = if let Some(target) = checkout {
                Scope {
                    host: target_host,
                    directory: target.cwd,
                    label: target.project_name,
                }
            } else {
                super::active_scope(ui)
            };
            super::open(ui, scope, item.path.clone(), jump);
        }
    }
}

fn render_notes_drawer(ui: Ui) -> impl IntoElement {
    let st = ui.files.workbench_review_state;
    let editing_id: Signal<Option<String>> = signal(None);
    let editing_draft: Signal<String> = signal(String::new());
    let summary_focused = signal(false);

    view()
        .w_full()
        .min_w(px(0.))
        .flex_shrink_0()
        .flex_col()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        // Drawer header
        .child(
            view()
                .w_full()
                .h(px(28.))
                .min_w(px(0.))
                .px_2()
                .bg(SURFACE)
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .child(
                    label(move || {
                        let (included, total) = st.pending_comments.with(|list| {
                            (
                                list.iter().filter(|c| c.is_included()).count(),
                                list.len(),
                            )
                        });
                        if included == total {
                            format!("Notes ({included})")
                        } else {
                            format!("Notes ({included}/{total})")
                        }
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate()
                    .min_w(px(0.)),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(
                            press_target()
                                .h(px(22.))
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .items_center()
                                .justify_center()
                                .bg(CLEAR)
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Clear notes")
                                .on_press(move || {
                                    clear_workbench_annotations(ui);
                                })
                                .child(muted("Clear").text_size(px(11.))),
                        )
                        .child(chrome_button(
                            Icon::Close,
                            "Close notes drawer",
                            move |_| {
                                let _ = ui.files.workbench_notes_drawer_open.try_set(false);
                            },
                        )),
                ),
        )
        // Flat 1px hairline list with 2px ACCENT left rail per item
        .child(
            scroll()
                .w_full()
                .min_w(px(0.))
                .max_h(px(240.))
                .label("Notes list")
                .child(dynamic(move || {
                    let list = st.pending_comments.get();
                    let active_edit = editing_id.get();
                    if list.is_empty() {
                        return view()
                            .w_full()
                            .px_2()
                            .py_3()
                            .items_center()
                            .child(muted("No notes").text_size(px(11.5)))
                            .into_element();
                    }
                    let mut col = view().w_full().min_w(px(0.)).flex_col();
                    for (idx, item) in list.into_iter().enumerate() {
                        let is_editing = active_edit.as_deref() == Some(item.id.as_str());
                        let is_included = item.is_included();
                        let is_reviewer = item.origin
                            == canban_types::ReviewCommentOrigin::Reviewer
                            || (item.author.is_some() && !item.edited_by_user);
                        let (tone, bar_color, row_bg) = if !is_included {
                            (Tone::Neutral, BORDER_SUBTLE, INSET)
                        } else if item.severity == Some(canban_types::ReviewSeverity::Blocker) {
                            (Tone::Danger, DANGER, DANGER_SURFACE)
                        } else if item.severity == Some(canban_types::ReviewSeverity::Nit) {
                            (Tone::Attention, ATTENTION, INSET)
                        } else {
                            (Tone::Info, ACCENT, BACKGROUND)
                        };
                        let tag_txt = item.source.label();
                        let tag_color = match item.source {
                            AnnotationSource::Diff => ACCENT,
                            AnnotationSource::File => MUTED,
                        };
                        let side_note = if item.source == AnnotationSource::Diff
                            && item.side == "LEFT"
                            && item.line > 0
                        {
                            " (old)"
                        } else {
                            ""
                        };
                        let file_note = if item.line == 0 { " (file)" } else { "" };
                        let loc_txt = format!("{}{file_note}{side_note}", item.location_display());

                        let jump_item = item.clone();
                        let toggle_id = item.id.clone();
                        let edit_item_id = item.id.clone();
                        let edit_item_body = item.body.clone();
                        let discard_id = item.id.clone();
                        let snippet_first = item
                            .snippet
                            .trim()
                            .lines()
                            .next()
                            .map(str::trim)
                            .unwrap_or("")
                            .to_owned();
                        let body_txt = item.body.clone();
                        let author_txt = if is_reviewer {
                            let base = item.author.as_deref().unwrap_or("Reviewer");
                            if item.edited_by_user {
                                format!("{base} · Edited")
                            } else {
                                base.to_owned()
                            }
                        } else {
                            "You".to_owned()
                        };

                        let mut meta_row = view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .gap_1p5();
                        if let Some(sev) = item.severity {
                            let (sev_txt, sev_fg) = match sev {
                                canban_types::ReviewSeverity::Blocker => ("Blocker", DANGER),
                                canban_types::ReviewSeverity::Nit => ("Nit", MUTED),
                            };
                            meta_row = meta_row.child(
                                label(sev_txt)
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(sev_fg)
                                    .flex_shrink_0(),
                            );
                        }
                        meta_row = meta_row.child(
                            label(author_txt)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED)
                                .truncate()
                                .min_w(px(0.)),
                        );

                        let mut row_body = view()
                            .flex_1()
                            .min_w(px(0.))
                            .flex_col()
                            .gap_0p5()
                            .px_2()
                            .py_1p5()
                            .child(
                                view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .overflow_hidden()
                                            .child(
                                                press_target()
                                                    .w(px(15.))
                                                    .h(px(15.))
                                                    .rounded(px(RADIUS_SM))
                                                    .ring(px(1.))
                                                    .ring_color(if is_included {
                                                        bar_color
                                                    } else {
                                                        MUTED
                                                    })
                                                    .bg(if is_included {
                                                        SELECTED
                                                    } else {
                                                        SURFACE
                                                    })
                                                    .hover(|s| s.bg(CARD_HOVER))
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_center()
                                                    .flex_shrink_0()
                                                    .accessibility_label(if is_included {
                                                        format!("Exclude note {} from Send", idx + 1)
                                                    } else {
                                                        format!("Include note {} in Send", idx + 1)
                                                    })
                                                    .on_press(move || {
                                                        let tid = toggle_id.clone();
                                                        st.pending_comments.update(|items| {
                                                            if let Some(c) = items
                                                                .iter_mut()
                                                                .find(|x| x.id == tid)
                                                            {
                                                                c.status = if c.status.is_included()
                                                                {
                                                                    canban_types::ReviewCommentStatus::Dismissed
                                                                } else {
                                                                    canban_types::ReviewCommentStatus::Active
                                                                };
                                                            }
                                                        });
                                                        sync_workbench_draft_to_server(ui);
                                                    })
                                                    .children(is_included.then(|| {
                                                        icon_tinted(Icon::Check, bar_color)
                                                            .w(px(10.))
                                                            .h(px(10.))
                                                    })),
                                            )
                                            .child(
                                                text(tag_txt)
                                                    .font_family(MONO_FONT)
                                                    .text_size(px(10.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(tag_color)
                                                    .flex_shrink_0(),
                                            )
                                            .child(
                                                press_target()
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .h(px(20.))
                                                    .px_0p5()
                                                    .rounded(px(RADIUS_SM))
                                                    .items_start()
                                                    .justify_center()
                                                    .hover(|s| s.bg(INSET))
                                                    .focus(|s| s.border_1().border_color(ACCENT))
                                                    .accessibility_label(format!(
                                                        "Jump to note {}",
                                                        idx + 1
                                                    ))
                                                    .tooltip(hint_tooltip(loc_txt.clone()))
                                                    .on_press(move || {
                                                        jump_to_annotation(ui, &jump_item);
                                                    })
                                                    .child(
                                                        label(loc_txt)
                                                            .font_family(MONO_FONT)
                                                            .text_size(px(11.))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .truncate()
                                                            .min_w(px(0.)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_0p5()
                                            .flex_shrink_0()
                                            .child(
                                                press_target()
                                                    .h(px(20.))
                                                    .px_1()
                                                    .rounded(px(RADIUS_SM))
                                                    .items_center()
                                                    .justify_center()
                                                    .hover(|s| s.bg(INSET))
                                                    .focus(|s| s.border_1().border_color(ACCENT))
                                                    .accessibility_label(format!(
                                                        "Edit note {}",
                                                        idx + 1
                                                    ))
                                                    .on_press(move || {
                                                        let id = edit_item_id.clone();
                                                        let body = edit_item_body.clone();
                                                        batch(move || {
                                                            let _ = editing_draft.try_set(body);
                                                            let _ = editing_id.try_set(Some(id));
                                                        });
                                                    })
                                                    .child(muted("Edit").text_size(px(11.))),
                                            )
                                            .child(
                                                press_target()
                                                    .w(px(20.))
                                                    .h(px(20.))
                                                    .rounded(px(RADIUS_SM))
                                                    .items_center()
                                                    .justify_center()
                                                    .hover(|s| s.bg(INSET))
                                                    .focus(|s| s.border_1().border_color(ACCENT))
                                                    .accessibility_label(format!(
                                                        "Discard note {}",
                                                        idx + 1
                                                    ))
                                                    .on_press(move || {
                                                        let rm = discard_id.clone();
                                                        batch(move || {
                                                            if editing_id
                                                                .try_get()
                                                                .flatten()
                                                                .as_deref()
                                                                == Some(rm.as_str())
                                                            {
                                                                let _ = editing_id.try_set(None);
                                                                let _ = editing_draft
                                                                    .try_set(String::new());
                                                            }
                                                            st.pending_comments.update(|items| {
                                                                items.retain(|c| c.id != rm);
                                                            });
                                                            if st
                                                                .pending_comments
                                                                .with_untracked(Vec::is_empty)
                                                                && st.submit_summary.with_untracked(
                                                                    |s| s.trim().is_empty(),
                                                                )
                                                            {
                                                                let _ = ui
                                                                    .files
                                                                    .workbench_notes_drawer_open
                                                                    .try_set(false);
                                                            }
                                                        });
                                                        sync_workbench_draft_to_server(ui);
                                                    })
                                                    .child(
                                                        icon_tinted(Icon::Close, MUTED)
                                                            .w(px(11.))
                                                            .h(px(11.)),
                                                    ),
                                            ),
                                    ),
                            )
                            .child(meta_row);

                        if !snippet_first.is_empty() {
                            row_body = row_body.child(
                                muted(snippet_first)
                                    .font_family(MONO_FONT)
                                    .text_size(px(10.5))
                                    .truncate()
                                    .min_w(px(0.)),
                            );
                        }

                        if is_editing {
                            let save_id = item.id.clone();
                            let save_id_key = item.id.clone();
                            let edit_focused = signal(false);
                            let edit_ref: ComponentRef<Editor> = component_ref();
                            ui.spawn(async move {
                                next_frame().await;
                                if let Some(api) = edit_ref.api::<EditorApi>() {
                                    api.focus();
                                }
                            });
                            effect(move || {
                                if !edit_focused.get() {
                                    return;
                                }
                                let sid = save_id_key.clone();
                                on_key_with(
                                    "mod+enter",
                                    KeyOptions {
                                        when: When::Always,
                                        over_focused: OverFocused::Always,
                                        ..Default::default()
                                    },
                                    move |_| {
                                        let Some(next_body) = editing_draft.try_get() else {
                                            return;
                                        };
                                        let trimmed = next_body.trim();
                                        if trimmed.is_empty() {
                                            return;
                                        }
                                        let owned = trimmed.to_owned();
                                        let sid_save = sid.clone();
                                        batch(move || {
                                            let _ = editing_id.try_set(None);
                                            let _ = editing_draft.try_set(String::new());
                                            st.pending_comments.update(|items| {
                                                if let Some(c) =
                                                    items.iter_mut().find(|c| c.id == sid_save)
                                                {
                                                    c.body = owned;
                                                    c.edited_by_user = c.author.is_some();
                                                }
                                            });
                                        });
                                        sync_workbench_draft_to_server(ui);
                                    },
                                );
                                on_key_with(
                                    "escape",
                                    KeyOptions {
                                        when: When::Always,
                                        over_focused: OverFocused::Always,
                                        ..Default::default()
                                    },
                                    move |_| {
                                        batch(move || {
                                            let _ = editing_id.try_set(None);
                                            let _ = editing_draft.try_set(String::new());
                                        });
                                    },
                                );
                            });
                            row_body = row_body
                                .child(
                                    view()
                                        .w_full()
                                        .h(px(48.))
                                        .min_w(px(0.))
                                        .bg(INSET)
                                        .border_b_1()
                                        .border_color(move || {
                                            if edit_focused.get() { ACCENT } else { BORDER }
                                        })
                                        .overflow_hidden()
                                        .child(
                                            nsh_base::editor()
                                                .component_ref(&edit_ref)
                                                .value(move || Some(editing_draft.get().into()))
                                                .on_change(move |v: &SharedString| {
                                                    let _ = editing_draft.try_set(v.to_string());
                                                })
                                                .on_focus(move |_: &()| {
                                                    let _ = edit_focused.try_set(true);
                                                    let _ = ui.files.sidebar_focused.try_set(true);
                                                })
                                                .on_blur(move |_: &()| {
                                                    let _ = edit_focused.try_set(false);
                                                })
                                                .accessibility_label("Edit note comment")
                                                .placeholder("Edit comment…")
                                                .line_numbers(false)
                                                .folding(false)
                                                .soft_wrap(true)
                                                .active_line(false)
                                                .indent_guides(false)
                                                .auto_close(false)
                                                .auto_indent(false)
                                                .font_size(px(12.))
                                                .line_height(px(17.))
                                                .text_color(TEXT)
                                                .px_1p5()
                                                .py_1()
                                                .size_full(),
                                        ),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_end()
                                        .gap_1()
                                        .pt_0p5()
                                        .child(
                                            compact_action("Cancel", Variant::Quiet, move |_| {
                                                batch(move || {
                                                    let _ = editing_id.try_set(None);
                                                    let _ = editing_draft.try_set(String::new());
                                                });
                                            })
                                            .accessibility_label("Cancel edit note"),
                                        )
                                        .child(
                                            compact_action("Save", Variant::Primary, move |_| {
                                                let Some(next_body) = editing_draft.try_get()
                                                else {
                                                    return;
                                                };
                                                let trimmed = next_body.trim();
                                                if trimmed.is_empty() {
                                                    return;
                                                }
                                                let owned = trimmed.to_owned();
                                                let sid_save = save_id.clone();
                                                batch(move || {
                                                    let _ = editing_id.try_set(None);
                                                    let _ = editing_draft.try_set(String::new());
                                                    st.pending_comments.update(|items| {
                                                        if let Some(c) = items
                                                            .iter_mut()
                                                            .find(|c| c.id == sid_save)
                                                        {
                                                            c.body = owned;
                                                            c.edited_by_user = c.author.is_some();
                                                        }
                                                    });
                                                });
                                                sync_workbench_draft_to_server(ui);
                                            })
                                            .accessibility_label("Save edited note")
                                            .disabled(move || {
                                                editing_draft.with(|s| s.trim().is_empty())
                                            }),
                                        ),
                                );
                        } else {
                            row_body = row_body.child(
                                label(body_txt)
                                    .text_size(px(12.))
                                    .text_color(TEXT)
                                    .min_w(px(0.)),
                            );
                        }

                        let mut rail_row = accent_rail_row(tone)
                            .rail_color(bar_color)
                            .bg(row_bg)
                            .border_color(BORDER)
                            .padding(0.0, 0.0)
                            .child(row_body);
                        if !is_included {
                            rail_row = rail_row.opacity(0.45);
                        }
                        col = col.child(rail_row);
                    }
                    col.into_element()
                })),
        )
        // Optional summary input strip (flat hairline, zero nested borders)
        .child(
            view()
                .w_full()
                .h(px(40.))
                .min_w(px(0.))
                .flex_shrink_0()
                .bg(SURFACE)
                .border_t_1()
                .border_color(move || {
                    if summary_focused.get() {
                        ACCENT
                    } else {
                        BORDER
                    }
                })
                .overflow_hidden()
                .child(
                    nsh_base::editor()
                        .value(move || Some(st.submit_summary.get().into()))
                        .on_change(move |v: &SharedString| {
                            let _ = st.submit_summary.try_set(v.to_string());
                        })
                        .on_focus(move |_: &()| {
                            let _ = summary_focused.try_set(true);
                            let _ = ui.files.sidebar_focused.try_set(true);
                        })
                        .on_blur(move |_: &()| {
                            let _ = summary_focused.try_set(false);
                            sync_workbench_draft_to_server(ui);
                        })
                        .accessibility_label("Annotation summary")
                        .placeholder("Summary…")
                        .line_numbers(false)
                        .folding(false)
                        .soft_wrap(true)
                        .active_line(false)
                        .indent_guides(false)
                        .auto_close(false)
                        .auto_indent(false)
                        .font_size(px(12.))
                        .line_height(px(17.))
                        .text_color(TEXT)
                        .px_2()
                        .py_1()
                        .size_full(),
                ),
        )
}

fn ranked_targets_tracked(
    ui: Ui,
    checkout: Option<&WorkbenchCheckoutTarget>,
) -> Vec<ConversationTarget> {
    let pane = ui.focused_pane();
    let focused_on_chats = pane.page.get() == "chats";
    let focused_tid = pane.chats.selected_thread.get();
    let active_card_id = checkout
        .and_then(|c| c.card_worktree.as_ref().map(|wt| wt.card_id.clone()))
        .or_else(|| {
            let drilled = ui.files.drilled_card.get();
            drilled.or_else(|| {
                let cid = pane.card.get();
                (!cid.is_empty()).then_some(cid)
            })
        });
    let active_host = checkout
        .map(|c| c.host_id.as_str())
        .filter(|h| !h.is_empty())
        .unwrap_or("local");
    let active_pid = checkout
        .map(|c| c.project_id.as_str())
        .filter(|p| !p.is_empty());
    let active_cwd = checkout.map(|c| c.cwd.as_str()).filter(|c| !c.is_empty());

    let input = ConversationRankInput {
        focused_on_chats,
        focused_thread_id: (!focused_tid.is_empty()).then_some(focused_tid.as_str()),
        active_host_id: active_host,
        active_project_id: active_pid,
        active_checkout_cwd: active_cwd,
        active_card_id: active_card_id.as_deref(),
    };
    ui.snapshot.with(|snap| {
        ui.hosts
            .with(|hosts| rank_conversation_targets(snap, hosts, &input))
    })
}

fn render_send_picker_drawer(
    ui: Ui,
    active_checkout: Memo<Option<WorkbenchCheckoutTarget>>,
    submit_ui: Ui,
) -> impl IntoElement {
    let targets_memo = computed(move || {
        let checkout = active_checkout.get();
        ranked_targets_tracked(ui, checkout.as_ref())
    });
    view()
        .w_full()
        .min_w(px(0.))
        .flex_shrink_0()
        .flex_col()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .child(
            view()
                .w_full()
                .h(px(28.))
                .min_w(px(0.))
                .px_2()
                .bg(SURFACE)
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .child(
                    label("Send to Conversation")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(chrome_button(
                    Icon::Close,
                    "Close conversation picker",
                    move |_| {
                        let _ = ui.files.workbench_send_picker_open.try_set(false);
                    },
                )),
        )
        .child(
            scroll()
                .w_full()
                .min_w(px(0.))
                .max_h(px(240.))
                .label("Conversation targets")
                .child(dynamic(move || {
                    let targets = targets_memo.get();
                    let mut col = view().w_full().min_w(px(0.)).flex_col();

                    if targets.is_empty() {
                        col = col.child(
                            view()
                                .w_full()
                                .px_2()
                                .py_2()
                                .border_b_1()
                                .border_color(BORDER)
                                .child(
                                    muted("No available conversations")
                                        .text_size(px(11.5))
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        );
                    } else {
                        for group in [
                            ConversationTargetGroup::Current,
                            ConversationTargetGroup::Project,
                            ConversationTargetGroup::Bots,
                        ] {
                            let group_items: Vec<ConversationTarget> = targets
                                .iter()
                                .filter(|t| t.group == group)
                                .cloned()
                                .collect();
                            if group_items.is_empty() {
                                continue;
                            }
                            col = col.child(
                                view()
                                    .w_full()
                                    .px_2()
                                    .py_1()
                                    .bg(SURFACE)
                                    .border_b_1()
                                    .border_color(BORDER)
                                    .child(
                                        muted(group.label())
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .truncate()
                                            .min_w(px(0.)),
                                    ),
                            );
                            for target in group_items {
                                let target_send = target.clone();
                                let row_label = target.label.clone();
                                let detail_opt = target.detail.clone();
                                let icon_kind = if target.group == ConversationTargetGroup::Bots {
                                    Icon::Agent
                                } else {
                                    Icon::MessageSquare
                                };
                                col = col.child(
                                    press_target()
                                        .w_full()
                                        .min_w(px(0.))
                                        .h(px(28.))
                                        .px_2()
                                        .border_b_1()
                                        .border_color(BORDER)
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_1p5()
                                        .hover(|s| s.bg(INSET))
                                        .focus(|s| s.border_1().border_color(ACCENT))
                                        .accessibility_label(format!("Send notes to {}", row_label))
                                        .on_press(move || {
                                            let _ =
                                                ui.files.workbench_send_picker_open.try_set(false);
                                            send_workbench_annotations(
                                                ui,
                                                Some(target_send.clone()),
                                            );
                                        })
                                        .child(
                                            view()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .overflow_hidden()
                                                .child(
                                                    icon_tinted(icon_kind, MUTED)
                                                        .w(px(12.))
                                                        .h(px(12.))
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    label(row_label)
                                                        .text_size(px(12.))
                                                        .truncate()
                                                        .min_w(px(0.)),
                                                ),
                                        )
                                        .children(
                                            detail_opt.map(|d| {
                                                muted(d).text_size(px(10.5)).flex_shrink_0()
                                            }),
                                        ),
                                );
                            }
                        }
                    }

                    // Secondary actions: Copy for Agent + Dispatch to Card / Terminal
                    col = col
                        .child(
                            press_target()
                                .w_full()
                                .min_w(px(0.))
                                .h(px(28.))
                                .px_2()
                                .border_b_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Picker Copy for Agent")
                                .on_press(move || {
                                    let _ = ui.files.workbench_send_picker_open.try_set(false);
                                    copy_workbench_annotations(ui);
                                })
                                .child(
                                    icon_tinted(Icon::Copy, MUTED)
                                        .w(px(12.))
                                        .h(px(12.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    label("Copy for Agent")
                                        .text_size(px(12.))
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        )
                        .child(
                            press_target()
                                .w_full()
                                .min_w(px(0.))
                                .h(px(28.))
                                .px_2()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .accessibility_label("Dispatch to Card or Terminal")
                                .on_press(move || {
                                    batch(move || {
                                        let _ = ui.files.workbench_send_picker_open.try_set(false);
                                        let _ = ui.files.workbench_notes_drawer_open.try_set(false);
                                        crate::review::submit::open_submit_panel(submit_ui);
                                    });
                                })
                                .child(
                                    icon_tinted(Icon::Terminal, MUTED)
                                        .w(px(12.))
                                        .h(px(12.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    label("Dispatch to Card / Terminal…")
                                        .text_size(px(12.))
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        );

                    col.into_element()
                })),
        )
}

/// Shared 32px Bottom Annotation Bar + Drawers mounted once at the Workbench level across both
/// `Diff` and `Files` tabs. Hidden (`0px`) when the current checkout has 0 annotations.
pub(super) fn workbench_annotation_bar(
    ui: Ui,
    active_checkout: Memo<Option<WorkbenchCheckoutTarget>>,
    tab: Memo<WorkbenchTab>,
) -> impl IntoElement {
    let st = ui.files.workbench_review_state;
    let notes_open = ui.files.workbench_notes_drawer_open;
    let picker_open = ui.files.workbench_send_picker_open;

    // Esc dismisses open notes/picker drawers while Workbench is focused.
    effect(move || {
        if !(notes_open.get() || picker_open.get())
            || !ui.files.sidebar_open.get()
            || !ui.files.sidebar_focused.get()
        {
            return;
        }
        on_key_with(
            "escape",
            KeyOptions {
                when: When::Always,
                ..Default::default()
            },
            move |_| {
                batch(move || {
                    let _ = notes_open.try_set(false);
                    let _ = picker_open.try_set(false);
                });
            },
        );
    });

    // Long-lived project/card signals for the compact Dispatch drawer, synced with active_checkout
    // so closing the drawer never disposes signals while async menus (e.g. profile_picker) are open.
    let submit_project = signal(String::new());
    let submit_card = signal(String::new());
    let submit_active_project = computed(move || {
        let pid = submit_project.get();
        if pid.is_empty() {
            None
        } else {
            ui.index.with(|idx| idx.projects.get(&pid).cloned())
        }
    });
    let submit_active_card = computed(move || {
        let cid = submit_card.get();
        if cid.is_empty() {
            None
        } else {
            ui.index.with(|idx| idx.cards.get(&cid).cloned())
        }
    });
    let submit_ui = Ui {
        project: submit_project,
        card: submit_card,
        views: crate::presenter::SnapshotDerivedViews {
            active_project: submit_active_project,
            active_card: submit_active_card,
            ..ui.views
        },
        card_view: None,
        review_state: st,
        ..ui
    };
    effect(move || {
        let checkout = active_checkout.get();
        let next_pid = checkout
            .as_ref()
            .map(|c| c.project_id.clone())
            .unwrap_or_default();
        let next_cid = checkout
            .as_ref()
            .filter(|c| c.using_card_worktree && c.worker_worktree.is_none())
            .and_then(|c| {
                let norm_cwd = super::sidebar::normalize_dir_for_cmp(&c.cwd);
                if let Some(wt) = c.card_worktree.as_ref()
                    && super::sidebar::normalize_dir_for_cmp(&wt.worktree_path) == norm_cwd
                {
                    return Some(wt.card_id.clone());
                }
                if norm_cwd.is_empty() || c.project_id.is_empty() {
                    return None;
                }
                ui.index.with(|idx| {
                    idx.cards
                        .values()
                        .filter(|card| {
                            card.project_id == c.project_id
                                && card.removed_at.is_none()
                                && card.archived_at.is_none()
                                && card
                                    .worktree
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|p| !p.is_empty())
                                    .or_else(|| {
                                        card.workspace
                                            .as_ref()
                                            .map(|w| w.path.trim())
                                            .filter(|p| !p.is_empty())
                                    })
                                    .is_some_and(|p| {
                                        super::sidebar::normalize_dir_for_cmp(p) == norm_cwd
                                    })
                        })
                        .max_by_key(|card| (card.number, &card.id))
                        .map(|card| card.id.clone())
                })
            })
            .unwrap_or_default();
        let next_cwd = checkout
            .as_ref()
            .filter(|c| c.using_card_worktree || c.worker_worktree.is_some())
            .map(|c| c.cwd.clone())
            .unwrap_or_default();
        batch(move || {
            if submit_project.get_untracked() != next_pid {
                let _ = submit_project.try_set(next_pid);
            }
            if submit_card.get_untracked() != next_cid {
                let _ = submit_card.try_set(next_cid);
            }
            if st.checkout_cwd.get_untracked() != next_cwd {
                let _ = st.checkout_cwd.try_set(next_cwd);
            }
        });
    });

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ActiveDrawer {
        None,
        Notes,
        Picker,
        Submit,
    }

    let bar_visible = computed(move || {
        matches!(tab.get(), WorkbenchTab::Diff | WorkbenchTab::Files)
            && (!st.pending_comments.with(Vec::is_empty)
                || !st.submit_summary.with(|s| s.trim().is_empty())
                || notes_open.get()
                || picker_open.get()
                || st.submit_open.get())
    });
    let active_drawer = computed(move || {
        if notes_open.get() {
            ActiveDrawer::Notes
        } else if picker_open.get() {
            ActiveDrawer::Picker
        } else if st.submit_open.get() {
            ActiveDrawer::Submit
        } else {
            ActiveDrawer::None
        }
    });

    effect(move || {
        let cid = submit_card.get();
        if cid.is_empty() {
            return;
        }
        let _rev = ui
            .index
            .with(|idx| idx.review_draft(&cid).map(|d| (d.revision, d.updated_at)));
        let checkout = active_checkout.get_untracked();
        sync_workbench_draft_scope(ui, checkout.as_ref());
        hydrate_workbench_card_draft(ui, &cid, false);
    });

    let active_card_running = computed(move || {
        let cid = submit_card.get();
        if cid.is_empty() {
            return false;
        }
        ui.views
            .card_status
            .with(|cs| cs.get(&cid).is_some_and(|s| !s.running.is_empty()))
    });

    let default_target_tip_memo = computed(move || {
        if !bar_visible.get() {
            return "Send notes to conversation".to_owned();
        }
        let checkout = active_checkout.get();
        let verb = if active_card_running.get() {
            "Queue for"
        } else {
            "Send to"
        };
        ranked_targets_tracked(ui, checkout.as_ref())
            .into_iter()
            .next()
            .map(|t| format!("{verb} {}", t.label))
            .unwrap_or_else(|| "Send notes to conversation".to_owned())
    });

    when(
        move || bar_visible.get(),
        move || {
            view()
                .w_full()
                .min_w(px(0.))
                .flex_shrink_0()
                .flex_col()
                .border_t_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .child(dynamic(move || match active_drawer.get() {
                    ActiveDrawer::Notes => render_notes_drawer(ui).into_element(),
                    ActiveDrawer::Picker => {
                        render_send_picker_drawer(ui, active_checkout, submit_ui).into_element()
                    }
                    ActiveDrawer::Submit => {
                        crate::review::submit::render_submit_drawer(submit_ui).into_element()
                    }
                    ActiveDrawer::None => view().into_element(),
                }))
                .child(
                    toolbar_strip()
                        .height(32.)
                        .padding_x(SPACE_SM)
                        .padding_y(0.)
                        .gap(SPACE_XS)
                        .left_gap(SPACE_XS)
                        .right_gap(SPACE_XS)
                        .borderless()
                        // Left: [● blocker dot] N note(s) ▴ [● sync dot]
                        .left(
                            press_target()
                                .h(px(24.))
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .min_w(px(0.))
                                .flex_shrink(1.0)
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .bg(move || if notes_open.get() { SELECTED } else { CLEAR })
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .expanded(move || Some(notes_open.get()))
                                .accessibility_label("Toggle notes drawer")
                                .on_press(move || {
                                    let next = !notes_open.get_untracked();
                                    batch(move || {
                                        let _ = notes_open.try_set(next);
                                        if next {
                                            let _ = picker_open.try_set(false);
                                            st.submit_open.set(false);
                                        }
                                    });
                                })
                                .child(when(
                                    move || {
                                        st.pending_comments.with(|list| {
                                            list.iter().any(PendingInlineComment::is_blocker)
                                        })
                                    },
                                    move || {
                                        view()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded_full()
                                            .bg(DANGER)
                                            .flex_shrink_0()
                                    },
                                ))
                                .child(
                                    label(move || {
                                        let count = st.pending_comments.with(|list| {
                                            list.iter().filter(|c| c.is_included()).count()
                                        });
                                        let open = notes_open.get();
                                        let chevron = if open { "▾" } else { "▴" };
                                        if count == 0
                                            && !st.submit_summary.with(|s| s.trim().is_empty())
                                        {
                                            format!("Summary {chevron}")
                                        } else {
                                            format!(
                                                "{count} note{} {chevron}",
                                                if count == 1 { "" } else { "s" },
                                            )
                                        }
                                    })
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(
                                        move || {
                                            if notes_open.get() { ACCENT } else { TEXT }
                                        },
                                    )
                                    .truncate()
                                    .min_w(px(0.)),
                                ),
                        )
                        .left(when(
                            move || ui.is_method_pending("review.draft.set"),
                            move || {
                                view()
                                    .w(px(5.))
                                    .h(px(5.))
                                    .rounded_full()
                                    .bg(MUTED)
                                    .flex_shrink_0()
                            },
                        ))
                        // Right: [⎘] icon-only Copy | [Send/Queue ▾]
                        .right(copy_icon_button(
                            "Copy notes for Agent",
                            "Copy Markdown",
                            24.0,
                            13.0,
                            INSET,
                            Placement::Top,
                            move || {
                                copy_workbench_annotations(ui);
                            },
                        ))
                        .right(
                            split_action_button("Send", Variant::Primary, move |_| {
                                send_workbench_annotations(ui, None);
                            })
                            .compact()
                            .height(24.)
                            .radius(RADIUS_SM)
                            .dynamic_label(move || {
                                if active_card_running.get() {
                                    "Queue".into()
                                } else {
                                    "Send".into()
                                }
                            })
                            .primary_a11y("Send notes to conversation")
                            .primary_tooltip(
                                move || default_target_tip_memo.get().into(),
                                Placement::Top,
                            )
                            .chevron_icon()
                            .menu_tooltip("Choose destination", Placement::Top)
                            .menu_expanded(move || Some(picker_open.get()))
                            .menu(
                                "Choose conversation to send notes",
                                move |_| {
                                    let next = !picker_open.get_untracked();
                                    batch(move || {
                                        let _ = picker_open.try_set(next);
                                        if next {
                                            let _ = notes_open.try_set(false);
                                            st.submit_open.set(false);
                                        }
                                    });
                                },
                            ),
                        ),
                )
        },
    )
}
