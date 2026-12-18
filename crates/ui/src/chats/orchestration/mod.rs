//! Unified Subagent & Swarm Orchestration UI state, pure projection helpers,
//! narrow `OrchestrationDelta` refresh handling, and Desktop Native chat/inspector views.
//!
//! Design contract:
//! - Flat hierarchy, zero nested borders (`2px` left semantic rails + `1px` `BORDER` hairlines).
//! - Strictly English-only UI copy, zero explanatory prose or empty-feature disclaimers.
//! - Bounded inline summaries with on-demand paginated drill-down (`agent.runs.list`,
//!   `agent.run.transcript`, `swarm.get`, `swarm.board.list`, `agent.run.control`).
//! - Narrow `OrchestrationDelta` refreshes only the open Inspector's active tab without
//!   triggering full chat list or `app.state` reloads.

#[cfg(not(target_arch = "wasm32"))]
mod inline;
#[cfg(not(target_arch = "wasm32"))]
mod inspector_board;
#[cfg(not(target_arch = "wasm32"))]
mod inspector_roster;
#[cfg(not(target_arch = "wasm32"))]
mod inspector_transcript;
mod model;
mod rpc;

pub use model::*;
pub use rpc::*;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use inline::{
    desktop_elapsed_el, render_single_subagent_row, render_subagent_group, render_swarm_anchor,
};

#[cfg(not(target_arch = "wasm32"))]
use crate::chats::state;
#[cfg(not(target_arch = "wasm32"))]
use crate::presenter::Ui;
#[cfg(not(target_arch = "wasm32"))]
use canban_types::{
    AgentRunRecord, AgentRunStatus, SwarmPlanProgress, SwarmStatus, ThreadOrchestrationBadge,
};
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::tokens::*;
#[cfg(not(target_arch = "wasm32"))]
use canban_ui_kit::*;
#[cfg(not(target_arch = "wasm32"))]
use inline::desktop_status_indicator;
#[cfg(not(target_arch = "wasm32"))]
use inspector_board::render_inspector_board_tab;
#[cfg(not(target_arch = "wasm32"))]
use inspector_roster::render_inspector_roster_tab;
#[cfg(not(target_arch = "wasm32"))]
use inspector_transcript::render_inspector_transcript_tab;
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::element::desktop::{MenuItem, popup_menu_at};
#[cfg(not(target_arch = "wasm32"))]
use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// Desktop Orchestration Inspector (Right Workbench `Swarm` Tab)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SwarmSwitcherEntry {
    pub(crate) thread_id: String,
    pub(crate) thread_title: String,
    pub(crate) swarm_id: String,
    pub(crate) title: String,
    pub(crate) status: SwarmStatus,
    pub(crate) working: u16,
    pub(crate) total: u16,
    pub(crate) waiting_permission: u16,
    pub(crate) plan_progress: Option<SwarmPlanProgress>,
    pub(crate) started_at: u64,
    pub(crate) finished_at: Option<u64>,
    pub(crate) updated_at: u64,
    pub(crate) in_current_thread: bool,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn collect_switcher_swarms_untracked(ui: Ui) -> Vec<SwarmSwitcherEntry> {
    let selected_tid = ui.chats.selected_thread.get_untracked();
    let rpc_swarms = ui
        .chats
        .orchestration
        .swarm_list
        .with_untracked(|l| l.swarms.clone());

    let mut thread_meta: BTreeMap<String, (String, Option<ThreadOrchestrationBadge>)> =
        BTreeMap::new();
    ui.snapshot.with_untracked(|s| {
        for t in &s.chat_threads {
            let label = if t.title.trim().is_empty() {
                "Thread".to_owned()
            } else {
                t.title.trim().to_owned()
            };
            thread_meta.insert(t.id.clone(), (label, t.active_orchestration.clone()));
        }
    });

    let mut by_key: BTreeMap<(String, String), SwarmSwitcherEntry> = BTreeMap::new();

    for sw in rpc_swarms {
        let tid = sw.thread_id.clone();
        let (thread_title, badge) = thread_meta
            .get(&tid)
            .cloned()
            .unwrap_or_else(|| ("Thread".to_owned(), None));
        let (working, total, waiting_permission) = badge
            .as_ref()
            .filter(|b| b.active_swarm_id.as_deref() == Some(sw.id.as_str()))
            .map(|b| (b.swarm_working, b.swarm_total, b.waiting_permission_count))
            .unwrap_or((0, 0, 0));
        let title = if sw.title.trim().is_empty() {
            thread_title.clone()
        } else {
            sw.title.trim().to_owned()
        };
        let in_current_thread = !selected_tid.is_empty() && tid == selected_tid;
        by_key.insert(
            (tid.clone(), sw.id.clone()),
            SwarmSwitcherEntry {
                thread_id: tid,
                thread_title,
                swarm_id: sw.id,
                title,
                status: sw.status,
                working,
                total,
                waiting_permission,
                plan_progress: compute_swarm_plan_progress(&sw.plan_steps),
                started_at: sw.started_at,
                finished_at: sw.finished_at,
                updated_at: sw.updated_at,
                in_current_thread,
            },
        );
    }

    // Also include any active swarms surfaced in `snapshot.chat_threads` (0ms fallback & multi-host).
    for (tid, (thread_title, badge)) in thread_meta {
        let Some(o) = badge else {
            continue;
        };
        let Some(sid) = o.active_swarm_id.clone() else {
            continue;
        };
        let key = (tid.clone(), sid.clone());
        if let Some(existing) = by_key.get_mut(&key) {
            existing.working = existing.working.max(o.swarm_working);
            existing.total = existing.total.max(o.swarm_total);
            existing.waiting_permission =
                existing.waiting_permission.max(o.waiting_permission_count);
            continue;
        }
        let in_current_thread = !selected_tid.is_empty() && tid == selected_tid;
        by_key.insert(
            key,
            SwarmSwitcherEntry {
                thread_id: tid,
                thread_title: thread_title.clone(),
                swarm_id: sid,
                title: thread_title,
                status: SwarmStatus::Active,
                working: o.swarm_working,
                total: o.swarm_total,
                waiting_permission: o.waiting_permission_count,
                plan_progress: None,
                started_at: 0,
                finished_at: None,
                updated_at: 0,
                in_current_thread,
            },
        );
    }

    let mut list: Vec<SwarmSwitcherEntry> = by_key.into_values().collect();
    list.sort_by(|a, b| {
        b.in_current_thread
            .cmp(&a.in_current_thread)
            .then_with(|| b.status.is_active().cmp(&a.status.is_active()))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.swarm_id.cmp(&b.swarm_id))
    });
    list
}

