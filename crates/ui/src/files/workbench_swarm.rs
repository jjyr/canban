//! Persistent adaptive Swarm / Orchestration tab host inside the Right Workbench.
//!
//! Keeps the Swarm inspector alive across tab switches and page navigations while
//! providing a unified 30px context strip, workspace-wide `swarm.list` switcher,
//! and pin toggle.
use super::sidebar::{self, WorkbenchTab};
use super::*;
use crate::chats::orchestration::{
    InspectorTab, SwarmSwitcherEntry, build_swarm_switcher_menu, collect_switcher_swarms_untracked,
    desktop_elapsed_el, fetch_swarm_list, open_swarm_inspector, render_pin_toggle,
};
use canban_types::SwarmStatus;
use nsh_core::element::desktop::popup_menu_at;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SwarmTabBadge {
    pub(super) visible: bool,
    pub(super) has_active: bool,
    pub(super) working: u16,
    pub(super) total: u16,
    pub(super) subagents: u16,
    pub(super) waiting_permission: u16,
}

pub(super) fn swarm_tab_badge(ui: Ui) -> SwarmTabBadge {
    let pane = ui.focused_pane();
    let pinned = ui.files.swarm_pinned.get();
    let active_tab = ui.files.workbench_tab.get() == WorkbenchTab::Swarm;
    let has_target = pane.chats.orchestration.target.get().is_some();
    let selected_tid = pane.chats.selected_thread.get();

    let (has_active, working, total, subagents, waiting_permission) = ui.snapshot.with(|s| {
        let mut active = false;
        let mut cur_badge = None;
        let mut sum_working = 0u16;
        let mut sum_total = 0u16;
        let mut sum_subagents = 0u16;
        let mut sum_wait = 0u16;

        for t in &s.chat_threads {
            let Some(ref o) = t.active_orchestration else {
                continue;
            };
            if o.is_empty() {
                continue;
            }
            if o.active_swarm_id.is_some() || o.active_subagents > 0 {
                active = true;
            }
            if t.id == selected_tid {
                cur_badge = Some(o.clone());
            }
            sum_working = sum_working.saturating_add(o.swarm_working);
            sum_total = sum_total.saturating_add(o.swarm_total);
            sum_subagents = sum_subagents.saturating_add(o.active_subagents);
            sum_wait = sum_wait.saturating_add(o.waiting_permission_count);
        }

        if let Some(o) = cur_badge {
            (
                active,
                o.swarm_working,
                o.swarm_total,
                o.active_subagents,
                o.waiting_permission_count.max(sum_wait),
            )
        } else {
            (active, sum_working, sum_total, sum_subagents, sum_wait)
        }
    });

    let visible = pinned || active_tab || has_target || has_active;
    SwarmTabBadge {
        visible,
        has_active,
        working,
        total,
        subagents,
        waiting_permission,
    }
}

/// Auto-select an active swarm from the current thread (or workspace) if the inspector
/// currently has no target loaded, and refresh the workspace-wide `swarm.list` cache.
pub(super) fn ensure_active_swarm_target_untracked(ui: Ui) {
    let pane = ui.focused_pane();
    let selected_tid = pane.chats.selected_thread.get_untracked();
    fetch_swarm_list(
        pane,
        (!selected_tid.is_empty()).then(|| selected_tid.clone()),
        true,
    );
    if pane
        .chats
        .orchestration
        .target
        .with_untracked(Option::is_some)
    {
        return;
    }
    let found = ui.snapshot.with_untracked(|s| {
        let pick_from = |t: &canban_types::ChatThreadSummary| {
            let o = t.active_orchestration.as_ref()?;
            let sid = o.active_swarm_id.as_ref()?.clone();
            let title = if t.title.trim().is_empty() {
                "Swarm".to_owned()
            } else {
                t.title.clone()
            };
            Some((t.id.clone(), sid, title))
        };
        s.chat_threads
            .iter()
            .find(|t| t.id == selected_tid)
            .and_then(pick_from)
            .or_else(|| s.chat_threads.iter().find_map(pick_from))
    });
    if let Some((tid, sid, title)) = found {
        open_swarm_inspector(pane, tid, sid, title, InspectorTab::Board, None);
    }
}

pub(crate) fn toggle_swarm(ui: Ui) {
    let open = ui.files.sidebar_open.get_untracked();
    let tab = ui.files.workbench_tab.get_untracked();
    if open && tab == WorkbenchTab::Swarm {
        sidebar::close(ui);
    } else {
        ensure_active_swarm_target_untracked(ui);
        sidebar::open_tab(ui, WorkbenchTab::Swarm);
    }
}

fn render_empty_swarm_context_strip(ui: Ui) -> View {
    let switcher_ref = element_ref();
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
            press_target()
                .element_ref(&switcher_ref)
                .h(px(22.))
                .px_1p5()
                .rounded(px(4.))
                .flex_row()
                .items_center()
                .gap_1()
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .on_press(move || {
                    let pane = ui.focused_pane();
                    let tid = pane.chats.selected_thread.get_untracked();
                    fetch_swarm_list(pane, (!tid.is_empty()).then_some(tid), true);
                    let items = build_swarm_switcher_menu(pane, None, None, None);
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
                .child(
                    label("Swarms")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT),
                )
                .child(muted("▾").text_size(px(10.))),
        )
        .child(render_pin_toggle(ui))
}

