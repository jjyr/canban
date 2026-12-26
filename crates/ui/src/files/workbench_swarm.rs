//! Strictly session-scoped Swarm / Orchestration tab host inside the Right Workbench.
//!
//! Unifies native Swarms (e.g. AGY) and standalone multi-subagent runs (e.g. Codex)
//! for the currently active Task / Conversation / Bot session with zero cross-thread leakage.
use super::sidebar::{self, WorkbenchTab};
use super::*;
use crate::chats::orchestration::{
    InspectorTab, InspectorTarget, SessionOrchestrationEntry, SessionOrchestrationKind,
    SessionSwarmTabBadge, agent_run_rail_color, build_swarm_switcher_menu, classify_agent_run_enum,
    collect_session_orchestration_entries, compute_session_swarm_tab_badge, desktop_elapsed_el,
    fetch_swarm_list, format_subagent_steps_label, open_subagent_inspector, open_swarm_inspector,
    render_swarm_overflow_menu_button, resolve_active_session_thread_id, same_session_thread,
    select_default_session_target, should_clear_target_for_session,
};
use canban_types::{AgentRunStatus, SwarmStatus};
use nsh_core::element::desktop::popup_menu_at;

/// Resolve the single active session thread ID across Task / Conversation / Bot (tracked).
pub(crate) fn active_session_thread_id(ui: Ui) -> Option<String> {
    let pane = ui.focused_pane();
    let page = pane.page.get();
    let selected_thread = pane.chats.selected_thread.get();
    let pane_card = pane.card.get();
    let drilled_card = ui.files.drilled_card.get();
    ui.snapshot.with(|s| {
        resolve_active_session_thread_id(
            s,
            &page,
            &selected_thread,
            &pane_card,
            drilled_card.as_deref(),
        )
    })
}

/// Resolve the single active session thread ID across Task / Conversation / Bot (untracked).
pub(crate) fn active_session_thread_id_untracked(ui: Ui) -> Option<String> {
    untracked(|| {
        let pane = ui.focused_pane();
        let page = pane.page.get_untracked();
        let selected_thread = pane.chats.selected_thread.get_untracked();
        let pane_card = pane.card.get_untracked();
        let drilled_card = ui.files.drilled_card.get_untracked();
        ui.snapshot.with_untracked(|s| {
            resolve_active_session_thread_id(
                s,
                &page,
                &selected_thread,
                &pane_card,
                drilled_card.as_deref(),
            )
        })
    })
}

pub(super) fn swarm_tab_badge(ui: Ui) -> SessionSwarmTabBadge {
    let active_tid = active_session_thread_id(ui);
    let pane = ui.focused_pane();
    let orch = pane.chats.orchestration;
    let target = orch.target.get();
    ui.snapshot.with(|s| {
        orch.swarm_list.with(|list| {
            compute_session_swarm_tab_badge(s, active_tid.as_deref(), list, target.as_ref())
        })
    })
}

fn swarm_tab_badge_untracked(ui: Ui) -> SessionSwarmTabBadge {
    let active_tid = active_session_thread_id_untracked(ui);
    let pane = untracked(|| ui.focused_pane());
    let orch = pane.chats.orchestration;
    let target = orch.target.get_untracked();
    ui.snapshot.with_untracked(|s| {
        orch.swarm_list.with_untracked(|list| {
            compute_session_swarm_tab_badge(s, active_tid.as_deref(), list, target.as_ref())
        })
    })
}

fn open_session_target_untracked(pane: Ui, target: InspectorTarget) {
    match target {
        InspectorTarget::Swarm {
            thread_id,
            swarm_id,
            title,
        } => {
            open_swarm_inspector(pane, thread_id, swarm_id, title, InspectorTab::Roster, None);
        }
        InspectorTarget::Subagent {
            thread_id,
            run_id,
            role,
            message_id,
        } => {
            open_subagent_inspector(pane, thread_id, run_id, role, message_id);
        }
    }
}

fn auto_select_session_target_untracked(ui: Ui, pane: Ui, active_tid: &str) -> bool {
    let target = ui.snapshot.with_untracked(|s| {
        pane.chats
            .orchestration
            .swarm_list
            .with_untracked(|list| select_default_session_target(s, Some(active_tid), list))
    });
    if let Some(target) = target {
        open_session_target_untracked(pane, target);
        true
    } else {
        false
    }
}

