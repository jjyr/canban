//! Auxiliary shell (`>_`) delegation for Card views.
//!
//! Card no longer mounts a nested `card_terminal_open` PTY split; toggling the auxiliary
//! shell delegates directly to the single window-owned right workbench (`Cmd+J`).
use super::*;
use crate::terminals::{
    Entry, card_live_entries_for_ui, default_card_terminal_for_ui, select_card_tab,
};

pub fn select_entry_for_card(ui: Ui, card_id: &str) -> Option<Entry> {
    let live = card_live_entries_for_ui(ui, card_id);
    if live.is_empty() {
        return None;
    }
    let selected = ui.card_tab.get();
    if !selected.is_empty()
        && let Some(e) = live.iter().find(|e| e.saved.id == selected)
    {
        return Some(e.clone());
    }
    let recent = ui.terminal_recent.with(|m| m.get(card_id).cloned());
    let fallback = default_card_terminal_for_ui(ui, card_id, recent.as_deref())?;
    live.into_iter().find(|e| e.saved.id == fallback)
}

/// Toggle the window-owned right workbench auxiliary shell (`>_`) bound to the active Card.
pub fn toggle(ui: Ui) {
    if ui.page.get_untracked() != "card" || ui.card.get_untracked().is_empty() {
        return;
    }
    if ui.files.sidebar_open.get_untracked() {
        batch(|| {
            ui.card_terminal_open.set(false);
            ui.card_terminal_focused.set(false);
        });
        crate::files::sidebar::toggle(ui);
        return;
    }
    let Some(card) = ui.current_card() else {
        return;
    };
    let recent = ui.terminal_recent.with(|m| m.get(&card.id).cloned());
    if let Some(id) = untracked(|| default_card_terminal_for_ui(ui, &card.id, recent.as_deref())) {
        batch(|| {
            select_card_tab(ui, &card.id, id);
            ui.card_terminal_open.set(false);
            ui.card_terminal_focused.set(false);
            ui.files.sidebar_open.set(true);
            ui.files.sidebar_focused.set(true);
        });
        return;
    }
    if card.archived_at.is_some() {
        ui.operation_error
            .set("Restore this Card before opening a shell.".into());
        return;
    }
    batch(|| {
        ui.card_terminal_open.set(false);
        ui.card_terminal_focused.set(false);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
    });
    crate::terminals::create_in_card(ui, card.project_id, card.id, false);
}

/// Open the active Card's auxiliary shell in the window-owned right workbench.
pub fn pop_out(ui: Ui) {
    let cid = ui.card_id();
    if cid.is_empty() {
        return;
    }
    let recent = ui.terminal_recent.with(|m| m.get(&cid).cloned());
    if let Some(id) = untracked(|| default_card_terminal_for_ui(ui, &cid, recent.as_deref())) {
        select_card_tab(ui, &cid, id);
    }
    batch(|| {
        ui.card_terminal_open.set(false);
        ui.card_terminal_focused.set(false);
        ui.files.sidebar_open.set(true);
        ui.files.sidebar_focused.set(true);
    });
}