#[cfg(not(target_arch = "wasm32"))]
fn swarm_status_glyph(status: SwarmStatus, waiting_permission: u16) -> &'static str {
    if waiting_permission > 0 {
        "◉"
    } else {
        match status {
            SwarmStatus::Active => "●",
            SwarmStatus::Waiting => "◌",
            SwarmStatus::Completed => "✓",
            SwarmStatus::Failed => "!",
            SwarmStatus::Cancelled => "–",
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn open_swarm_owning_thread(ui: Ui, thread_id: String, swarm_id: String, title: String) {
    let orch = ui.chats.orchestration;
    let cur_tab = orch.tab.get_untracked();
    let cur_worker = orch
        .transcript_data
        .with_untracked(|t| (!t.selected_run_id.is_empty()).then(|| t.selected_run_id.clone()));
    state::open_thread(ui, thread_id.clone());
    open_swarm_inspector(ui, thread_id, swarm_id, title, cur_tab, cur_worker);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn build_swarm_switcher_menu(
    ui: Ui,
    active_swarm_id: Option<&str>,
    active_thread_id: Option<&str>,
    active_title: Option<&str>,
) -> Vec<MenuItem> {
    let entries = collect_switcher_swarms_untracked(ui);
    let selected_tid = ui.chats.selected_thread.get_untracked();
    let mut items = Vec::new();

    let (current_entries, other_entries): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|e| e.in_current_thread);

    for entry in current_entries {
        let is_cur = active_swarm_id == Some(entry.swarm_id.as_str())
            && active_thread_id.is_none_or(|t| t == entry.thread_id);
        let glyph = swarm_status_glyph(entry.status, entry.waiting_permission);
        let mut lbl = format!("{glyph} {}", entry.title);
        if let Some(plan) = entry.plan_progress {
            lbl.push_str(&format!(" · {}/{}", plan.done, plan.total));
        } else if entry.total > 0 {
            lbl.push_str(&format!(" · {}/{}", entry.working, entry.total));
        }
        let tid = entry.thread_id;
        let sid = entry.swarm_id;
        let title = entry.title;
        items.push(MenuItem::new(lbl).checked(is_cur).on_select(move || {
            open_swarm_inspector(
                ui,
                tid.clone(),
                sid.clone(),
                title.clone(),
                InspectorTab::Roster,
                None,
            );
        }));
    }

    if !items.is_empty() && !other_entries.is_empty() {
        items.push(MenuItem::separator());
    }

    for entry in other_entries {
        let is_cur = active_swarm_id == Some(entry.swarm_id.as_str())
            && active_thread_id.is_none_or(|t| t == entry.thread_id);
        let glyph = swarm_status_glyph(entry.status, entry.waiting_permission);
        let lbl = if entry.title == entry.thread_title {
            format!("{glyph} {}", entry.title)
        } else {
            format!("{glyph} {} · {}", entry.title, entry.thread_title)
        };
        let tid = entry.thread_id;
        let sid = entry.swarm_id;
        let title = entry.title;
        items.push(MenuItem::new(lbl).checked(is_cur).on_select(move || {
            open_swarm_inspector(
                ui,
                tid.clone(),
                sid.clone(),
                title.clone(),
                InspectorTab::Roster,
                None,
            );
        }));
    }

    if let (Some(tid), Some(sid)) = (active_thread_id, active_swarm_id)
        && !tid.is_empty()
        && tid != selected_tid
    {
        if !items.is_empty() {
            items.push(MenuItem::separator());
        }
        let open_tid = tid.to_owned();
        let open_sid = sid.to_owned();
        let open_title = active_title.unwrap_or("Swarm").to_owned();
        items.push(MenuItem::new("Open Thread ↗").on_select(move || {
            open_swarm_owning_thread(ui, open_tid.clone(), open_sid.clone(), open_title.clone());
        }));
    }

    if items.is_empty() {
        items.push(MenuItem::new("No swarms").disabled(true));
    }
    items
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn render_swarm_overflow_menu_button(
    ui: Ui,
    active_swarm: Option<(String, String, String)>,
) -> impl IntoElement {
    let btn_ref = element_ref();
    press_target()
        .element_ref(&btn_ref)
        .w(px(22.))
        .h(px(20.))
        .rounded(px(4.))
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .accessibility_label("Swarm actions")
        .tooltip(hint_tooltip("Swarm actions"))
        .on_press(move || {
            let pinned = ui.files.swarm_pinned.get_untracked();
            let mut items = vec![
                MenuItem::new(if pinned { "Unpin Tab" } else { "Pin Tab" }).on_select(move || {
                    ui.files.swarm_pinned.update(|p| *p = !*p);
                }),
            ];
            if let Some((ref tid, ref sid, ref fallback_title)) = active_swarm {
                let selected_tid = ui.chats.selected_thread.get_untracked();
                if !tid.is_empty() && !selected_tid.is_empty() && selected_tid != *tid {
                    let open_tid = tid.clone();
                    let open_sid = sid.clone();
                    let open_title = ui
                        .chats
                        .orchestration
                        .swarm_data
                        .with_untracked(|d| {
                            d.swarm
                                .as_ref()
                                .map(|s| s.title.trim().to_owned())
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_else(|| fallback_title.clone());
                    items.push(MenuItem::new("Open Thread ↗").on_select(move || {
                        open_swarm_owning_thread(
                            ui,
                            open_tid.clone(),
                            open_sid.clone(),
                            open_title.clone(),
                        );
                    }));
                }
            }
            if !pinned {
                let has_swarm = active_swarm.is_some();
                items.push(MenuItem::separator());
                items.push(MenuItem::new("Close").on_select(move || {
                    if has_swarm {
                        close_inspector(ui);
                    } else {
                        crate::files::sidebar::close(ui);
                    }
                }));
            }
            ui.spawn(async move {
                if let Some(bounds) = btn_ref.measure().await {
                    popup_menu_at(
                        items,
                        point(bounds.page.x, bounds.page.y + bounds.frame.size.height),
                    )
                    .await;
                }
            });
        })
        .child(
            text("···")
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .text_color(MUTED),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_pin_toggle(ui: Ui) -> impl IntoElement {
    let pinned = ui.files.swarm_pinned;
    press_target()
        .h(px(20.))
        .px_1p5()
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .bg(move || if pinned.get() { SELECTED } else { CLEAR })
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .accessibility_label("Pin Swarm tab")
        .tooltip(hint_tooltip(move || {
            if pinned.get() {
                "Unpin Swarm tab"
            } else {
                "Pin Swarm tab"
            }
        }))
        .on_press(move || {
            pinned.update(|p| *p = !*p);
        })
        .child(
            text(move || if pinned.get() { "Pinned" } else { "Pin" })
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || if pinned.get() { ACCENT } else { MUTED }),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_worker_worktree(
    ui: Ui,
    thread_id: &str,
    worker: &AgentRunRecord,
) -> Option<crate::files::WorkbenchWorkerWorktree> {
    let path = worker
        .workspace_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())?;
    let mode = worker
        .workspace_mode
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("worktree")
        .to_owned();
    let (project_id, host_id, branch) = ui.snapshot.with_untracked(|s| {
        let project_id = state::thread_scope_project_id(s, thread_id)
            .or_else(|| ui.files.workbench_project.get_untracked())
            .unwrap_or_else(|| ui.project.get_untracked());
        let host_id = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h.to_owned())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| s.host_of(thread_id).to_owned());
        let host_id = if host_id.is_empty() {
            "local".to_owned()
        } else {
            host_id
        };
        let branch = s
            .worktrees
            .iter()
            .find(|w| w.path.trim() == path)
            .map(|w| w.branch.clone())
            .unwrap_or_default();
        (project_id, host_id, branch)
    });
    Some(crate::files::WorkbenchWorkerWorktree {
        worker_name: run_display_label(worker),
        mode,
        project_id,
        host_id,
        worktree_path: path.to_owned(),
        branch,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn render_worker_worktree_actions(ui: Ui, wt: crate::files::WorkbenchWorkerWorktree) -> View {
    let btn = |label_txt: &'static str,
               hint: &'static str,
               wt_target: crate::files::WorkbenchWorkerWorktree,
               tab: crate::files::sidebar::WorkbenchTab| {
        let mut txt = text(label_txt)
            .text_size(px(10.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(TEXT);
        if label_txt == ">_" {
            txt = txt.font_family(MONO_FONT);
        }
        press_target()
            .h(px(20.))
            .px_1p5()
            .rounded(px(4.))
            .bg(INSET)
            .hover(|s| s.bg(SELECTED))
            .focus(|s| s.border_1().border_color(ACCENT))
            .items_center()
            .justify_center()
            .tooltip(hint_tooltip(hint))
            .on_press(move || {
                crate::files::sidebar::open_worker_worktree_tab(ui, wt_target.clone(), tab);
            })
            .child(txt)
    };
    view()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .flex_shrink_0()
        .child(btn(
            "Diff",
            "Open worker diff",
            wt.clone(),
            crate::files::sidebar::WorkbenchTab::Diff,
        ))
        .child(btn(
            "Files",
            "Browse worker files",
            wt.clone(),
            crate::files::sidebar::WorkbenchTab::Files,
        ))
        .child(btn(
            ">_",
            "Open worker shell",
            wt,
            crate::files::sidebar::WorkbenchTab::Shell,
        ))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn render_inspector_pane(ui: Ui) -> AnyElement {
    let orch = ui.chats.orchestration;

    view()
        .size_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(dynamic(move || {
            let Some(target) = orch.target.get() else {
                return view().into_element();
            };
            match target {
                InspectorTarget::Swarm {
                    thread_id,
                    swarm_id,
                    title,
                } => render_swarm_inspector(ui, thread_id, swarm_id, title).into_element(),
                InspectorTarget::Subagent {
                    thread_id,
                    run_id,
                    role,
                    ..
                } => render_subagent_inspector(ui, thread_id, run_id, role).into_element(),
            }
        }))
        .into_element()
}

#[cfg(not(target_arch = "wasm32"))]
fn render_swarm_overview_header(
    ui: Ui,
    thread_id: String,
    swarm_id: String,
    title: String,
) -> View {
    let orch = ui.chats.orchestration;
    let switcher_ref = element_ref();

    let header_meta = computed(move || {
        orch.swarm_data.with(|d| {
            let (status, started_at, finished_at, sw_title) = match d.swarm.as_ref() {
                Some(sw) => (
                    sw.status,
                    (sw.started_at > 0).then_some(sw.started_at),
                    sw.finished_at,
                    (!sw.title.trim().is_empty()).then(|| sw.title.trim().to_owned()),
                ),
                None => (SwarmStatus::Active, None, None, None),
            };
            let attention = d
                .roster
                .iter()
                .filter(|w| w.status == AgentRunStatus::WaitingPermission)
                .count() as u16;
            (status, attention, started_at, finished_at, sw_title)
        })
    });

    let has_switcher_swarms = computed(move || {
        let rpc_non_empty = orch.swarm_list.with(|l| !l.swarms.is_empty());
        let snap_active = ui.snapshot.with(|s| {
            s.chat_threads.iter().any(|t| {
                t.active_orchestration
                    .as_ref()
                    .is_some_and(|o| o.active_swarm_id.is_some())
            })
        });
        rpc_non_empty || snap_active
    });

    let tid_menu = thread_id.clone();
    let sid_menu = swarm_id.clone();
    let title_menu = title.clone();
    let title_fallback = title.clone();

    let switcher_btn = press_target()
        .element_ref(&switcher_ref)
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .gap_1()
        .min_w(px(0.))
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .on_press(move || {
            let cur_title = header_meta
                .get_untracked()
                .4
                .unwrap_or_else(|| title_menu.clone());
            fetch_swarm_list(ui, Some(tid_menu.clone()), true);
            let items = build_swarm_switcher_menu(
                ui,
                Some(sid_menu.as_str()),
                Some(tid_menu.as_str()),
                Some(cur_title.as_str()),
            );
            ui.spawn(async move {
                if let Some(bounds) = switcher_ref.measure().await {
                    popup_menu_at(
                        items,
                        point(bounds.page.x, bounds.page.y + bounds.frame.size.height),
                    )
                    .await;
                }
            });
        })
        .child(dynamic(move || {
            let (status, attention, _, _, _) = header_meta.get();
            let indicator_state = if attention > 0 {
                AgentRunVisualState::WaitingPermission
            } else {
                match status {
                    SwarmStatus::Active => AgentRunVisualState::Running,
                    SwarmStatus::Waiting => AgentRunVisualState::Waiting,
                    SwarmStatus::Completed => AgentRunVisualState::Completed,
                    SwarmStatus::Failed => AgentRunVisualState::Failed,
                    SwarmStatus::Cancelled => AgentRunVisualState::Cancelled,
                }
            };
            desktop_status_indicator(indicator_state)
        }))
        .child(
            text(move || {
                header_meta
                    .get()
                    .4
                    .unwrap_or_else(|| title_fallback.clone())
            })
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(TEXT)
            .truncate()
            .min_w(px(0.)),
        )
        .child(when(
            move || has_switcher_swarms.get(),
            || muted("▾").text_size(px(10.)).flex_shrink_0(),
        ));

    let elapsed_meta = dynamic(move || {
        let (status, _, started_at, finished_at, _) = header_meta.get();
        if let Some(elapsed) =
            desktop_elapsed_el(ui, started_at, finished_at, status == SwarmStatus::Active)
        {
            elapsed
        } else {
            view().into_element()
        }
    });

    view()
        .w_full()
        .h(px(30.))
        .px_2()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .child(switcher_btn),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .child(elapsed_meta)
                .child(render_swarm_overflow_menu_button(
                    ui,
                    Some((thread_id, swarm_id, title)),
                )),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_swarm_worker_detail_header(
    ui: Ui,
    thread_id: String,
    swarm_id: String,
    title: String,
) -> View {
    let orch = ui.chats.orchestration;
    let title_fallback = title.clone();
    let live_title = computed(move || {
        orch.swarm_data.with(|d| {
            d.swarm
                .as_ref()
                .map(|sw| sw.title.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
    });

    let back_btn = press_target()
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .gap_1()
        .min_w(px(0.))
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .on_press(move || select_inspector_tab(ui, InspectorTab::Roster))
        .child(
            muted("‹")
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .flex_shrink_0(),
        )
        .child(
            text(move || live_title.get().unwrap_or_else(|| title_fallback.clone()))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .truncate()
                .min_w(px(0.)),
        );

    view()
        .w_full()
        .h(px(30.))
        .px_2()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .child(back_btn),
        )
        .child(render_swarm_overflow_menu_button(
            ui,
            Some((thread_id, swarm_id, title)),
        ))
}

#[cfg(not(target_arch = "wasm32"))]
fn render_swarm_board_detail_header(ui: Ui, title: String) -> View {
    let orch = ui.chats.orchestration;
    let filter_ref = element_ref();
    let title_fallback = title;
    let live_title = computed(move || {
        orch.swarm_data.with(|d| {
            d.swarm
                .as_ref()
                .map(|sw| sw.title.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
    });

    let back_btn = press_target()
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .gap_1()
        .min_w(px(0.))
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .on_press(move || select_inspector_tab(ui, InspectorTab::Roster))
        .child(
            muted("‹")
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .flex_shrink_0(),
        )
        .child(
            text(move || live_title.get().unwrap_or_else(|| title_fallback.clone()))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .truncate()
                .min_w(px(0.)),
        );

    let filter_btn = press_target()
        .element_ref(&filter_ref)
        .h(px(22.))
        .px_1p5()
        .rounded(px(4.))
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .bg(move || {
            if orch.board_worker_filter.with(Option::is_some) {
                SELECTED
            } else {
                INSET
            }
        })
        .hover(|s| s.bg(SELECTED))
        .focus(|s| s.border_1().border_color(ACCENT))
        .on_press(move || {
            let active_filter = orch.board_worker_filter.get_untracked();
            let mut items = vec![
                MenuItem::new("All")
                    .checked(active_filter.is_none())
                    .on_select(move || orch.board_worker_filter.set(None)),
            ];
            let mut seen_handles: BTreeSet<String> = BTreeSet::new();
            let roster_entries: Vec<(String, String, &'static str)> =
                orch.swarm_data.with_untracked(|d| {
                    d.roster
                        .iter()
                        .filter_map(|w| {
                            let display = run_display_label(w);
                            let handle = normalize_handle(&display);
                            if handle.is_empty() {
                                return None;
                            }
                            let (glyph, _) = agent_run_glyph(classify_agent_run_enum(w.status));
                            Some((handle, display, glyph))
                        })
                        .collect()
                });
            let extra_senders: Vec<(String, String)> = orch.board_data.with_untracked(|b| {
                let mut extras = Vec::new();
                for m in &b.messages {
                    let clean = m.sender.trim().trim_start_matches('@');
                    let handle = normalize_handle(clean);
                    if !handle.is_empty() {
                        extras.push((handle, format!("@{clean}")));
                    }
                }
                extras
            });

            if !roster_entries.is_empty() || !extra_senders.is_empty() {
                items.push(MenuItem::separator());
            }
            for (handle, display, glyph) in roster_entries {
                if !seen_handles.insert(handle.clone()) {
                    continue;
                }
                let is_cur = active_filter.as_deref() == Some(handle.as_str());
                let h_sel = handle;
                items.push(
                    MenuItem::new(format!("{glyph} {display}"))
                        .checked(is_cur)
                        .on_select(move || orch.board_worker_filter.set(Some(h_sel.clone()))),
                );
            }
            for (handle, display) in extra_senders {
                if !seen_handles.insert(handle.clone()) {
                    continue;
                }
                let is_cur = active_filter.as_deref() == Some(handle.as_str());
                let h_sel = handle;
                items.push(
                    MenuItem::new(display)
                        .checked(is_cur)
                        .on_select(move || orch.board_worker_filter.set(Some(h_sel.clone()))),
                );
            }
            ui.spawn(async move {
                if let Some(bounds) = filter_ref.measure().await {
                    popup_menu_at(
                        items,
                        point(bounds.page.x, bounds.page.y + bounds.frame.size.height),
                    )
                    .await;
                }
            });
        })
        .child(
            text(move || match orch.board_worker_filter.get() {
                Some(ref h) => format!("Filter: @{h}"),
                None => "Filter: All".to_owned(),
            })
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || {
                if orch.board_worker_filter.with(Option::is_some) {
                    TEXT
                } else {
                    MUTED
                }
            }),
        )
        .child(muted("▾").text_size(px(10.)).flex_shrink_0());

    view()
        .w_full()
        .h(px(30.))
        .px_2()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1()
                .child(back_btn)
                .child(muted("/ Board").text_size(px(11.5)).flex_shrink_0()),
        )
        .child(filter_btn)
}

#[cfg(not(target_arch = "wasm32"))]
fn render_swarm_inspector(ui: Ui, thread_id: String, swarm_id: String, title: String) -> View {
    let orch = ui.chats.orchestration;
    let tid_hdr = thread_id.clone();
    let sid_hdr = swarm_id;
    let title_hdr = title;
    let tid_body = thread_id;

    view()
        .size_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(dynamic(move || match orch.tab.get() {
            InspectorTab::Roster => render_swarm_overview_header(
                ui,
                tid_hdr.clone(),
                sid_hdr.clone(),
                title_hdr.clone(),
            )
            .into_element(),
            InspectorTab::Transcript => render_swarm_worker_detail_header(
                ui,
                tid_hdr.clone(),
                sid_hdr.clone(),
                title_hdr.clone(),
            )
            .into_element(),
            InspectorTab::Board => {
                render_swarm_board_detail_header(ui, title_hdr.clone()).into_element()
            }
        }))
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_col()
                .bg(BACKGROUND)
                .child(dynamic(move || match orch.tab.get() {
                    InspectorTab::Roster => {
                        render_inspector_roster_tab(ui, &tid_body).into_element()
                    }
                    InspectorTab::Board => {
                        render_inspector_board_tab(ui, tid_body.clone()).into_element()
                    }
                    InspectorTab::Transcript => {
                        render_inspector_transcript_tab(ui, &tid_body, true).into_element()
                    }
                })),
        )
}

#[cfg(not(target_arch = "wasm32"))]
fn render_subagent_inspector(ui: Ui, thread_id: String, _run_id: String, role: String) -> View {
    let orch = ui.chats.orchestration;
    let run_meta = computed(move || {
        orch.transcript_data.with(|td| {
            td.run.as_ref().map(|r| {
                (
                    classify_agent_run_enum(r.status),
                    (r.started_at > 0).then_some(r.started_at),
                    r.finished_at,
                )
            })
        })
    });

    let strip = view()
        .w_full()
        .h(px(30.))
        .px_2()
        .bg(BACKGROUND)
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(dynamic(move || {
                    let st = run_meta
                        .get()
                        .map(|(s, _, _)| s)
                        .unwrap_or(AgentRunVisualState::Running);
                    desktop_status_indicator(st)
                }))
                .child(
                    label(role)
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                ),
        )
        .child(dynamic(move || {
            if let Some((st, start, finish)) = run_meta.get()
                && let Some(el) =
                    desktop_elapsed_el(ui, start, finish, st == AgentRunVisualState::Running)
            {
                el
            } else {
                view().into_element()
            }
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(render_pin_toggle(ui))
                .child(
                    press_target()
                        .w(px(20.))
                        .h(px(20.))
                        .rounded(px(4.))
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .accessibility_label("Close Inspector")
                        .on_press(move || close_inspector(ui))
                        .child(icon_tinted(Icon::Close, MUTED).w(px(12.)).h(px(12.))),
                ),
        );

    view()
        .size_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(strip)
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_col()
                .bg(BACKGROUND)
                .child(render_inspector_transcript_tab(ui, &thread_id, false)),
        )
}
