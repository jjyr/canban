//! Lean manual Shell helpers, Right Workbench `>_ Shell` keybindings, and shell modals.
pub mod entries;
pub mod worktrees;

use crate::presenter::*;
use canban_types::{Snapshot, TerminalContext, TerminalEntry};
use canban_ui_kit::{tokens::*, *};
pub use entries::{Entry, LiveBindingTarget, entries};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::path::Path;

pub fn select_workbench_shell(ui: Ui, id: String) {
    ui.files.shell_terminal_id.set(id);
}

pub fn active_workbench_shell(ui: Ui) -> String {
    ui.files.shell_terminal_id.get()
}

pub(crate) fn open_shell_in_workbench(ui: Ui, id: String) {
    if id.is_empty() || ui.closing_terminals.with_untracked(|c| c.contains(&id)) {
        return;
    }
    batch(|| {
        ui.files.shell_terminal_id.set(id);
        ui.terminal_focus.update(|v| *v += 1);
    });
    crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
}

pub(crate) fn host_connect_epoch(ui: Ui, host_id: &str) -> u64 {
    if host_id.is_empty() || host_id == "local" {
        return 0;
    }
    ui.host_previews
        .connect_epochs
        .with(|m| m.get(host_id).copied().unwrap_or(0))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn estimate_terminal_size_for_layout(
    window_size: (f32, f32),
    narrow: bool,
    terminal_sidebar: bool,
    terminal_width: f32,
    card_terminal_width: f32,
    font_size: u16,
    cell_metrics_milli: Option<(u32, u32)>,
    for_card_split: bool,
) -> Option<(u16, u16)> {
    if window_size.0 <= 100.0 || window_size.1 <= 100.0 {
        return None;
    }
    const RAIL_W: f32 = 56.0;
    const TOP_CHROME_H: f32 = 42.0;
    const CARD_TAB_H: f32 = 38.0;
    const UTILITY_BAR_H: f32 = 32.0;
    #[cfg(target_os = "macos")]
    const PAD_X: f32 = 8.0;
    #[cfg(not(target_os = "macos"))]
    const PAD_X: f32 = 6.0;
    const PAD_Y: f32 = 6.0;

    let avail_w = (window_size.0 - RAIL_W).max(0.0);
    let (pane_w, pane_h) = if for_card_split {
        let pane_w = if narrow {
            avail_w
        } else {
            (avail_w - card_terminal_width).clamp(340.0, (avail_w - 540.0).max(340.0))
        };
        let pane_h = (window_size.1 - TOP_CHROME_H - CARD_TAB_H - UTILITY_BAR_H).max(0.0);
        (pane_w, pane_h)
    } else {
        let sidebar_w = if !narrow && terminal_sidebar {
            terminal_width.clamp(190.0, 544.0_f32.min((avail_w - 300.0).max(190.0)))
        } else {
            0.0
        };
        let pane_w = (avail_w - sidebar_w).max(0.0);
        let pane_h = (window_size.1 - TOP_CHROME_H - UTILITY_BAR_H).max(0.0);
        (pane_w, pane_h)
    };

    let (cw, ch) = match cell_metrics_milli {
        Some((wm, hm)) if wm >= 4000 && hm >= 8000 => (wm as f32 / 1000.0, hm as f32 / 1000.0),
        _ => {
            let sz = f32::from(font_size.clamp(9, 32));
            ((sz * 0.60).max(4.0), (sz * 1.38).ceil().max(8.0))
        }
    };
    let inner_w = (pane_w - PAD_X * 2.0).max(cw * 2.0);
    let inner_h = (pane_h - PAD_Y * 2.0).max(ch);
    let cols = (inner_w / cw).floor().clamp(20.0, 500.0) as u16;
    let rows = (inner_h / ch).floor().clamp(5.0, 200.0) as u16;
    Some((cols, rows))
}

pub(crate) fn launch_terminal_size(ui: Ui, for_card_split: bool) -> Option<(u16, u16)> {
    let font_size = ui.utility_bar.data.with_untracked(|v| {
        v["preferences"]["terminal_font_size"]
            .as_u64()
            .map(|n| n as u16)
            .unwrap_or(crate::utilities::DEFAULT_TERMINAL_FONT_SIZE)
    });
    let cell_metrics = {
        #[cfg(feature = "native-client")]
        {
            canban_terminal::last_cell_metrics_milli()
        }
        #[cfg(not(feature = "native-client"))]
        {
            None
        }
    };
    let size = estimate_terminal_size_for_layout(
        ui.window_size.get_untracked(),
        ui.narrow.get_untracked(),
        ui.terminal_sidebar.get_untracked(),
        ui.terminal_width.get_untracked(),
        ui.card_terminal_width.get_untracked(),
        font_size,
        cell_metrics,
        for_card_split,
    );
    #[cfg(feature = "native-client")]
    {
        size.or_else(canban_terminal::last_viewport_size)
    }
    #[cfg(not(feature = "native-client"))]
    {
        size
    }
}

pub(crate) fn estimate_terminal_size_for_pane_bounds(
    pane_w: f32,
    pane_h: f32,
    font_size: u16,
    cell_metrics_milli: Option<(u32, u32)>,
) -> Option<(u16, u16)> {
    if pane_w <= 60.0 || pane_h <= 40.0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    const PAD_X: f32 = 8.0;
    #[cfg(not(target_os = "macos"))]
    const PAD_X: f32 = 6.0;
    const PAD_Y: f32 = 6.0;

    let (cw, ch) = match cell_metrics_milli {
        Some((wm, hm)) if wm >= 4000 && hm >= 8000 => (wm as f32 / 1000.0, hm as f32 / 1000.0),
        _ => {
            let sz = f32::from(font_size.clamp(9, 32));
            ((sz * 0.60).max(4.0), (sz * 1.38).ceil().max(8.0))
        }
    };
    let inner_w = (pane_w - PAD_X * 2.0).max(cw * 2.0);
    let inner_h = (pane_h - PAD_Y * 2.0).max(ch);
    let cols = (inner_w / cw).floor().clamp(20.0, 500.0) as u16;
    let rows = (inner_h / ch).floor().clamp(5.0, 200.0) as u16;
    Some((cols, rows))
}

pub(crate) fn attach_launch_size(params: &mut Value, ui: Ui, for_card_split: bool) {
    if params.get("size").is_none()
        && let Some((cols, rows)) = launch_terminal_size(ui, for_card_split)
    {
        params["size"] = json!({ "cols": cols, "rows": rows });
    }
}

pub(crate) fn attach_launch_size_for_bounds(
    params: &mut Value,
    ui: Ui,
    pane_bounds: Option<(f32, f32)>,
    for_card_split: bool,
) {
    if params.get("size").is_some() {
        return;
    }
    if let Some((pane_w, pane_h)) = pane_bounds {
        let font_size = ui.utility_bar.data.with_untracked(|v| {
            v["preferences"]["terminal_font_size"]
                .as_u64()
                .map(|n| n as u16)
                .unwrap_or(crate::utilities::DEFAULT_TERMINAL_FONT_SIZE)
        });
        let cell_metrics = {
            #[cfg(feature = "native-client")]
            {
                canban_terminal::last_cell_metrics_milli()
            }
            #[cfg(not(feature = "native-client"))]
            {
                None
            }
        };
        if let Some((cols, rows)) =
            estimate_terminal_size_for_pane_bounds(pane_w, pane_h, font_size, cell_metrics)
        {
            params["size"] = json!({ "cols": cols, "rows": rows });
            return;
        }
    }
    attach_launch_size(params, ui, for_card_split);
}

#[derive(Clone, Copy)]
struct WorkbenchDismissedShells(Signal<std::collections::BTreeSet<String>>);

pub(crate) fn workbench_dismissed_shells(ui: Ui) -> Signal<std::collections::BTreeSet<String>> {
    if let Some(existing) = ui.owner.run(use_context::<WorkbenchDismissedShells>) {
        return existing.0;
    }
    ui.owner.run(|| {
        let sig = signal(std::collections::BTreeSet::new());
        provide_context(WorkbenchDismissedShells(sig));
        sig
    })
}

pub(crate) fn mark_workbench_shell_dismissed(ui: Ui, id: &str) {
    if id.is_empty() {
        return;
    }
    let sig = workbench_dismissed_shells(ui);
    if !sig.with_untracked(|s| s.contains(id)) {
        sig.update(|s| {
            s.insert(id.to_owned());
        });
    }
}

pub(crate) fn open_rename_dialog(ui: Ui, id: String) {
    if id.is_empty() {
        return;
    }
    ui.terminal_rename.set(Some(id));
}

pub fn watch(ui: Ui) {
    effect(move || {
        let terminal = if ui.files.sidebar_open.get()
            && ui.files.workbench_tab.get() == crate::files::sidebar::WorkbenchTab::Shell
        {
            ui.files.shell_terminal_id.get()
        } else if ui.page.get() == "card" {
            ui.card_tab.get()
        } else {
            String::new()
        };
        if terminal.is_empty() {
            return;
        }
        if crate::backend::is_connected() {
            ui.spawn(async move {
                let _ = blocking(move || {
                    crate::routed_call("terminal.context", json!({"terminal_id": terminal}), None)
                })
                .await;
            });
        }
    });
    let listed = computed(move || {
        ui.closing_terminals.with(|closing| {
            ui.terminal_entries.with(|rows| {
                rows.iter()
                    .filter(|e| e.listed() && !closing.contains(&e.saved.id))
                    .map(|e| e.saved.id.clone())
                    .collect::<Vec<_>>()
            })
        })
    });
    effect(move || {
        if crate::backend::is_connected() && !ui.snapshot_ready.get() {
            return;
        }
        let ids = listed.get();
        if let Some(confirm_id) = ui.terminal_close_confirm.get_untracked()
            && !ids.contains(&confirm_id)
        {
            ui.terminal_close_confirm.set(None);
        }
        let active_card_tab = ui.card_tab.get();
        if !active_card_tab.is_empty() && !ids.contains(&active_card_tab) {
            let cid = ui.card.get_untracked();
            let recent = ui.terminal_recent.with(|m| m.get(&cid).cloned());
            let next = untracked(|| default_card_terminal_for_ui(ui, &cid, recent.as_deref()))
                .unwrap_or_default();
            if next.is_empty() {
                ui.card_tab.set(String::new());
            } else {
                select_card_tab(ui, &cid, next);
            }
        }
    });
}

pub fn current(ui: Ui) -> Option<Entry> {
    let sel = ui.files.shell_terminal_id.get();
    if sel.is_empty() {
        return None;
    }
    ui.terminal_entries.with(|rows| {
        rows.iter()
            .find(|e| e.saved.id == sel && e.listed())
            .cloned()
    })
}

pub fn fallback_after_close(
    s: &Snapshot,
    rows: &[Entry],
    closing: &std::collections::BTreeSet<String>,
    closed_id: &str,
) -> Option<String> {
    let pick_neighbor = |ordered: &[&Entry]| -> Option<String> {
        let pos = ordered.iter().position(|e| e.saved.id == closed_id)?;
        if pos > 0 {
            return Some(ordered[pos - 1].saved.id.clone());
        }
        if pos + 1 < ordered.len() {
            return Some(ordered[pos + 1].saved.id.clone());
        }
        None
    };

    let closed_entry = rows.iter().find(|e| e.saved.id == closed_id)?;
    let target_scope = worktrees::entry_scope(s, closed_entry);
    let is_live_or_target =
        |e: &Entry| e.saved.id == closed_id || (e.listed() && !closing.contains(&e.saved.id));

    let same_scope: Vec<&Entry> = rows
        .iter()
        .filter(|e| {
            is_live_or_target(e)
                && worktrees::location_key(e) == worktrees::location_key(closed_entry)
        })
        .collect();
    if let Some(next) = pick_neighbor(&same_scope) {
        return Some(next);
    }

    let project_id = target_scope.project_id(s);
    let candidate_rows: Vec<Entry> = rows
        .iter()
        .filter(|e| is_live_or_target(e))
        .cloned()
        .collect();

    if let Some(pid) = project_id.as_deref() {
        let ordered_scopes = worktrees::project_scopes_in_tree_order(s, &candidate_rows, Some(pid));
        let same_project: Vec<Entry> = ordered_scopes
            .into_iter()
            .flat_map(|(_, children)| children)
            .collect();
        let refs: Vec<&Entry> = same_project.iter().collect();
        if let Some(next) = pick_neighbor(&refs) {
            return Some(next);
        }
    }

    let closed_host = closed_entry.host_id.as_str();
    let append_host_tree = |host_id: &str, out: &mut Vec<Entry>| {
        let host_rows: Vec<Entry> = candidate_rows
            .iter()
            .filter(|e| e.host_id == host_id)
            .cloned()
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        for p in s
            .projects
            .iter()
            .filter(|p| s.project_host(&p.id) == host_id)
        {
            for (_, children) in
                worktrees::project_scopes_in_tree_order(s, &host_rows, Some(p.id.as_str()))
            {
                for child in children {
                    if seen.insert(child.saved.id.clone()) {
                        out.push(child);
                    }
                }
            }
        }
        for (_, children) in worktrees::project_scopes_in_tree_order(s, &host_rows, None) {
            for child in children {
                if seen.insert(child.saved.id.clone()) {
                    out.push(child);
                }
            }
        }
        for e in host_rows {
            if seen.insert(e.saved.id.clone()) {
                out.push(e);
            }
        }
    };

    let mut same_host_tree: Vec<Entry> = Vec::new();
    append_host_tree(closed_host, &mut same_host_tree);
    let same_host_refs: Vec<&Entry> = same_host_tree.iter().collect();
    if let Some(next) = pick_neighbor(&same_host_refs) {
        return Some(next);
    }

    let mut global_tree: Vec<Entry> = Vec::new();
    let mut host_ids: Vec<String> = Vec::new();
    let mut push_host = |hid: &str| {
        if !hid.is_empty() && !host_ids.iter().any(|h| h == hid) {
            host_ids.push(hid.to_owned());
        }
    };
    push_host("local");
    for hid in s.host_summaries.keys() {
        push_host(hid);
    }
    for p in &s.projects {
        push_host(s.project_host(&p.id));
    }
    for e in &candidate_rows {
        push_host(&e.host_id);
    }
    for hid in host_ids {
        append_host_tree(&hid, &mut global_tree);
    }
    let global_refs: Vec<&Entry> = global_tree.iter().collect();
    pick_neighbor(&global_refs)
}

pub(crate) fn is_card_live_entry(e: &Entry, card_id: &str) -> bool {
    e.card.as_ref().is_some_and(|c| c.id == card_id)
        && e.listed()
        && (e.agent.is_none()
            || e.binding().is_some()
            || matches!(e.status().as_str(), "queued" | "starting"))
}

pub fn card_live_entries(snapshot: &Snapshot, card_id: &str) -> Vec<Entry> {
    if card_id.is_empty() {
        return Vec::new();
    }
    entries(snapshot)
        .into_iter()
        .filter(|e| is_card_live_entry(e, card_id))
        .collect()
}

pub fn card_live_entries_for_ui(ui: Ui, card_id: &str) -> Vec<Entry> {
    if card_id.is_empty() {
        return Vec::new();
    }
    ui.closing_terminals.with(|closing| {
        ui.terminal_entries.with(|rows| {
            rows.iter()
                .filter(|e| is_card_live_entry(e, card_id) && !closing.contains(&e.saved.id))
                .cloned()
                .collect()
        })
    })
}

fn pick_default_card_terminal(live: &[Entry], recent: Option<&str>) -> Option<String> {
    if let Some(id) = recent.filter(|rid| live.iter().any(|e| e.saved.id.as_str() == *rid)) {
        return Some(id.to_owned());
    }
    if let Some(active_agent) = live.iter().find(|e| {
        e.agent.is_some()
            && !e.ended()
            && (e.needs_attention()
                || matches!(
                    e.herdr_status(),
                    canban_types::HerdrStatus::Working
                        | canban_types::HerdrStatus::Starting
                        | canban_types::HerdrStatus::Blocked
                )
                || matches!(
                    e.status().as_str(),
                    "queued" | "starting" | "running" | "working"
                ))
    }) {
        return Some(active_agent.saved.id.clone());
    }
    live.first().map(|e| e.saved.id.clone())
}

pub fn default_card_terminal(
    snapshot: &Snapshot,
    card_id: &str,
    recent: Option<&str>,
) -> Option<String> {
    let live = card_live_entries(snapshot, card_id);
    pick_default_card_terminal(&live, recent)
}

pub fn default_card_terminal_for_ui(ui: Ui, card_id: &str, recent: Option<&str>) -> Option<String> {
    let live = card_live_entries_for_ui(ui, card_id);
    pick_default_card_terminal(&live, recent)
}

pub(crate) fn select_card_tab(ui: Ui, card_id: &str, terminal_id: String) {
    if !card_id.is_empty() && !terminal_id.is_empty() {
        ui.terminal_recent.with(|m| {
            m.insert(card_id.to_owned(), terminal_id.clone());
        });
    }
    ui.card_tab.set(terminal_id);
    ui.terminal_focus.update(|v| *v += 1);
}

fn gallery_create_entry(ui: Ui, params: Value) -> String {
    let project_id = params["project_id"].as_str().map(str::to_owned);
    let card_id = params["card_id"].as_str().map(str::to_owned);
    let id = format!("gallery-shell-{}", canban_types::id());
    let origin_project = project_id.clone().or_else(|| {
        card_id.as_deref().and_then(|cid| {
            ui.snapshot.with_untracked(|s| {
                s.cards
                    .iter()
                    .find(|c| c.id == cid)
                    .map(|c| c.project_id.clone())
            })
        })
    });
    let resolved_name = ui
        .snapshot
        .with_untracked(|s| s.next_terminal_label(origin_project.as_deref(), None, None));
    let saved = TerminalEntry {
        id: id.clone(),
        conversation_id: None,
        number: ui
            .snapshot
            .with_untracked(|s| s.terminals.iter().map(|t| t.number).max().unwrap_or(8))
            + 1,
        name: Some(resolved_name),
        origin_card_id: card_id,
        agent_engine: None,
        agent: None,
        created_at: 0,
        runtime: Some(canban_types::TerminalRuntime {
            core_id: Some("gallery".into()),
            terminal: Some(id.clone()),
            state: "running".into(),
            connection: "connected".into(),
            error: None,
            agent_status: None,
            agent_turn: None,
            observed_agent: None,
            waiting: None,
            command: None,
        }),
    };
    let host = params["host_id"].as_str().unwrap_or("local");
    let hint = ui.snapshot.with_untracked(|s| {
        ui.terminal_entries
            .with_untracked(|rows| location_hint(s, rows, &params, &saved, host))
    });
    ui.snapshot.update(|s| {
        s.entity_hosts.insert(id.clone(), host.into());
        s.terminals.push(saved);
        if let Some(hint) = hint {
            s.terminal_contexts.push(hint);
        }
    });
    id
}

/// Open the Card's shell in the Right Workbench `>_ Shell` (reusing an existing live shell
/// or spawning a new one).
pub fn open_card_quick(ui: Ui, card_id: &str) {
    let Some(card) = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card_id).cloned())
    else {
        return;
    };
    if ui.page.get_untracked() != "card" || ui.card.get_untracked() != card.id {
        ui.open_card(card.id.clone());
    }
    let recent = ui.terminal_recent.with(|m| m.get(&card.id).cloned());
    if let Some(id) = untracked(|| default_card_terminal_for_ui(ui, &card.id, recent.as_deref())) {
        select_card_tab(ui, &card.id, id.clone());
        open_shell_in_workbench(ui, id);
        return;
    }
    if card.archived_at.is_some() {
        ui.operation_error
            .set("Restore this Card before opening a new terminal.".into());
        return;
    }
    create_in_card(ui, card.project_id, card.id, false);
}