/// Synchronize orchestration target & thread-scoped list whenever `active_session_thread_id`
/// changes, the right Workbench mounts/opens, or `active_orchestration` updates mid-session.
/// Immediately clears any target belonging to a different session so no stale cross-thread
/// swarm or subagent lingers.
pub(super) fn sync_swarm_session_untracked(ui: Ui, active_tid: Option<&str>, force_refresh: bool) {
    let pane = untracked(|| ui.focused_pane());
    let orch = pane.chats.orchestration;
    if orch
        .target
        .with_untracked(|t| should_clear_target_for_session(t.as_ref(), active_tid))
    {
        orch.close();
    }

    let is_open = ui.files.sidebar_open.get_untracked();
    let list_matches = active_tid.is_some_and(|tid| {
        orch.swarm_list
            .with_untracked(|l| same_session_thread(&l.thread_id, tid))
    });

    if !list_matches {
        if is_open && let Some(tid) = active_tid {
            fetch_swarm_list(pane, Some(tid.to_owned()), true);
        } else {
            fetch_swarm_list(pane, None, true);
        }
    } else if is_open
        && let Some(tid) = active_tid
        && !orch.is_swarm_list_loading_for(tid)
        && orch
            .swarm_list
            .with_untracked(|l| force_refresh || !l.loaded_once)
    {
        fetch_swarm_list(pane, Some(tid.to_owned()), true);
    }

    if is_open
        && let Some(tid) = active_tid
        && ui.files.workbench_tab.get_untracked() == WorkbenchTab::Swarm
        && orch.target.with_untracked(Option::is_none)
    {
        let _ = auto_select_session_target_untracked(ui, pane, tid);
    }
}

/// Auto-select an active/latest swarm or standalone subagent from the current session ONLY
/// (never falling back to another thread), and refresh the current-session orchestration list.
pub(super) fn ensure_active_swarm_target_untracked(ui: Ui) {
    let pane = untracked(|| ui.focused_pane());
    let Some(active_tid) = active_session_thread_id_untracked(ui) else {
        return;
    };
    let orch = pane.chats.orchestration;
    if orch
        .target
        .with_untracked(|t| should_clear_target_for_session(t.as_ref(), Some(&active_tid)))
    {
        orch.close();
    }
    if !orch.is_swarm_list_loading_for(&active_tid) {
        fetch_swarm_list(pane, Some(active_tid.clone()), true);
    }
    if orch.target.with_untracked(Option::is_none) {
        let _ = auto_select_session_target_untracked(ui, pane, &active_tid);
    }
}

pub(crate) fn toggle_swarm(ui: Ui) {
    let open = ui.files.sidebar_open.get_untracked();
    let tab = ui.files.workbench_tab.get_untracked();
    if open && tab == WorkbenchTab::Swarm {
        sidebar::close(ui);
    } else {
        ensure_active_swarm_target_untracked(ui);
        if swarm_tab_badge_untracked(ui).visible {
            sidebar::open_tab(ui, WorkbenchTab::Swarm);
        }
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
                .rounded(px(RADIUS_SM))
                .flex_row()
                .items_center()
                .gap_1()
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .on_press(move || {
                    let pane = untracked(|| ui.focused_pane());
                    let active_tid = active_session_thread_id_untracked(ui);
                    fetch_swarm_list(pane, active_tid.clone(), true);
                    let items = build_swarm_switcher_menu(pane, active_tid.as_deref(), None, None);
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
                    label("Swarm")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT),
                )
                .child(muted("▾").text_size(px(10.))),
        )
        .child(render_swarm_overflow_menu_button(ui, false))
}

