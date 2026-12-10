//! Auxiliary shell (`>_`) delegation for Card views.
//!
//! Card no longer mounts a nested `card_terminal_open` PTY split; toggling the auxiliary
//! shell delegates directly to the single window-owned right workbench (`Cmd+J`).
use super::*;
use crate::terminals::{Entry, card_live_entries_for_ui, default_card_terminal_for_ui};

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
    if ui.files.sidebar_open.get_untracked()
        && ui.files.workbench_tab.get_untracked() == crate::files::sidebar::WorkbenchTab::Shell
    {
        batch(|| {
            ui.card_terminal_open.set(false);
            ui.card_terminal_focused.set(false);
        });
        crate::files::sidebar::close(ui);
        return;
    }
    let Some(card) = ui.current_card() else {
        return;
    };
    let existing_shell = ui.terminal_entries.with_untracked(|entries| {
        entries.iter().find_map(|e| {
            (e.listed()
                && e.saved.agent.is_none()
                && e.project_id.as_deref() == Some(card.project_id.as_str())
                && !ui
                    .closing_terminals
                    .with_untracked(|c| c.contains(&e.saved.id)))
            .then(|| e.saved.id.clone())
        })
    });
    if let Some(id) = existing_shell {
        batch(|| {
            ui.files.shell_terminal_id.set(id);
            ui.card_terminal_open.set(false);
            ui.card_terminal_focused.set(false);
        });
        crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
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
    });
    crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
    crate::files::sidebar::create_auxiliary_shell(ui);
}

/// Open the project auxiliary shell in the window-owned right workbench.
pub fn pop_out(ui: Ui) {
    let cid = ui.card_id();
    if cid.is_empty() {
        return;
    }
    let project_id = ui.current_card().map(|c| c.project_id).unwrap_or_default();
    let existing_shell = ui.terminal_entries.with_untracked(|entries| {
        entries.iter().find_map(|e| {
            (e.listed()
                && e.saved.agent.is_none()
                && (project_id.is_empty() || e.project_id.as_deref() == Some(project_id.as_str()))
                && !ui
                    .closing_terminals
                    .with_untracked(|c| c.contains(&e.saved.id)))
            .then(|| e.saved.id.clone())
        })
    });
    if let Some(id) = existing_shell {
        ui.files.shell_terminal_id.set(id);
    }
    batch(|| {
        ui.card_terminal_open.set(false);
        ui.card_terminal_focused.set(false);
    });
    crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
}