/// Spawn a new manual Shell in a Card's workspace and open it in Right Workbench `>_ Shell`.
pub fn create_in_card(ui: Ui, project_id: String, card_id: String, agent: bool) {
    let archived = ui.snapshot.with_untracked(|s| {
        s.cards
            .iter()
            .any(|c| c.id == card_id && c.archived_at.is_some())
    });
    if archived {
        ui.operation_error
            .set("Restore this Card before opening a new terminal.".into());
        return;
    }
    if ui.page.get_untracked() != "card" || ui.card.get_untracked() != card_id {
        ui.open_card(card_id.clone());
    }
    if !crate::backend::is_connected() {
        let id = gallery_create_entry(
            ui,
            json!({"project_id": project_id, "card_id": card_id, "agent": agent}),
        );
        if ui.page.get_untracked() == "card" && ui.card.get_untracked() == card_id {
            select_card_tab(ui, &card_id, id.clone());
        }
        open_shell_in_workbench(ui, id);
        return;
    }
    let mut params = json!({"project_id": project_id, "card_id": card_id});
    if agent {
        params["agent"] = json!(true);
    }
    attach_launch_size(&mut params, ui, true);
    let target_card = card_id;
    dispatch_then(ui, "terminal.create", params, move |v| {
        let Some(id) = v["id"].as_str().map(str::to_owned) else {
            return;
        };
        if ui.page.get_untracked() == "card" && ui.card.get_untracked() == target_card {
            select_card_tab(ui, &target_card, id.clone());
        }
        open_shell_in_workbench(ui, id);
    });
}

