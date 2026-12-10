//! Independent Terminal workspace: split window chrome, numbered tabs and one viewer.
pub(crate) mod creation;
pub mod entries;
pub(crate) mod labels;
pub mod model;
pub mod navigation;
pub(crate) mod tabs;
pub(crate) mod tree;
pub(crate) mod viewer;
pub mod worktrees;
use crate::presenter::*;
use canban_notifications::OverviewRow;
use canban_ui_kit::{tokens::*, *};
pub use entries::{Entry, LiveBindingTarget, entries};
use nsh_core::prelude::*;
use serde_json::json;
pub fn terminal_toolbar(ui: Ui) -> impl IntoElement {
    tabs::header(ui, ui.pane_side == crate::panes::Side::Left)
}

pub(crate) fn host_connect_epoch(ui: Ui, host_id: &str) -> u64 {
    if host_id.is_empty() || host_id == "local" {
        return 0;
    }
    ui.host_connect_epochs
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
    let page = ui.page.get_untracked();
    let exact_match = if for_card_split {
        page == "card" && ui.card_terminal_open.get_untracked()
    } else {
        matches!(page.as_str(), "terminals" | "terminal")
            && !(ui.narrow.get_untracked() && ui.terminal_sidebar.get_untracked())
    };
    #[cfg(feature = "native-client")]
    if exact_match && let Some(sz) = canban_terminal::last_viewport_size() {
        return Some(sz);
    }
    #[cfg(not(feature = "native-client"))]
    let _ = exact_match;
    let font_size = ui.utility.with_untracked(|v| {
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

pub(crate) fn attach_launch_size(params: &mut serde_json::Value, ui: Ui, for_card_split: bool) {
    if params.get("size").is_none()
        && let Some((cols, rows)) = launch_terminal_size(ui, for_card_split)
    {
        params["size"] = json!({ "cols": cols, "rows": rows });
    }
}

/// Finished/archived entries retain Card history but never leave stale tabs in Terminals.
pub fn watch(ui: Ui) {
    navigation::watch(ui);
    effect(move || {
        let terminal = if ui.page.get() == "terminals" {
            ui.terminal_selection.get()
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
                    crate::routed_call("terminal.context", json!({"terminal_id":terminal}), None)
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
    let prev_entries = signal(Vec::<Entry>::new());
    effect(move || {
        if crate::backend::is_connected() && !ui.snapshot_ready.get() {
            return;
        }
        let ids = listed.get();
        let current_rows = ui.terminal_entries.get();
        // Adoption changes the product entry ID while the original PTY stays live.
        // Follow that exact runtime before ordinary close/fallback navigation runs.
        let previous = prev_entries.get_untracked();
        let promoted = |id: &str| {
            let binding = previous.iter().find(|e| e.saved.id == id)?.binding()?;
            current_rows
                .iter()
                .find(|e| {
                    e.saved.id != id
                        && e.listed()
                        && e.binding().is_some_and(|b| {
                            b["core_id"] == binding["core_id"]
                                && b["terminal"] == binding["terminal"]
                        })
                })
                .map(|e| e.saved.id.clone())
        };
        let selected = ui.terminal_selection.get_untracked();
        if !ids.contains(&selected)
            && let Some(next) = promoted(&selected)
        {
            batch(|| {
                ui.terminal_tabs.update(|tabs| {
                    for tab in tabs.iter_mut() {
                        if *tab == selected {
                            *tab = next.clone();
                        }
                    }
                    tabs.dedup();
                });
                ui.terminal_selection.set(next);
            });
        }
        let active_card_tab = ui.card_tab.get();
        if !ids.contains(&active_card_tab)
            && let Some(next) = promoted(&active_card_tab)
        {
            select_card_tab(ui, &ui.card.get_untracked(), next);
        }
        if let Some(confirm_id) = ui.terminal_close_confirm.get_untracked()
            && !ids.contains(&confirm_id)
        {
            ui.terminal_close_confirm.set(None);
        }
        if !active_card_tab.is_empty() && !ids.contains(&active_card_tab) {
            let cid = ui.card.get_untracked();
            let recent = ui.terminal_recent.with(|m| m.get(&cid).cloned());
            let next = untracked(|| default_card_terminal_for_ui(ui, &cid, recent.as_deref()))
                .unwrap_or_default();
            if next.is_empty() {
                ui.card_tab.set(String::new());
                if !ui.is_method_pending("terminal.create") && !ui.is_method_pending("agent.open") {
                    ui.card_terminal_open.set(false);
                    ui.card_terminal_focused.set(false);
                }
            } else {
                select_card_tab(ui, &cid, next);
            }
        }
        let tabs = ui.terminal_tabs.get();
        let kept: Vec<_> = tabs.iter().filter(|id| ids.contains(id)).cloned().collect();
        let selected = ui.terminal_selection.get_untracked();
        let selected_gone = !selected.is_empty() && !ids.contains(&selected);
        if tabs != kept || selected_gone {
            let fallback = if selected_gone {
                let s = ui.snapshot.get_untracked();
                let closing = ui.closing_terminals.get_untracked();
                let mut combined = prev_entries.get_untracked();
                for r in &current_rows {
                    if let Some(existing) = combined.iter_mut().find(|e| e.saved.id == r.saved.id) {
                        let prev_location = existing.location.clone();
                        let prev_project_id = existing.project_id.clone();
                        let prev_project_name = existing.project_name.clone();
                        *existing = r.clone();
                        // When a terminal exits naturally, AppServer clears its `terminal_contexts`.
                        // Preserve its last known location/project so close-fallback still resolves
                        // same-worktree -> same-project -> same-host accurately.
                        if !r.listed() && existing.location.is_none() && prev_location.is_some() {
                            existing.location = prev_location;
                            if existing.project_id.is_none() {
                                existing.project_id = prev_project_id;
                                existing.project_name = prev_project_name;
                            }
                        }
                    } else {
                        combined.push(r.clone());
                    }
                }
                fallback_after_close(&s, &combined, &closing, &selected)
                    .filter(|nid| ids.contains(nid))
                    .unwrap_or_default()
            } else {
                selected.clone()
            };
            batch(move || {
                ui.terminal_tabs.set(kept);
                if selected_gone {
                    ui.terminal_selection.set(fallback.clone());
                    if !fallback.is_empty() {
                        ui.terminal_tabs.update(|ts| {
                            if !ts.contains(&fallback) {
                                ts.push(fallback.clone());
                            }
                        });
                        if let Some(pid) = ui.snapshot.with_untracked(|s| {
                            ui.terminal_entries.with_untracked(|rows| {
                                rows.iter()
                                    .find(|e| e.saved.id == fallback)
                                    .and_then(|e| worktrees::entry_scope(s, e).project_id(s))
                            })
                        }) {
                            ui.project.set(pid);
                        }
                    }
                    ui.terminal_card_context.set(String::new());
                    ui.terminal_details.set(false);
                    crate::navigation::replace(ui);
                }
            });
        }
        prev_entries.set(current_rows);
    });
}
pub fn selected(ui: Ui) -> Option<OverviewRow> {
    let sel = ui.terminal_selection.get();
    ui.overview_rows.with(|rows| {
        rows.iter()
            .find(|r| r.id == sel && r.terminal.is_some())
            .cloned()
    })
}
pub fn current(ui: Ui) -> Option<Entry> {
    let sel = ui.terminal_selection.get();
    if sel.is_empty() || ui.closing_terminals.with(|c| c.contains(&sel)) {
        return None;
    }
    ui.terminal_entries
        .with(|rows| rows.iter().find(|r| r.saved.id == sel).cloned())
}

/// Live Terminals belonging to the same `WorktreeScope` as `current(ui)`, in creation order.
pub fn scope_tabs(ui: Ui) -> Vec<Entry> {
    let Some(cur) = current(ui) else {
        return Vec::new();
    };
    {
        let target_scope = worktrees::location_key(&cur);
        ui.closing_terminals.with(|closing| {
            ui.terminal_entries.with(|rows| {
                rows.iter()
                    .filter(|e| {
                        e.listed()
                            && !closing.contains(&e.saved.id)
                            && !ui.terminal_in_other_pane(&e.saved.id)
                            && worktrees::location_key(e) == target_scope
                    })
                    .cloned()
                    .collect()
            })
        })
    }
}

/// Pure fallback resolution when closing or exiting a live Terminal:
/// 1. Previous live Terminal in the same `WorktreeScope` (or next if none precedes it);
/// 2. Previous live Terminal in the same Project in tree order (or next if none precedes it);
/// 3. Previous live Terminal on the same Host / Machine in sidebar tree order (or next if none precedes it);
/// 4. Previous live Terminal globally in sidebar tree order (or next if none precedes it).
pub fn fallback_after_close(
    s: &canban_types::Snapshot,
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

    // 1. Same worktree / directory scope.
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

    // 2. Same Project (only when the closed terminal belongs to a Project).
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

    // 3. Same Host / Machine in sidebar tree order (Projects on host -> Other on host -> remaining).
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

    // 4. Global cross-host sidebar tree order.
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
pub fn restore_selection(ui: Ui) {
    if !ui.terminal_selection.get_untracked().is_empty() {
        return;
    }
    let entry = ui.closing_terminals.with_untracked(|closing| {
        ui.terminal_entries.with_untracked(|rows| {
            ui.terminal_tabs
                .with_untracked(|ts| {
                    ts.last()
                        .and_then(|id| rows.iter().find(|e| &e.saved.id == id))
                        .cloned()
                })
                .filter(|e| {
                    e.listed()
                        && !closing.contains(&e.saved.id)
                        && !ui.terminal_in_other_pane(&e.saved.id)
                })
                .or_else(|| {
                    rows.iter()
                        .find(|e| {
                            e.listed()
                                && !closing.contains(&e.saved.id)
                                && !ui.terminal_in_other_pane(&e.saved.id)
                        })
                        .cloned()
                })
        })
    });
    if let Some(entry) = entry {
        ui.claim_terminal(&entry.saved.id);
        ui.terminal_selection.set(entry.saved.id.clone());
        ui.terminal_tabs.update(|tabs| {
            if !tabs.contains(&entry.saved.id) {
                tabs.push(entry.saved.id.clone());
            }
        });
    }
}
pub fn reveal(ui: Ui, id: &str) {
    reveal_group(ui, id);
    if ui.narrow.get_untracked() {
        ui.terminal_sidebar.set(false);
    }
}
pub(crate) fn reveal_project(ui: Ui, id: &str) {
    let pid = ui.snapshot.with_untracked(|s| {
        ui.terminal_entries.with_untracked(|rows| {
            rows.iter()
                .find(|r| r.saved.id == id)
                .and_then(|row| worktrees::entry_scope(s, row).project_id(s))
        })
    });
    if let Some(pid) = pid {
        ui.terminal_folds.update(|folds| {
            folds.remove(&tree::project_fold_key(&pid));
        });
    }
    if ui.narrow.get_untracked() {
        ui.terminal_sidebar.set(false);
    }
}
pub fn reveal_group(ui: Ui, id: &str) {
    let keys = ui.snapshot.with_untracked(|s| {
        ui.terminal_entries.with_untracked(|rows| {
            rows.iter().find(|r| r.saved.id == id).map(|row| {
                (
                    worktrees::entry_scope(s, row).project_id(s),
                    worktrees::location_key(row),
                )
            })
        })
    });
    if let Some((pid, loc)) = keys {
        ui.terminal_folds.update(|folds| {
            if let Some(pid) = pid {
                folds.remove(&tree::project_fold_key(&pid));
            }
            folds.remove(&tree::scope_fold_key(&loc));
        });
    }
}
pub(crate) fn is_card_live_entry(e: &Entry, card_id: &str) -> bool {
    e.card.as_ref().is_some_and(|c| c.id == card_id)
        && e.listed()
        && (e.agent.is_none()
            || e.binding().is_some()
            || matches!(e.status().as_str(), "queued" | "starting"))
}

pub fn card_live_entries(snapshot: &canban_types::Snapshot, card_id: &str) -> Vec<Entry> {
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
    // Prefer an actively working/waiting/blocked Agent tab (e.g., `@reviewer` running in Review)
    // over idle or shell tabs when no recent tab is active.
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

/// Resolve the active Terminal/Agent tab for a Card: prefer the Card's last-selected
/// live entry when still active, otherwise an actively running Agent tab, else `live.first()`.
pub fn default_card_terminal(
    snapshot: &canban_types::Snapshot,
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

fn gallery_create_entry(ui: Ui, params: serde_json::Value) -> String {
    let project_id = params["project_id"].as_str().map(str::to_owned);
    let card_id = params["card_id"].as_str().map(str::to_owned);
    let agent = params["agent"] == true;
    let inherit = params["inherit_terminal_id"].as_str().is_some();
    let prefix = if agent {
        "gallery-agent"
    } else {
        "gallery-shell"
    };
    let id = format!("{prefix}-{}", canban_types::id());
    let agent_engine = agent.then(|| {
        let def = ui.default_agent.get_untracked();
        let project = project_id.as_deref().and_then(|pid| {
            ui.snapshot
                .with_untracked(|s| s.projects.iter().find(|p| p.id == pid).cloned())
        });
        ui.profiles
            .with_untracked(|ps| {
                ps.iter()
                    .find(|p| p.id == def)
                    .or_else(|| ps.first())
                    .map(|p| {
                        let (_, _, _) = crate::profiles::effective_provider(p, project.as_ref());
                        project
                            .as_ref()
                            .filter(|_| p.is_identity())
                            .and_then(|proj| {
                                proj.agent_overrides
                                    .get(&p.id)
                                    .and_then(|ov| ov.normalized().agent)
                            })
                            .or_else(|| p.preset.clone())
                            .unwrap_or_else(|| p.command_name())
                    })
            })
            .unwrap_or_else(|| "codex".into())
    });
    let inherited = inherit.then(|| untracked(|| current(ui))).flatten();
    let origin_card = card_id.clone().or_else(|| {
        inherited
            .as_ref()
            .filter(|e| e.agent.is_none())
            .and_then(|e| e.saved.origin_card_id.clone())
    });
    let origin_project = project_id
        .clone()
        .or_else(|| {
            origin_card.as_deref().and_then(|cid| {
                ui.snapshot.with_untracked(|s| {
                    s.cards
                        .iter()
                        .find(|c| c.id == cid)
                        .map(|c| c.project_id.clone())
                })
            })
        })
        .or_else(|| inherited.as_ref().and_then(|e| e.project_id.clone()));
    let resolved_name = ui.snapshot.with_untracked(|s| {
        s.next_terminal_label(origin_project.as_deref(), agent_engine.as_deref(), None)
    });
    let saved = canban_types::TerminalEntry {
        id: id.clone(),
        conversation_id: None,
        number: ui
            .snapshot
            .with_untracked(|s| s.terminals.iter().map(|t| t.number).max().unwrap_or(8))
            + 1,
        name: Some(resolved_name),
        origin_card_id: origin_card,
        agent_engine,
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
            .with_untracked(|rows| creation::location_hint(s, rows, &params, &saved, host))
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

/// Open or resume an interactive Agent session on a Card (defaults to `card.assignee`).
pub fn open_card_agent(ui: Ui, card_id: &str, profile_id: Option<&str>) {
    let Some(card) = ui
        .snapshot
        .with_untracked(|s| s.cards.iter().find(|c| c.id == card_id).cloned())
    else {
        return;
    };
    if card.archived_at.is_some() {
        ui.operation_error
            .set("Restore this Card before opening an Agent.".into());
        return;
    }
    let requested = profile_id
        .map(str::trim)
        .map(|s| s.trim_start_matches('@'))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| card.assignee.clone());
    let Some(target_profile) = requested else {
        create_in_card(ui, card.project_id, card.id, false);
        return;
    };
    let source_page = ui.page.get_untracked();
    let in_card_workspace = source_page != "terminals";
    if !crate::backend::is_connected() {
        if in_card_workspace {
            if source_page != "card" || ui.card.get_untracked() != card.id {
                ui.open_card(card.id.clone());
            }
            ui.card_terminal_open.set(true);
            ui.card_terminal_focused.set(true);
        }
        let id = gallery_create_entry(
            ui,
            json!({"project_id":card.project_id,"card_id":card.id,"agent":true}),
        );
        if ui.page.get_untracked() == "card" && ui.card.get_untracked() == card.id {
            select_card_tab(ui, &card.id, id);
            ui.card_terminal_open.set(true);
            ui.card_terminal_focused.set(true);
        } else {
            ui.open_terminal(id);
        }
        return;
    }
    let mut params = json!({"card_id": card.id, "profile_id": target_profile});
    attach_launch_size(&mut params, ui, in_card_workspace);
    let target_card = card.id;
    dispatch_then(ui, "agent.open", params, move |v| {
        if crate::sessions::handle_routed_to_bot(ui, &v) {
            return;
        }
        let Some(id) = v["terminal_id"].as_str().map(str::to_owned) else {
            return;
        };
        if ui.page.get_untracked() == "card" && ui.card.get_untracked() == target_card {
            select_card_tab(ui, &target_card, id);
            ui.card_terminal_open.set(false);
            ui.card_terminal_focused.set(false);
            crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
        } else if source_page == "terminals" {
            ui.open_terminal(id);
        }
    });
}

/// Open the Card's side-by-side terminal split directly (selecting the active tab,
/// opening the assigned Agent session when unassigned/idle, or spawning a shell).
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
        select_card_tab(ui, &card.id, id);
        ui.card_terminal_open.set(true);
        ui.card_terminal_focused.set(true);
        ui.terminal_focus.update(|v| *v += 1);
        return;
    }
    if card.archived_at.is_some() {
        ui.operation_error
            .set("Restore this Card before opening a new terminal.".into());
        return;
    }
    if card.assignee.is_some() {
        open_card_agent(ui, &card.id, None);
    } else {
        create_in_card(ui, card.project_id, card.id, false);
    }
}

/// Spawn a new Shell Terminal (`agent == false`) or clean ephemeral CLI Agent (`agent == true`) on a Card.
pub fn create_in_card(ui: Ui, project_id: String, card_id: String, agent: bool) {
    let archived = ui.snapshot.with_untracked(|s| {
        s.cards
            .iter()
            .any(|c| c.id == card_id && c.archived_at.is_some())
    });
    if archived {
        ui.operation_error.set(if agent {
            "Restore this Card before opening an Agent.".into()
        } else {
            "Restore this Card before opening a new terminal.".into()
        });
        return;
    }
    let source_page = ui.page.get_untracked();
    let in_card_workspace = source_page != "terminals";
    if in_card_workspace {
        if source_page != "card" || ui.card.get_untracked() != card_id {
            ui.open_card(card_id.clone());
        }
        ui.card_terminal_open.set(true);
        ui.card_terminal_focused.set(true);
    }
    if !crate::backend::is_connected() {
        let id = gallery_create_entry(
            ui,
            json!({"project_id":project_id,"card_id":card_id,"agent":agent}),
        );
        if !agent {
            ui.files.shell_terminal_id.set(id.clone());
        }
        if ui.page.get_untracked() == "card" && ui.card.get_untracked() == card_id {
            select_card_tab(ui, &card_id, id);
            ui.card_terminal_open.set(false);
            ui.card_terminal_focused.set(false);
            crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
        } else {
            ui.open_terminal(id);
        }
        return;
    }
    let mut params = json!({"project_id": project_id, "card_id": card_id});
    if agent {
        params["agent"] = json!(true);
    }
    attach_launch_size(&mut params, ui, in_card_workspace);
    let target_card = card_id;
    dispatch_then(ui, "terminal.create", params, move |v| {
        let Some(id) = v["id"].as_str().map(str::to_owned) else {
            return;
        };
        if !agent {
            ui.files.shell_terminal_id.set(id.clone());
        }
        if ui.page.get_untracked() == "card" && ui.card.get_untracked() == target_card {
            select_card_tab(ui, &target_card, id);
            ui.card_terminal_open.set(false);
            ui.card_terminal_focused.set(false);
            crate::files::sidebar::open_tab(ui, crate::files::sidebar::WorkbenchTab::Shell);
        } else if source_page == "terminals" {
            ui.open_terminal(id);
        }
    });
}

/// Open Card terminal from global/menu surfaces without intermediate prompts.
pub fn open_card(ui: Ui, card_id: &str) {
    navigation::open_card(ui, card_id);
}

pub fn card_context(ui: Ui) -> Option<canban_types::Card> {
    if let Some(entry) = current(ui) {
        return entry.card;
    }
    let card = ui.terminal_card_context.get();
    ui.snapshot
        .with(|s| s.cards.iter().find(|c| c.id == card).cloned())
}

/// Launch a clean ephemeral interactive CLI Agent in the current terminal/card context (never Resume).
pub fn open_ephemeral_agent(ui: Ui) {
    if let Some(card) = card_context(ui).filter(|c| c.archived_at.is_none()) {
        create_in_card(ui, card.project_id, card.id, true);
        return;
    }
    let selected = ui.terminal_selection.get_untracked();
    let mut params = json!({"agent": true});
    if !selected.is_empty() {
        params["inherit_terminal_id"] = json!(selected);
    } else if !ui.project.get_untracked().is_empty() {
        params["project_id"] = json!(ui.project.get_untracked());
    }
    launch(ui, params);
}

pub fn open_request(ui: Ui, request_id: &str) {
    navigation::open_request(ui, request_id);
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
    launch(ui, json!({"project_id":project,"card_id":card}));
}
pub(crate) fn launch_custom(ui: Ui, params: serde_json::Value) {
    launch(ui, params);
}

fn launch(ui: Ui, mut params: serde_json::Value) {
    let source = ui.location();
    let selection = ui.terminal_selection.get_untracked();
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
        ui.open_terminal(id);
        return;
    }
    attach_launch_size(&mut params, ui, ui.page.get_untracked() == "card");
    dispatch_then(ui, "terminal.create", params, move |v| {
        if ui.location() == source
            && let Some(id) = v["id"].as_str()
        {
            if ui.page.get_untracked() == "card" && !ui.card.get_untracked().is_empty() {
                ui.open_card_with_terminal(ui.card.get_untracked(), Some(id.into()));
            } else if ui.terminal_selection.get_untracked() == selection {
                ui.open_terminal(id.into());
            }
        }
    });
}

/// In-page `+` and `⌘T` while already on `Terminals`: inherits the current `WorktreeScope`,
/// or falls back to the active project's root directory when no Terminal is selected.
pub fn new_tab(ui: Ui) {
    if let Some(cur) = untracked(|| current(ui)) {
        launch(ui, json!({ "inherit_terminal_id": cur.saved.id }));
        return;
    }
    let pid = ui.project.get_untracked();
    if !pid.is_empty() {
        launch(ui, json!({ "project_id": pid }));
    } else {
        launch(ui, json!({}));
    }
}

/// Global New Terminal (`⌘T` / `new-terminal` outside `Terminals`): opens a fresh shell in the
/// active project's root (`ProjectRoot`) without inheriting any previous sub-worktree session.
pub fn open_global(ui: Ui) {
    let return_to = ui.location();
    let pid = ui.project.get_untracked();
    let target_project = if !pid.is_empty() {
        Some(pid)
    } else {
        ui.snapshot
            .with_untracked(|s| s.projects.first().map(|p| p.id.clone()))
    };
    if !crate::backend::is_connected() {
        if let Some(ref p) = target_project {
            ui.project.set(p.clone());
        }
        let id = gallery_create_entry(ui, json!({"project_id":target_project}));
        ui.open_terminal(id);
        ui.terminal_focus.update(|v| *v += 1);
        return;
    }
    if let Some(ref p) = target_project {
        ui.project.set(p.clone());
    }
    ui.navigate("terminals");
    let selection = ui.terminal_selection.get_untracked();
    let intermediate = ui.location();
    let mut params = match target_project {
        Some(p) => json!({ "project_id": p }),
        None => json!({}),
    };
    attach_launch_size(&mut params, ui, false);
    dispatch_then(ui, "terminal.create", params, move |v| {
        if ui.location() == intermediate
            && let Some(id) = v["id"].as_str()
            && ui.terminal_selection.get_untracked() == selection
        {
            ui.history.update(|history| {
                history.visit(intermediate.clone());
                history.entries[history.index] = return_to.clone();
                if history.index > 0 && history.entries[history.index - 1] == return_to {
                    history.entries.remove(history.index);
                    history.index -= 1;
                }
            });
            ui.open_terminal(id.into());
        }
    });
}

pub fn machine_menu(ui: Ui) {
    use nsh_core::element::desktop::{MenuItem, popup_menu};
    ui.spawn(async move {
        let mut items = vec![
            MenuItem::new(format!(
                "New Terminal in Current Worktree · {}",
                crate::commands::shortcuts::NEW_TERMINAL_DISPLAY
            ))
            .on_select(move || new_tab(ui)),
        ];
        let active_pid = {
            let pid = ui.project.get_untracked();
            if !pid.is_empty() {
                Some(pid)
            } else {
                ui.snapshot
                    .with_untracked(|s| s.projects.first().map(|p| p.id.clone()))
            }
        };
        if let Some(pid) = active_pid.clone() {
            let proj_name = ui
                .snapshot
                .with_untracked(|s| {
                    s.projects
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| s.project_display_name(&p.id))
                })
                .unwrap_or_else(|| "Project".into());
            let pid_root = pid.clone();
            items.push(
                MenuItem::new(format!("New Terminal in {proj_name} Root"))
                    .on_select(move || create(ui, pid_root.clone(), None)),
            );
            let pid_wt = pid.clone();
            items.push(
                MenuItem::new("New Managed Branch Worktree…")
                    .on_select(move || ui.worktree_modal.set(Some(pid_wt.clone()))),
            );
            let worktrees: Vec<_> = ui.snapshot.with_untracked(|s| {
                s.worktrees
                    .iter()
                    .filter(|w| w.project_id == pid)
                    .cloned()
                    .collect()
            });
            if !worktrees.is_empty() {
                items.push(MenuItem::separator());
                for wt in worktrees {
                    let wt_open = wt.clone();
                    items.push(
                        MenuItem::new(format!("Open Shell in ⎇ {}", wt.branch))
                            .on_select(move || worktrees::open_shell(ui, &wt_open)),
                    );
                }
            }
        }
        items.push(MenuItem::separator());
        for h in crate::hosts::effective_hosts(ui) {
            if h.is_local {
                items.push(
                    MenuItem::new(format!(
                        "New Terminal ($HOME · {})",
                        crate::platform::LOCAL_HOST_NAME
                    ))
                    .on_select(move || launch(ui, json!({ "host_id": "local" }))),
                );
            } else {
                let hid = h.id.clone();
                let offline = !h.is_connected();
                let label = if offline {
                    format!("New Terminal ($HOME · {} · offline)", h.name)
                } else {
                    format!("New Terminal ($HOME · {})", h.name)
                };
                items.push(
                    MenuItem::new(label)
                        .disabled(offline)
                        .on_select(move || launch(ui, json!({ "host_id": hid }))),
                );
            }
        }
        items.push(MenuItem::separator());
        items.push(
            MenuItem::new("Connect Machine…")
                .on_select(move || crate::hosts::open_connect_modal(ui)),
        );
        popup_menu(items).await;
    });
}
pub fn reopen(ui: Ui, id: String) {
    if let Some((project, profile)) = ui.snapshot.with_untracked(|s| {
        s.configuration_sessions
            .iter()
            .find(|c| c.id == id)
            .map(|c| (c.project_id.clone(), c.profile_id.clone()))
    }) {
        let mut params = json!({
            "project_id": project,
            "profile_id": profile,
            "auto_fresh": true,
        });
        attach_launch_size(&mut params, ui, false);
        dispatch_complete(ui, "configuration.open", params, move |result| {
            if let Ok(value) = result
                && let Some(tid) = value["terminal_id"].as_str()
            {
                ui.open_terminal(tid.into());
            }
        });
        return;
    }

    launch(ui, json!({"inherit_terminal_id":id}));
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

fn mark_entry_finished_in_snapshot(s: &mut canban_types::Snapshot, id: &str) {
    if let Some(t) = s.terminals.iter_mut().find(|t| t.id == id) {
        if let Some(runtime) = &mut t.runtime {
            runtime.state = "finished".into();
        }
        if let Some(run) = &mut t.agent {
            run.observed = Some(json!({"state":"finished"}));
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OptimisticCloseContext {
    pub id: String,
    host_id: String,
    pub prev_tab_index: Option<usize>,
    pub was_selected_tab: bool,
    pub fallback_tab: Option<String>,
    pub was_card_tab_for: Option<String>,
}

pub(crate) fn begin_optimistic_close(ui: Ui, id: &str) -> Option<OptimisticCloseContext> {
    if id.is_empty() || ui.closing_terminals.with_untracked(|c| c.contains(id)) {
        return None;
    }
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
    let prev_tab_index = ui
        .terminal_tabs
        .with_untracked(|tabs| tabs.iter().position(|t| t == id));
    let was_selected_tab = ui.terminal_selection.get_untracked() == id;
    let was_card_tab_for = (ui.page.get_untracked() == "card" && ui.card_tab.get_untracked() == id)
        .then(|| ui.card.get_untracked())
        .filter(|cid| !cid.is_empty());

    let fallback = was_selected_tab
        .then(|| {
            let s = ui.snapshot.get_untracked();
            let closing = ui.closing_terminals.get_untracked();
            ui.terminal_entries
                .with_untracked(|rows| fallback_after_close(&s, rows, &closing, id))
        })
        .flatten();

    batch(|| {
        ui.closing_terminals.update(|c| {
            c.insert(id.to_owned());
        });
        apply_tab_removal(ui, id, fallback.clone());
        if let Some(ref cid) = was_card_tab_for {
            let recent = ui.terminal_recent.with(|m| m.get(cid).cloned());
            let next = untracked(|| default_card_terminal_for_ui(ui, cid, recent.as_deref()))
                .unwrap_or_default();
            if next.is_empty() {
                ui.card_tab.set(String::new());
                if !ui.is_method_pending("terminal.create") && !ui.is_method_pending("agent.open") {
                    ui.card_terminal_open.set(false);
                    ui.card_terminal_focused.set(false);
                }
            } else {
                select_card_tab(ui, cid, next);
            }
        }
    });

    Some(OptimisticCloseContext {
        id: id.to_owned(),
        host_id: entry.map_or_else(
            || {
                ui.snapshot
                    .with_untracked(|s| s.terminal_host(id).to_owned())
            },
            |entry| entry.host_id,
        ),
        prev_tab_index,
        was_selected_tab,
        fallback_tab: fallback,
        was_card_tab_for,
    })
}

pub(crate) fn finish_optimistic_close(
    ui: Ui,
    ctx: &OptimisticCloseContext,
    outcome: Result<serde_json::Value, String>,
) {
    match outcome {
        Ok(value) if value["state"] == "closed" => {
            batch(|| {
                ui.saved_outputs.update(|outputs| {
                    outputs.remove(&(ctx.host_id.clone(), ctx.id.clone()));
                });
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
        if let Some(idx) = ctx.prev_tab_index {
            ui.terminal_tabs.update(|tabs| {
                if !tabs.contains(&ctx.id) {
                    let insert_at = idx.min(tabs.len());
                    tabs.insert(insert_at, ctx.id.clone());
                }
            });
        }
        if ctx.was_selected_tab {
            let cur_sel = ui.terminal_selection.get_untracked();
            if cur_sel.is_empty() || ctx.fallback_tab.as_deref() == Some(cur_sel.as_str()) {
                ui.terminal_selection.set(ctx.id.clone());
            }
        }
        if let Some(ref cid) = ctx.was_card_tab_for
            && ui.page.get_untracked() == "card"
            && ui.card.get_untracked() == *cid
            && ui.card_tab.get_untracked().is_empty()
        {
            select_card_tab(ui, cid, ctx.id.clone());
            ui.card_terminal_open.set(true);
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
        // A static Gallery has no runtime; simulate the same closed outcome.
        ui.terminal_close_confirm.set(None);
        let was_selected = ui.terminal_selection.get_untracked() == id;
        let fallback = was_selected
            .then(|| {
                let s = ui.snapshot.get_untracked();
                let closing = ui.closing_terminals.get_untracked();
                ui.terminal_entries
                    .with_untracked(|rows| fallback_after_close(&s, rows, &closing, id))
            })
            .flatten();
        ui.snapshot.update(|s| {
            mark_entry_finished_in_snapshot(s, id);
        });
        apply_tab_removal(ui, id, fallback);
        return;
    }
    let Some(ctx) = begin_optimistic_close(ui, id) else {
        return;
    };
    let rpc_id = ctx.id.clone();
    let request_key = ui.next_request_key();
    let params = json!({"terminal_id": rpc_id, "request_key": request_key});
    ui.spawn(async move {
        if ui.rpc_dispatcher.with(|rpc| rpc.is_some()) {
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

pub fn close_tab(ui: Ui, id: &str) {
    if id.is_empty() {
        return;
    }
    let can_close = ui
        .terminal_tabs
        .with_untracked(|tabs| tabs.iter().any(|t| t == id))
        || ui
            .terminal_entries
            .with_untracked(|rows| rows.iter().any(|e| e.saved.id == id && e.listed()));
    if !can_close {
        return;
    }
    close_entry(ui, id);
}

fn apply_tab_removal(ui: Ui, id: &str, fallback: Option<String>) {
    ui.terminal_focus.update(|v| *v += 1);
    let mut tabs = ui.terminal_tabs.get_untracked();
    if let Some(i) = tabs.iter().position(|t| t == id) {
        tabs.remove(i);
    }
    if ui.terminal_selection.get_untracked() == id {
        let next = fallback.unwrap_or_default();
        if !next.is_empty() && !tabs.contains(&next) {
            tabs.push(next.clone());
        }
        ui.terminal_tabs.set(tabs);
        if !next.is_empty()
            && let Some((card_id, scope_key, pid)) = ui.snapshot.with_untracked(|s| {
                ui.terminal_entries.with_untracked(|rows| {
                    rows.iter().find(|e| e.saved.id == next).map(|e| {
                        let scope = worktrees::entry_scope(s, e);
                        (
                            e.card.as_ref().map(|c| c.id.clone()),
                            scope.recent_key(),
                            scope.project_id(s),
                        )
                    })
                })
            })
        {
            ui.terminal_recent.with(|recent| {
                if let Some(cid) = card_id {
                    recent.insert(cid, next.clone());
                }
                recent.insert(scope_key, next.clone());
            });
            if let Some(pid) = pid {
                ui.project.set(pid);
            }
        }
        ui.terminal_selection.set(next);
        ui.terminal_details.set(false);
        if ui.narrow.get_untracked() && ui.terminal_selection.get_untracked().is_empty() {
            ui.terminal_sidebar.set(true);
        }
    } else {
        ui.terminal_tabs.set(tabs);
    }
}

pub fn cycle(ui: Ui, forward: bool) {
    if crate::files::sidebar::is_shell_focused_untracked(ui) {
        crate::files::sidebar::cycle_shell(ui, forward);
        return;
    }
    if ui.page.get_untracked() == "card"
        && ui.card_terminal_open.get_untracked()
        && let Some(c) = ui.current_card()
    {
        let slots: Vec<_> = untracked(|| card_live_entries_for_ui(ui, &c.id))
            .into_iter()
            .map(|e| e.saved.id)
            .collect();
        if slots.is_empty() {
            return;
        }
        let cur = ui.card_tab.get_untracked();
        let old = slots.iter().position(|s| *s == cur).unwrap_or(0);
        let next = if forward {
            (old + 1) % slots.len()
        } else {
            (old + slots.len() - 1) % slots.len()
        };
        select_card_tab(ui, &c.id, slots[next].clone());
        return;
    }
    let tabs: Vec<String> = untracked(|| scope_tabs(ui))
        .into_iter()
        .map(|e| e.saved.id)
        .collect();
    if tabs.is_empty() {
        return;
    }
    let old = tabs
        .iter()
        .position(|t| *t == ui.terminal_selection.get_untracked())
        .unwrap_or(0);
    let next = if forward {
        (old + 1) % tabs.len()
    } else {
        (old + tabs.len() - 1) % tabs.len()
    };
    ui.select_terminal_in_scope(tabs[next].clone());
}
pub fn select_tab_index(ui: Ui, index: usize) {
    if crate::files::sidebar::is_shell_focused_untracked(ui) {
        crate::files::sidebar::select_shell_index(ui, index);
        return;
    }
    if ui.page.get_untracked() == "card"
        && ui.card_terminal_open.get_untracked()
        && let Some(c) = ui.current_card()
    {
        let slots: Vec<_> = untracked(|| card_live_entries_for_ui(ui, &c.id))
            .into_iter()
            .map(|e| e.saved.id)
            .collect();
        if let Some(target) = slots.get(index) {
            select_card_tab(ui, &c.id, target.clone());
        }
        return;
    }
    let tabs: Vec<String> = untracked(|| scope_tabs(ui))
        .into_iter()
        .map(|e| e.saved.id)
        .collect();
    if let Some(target) = tabs.get(index) {
        ui.select_terminal_in_scope(target.clone());
    }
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
        let on_terminals = ui.page.get() == "terminals";
        let on_card_terminal = ui.page.get() == "card" && ui.card_terminal_open.get();
        let on_workbench_shell = ui.files.sidebar_open.get()
            && ui.files.sidebar_focused.get()
            && ui.files.workbench_tab.get() == crate::files::sidebar::WorkbenchTab::Shell;
        let active_side = ui.panes.active.get() == ui.pane_side;
        if !active_side
            || (!on_workbench_shell
                && (!ui.pane_is_active() || (!on_terminals && !on_card_terminal)))
            || ui.quick_open.get()
            || ui.terminal_rename.get().is_some()
            || ui.terminal_close_confirm.get().is_some()
            || ui.worktree_modal.get().is_some()
            || ui.worktree_promote.get().is_some()
            || ui.worktree_remove_confirm.get().is_some()
            || ui.project_archive_confirm.get().is_some()
            || ui.project_restore_modal.get().is_some()
            || ui.files.has_modal_open()
            || !ui.utility_popup.get().is_empty()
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
                    if crate::files::sidebar::is_shell_focused_untracked(ui) {
                        match action {
                            1 => crate::files::sidebar::close_active_shell(ui),
                            2 => crate::files::sidebar::cycle_shell(ui, true),
                            3 => crate::files::sidebar::cycle_shell(ui, false),
                            n @ 11..=19 => {
                                crate::files::sidebar::select_shell_index(ui, usize::from(n - 11))
                            }
                            _ => {}
                        }
                        return;
                    }
                    match action {
                        1 => {
                            if ui.page.get_untracked() == "card" {
                                let cid = ui.card_id();
                                if let Some(entry) =
                                    crate::card::terminal::select_entry_for_card(ui, &cid)
                                {
                                    close_entry(ui, &entry.saved.id);
                                }
                            } else {
                                close_tab(ui, &ui.terminal_selection.get_untracked());
                            }
                        }
                        2 => cycle(ui, true),
                        3 => cycle(ui, false),
                        n @ 11..=19 => select_tab_index(ui, usize::from(n - 11)),
                        _ => {}
                    }
                    ui.terminal_focus.update(|v| *v += 1);
                },
            );
        }
    });
}
fn controls(ui: Ui) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .child(when(|| true, move || crate::navigation::controls(ui)))
        .child(crate::panes::compact_switch(ui))
        .child(chrome_button(
            Icon::Sidebar,
            "Show / hide terminal list",
            move |_| {
                ui.terminal_sidebar
                    .set(!ui.terminal_sidebar.get_untracked());
                ui.terminal_focus.update(|v| *v += 1);
            },
        ))
}
pub fn screen(ui: Ui) -> impl IntoElement {
    pane_screen(ui, true)
}
pub(crate) fn pane_screen(ui: Ui, primary: bool) -> impl IntoElement {
    tabs::context_updates(ui);

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_row()
        .children(primary.then(|| {
            view()
                .w(px(56.))
                .flex_shrink_0()
                .min_h(px(0.))
                .bg(SURFACE)
                .child(
                    view()
                        .h(px(42.))
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(BORDER)
                        .window_drag(true),
                )
                .child(
                    view()
                        .flex_1()
                        .min_h(px(0.))
                        .child(crate::rail::sidebar(ui)),
                )
        }))
        .child(crate::panes::focused(
            ui,
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .child({
                    let narrow = computed(move || ui.narrow.get());
                    let sidebar_open = computed(move || ui.terminal_sidebar.get());
                    let left_pane = view()
                        .flex_1()
                        .min_h(px(0.))
                        .bg(SURFACE)
                        .child(
                            view()
                                .h(px(42.))
                                .flex_shrink_0()
                                .flex_row()
                                .items_center()
                                .border_b_1()
                                .border_color(BORDER)
                                .window_drag(true)
                                .pl(move || {
                                    px(if primary {
                                        (crate::frame::chrome_left_padding() - 56.).max(6.)
                                    } else {
                                        6.
                                    })
                                })
                                .child(controls(ui)),
                        )
                        .child(tree::sidebar(ui))
                        .into_element();
                    let right_pane = view()
                        .flex_1()
                        .min_h(px(0.))
                        .min_w(px(0.))
                        .child(terminal_toolbar(ui))
                        .child(viewer::screen(ui))
                        .into_element();
                    canban_ui_kit::split::reveal_left_split(
                        left_pane,
                        right_pane,
                        ui.terminal_width,
                        190.,
                        544.,
                        300.,
                        narrow,
                        sidebar_open,
                        "Resize Terminal sidebar",
                        move |_| {
                            ui.terminal_focus.update(|v| *v += 1);
                        },
                    )
                })
                .children(primary.then(|| crate::frame::backend_notice(ui)))
                .children(primary.then(|| crate::utilities::bar(ui)))
                .into_element(),
        ))
}