pub(super) fn workbench_swarm(ui: Ui) -> impl IntoElement {
    let pane_target = computed(move || ui.focused_pane().chats.orchestration.target.get());

    // Refresh workspace-wide swarm list once when mounted and whenever the Swarm tab is focused.
    effect(move || {
        let is_swarm_tab = ui.files.workbench_tab.get() == WorkbenchTab::Swarm;
        let is_open = ui.files.sidebar_open.get();
        if is_swarm_tab && is_open {
            let pane = ui.focused_pane();
            let already_loaded = pane
                .chats
                .orchestration
                .swarm_list
                .with_untracked(|l| l.loaded_once || l.loading);
            if !already_loaded {
                let tid = pane.chats.selected_thread.get_untracked();
                fetch_swarm_list(pane, (!tid.is_empty()).then_some(tid), true);
            }
        }
    });

    let workspace_swarms: Memo<Vec<SwarmSwitcherEntry>> = computed(move || {
        let pane = ui.focused_pane();
        let _ = pane.chats.selected_thread.get();
        let _ = pane.chats.orchestration.swarm_list.with(|l| {
            l.swarms
                .iter()
                .map(|s| {
                    (
                        s.id.clone(),
                        s.status,
                        s.updated_at,
                        s.title.clone(),
                        s.thread_id.clone(),
                    )
                })
                .collect::<Vec<_>>()
        });
        let _ = ui.snapshot.with(|s| {
            s.chat_threads
                .iter()
                .filter_map(|t| {
                    t.active_orchestration
                        .as_ref()
                        .map(|o| (t.id.clone(), t.title.clone(), o.clone()))
                })
                .collect::<Vec<_>>()
        });
        collect_switcher_swarms_untracked(pane)
    });

    view()
        .flex_1()
        .w_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_hidden()
        .flex_col()
        .bg(BACKGROUND)
        .child(dynamic(move || {
            if pane_target.get().is_some() {
                let pane = ui.focused_pane();
                return untracked(|| crate::chats::orchestration::render_inspector_pane(pane));
            }
            let list = workspace_swarms.get();
            let pane = ui.focused_pane();
            let content = if list.is_empty() {
                view()
                    .flex_1()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .p_5()
                    .child(muted("No active swarm").text_size(px(12.5)))
                    .into_element()
            } else {
                let mut col = view().flex_1().w_full().min_w(px(0.)).flex_col();
                for item in list {
                    let tid = item.thread_id.clone();
                    let sid = item.swarm_id.clone();
                    let title = item.title.clone();
                    let rail_color = if item.waiting_permission > 0 {
                        ATTENTION
                    } else {
                        match item.status {
                            SwarmStatus::Active => ACCENT,
                            SwarmStatus::Completed => SUCCESS,
                            SwarmStatus::Failed => ATTENTION,
                            _ => BORDER,
                        }
                    };
                    let dot_el = if item.waiting_permission > 0 {
                        live_dot(ATTENTION).into_element()
                    } else if item.status == SwarmStatus::Active {
                        live_dot(ACCENT).into_element()
                    } else if item.status == SwarmStatus::Completed {
                        status_dot(SUCCESS).into_element()
                    } else if item.status == SwarmStatus::Failed {
                        status_dot(DANGER).into_element()
                    } else {
                        status_dot(MUTED).into_element()
                    };
                    let meta_right = if let Some(plan) = item.plan_progress {
                        format!("{}/{}", plan.done, plan.total)
                    } else if item.total > 0 {
                        format!("{}/{}", item.working, item.total)
                    } else {
                        String::new()
                    };
                    let subtitle = (!item.in_current_thread && item.thread_title != item.title)
                        .then(|| item.thread_title.clone());
                    let elapsed_el = desktop_elapsed_el(
                        pane,
                        (item.started_at > 0).then_some(item.started_at),
                        item.finished_at,
                        item.status == SwarmStatus::Active,
                    );

                    col = col.child(
                        press_target()
                            .w_full()
                            .min_w(px(0.))
                            .border_b_1()
                            .border_color(BORDER)
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .flex_row()
                            .items_stretch()
                            .on_press(move || {
                                let target_pane = ui.focused_pane();
                                open_swarm_inspector(
                                    target_pane,
                                    tid.clone(),
                                    sid.clone(),
                                    title.clone(),
                                    InspectorTab::Board,
                                    None,
                                );
                            })
                            .child(
                                view()
                                    .w(px(2.))
                                    .flex_shrink_0()
                                    .self_stretch()
                                    .bg(rail_color),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .pl_2p5()
                                    .pr_3()
                                    .py_2()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        view()
                                            .w_full()
                                            .min_w(px(0.))
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                view()
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(dot_el)
                                                    .child(
                                                        label(item.title)
                                                            .text_size(px(12.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .truncate()
                                                            .min_w(px(0.)),
                                                    ),
                                            )
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .flex_shrink_0()
                                                    .children(elapsed_el)
                                                    .children((!meta_right.is_empty()).then(
                                                        || {
                                                            muted(meta_right)
                                                                .font_family(MONO_FONT)
                                                                .tabular_nums()
                                                                .text_size(px(11.))
                                                        },
                                                    )),
                                            ),
                                    )
                                    .children(subtitle.map(|sub| {
                                        muted(sub).text_size(px(11.)).truncate().min_w(px(0.))
                                    })),
                            ),
                    );
                }
                scroll().flex_1().min_h(px(0.)).child(col).into_element()
            };

            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex_col()
                .bg(BACKGROUND)
                .child(render_empty_swarm_context_strip(ui))
                .child(content)
                .into_element()
        }))
}