pub(super) fn workbench_swarm(ui: Ui) -> impl IntoElement {
    let active_tid = computed(move || active_session_thread_id(ui));
    let pane_target = computed(move || {
        let pane = ui.focused_pane();
        let tid = active_tid.get()?;
        let target = pane.chats.orchestration.target.get()?;
        same_session_thread(target.thread_id(), &tid).then_some(target)
    });

    // Refresh current-session swarms & standalone subagent runs whenever the Swarm tab opens
    // or the active session changes while the Swarm tab is open (unless already loading).
    let last_open_swarm_tid = stored(Option::<String>::None);
    effect(move || {
        let is_swarm_tab = ui.files.workbench_tab.get() == WorkbenchTab::Swarm;
        let is_open = ui.files.sidebar_open.get();
        let cur_tid = active_tid.get();
        if is_swarm_tab && is_open {
            let pane = ui.focused_pane();
            let prev_tid = last_open_swarm_tid.replace(cur_tid.clone());
            if let Some(tid) = cur_tid {
                let opened_or_changed = prev_tid
                    .as_deref()
                    .is_none_or(|p| !same_session_thread(p, &tid));
                let should_fetch = pane.chats.orchestration.swarm_list.with_untracked(|l| {
                    if same_session_thread(&l.thread_id, &tid) {
                        !pane.chats.orchestration.is_swarm_list_loading_for(&tid)
                            && (opened_or_changed || !l.loaded_once)
                    } else {
                        true
                    }
                });
                if should_fetch {
                    fetch_swarm_list(pane, Some(tid), true);
                }
            }
        } else {
            last_open_swarm_tid.replace(None);
        }
    });

    // Auto-select the active/latest current-session swarm or standalone subagent run into the
    // inspector once loaded so the user sees Roster/Board/Transcript without an extra list-click.
    let last_auto_tid = stored(Option::<String>::None);
    let auto_selected_for = stored(Option::<String>::None);
    effect(move || {
        let is_swarm_tab = ui.files.workbench_tab.get() == WorkbenchTab::Swarm;
        let is_open = ui.files.sidebar_open.get();
        let cur_tid = active_tid.get();
        let pane = ui.focused_pane();
        let _ = pane.chats.orchestration.swarm_list.with(|l| {
            (
                l.thread_id.clone(),
                l.loaded_once,
                l.swarms.len(),
                l.subagent_runs.len(),
            )
        });
        if last_auto_tid.replace(cur_tid.clone()) != cur_tid || !is_swarm_tab || !is_open {
            auto_selected_for.replace(None);
        }
        if !is_swarm_tab || !is_open {
            return;
        }
        let Some(tid) = cur_tid else {
            return;
        };
        if auto_selected_for.with(|prev| {
            prev.as_deref()
                .is_some_and(|p| same_session_thread(p, &tid))
        }) {
            return;
        }
        if pane
            .chats
            .orchestration
            .target
            .with_untracked(Option::is_some)
        {
            auto_selected_for.replace(Some(tid));
            return;
        }
        if auto_select_session_target_untracked(ui, pane, &tid) {
            auto_selected_for.replace(Some(tid));
        }
    });

    let session_entries: Memo<Vec<SessionOrchestrationEntry>> = computed(move || {
        let pane = ui.focused_pane();
        let cur_tid = active_tid.get();
        let mut entries = ui.snapshot.with(|s| {
            pane.chats
                .orchestration
                .swarm_list
                .with(|l| collect_session_orchestration_entries(s, cur_tid.as_deref(), l))
        });
        for entry in &mut entries {
            entry.updated_at = 0;
        }
        entries
    });
    let session_loading = computed(move || {
        let pane = ui.focused_pane();
        let Some(cur_tid) = active_tid.get() else {
            return false;
        };
        pane.chats
            .orchestration
            .swarm_list
            .with(|l| l.loading && same_session_thread(&l.thread_id, &cur_tid))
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
            let list = session_entries.get();
            let pane = ui.focused_pane();
            let content = if list.is_empty() {
                let empty_label = if session_loading.get() {
                    "Loading…"
                } else {
                    "No swarm in this session"
                };
                view()
                    .flex_1()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .p_5()
                    .child(muted(empty_label).text_size(px(12.5)))
                    .into_element()
            } else {
                let mut col = view().flex_1().w_full().min_w(px(0.)).flex_col();
                for item in list {
                    let target_for_press = item.to_inspector_target();
                    let (rail_color, dot_el, meta_right, subtitle, is_live) = match &item.kind {
                        SessionOrchestrationKind::Swarm {
                            status,
                            working,
                            total,
                            waiting_permission,
                            plan_progress,
                            ..
                        } => {
                            let rail = if *waiting_permission > 0 {
                                ATTENTION
                            } else {
                                match status {
                                    SwarmStatus::Active => ACCENT,
                                    SwarmStatus::Completed => SUCCESS,
                                    SwarmStatus::Failed => ATTENTION,
                                    _ => BORDER,
                                }
                            };
                            let dot = if *waiting_permission > 0 {
                                live_dot(ATTENTION).into_element()
                            } else if *status == SwarmStatus::Active {
                                live_dot(ACCENT).into_element()
                            } else if *status == SwarmStatus::Completed {
                                status_dot(SUCCESS).into_element()
                            } else if *status == SwarmStatus::Failed {
                                status_dot(DANGER).into_element()
                            } else {
                                status_dot(MUTED).into_element()
                            };
                            let meta = if let Some(plan) = plan_progress {
                                format!("{}/{}", plan.done, plan.total)
                            } else if *total > 0 {
                                format!("{working}/{total}")
                            } else {
                                String::new()
                            };
                            (rail, dot, meta, None, *status == SwarmStatus::Active)
                        }
                        SessionOrchestrationKind::Subagent {
                            status,
                            step_count,
                            task_preview,
                            ..
                        } => {
                            let st = classify_agent_run_enum(*status);
                            let rail = agent_run_rail_color(st);
                            let dot = match status {
                                AgentRunStatus::WaitingPermission => {
                                    live_dot(ATTENTION).into_element()
                                }
                                AgentRunStatus::PendingInit | AgentRunStatus::Running => {
                                    live_dot(ACCENT).into_element()
                                }
                                AgentRunStatus::Completed => status_dot(SUCCESS).into_element(),
                                AgentRunStatus::Failed => status_dot(DANGER).into_element(),
                                _ => status_dot(MUTED).into_element(),
                            };
                            let meta = if *step_count > 0 {
                                format_subagent_steps_label(*step_count, 0)
                            } else {
                                String::new()
                            };
                            let sub = (!task_preview.is_empty()).then(|| task_preview.clone());
                            (rail, dot, meta, sub, status.is_active())
                        }
                    };
                    let elapsed_el = desktop_elapsed_el(
                        pane,
                        (item.started_at > 0).then_some(item.started_at),
                        item.finished_at,
                        is_live,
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
                                let target_pane = untracked(|| ui.focused_pane());
                                open_session_target_untracked(
                                    target_pane,
                                    target_for_press.clone(),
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
