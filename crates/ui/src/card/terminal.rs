//! Auxiliary shell (`>_`) delegation for Card views.
//!
//! Card no longer mounts a nested `card_terminal_open` PTY split; toggling the auxiliary
//! shell delegates directly to the single window-owned right workbench (`Cmd+J`).
use super::*;

/// Toggle the window-owned right workbench auxiliary shell (`>_`) bound to the active Card.
pub fn toggle(ui: Ui) {
    if ui.page.get_untracked() != "card" || ui.card.get_untracked().is_empty() {
        return;
    }
    if ui.files.sidebar_open.get_untracked()
        && ui.files.workbench_tab.get_untracked() == crate::files::sidebar::WorkbenchTab::Shell
    {
        ui.card_terminal_focused.set(false);
        crate::files::sidebar::close(ui);
        return;
    }
    let Some(card) = ui.current_card() else {
        return;
    };
    let existing_shell = ui.terminals.entries.with_untracked(|entries| {
        entries.iter().find_map(|e| {
            (e.listed()
                && e.saved.agent.is_none()
                && e.project_id.as_deref() == Some(card.project_id.as_str())
                && !ui
                    .terminals
                    .closing
                    .with_untracked(|c| c.contains(&e.saved.id)))
            .then(|| e.saved.id.clone())
        })
    });
    if let Some(id) = existing_shell {
        batch(|| {
            ui.files.shell_terminal_id.set(id);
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
    ui.card_terminal_focused.set(false);
    crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
    crate::files::sidebar::create_auxiliary_shell(ui);
}
