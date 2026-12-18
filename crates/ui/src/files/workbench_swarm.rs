//! Persistent adaptive Swarm / Orchestration tab host inside the Right Workbench.
//!
//! Keeps the Swarm inspector alive across tab switches and page navigations while
//! providing a pin toggle and active-swarm switcher when no target is selected yet.
use super::sidebar::{self, WorkbenchTab};
use super::*;
use crate::chats::orchestration::{InspectorTab, open_swarm_inspector};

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
/// currently has no target loaded.
pub(super) fn ensure_active_swarm_target_untracked(ui: Ui) {
    let pane = ui.focused_pane();
    if pane
        .chats
        .orchestration
        .target
        .with_untracked(Option::is_some)
    {
        return;
    }
    let selected_tid = pane.chats.selected_thread.get_untracked();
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

#[derive(Clone, PartialEq, Eq)]
struct ActiveSwarmItem {
    thread_id: String,
    swarm_id: String,
    title: String,
    working: u16,
    total: u16,
    waiting_permission: u16,
}

pub(super) fn workbench_swarm(ui: Ui) -> impl IntoElement {
    let pane_target = computed(move || ui.focused_pane().chats.orchestration.target.get());
    let pinned = ui.files.swarm_pinned;

    let active_swarms = computed(move || {
        ui.snapshot.with(|s| {
            s.chat_threads
                .iter()
                .filter_map(|t| {
                    let o = t.active_orchestration.as_ref()?;
                    let sid = o.active_swarm_id.as_ref()?.clone();
                    let title = if t.title.trim().is_empty() {
                        "Swarm".to_owned()
                    } else {
                        t.title.clone()
                    };
                    Some(ActiveSwarmItem {
                        thread_id: t.id.clone(),
                        swarm_id: sid,
                        title,
                        working: o.swarm_working,
                        total: o.swarm_total,
                        waiting_permission: o.waiting_permission_count,
                    })
                })
                .collect::<Vec<_>>()
        })
    });

    view()
        .flex_1()
        .w_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_hidden()
        .flex_col()
        .child(
            view()
                .w_full()
                .h(px(28.))
                .px_2p5()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .border_b_1()
                .border_color(BORDER)
                .child(
                    muted("Swarm Board")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(
                    press_target()
                        .h(px(22.))
                        .px_1p5()
                        .rounded(px(4.))
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .bg(move || if pinned.get() { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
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
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || if pinned.get() { ACCENT } else { MUTED }),
                        ),
                ),
        )
        .child(
            view()
                .flex_1()
                .w_full()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .flex_col()
                .child(dynamic(move || {
                    if pane_target.get().is_some() {
                        let pane = ui.focused_pane();
                        return untracked(|| {
                            crate::chats::orchestration::render_inspector_pane(pane)
                        });
                    }
                    let list = active_swarms.get();
                    if list.is_empty() {
                        return view()
                            .flex_1()
                            .w_full()
                            .items_center()
                            .justify_center()
                            .p_5()
                            .child(muted("No active swarm").text_size(px(12.5)))
                            .into_element();
                    }
                    let mut col = view().flex_1().w_full().min_w(px(0.)).flex_col();
                    for item in list {
                        let tid = item.thread_id.clone();
                        let sid = item.swarm_id.clone();
                        let title = item.title.clone();
                        let count = format!("{}/{}", item.working, item.total);
                        let dot_color = if item.waiting_permission > 0 {
                            ATTENTION
                        } else if item.working > 0 {
                            ACCENT
                        } else {
                            MUTED
                        };
                        col = col.child(
                            press_target()
                                .w_full()
                                .min_w(px(0.))
                                .px_3()
                                .py_2()
                                .border_b_1()
                                .border_color(BORDER)
                                .hover(|s| s.bg(INSET))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .on_press(move || {
                                    let pane = ui.focused_pane();
                                    open_swarm_inspector(
                                        pane,
                                        tid.clone(),
                                        sid.clone(),
                                        title.clone(),
                                        InspectorTab::Board,
                                        None,
                                    );
                                })
                                .child(
                                    view()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(status_dot(dot_color))
                                        .child(
                                            label(item.title)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .truncate()
                                                .min_w(px(0.)),
                                        ),
                                )
                                .child(
                                    muted(count)
                                        .font_family(MONO_FONT)
                                        .tabular_nums()
                                        .text_size(px(11.5))
                                        .flex_shrink_0(),
                                ),
                        );
                    }
                    scroll().flex_1().min_h(px(0.)).child(col).into_element()
                })),
        )
}