pub fn open_card(ui: Ui, card_id: &str) {
    open_card_quick(ui, card_id);
}

pub fn open_request(ui: Ui, request_id: &str) {
    let snapshot = ui.snapshot.get_untracked();
    let Some(entry) = snapshot.terminals.iter().find(|t| t.id == request_id) else {
        ui.operation_error
            .set("This execution is no longer available".into());
        return;
    };
    if let Some(att) = entry.agent.as_ref() {
        ui.open_card(att.card_id.clone());
        ui.request.set(entry.id.clone());
        return;
    }
    open_shell_in_workbench(ui, entry.id.clone());
}

pub fn create(ui: Ui, project: String, card: Option<String>) {
    if card.as_ref().is_some_and(|id| {
        ui.snapshot.with_untracked(|s| {
            s.cards
                .iter()
                .any(|c| &c.id == id && c.archived_at.is_some())
        })
    }) {
        ui.operation_error
            .set("Restore this Card before opening a new terminal.".into());
        return;
    }
    launch(ui, json!({"project_id": project, "card_id": card}));
}

pub(crate) fn launch_custom(ui: Ui, params: Value) {
    launch(ui, params);
}

fn launch(ui: Ui, mut params: Value) {
    if !crate::backend::is_connected() {
        let custom_name = params["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let id = gallery_create_entry(ui, params.clone());
        if let Some(hid) = params["host_id"]
            .as_str()
            .filter(|h| !h.is_empty() && *h != "local")
        {
            ui.snapshot.update(|s| {
                s.entity_hosts.insert(id.clone(), hid.to_owned());
            });
        }
        if let Some(name) = custom_name {
            ui.snapshot.update(|s| {
                if let Some(t) = s.terminals.iter_mut().find(|t| t.id == id) {
                    t.name = Some(name);
                }
            });
        }
        open_shell_in_workbench(ui, id);
        return;
    }
    attach_launch_size(&mut params, ui, false);
    dispatch_then(ui, "terminal.create", params, move |v| {
        if let Some(id) = v["id"].as_str() {
            open_shell_in_workbench(ui, id.to_owned());
        }
    });
}

pub fn close_entry(ui: Ui, id: &str) {
    if id.is_empty() || ui.closing_terminals.with_untracked(|c| c.contains(id)) {
        return;
    }
    let needs_confirm = ui.snapshot.with_untracked(|s| {
        ui.terminal_entries.with_untracked(|rows| {
            rows.iter()
                .find(|e| e.saved.id == id)
                .and_then(|e| e.close_confirm_reason(s))
                .is_some()
        })
    });
    if needs_confirm {
        ui.terminal_close_confirm.set(Some(id.to_owned()));
        return;
    }
    close_entry_confirmed(ui, id);
}

fn mark_entry_finished_in_snapshot(s: &mut Snapshot, id: &str) {
    if let Some(t) = s.terminals.iter_mut().find(|t| t.id == id) {
        if let Some(runtime) = &mut t.runtime {
            runtime.state = "finished".into();
        }
        if let Some(run) = &mut t.agent {
            run.observed = Some(json!({"state": "finished"}));
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OptimisticCloseContext {
    pub id: String,
    pub was_card_tab_for: Option<String>,
}

pub(crate) fn begin_optimistic_close(ui: Ui, id: &str) -> Option<OptimisticCloseContext> {
    if id.is_empty() || ui.closing_terminals.with_untracked(|c| c.contains(id)) {
        return None;
    }
    mark_workbench_shell_dismissed(ui, id);
    ui.terminal_close_confirm.set(None);
    let entry = ui
        .terminal_entries
        .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned());
    if let Some(ref e) = entry
        && let Some(b) = e.binding()
    {
        let core_id = b["core_id"].as_str().unwrap_or("");
        let terminal = b["terminal"].as_str().unwrap_or("");
        if !core_id.is_empty() && !terminal.is_empty() {
            #[cfg(feature = "native-client")]
            canban_terminal::evict_session(core_id, terminal);
        }
    }
    let was_card_tab_for = (ui.page.get_untracked() == "card" && ui.card_tab.get_untracked() == id)
        .then(|| ui.card.get_untracked())
        .filter(|cid| !cid.is_empty());

    batch(|| {
        ui.closing_terminals.update(|c| {
            c.insert(id.to_owned());
        });
        if ui.files.shell_terminal_id.get_untracked() == id {
            ui.files.shell_terminal_id.set(String::new());
        }
        if let Some(ref cid) = was_card_tab_for {
            let recent = ui.terminal_recent.with(|m| m.get(cid).cloned());
            let next = untracked(|| default_card_terminal_for_ui(ui, cid, recent.as_deref()))
                .unwrap_or_default();
            if next.is_empty() {
                ui.card_tab.set(String::new());
            } else {
                select_card_tab(ui, cid, next);
            }
        }
    });

    Some(OptimisticCloseContext {
        id: id.to_owned(),
        was_card_tab_for,
    })
}

pub(crate) fn finish_optimistic_close(
    ui: Ui,
    ctx: &OptimisticCloseContext,
    outcome: Result<Value, String>,
) {
    match outcome {
        Ok(value) if value["state"] == "closed" => {
            batch(|| {
                ui.snapshot.update(|s| {
                    mark_entry_finished_in_snapshot(s, &ctx.id);
                });
                ui.closing_terminals.update(|c| {
                    c.remove(&ctx.id);
                });
            });
        }
        Ok(value) => {
            let msg = crate::presenter::format_incomplete_outcome("terminal.close", &value);
            rollback_optimistic_close(ui, ctx, msg);
        }
        Err(error) => {
            rollback_optimistic_close(ui, ctx, error);
        }
    }
}

fn rollback_optimistic_close(ui: Ui, ctx: &OptimisticCloseContext, message: String) {
    batch(|| {
        ui.closing_terminals.update(|c| {
            c.remove(&ctx.id);
        });
        if let Some(ref cid) = ctx.was_card_tab_for
            && ui.page.get_untracked() == "card"
            && ui.card.get_untracked() == *cid
            && ui.card_tab.get_untracked().is_empty()
        {
            select_card_tab(ui, cid, ctx.id.clone());
        }
        ui.status.set(message.clone());
        ui.operation_error.set(message);
    });
}

pub fn close_entry_confirmed(ui: Ui, id: &str) {
    if id.is_empty() {
        return;
    }
    if !ui.has_rpc_dispatcher() {
        mark_workbench_shell_dismissed(ui, id);
        ui.terminal_close_confirm.set(None);
        ui.snapshot.update(|s| {
            mark_entry_finished_in_snapshot(s, id);
        });
        if ui.files.shell_terminal_id.get_untracked() == id {
            ui.files.shell_terminal_id.set(String::new());
        }
        return;
    }
    let Some(ctx) = begin_optimistic_close(ui, id) else {
        return;
    };
    let rpc_id = ctx.id.clone();
    let request_key = ui.next_request_key();
    let params = json!({"terminal_id": rpc_id, "request_key": request_key});
    ui.spawn(async move {
        if ui.host_hooks.rpc_dispatcher.with(|rpc| rpc.is_some()) {
            let result = ui.call_pane_rpc("terminal.close", params).await;
            finish_optimistic_close(ui, &ctx, result.map_err(|error| format!("{error:#}")));
            return;
        }
        let result = blocking(move || {
            let value = crate::routed_call("terminal.close", params, None)?;
            let snapshot = crate::merged_snapshot().ok();
            Ok::<_, anyhow::Error>((value, snapshot))
        })
        .await;
        match result {
            Ok(Ok((value, snapshot))) => {
                if let Some(s) = snapshot {
                    ui.snapshot_epoch.update(|v| *v += 1);
                    ui.accept_snapshot(s);
                }
                finish_optimistic_close(ui, &ctx, Ok(value));
            }
            Ok(Err(e)) => {
                finish_optimistic_close(ui, &ctx, Err(format!("{e:#}")));
                refresh(ui);
            }
            Err(e) => {
                finish_optimistic_close(ui, &ctx, Err(e.to_string()));
                refresh(ui);
            }
        }
    });
}

#[cfg(target_os = "macos")]
pub(crate) const TAB_KEYS: [(&str, u8); 12] = [
    ("mod+w", 1),
    ("mod+shift+]", 2),
    ("mod+shift+[", 3),
    ("mod+1", 11),
    ("mod+2", 12),
    ("mod+3", 13),
    ("mod+4", 14),
    ("mod+5", 15),
    ("mod+6", 16),
    ("mod+7", 17),
    ("mod+8", 18),
    ("mod+9", 19),
];

#[cfg(not(target_os = "macos"))]
pub(crate) const TAB_KEYS: [(&str, u8); 12] = [
    ("ctrl+shift+w", 1),
    ("ctrl+shift+]", 2),
    ("ctrl+shift+[", 3),
    ("alt+1", 11),
    ("alt+2", 12),
    ("alt+3", 13),
    ("alt+4", 14),
    ("alt+5", 15),
    ("alt+6", 16),
    ("alt+7", 17),
    ("alt+8", 18),
    ("alt+9", 19),
];

pub fn bindings(ui: Ui) {
    use nsh_core::keymap::When;
    effect(move || {
        let on_workbench_shell = ui.files.sidebar_open.get()
            && ui.files.sidebar_focused.get()
            && ui.files.workbench_tab.get() == crate::files::sidebar::WorkbenchTab::Shell;
        let active_side = ui.panes.active.get() == ui.pane_side;
        if !active_side
            || !on_workbench_shell
            || ui.overlays.quick_open.get()
            || ui.terminal_rename.get().is_some()
            || ui.terminal_close_confirm.get().is_some()
            || ui.overlays.worktree_modal.get().is_some()
            || ui.overlays.worktree_promote.get().is_some()
            || ui.overlays.worktree_remove_confirm.get().is_some()
            || ui.overlays.project_archive_confirm.get().is_some()
            || ui.overlays.project_restore_modal.get().is_some()
            || ui.files.has_modal_open()
            || !ui.utility_bar.popup.get().is_empty()
        {
            return;
        }
        for (key, action) in TAB_KEYS {
            on_key_with(
                key,
                KeyOptions {
                    when: When::Always,
                    ..Default::default()
                },
                move |_| {
                    if !crate::files::sidebar::is_shell_focused_untracked(ui) {
                        return;
                    }
                    match action {
                        1 => crate::files::sidebar::close_active_shell(ui),
                        2 => crate::files::sidebar::cycle_shell(ui, true),
                        3 => crate::files::sidebar::cycle_shell(ui, false),
                        n @ 11..=19 => {
                            crate::files::sidebar::select_shell_index(ui, usize::from(n - 11))
                        }
                        _ => {}
                    }
                },
            );
        }
    });
}

pub(crate) fn location_hint(
    snapshot: &Snapshot,
    rows: &[Entry],
    params: &Value,
    terminal: &TerminalEntry,
    host: &str,
) -> Option<TerminalContext> {
    let runtime = terminal.runtime.as_ref()?;
    let inherited = params["inherit_terminal_id"].as_str().and_then(|id| {
        rows.iter()
            .find(|e| e.saved.id == id && e.host_id == host)
            .and_then(|e| e.location.as_ref())
    });
    let explicit_card = params["card_id"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty());
    let explicit_project = params["project_id"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty());
    let inherited_cwd = inherited
        .and_then(|c| c.cwd.as_deref())
        .filter(|s| !s.is_empty());
    let card = if explicit_card {
        params["card_id"]
            .as_str()
            .and_then(|id| snapshot.cards.iter().find(|c| c.id == id))
    } else {
        inherited.and_then(|c| c.card_id.as_deref()).and_then(|id| {
            snapshot
                .cards
                .iter()
                .find(|c| c.id == id && c.archived_at.is_none())
        })
    };
    let project = params["project_id"]
        .as_str()
        .or_else(|| card.map(|c| c.project_id.as_str()))
        .or_else(|| inherited.and_then(|c| c.project_id.as_deref()))
        .and_then(|id| snapshot.projects.iter().find(|p| p.id == id));
    if params["cwd"].as_str().is_none_or(str::is_empty)
        && !params["setup_argv"].is_array()
        && (explicit_card || inherited_cwd.is_none())
        && card.is_some_and(|c| {
            c.active()
                && !c.resolved()
                && c.worktree
                    .as_deref()
                    .is_none_or(|w| !Path::new(w).is_absolute())
        })
    {
        return None;
    }
    let directory = card
        .and_then(|c| c.workspace.as_ref().map(|w| w.directory.as_str()))
        .or_else(|| project.map(|p| p.directory.as_str()));
    let cwd = params["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            (!explicit_card && !explicit_project)
                .then_some(inherited_cwd)
                .flatten()
        })
        .or_else(|| {
            card.and_then(|c| c.worktree.as_deref())
                .filter(|s| !s.is_empty())
        })
        .or(directory)
        .or(inherited_cwd)?;
    if let Some((_, known)) = rows
        .iter()
        .filter(|e| e.listed() && e.host_id == host)
        .filter_map(|e| e.location.as_ref())
        .filter(|c| c.cwd.is_some())
        .filter_map(|c| {
            let root = c.directory_root.as_deref().or(c.cwd.as_deref())?;
            let same = Path::new(cwd) == Path::new(root)
                || c.cwd
                    .as_deref()
                    .is_some_and(|d| Path::new(cwd) == Path::new(d));
            let git = c.branch.is_some() || c.card_id.is_some() || c.worktree_id.is_some();
            (same || (git && Path::new(cwd).starts_with(root))).then_some((root, c))
        })
        .max_by_key(|(root, _)| root.len())
    {
        let mut hint = known.clone();
        hint.terminal_id = terminal.id.clone();
        hint.core_id = runtime.core_id.clone()?;
        hint.terminal = runtime.terminal.clone()?;
        hint.directory_root = known.directory_root.clone().or_else(|| known.cwd.clone());
        hint.cwd = Some(cwd.into());
        return Some(hint);
    }

    let core_id = runtime.core_id.clone()?;
    let terminal_addr = runtime.terminal.clone()?;
    if let Some(wt) = snapshot.worktrees.iter().find(|w| {
        snapshot.host_of(&w.id) == host
            && !w.path.is_empty()
            && Path::new(cwd).starts_with(Path::new(&w.path))
    }) {
        return Some(TerminalContext {
            terminal_id: terminal.id.clone(),
            core_id,
            terminal: terminal_addr,
            cwd: Some(cwd.into()),
            directory_root: Some(wt.path.clone()),
            project_id: Some(wt.project_id.clone()),
            worktree_id: Some(wt.id.clone()),
            branch: Some(wt.branch.clone()),
            ..Default::default()
        });
    }
    if let Some(c) = card
        && snapshot.card_host(&c.id) == host
        && let Some(wt) = c.worktree.as_deref().filter(|w| !w.is_empty())
        && Path::new(cwd).starts_with(Path::new(wt))
    {
        return Some(TerminalContext {
            terminal_id: terminal.id.clone(),
            core_id,
            terminal: terminal_addr,
            cwd: Some(cwd.into()),
            directory_root: Some(wt.into()),
            project_id: Some(c.project_id.clone()),
            card_id: Some(c.id.clone()),
            branch: c.branch.clone(),
            ..Default::default()
        });
    }
    if let Some(proj) = project
        && snapshot.project_host(&proj.id) == host
        && !proj.directory.is_empty()
        && Path::new(cwd).starts_with(Path::new(&proj.directory))
    {
        return Some(TerminalContext {
            terminal_id: terminal.id.clone(),
            core_id,
            terminal: terminal_addr,
            cwd: Some(cwd.into()),
            directory_root: Some(proj.directory.clone()),
            project_id: Some(proj.id.clone()),
            branch: proj.target_branch.clone(),
            ..Default::default()
        });
    }
    None
}

pub fn rename_dialog(ui: Ui) -> impl IntoElement {
    when(
        move || ui.terminal_rename.get().is_some(),
        move || {
            let id = ui.terminal_rename.get_untracked().unwrap();
            let initial = ui
                .terminal_entries
                .with_untracked(|rows| {
                    rows.iter()
                        .find(|e| e.saved.id == id)
                        .and_then(|e| e.saved.name.clone())
                })
                .unwrap_or_default();
            let name = signal(initial);
            let input = element_ref();
            on_key_with(
                "mod+a",
                KeyOptions {
                    when: nsh_core::keymap::When::Always,
                    ..Default::default()
                },
                move |_| input.set_selection(0, name.get_untracked().encode_utf16().count() as u32),
            );
            let error = signal(String::new());
            let close_rename = move || {
                ui.terminal_rename.set(None);
                ui.terminal_focus.update(|n| *n += 1);
            };
            let save = move || {
                let next = name.get_untracked();
                if next.chars().count() > 80 || next.chars().any(char::is_control) {
                    error.set("Use at most 80 printable characters".into());
                    return;
                }
                let trimmed = next.trim();
                let optimistic_name = if !trimmed.is_empty() {
                    Some(trimmed.to_owned())
                } else {
                    ui.snapshot.with_untracked(|s| {
                        s.terminals.iter().find(|t| t.id == id).and_then(|target| {
                            if target.conversation_id.is_none() {
                                let pid = s.terminal_project_id(target).map(str::to_owned);
                                Some(s.next_terminal_label(
                                    pid.as_deref(),
                                    target.agent_engine.as_deref(),
                                    Some(&target.id),
                                ))
                            } else {
                                None
                            }
                        })
                    })
                };
                if !crate::backend::is_connected() {
                    ui.snapshot.update(|s| {
                        if let Some(t) = s.terminals.iter_mut().find(|t| t.id == id) {
                            t.name = optimistic_name;
                        }
                    });
                    close_rename();
                    return;
                }
                if ui.is_entity_pending_untracked(&id) || ui.is_method_pending("terminal.rename") {
                    return;
                }
                let op_id = ui.begin_in_flight(
                    id.clone(),
                    crate::presenter::submission::InFlightMutationKind::TerminalRename {
                        name: optimistic_name,
                    },
                );
                close_rename();
                dispatch_complete(
                    ui,
                    "terminal.rename",
                    json!({"terminal_id": id, "name": next}),
                    move |r| match r {
                        Ok(_) => ui.finish_in_flight(op_id, true, None),
                        Err(e) => ui.finish_in_flight(
                            op_id,
                            false,
                            Some(format!("Failed to rename terminal: {e}")),
                        ),
                    },
                );
            };
            let enter = save.clone();
            nsh_base::dialog()
                .animation(canban_ui_kit::motion::modal)
                .close_on_escape(true)
                .close_on_backdrop_press(true)
                .on_cancel(close_rename)
                .child(
                    view()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .bg(rgba(0x00000055))
                        .child(
                            panel()
                                .w(px(360.))
                                .border_1()
                                .border_color(BORDER)
                                .child(
                                    view()
                                        .flex_row()
                                        .justify_between()
                                        .items_center()
                                        .child(
                                            label("Rename tab").font_weight(FontWeight::SEMIBOLD),
                                        )
                                        .child(chrome_button(
                                            Icon::Close,
                                            "Close rename dialog",
                                            move |_| close_rename(),
                                        )),
                                )
                                .child(
                                    field(name, "Custom name (optional)")
                                        .element_ref(&input)
                                        .on_focus(move || {
                                            input.set_selection(
                                                0,
                                                name.get_untracked().encode_utf16().count() as u32,
                                            )
                                        })
                                        .label("Custom name (optional)")
                                        .auto_focus(true)
                                        .on_submit(move |_: &str| enter()),
                                )
                                .child(muted("Leave empty to restore its automatic title."))
                                .child(muted(move || error.get()))
                                .child(
                                    view()
                                        .flex_row()
                                        .gap_2()
                                        .child(action("Save", Variant::Primary, move |_| save()))
                                        .child(action("Cancel", Variant::Quiet, move |_| {
                                            close_rename()
                                        })),
                                ),
                        ),
                )
        },
    )
}

pub fn close_confirm_dialog(ui: Ui) -> impl IntoElement {
    when(
        move || ui.terminal_close_confirm.get().is_some(),
        move || {
            let id = ui
                .terminal_close_confirm
                .get_untracked()
                .unwrap_or_default();
            let (title, subtitle, reason) = ui.snapshot.with_untracked(|s| {
                let entry = ui
                    .terminal_entries
                    .with_untracked(|rows| rows.iter().find(|e| e.saved.id == id).cloned());
                let title = entry
                    .as_ref()
                    .map(|e| format!("Close {}?", e.title()))
                    .unwrap_or_else(|| "Close terminal?".into());
                let subtitle = entry.as_ref().and_then(|e| {
                    if let Some(card) = &e.card {
                        Some(format!(
                            "{} · #{} {}",
                            e.project_name, card.number, card.title
                        ))
                    } else if e.project_id.is_some() {
                        Some(e.project_name.clone())
                    } else {
                        None
                    }
                });
                let reason = entry
                    .and_then(|e| e.close_confirm_reason(s))
                    .unwrap_or_else(|| "Closing this terminal terminates its live process.".into());
                (title, subtitle, reason)
            });
            let dismiss = move || {
                ui.terminal_close_confirm.set(None);
                ui.terminal_focus.update(|n| *n += 1);
            };
            let confirm_id = id.clone();
            let confirm_id_pending = id.clone();
            let mut body = panel()
                .w(px(420.))
                .max_w(Percentage(0.95))
                .border_1()
                .border_color(BORDER)
                .gap_3()
                .child(
                    view()
                        .flex_row()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            label(title)
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex_1()
                                .min_w(px(0.))
                                .truncate(),
                        )
                        .child(chrome_button(
                            Icon::Close,
                            "Cancel terminal close",
                            move |_| dismiss(),
                        )),
                );
            if let Some(sub) = subtitle {
                body = body.child(muted(sub).w_full().min_w(px(0.)).truncate());
            }
            body = body.child(notice(reason, Tone::Attention)).child(
                view()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(action("Cancel", Variant::Quiet, move |_| dismiss()))
                    .child(
                        action("Close terminal", Variant::Danger, move |_| {
                            close_entry_confirmed(ui, &confirm_id)
                        })
                        .disabled(move || {
                            ui.closing_terminals
                                .with(|c| c.contains(&confirm_id_pending))
                        }),
                    ),
            );
            nsh_base::dialog()
                .animation(canban_ui_kit::motion::modal)
                .close_on_escape(true)
                .close_on_backdrop_press(true)
                .on_cancel(dismiss)
                .child(
                    view()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .bg(rgba(0x00000055))
                        .child(body),
                )
        },
    )
}
