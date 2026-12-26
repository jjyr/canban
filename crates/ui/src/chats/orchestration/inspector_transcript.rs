use super::inline::{desktop_elapsed_el, desktop_status_indicator, hairline_sep, inset_chip};
use super::model::*;
use super::rpc::*;
use super::{render_worker_worktree_actions, resolve_worker_worktree};
use crate::chats::state;
use crate::presenter::Ui;
use canban_types::{AgentRunControlAction, AgentRunRecord, ChatMessage, ChatSenderKind};
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::element::desktop::{MenuItem, popup_menu_at};
use nsh_core::prelude::*;

#[derive(Clone, PartialEq, Eq)]
struct TranscriptFooterKey {
    run_id: String,
    worker_label: String,
    steer: bool,
    interrupt: bool,
    kill: bool,
    resume: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HeaderTrailItem {
    id: String,
    display_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HeaderRunSummary {
    id: String,
    display_label: String,
    visual_state: AgentRunVisualState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SelectedRunLiveState {
    visual_state: AgentRunVisualState,
    started_at: Option<u64>,
    finished_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedRunHeaderView {
    id: String,
    display_label: String,
    model: Option<String>,
    workspace_mode: Option<String>,
    worktree: Option<crate::files::WorkbenchWorkerWorktree>,
    can_steer: bool,
    can_interrupt: bool,
    can_kill: bool,
    can_resume: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TranscriptHeaderState {
    selected_run_id: String,
    selected: Option<SelectedRunHeaderView>,
    has_multiple_roster: bool,
    trail: Vec<HeaderTrailItem>,
    children: Vec<HeaderRunSummary>,
    show_nested_bar: bool,
}

#[derive(Clone, PartialEq)]
struct TranscriptMessageRow {
    msg: ChatMessage,
    is_first: bool,
    grouped: bool,
    is_new_turn: bool,
}

fn header_run_summary(r: &AgentRunRecord) -> HeaderRunSummary {
    HeaderRunSummary {
        id: r.id.clone(),
        display_label: run_display_label(r),
        visual_state: classify_agent_run_enum(r.status),
    }
}

pub(super) fn render_inspector_transcript_tab(ui: Ui, thread_id: &str, is_swarm: bool) -> View {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
    let tid_body = thread_id.to_owned();
    let tid_footer = thread_id.to_owned();
    let scroll_ref = element_ref();
    let last_layout_height = stored(0.0_f32);
    let show_latest = signal(false);

    let tid_sel = thread_id.to_owned();
    let tid_sel_hdr = tid_sel.clone();
    let header_state: Memo<TranscriptHeaderState> = computed(move || {
        let (selected_run_id, effective_run, nested_len, trail, children) =
            orch.transcript_data.with(|td| {
                let eff = td.run.clone().or_else(|| {
                    td.nested_runs
                        .iter()
                        .find(|w| w.id == td.selected_run_id)
                        .cloned()
                });
                let trail: Vec<HeaderTrailItem> =
                    build_nested_run_trail(&td.nested_runs, &td.selected_run_id)
                        .iter()
                        .map(|r| HeaderTrailItem {
                            id: r.id.clone(),
                            display_label: run_display_label(r),
                        })
                        .collect();
                let children: Vec<HeaderRunSummary> = td
                    .nested_runs
                    .iter()
                    .filter(|r| r.parent_run_id.as_deref() == Some(td.selected_run_id.as_str()))
                    .map(header_run_summary)
                    .collect();
                (
                    td.selected_run_id.clone(),
                    eff,
                    td.nested_runs.len(),
                    trail,
                    children,
                )
            });

        let (has_multiple_roster, roster_fallback) = if is_swarm {
            orch.swarm_data.with(|sw| {
                let fallback = if effective_run.is_none() {
                    sw.roster.iter().find(|w| w.id == selected_run_id).cloned()
                } else {
                    None
                };
                (sw.roster.len() > 1, fallback)
            })
        } else {
            (false, None)
        };

        let run_opt = effective_run.or(roster_fallback);
        let selected = run_opt.map(|run| {
            let runtime_caps = runtime_orchestration_caps_for_thread(ui, &tid_sel_hdr);
            let has_child_session = run
                .provider_session_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let caps = control_caps_for_run(runtime_caps, run.status, has_child_session);
            let model = run
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let workspace_mode = run
                .workspace_mode
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("inherit"))
                .map(str::to_owned);
            let worktree = resolve_worker_worktree(ui, &tid_sel_hdr, &run);
            SelectedRunHeaderView {
                id: run.id.clone(),
                display_label: run_display_label(&run),
                model,
                workspace_mode,
                worktree,
                can_steer: caps.steer,
                can_interrupt: caps.interrupt,
                can_kill: caps.kill,
                can_resume: caps.resume,
            }
        });
        let show_nested_bar =
            (!is_swarm && nested_len > 1) || trail.len() > 1 || !children.is_empty();

        TranscriptHeaderState {
            selected_run_id,
            selected,
            has_multiple_roster,
            trail,
            children,
            show_nested_bar,
        }
    });

    let selected_live_state: Memo<SelectedRunLiveState> = computed(move || {
        let (selected_id, td_live) = orch.transcript_data.with(|td| {
            let live = td
                .run
                .as_ref()
                .or_else(|| td.nested_runs.iter().find(|w| w.id == td.selected_run_id))
                .map(|r| SelectedRunLiveState {
                    visual_state: classify_agent_run_enum(r.status),
                    started_at: (r.started_at > 0).then_some(r.started_at),
                    finished_at: r.finished_at,
                });
            (td.selected_run_id.clone(), live)
        });
        td_live.unwrap_or_else(|| {
            if is_swarm {
                orch.swarm_data.with(|sw| {
                    sw.roster
                        .iter()
                        .find(|w| w.id == selected_id)
                        .map(|r| SelectedRunLiveState {
                            visual_state: classify_agent_run_enum(r.status),
                            started_at: (r.started_at > 0).then_some(r.started_at),
                            finished_at: r.finished_at,
                        })
                        .unwrap_or(SelectedRunLiveState {
                            visual_state: AgentRunVisualState::Waiting,
                            started_at: None,
                            finished_at: None,
                        })
                })
            } else {
                SelectedRunLiveState {
                    visual_state: AgentRunVisualState::Waiting,
                    started_at: None,
                    finished_at: None,
                }
            }
        })
    });

    let selected_step_count: Memo<u32> = computed(move || {
        let (selected_id, td_steps) = orch.transcript_data.with(|td| {
            let s = td.run.as_ref().map(|r| r.step_count).or_else(|| {
                td.nested_runs
                    .iter()
                    .find(|w| w.id == td.selected_run_id)
                    .map(|r| r.step_count)
            });
            (td.selected_run_id.clone(), s)
        });
        td_steps.unwrap_or_else(|| {
            if is_swarm {
                orch.swarm_data.with(|sw| {
                    sw.roster
                        .iter()
                        .find(|w| w.id == selected_id)
                        .map_or(0, |r| r.step_count)
                })
            } else {
                0
            }
        })
    });

    let selector_bar = dynamic(move || {
        let TranscriptHeaderState {
            selected_run_id,
            selected,
            has_multiple_roster,
            trail,
            children,
            show_nested_bar,
        } = header_state.get();

        if selected.is_none() && !show_nested_bar {
            return view().into_element();
        }

        let mut col = view()
            .w_full()
            .min_w(px(0.))
            .px_2p5()
            .py_1p5()
            .bg(BACKGROUND)
            .border_b_1()
            .border_color(BORDER)
            .flex_shrink_0()
            .gap_1();

        if is_swarm && let Some(ref run) = selected {
            let worker_label = run.display_label.clone();

            // Line 1: status_indicator + @worker (clickable popup_menu_at if >1 worker) + right-aligned elapsed · N tools
            let worker_left: AnyElement = if has_multiple_roster {
                let switcher_ref = element_ref();
                let cur_run_id = selected_run_id.clone();
                press_target()
                    .element_ref(&switcher_ref)
                    .h(px(22.))
                    .px_1()
                    .rounded(px(RADIUS_SM))
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.))
                    .hover(|s| s.bg(INSET))
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .on_press(move || {
                        let items: Vec<MenuItem> = orch.swarm_data.with_untracked(|sw| {
                            sw.roster
                                .iter()
                                .map(|w| {
                                    let wid = w.id.clone();
                                    let is_cur = w.id == cur_run_id;
                                    let (glyph, _) =
                                        agent_run_glyph(classify_agent_run_enum(w.status));
                                    let lbl = format!("{glyph} {}", run_display_label(w));
                                    MenuItem::new(lbl).checked(is_cur).on_select(move || {
                                        select_transcript_worker(ui, wid.clone());
                                    })
                                })
                                .collect()
                        });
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
                        desktop_status_indicator(selected_live_state.with(|s| s.visual_state))
                    }))
                    .child(
                        label(worker_label)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .child(muted("▾").text_size(px(10.)).flex_shrink_0())
                    .into_element()
            } else {
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.))
                    .child(dynamic(move || {
                        desktop_status_indicator(selected_live_state.with(|s| s.visual_state))
                    }))
                    .child(
                        label(worker_label)
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .into_element()
            };

            let line1_right = view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(dynamic(move || {
                    let live = selected_live_state.get();
                    desktop_elapsed_el(
                        ui,
                        live.started_at,
                        live.finished_at,
                        live.visual_state == AgentRunVisualState::Running,
                    )
                    .unwrap_or_else(|| view().into_element())
                }))
                .child(when(
                    move || selected_step_count.get() > 0,
                    move || {
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(when(
                                move || selected_live_state.with(|s| s.started_at.is_some()),
                                || muted("·").text_size(px(11.)).flex_shrink_0(),
                            ))
                            .child(
                                muted(move || {
                                    let n = selected_step_count.get();
                                    if n == 1 {
                                        "1 tool".to_owned()
                                    } else {
                                        format!("{n} tools")
                                    }
                                })
                                .font_family(MONO_FONT)
                                .text_size(px(10.5))
                                .tabular_nums()
                                .flex_shrink_0(),
                            )
                    },
                ));

            let line1 = view()
                .w_full()
                .min_w(px(0.))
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
                        .child(worker_left),
                )
                .child(line1_right);
            col = col.child(line1);

            // Line 2: model · workspace_mode + right-aligned [Diff] [Files] [>_] + capability-gated [Interrupt] / [Stop] / [Resume]
            let has_ctrl_btns = run.can_interrupt || run.can_kill || run.can_resume;

            if run.model.is_some()
                || run.workspace_mode.is_some()
                || run.worktree.is_some()
                || has_ctrl_btns
            {
                let mut left_meta = view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .flex_1()
                    .min_w(px(0.));
                if let Some(ref m) = run.model {
                    left_meta = left_meta.child(inset_chip(m.clone(), MUTED));
                }
                if let Some(ref mode) = run.workspace_mode {
                    left_meta = left_meta.child(inset_chip(mode.clone(), ACCENT));
                }

                let mut right_actions = view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .flex_shrink_0();
                if let Some(ref wt) = run.worktree {
                    right_actions =
                        right_actions.child(render_worker_worktree_actions(ui, wt.clone()));
                }
                if has_ctrl_btns {
                    let rid_busy = run.id.clone();
                    let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));
                    if run.can_interrupt {
                        let tid_i = tid_sel.clone();
                        let rid_i = run.id.clone();
                        right_actions = right_actions.child(
                            press_target()
                                .h(px(20.))
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .bg(INSET)
                                .hover(|s| s.bg(SELECTED))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .items_center()
                                .justify_center()
                                .disabled(move || busy.get())
                                .on_press(move || {
                                    send_run_control(
                                        ui,
                                        tid_i.clone(),
                                        rid_i.clone(),
                                        AgentRunControlAction::Interrupt,
                                    );
                                })
                                .child(
                                    text("Interrupt")
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(TEXT),
                                ),
                        );
                    }
                    if run.can_kill {
                        let tid_k = tid_sel.clone();
                        let rid_k = run.id.clone();
                        right_actions = right_actions.child(
                            press_target()
                                .h(px(20.))
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .bg(INSET)
                                .hover(|s| s.bg(SELECTED))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .items_center()
                                .justify_center()
                                .disabled(move || busy.get())
                                .on_press(move || {
                                    send_run_control(
                                        ui,
                                        tid_k.clone(),
                                        rid_k.clone(),
                                        AgentRunControlAction::Cancel,
                                    );
                                })
                                .child(
                                    text("Stop")
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(DANGER),
                                ),
                        );
                    }
                    if run.can_resume {
                        let tid_r = tid_sel.clone();
                        let rid_r = run.id.clone();
                        right_actions = right_actions.child(
                            press_target()
                                .h(px(20.))
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .bg(INSET)
                                .hover(|s| s.bg(SELECTED))
                                .focus(|s| s.border_1().border_color(ACCENT))
                                .items_center()
                                .justify_center()
                                .disabled(move || busy.get())
                                .on_press(move || {
                                    send_run_control(
                                        ui,
                                        tid_r.clone(),
                                        rid_r.clone(),
                                        AgentRunControlAction::Resume { text: None },
                                    );
                                })
                                .child(
                                    text("Resume")
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(ACCENT),
                                ),
                        );
                    }
                }

                col = col.child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .child(left_meta)
                        .child(right_actions),
                );
            }

            if !run.can_steer {
                col = col.child(when(
                    move || !orch.control_error.with(String::is_empty),
                    move || {
                        label(move || orch.control_error.get())
                            .text_size(px(11.5))
                            .text_color(ATTENTION)
                    },
                ));
            }
        }

        // Nested depth >= 2 breadcrumb + children bar ONLY when nested runs exist.
        if show_nested_bar {
            let mut crumb = view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1();
            for (i, r) in trail.iter().enumerate() {
                if i > 0 {
                    crumb = crumb.child(muted("›").text_size(px(11.)));
                }
                let rid = r.id.clone();
                let active = r.id == selected_run_id;
                crumb = crumb.child(
                    press_target()
                        .px_1()
                        .py(px(1.))
                        .rounded(px(RADIUS_SM))
                        .bg(if active { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(INSET))
                        .focus(|s| s.border_1().border_color(ACCENT))
                        .on_press(move || select_transcript_worker(ui, rid.clone()))
                        .child(
                            text(r.display_label.clone())
                                .text_size(px(11.5))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if active { TEXT } else { MUTED }),
                        ),
                );
            }
            col = col.child(crumb);

            if !children.is_empty() {
                let mut child_bar = view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1();
                for ch in children {
                    let cid = ch.id.clone();
                    let (glyph, color) = agent_run_glyph(ch.visual_state);
                    child_bar = child_bar.child(
                        press_target()
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(RADIUS_SM))
                            .bg(INSET)
                            .hover(|s| s.bg(SELECTED))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .on_press(move || select_transcript_worker(ui, cid.clone()))
                            .child(text(glyph).text_size(px(10.5)).text_color(color))
                            .child(
                                text(format!("Nested · {}", ch.display_label))
                                    .text_size(px(11.))
                                    .text_color(TEXT),
                            ),
                    );
                }
                col = col.child(child_bar);
            }
        }

        // Standalone Subagent Inspector meta row.
        if !is_swarm && let Some(ref run) = selected {
            let mut left_meta = view()
                .flex_row()
                .items_center()
                .flex_wrap()
                .gap_1p5()
                .flex_1()
                .min_w(px(0.));
            if let Some(ref m) = run.model {
                left_meta = left_meta.child(inset_chip(m.clone(), MUTED));
            }
            if let Some(ref mode) = run.workspace_mode {
                left_meta = left_meta.child(inset_chip(mode.clone(), ACCENT));
            }
            left_meta = left_meta
                .child(
                    muted(move || {
                        agent_run_status_label(selected_live_state.with(|s| s.visual_state))
                    })
                    .text_size(px(11.))
                    .flex_shrink_0(),
                )
                .child(dynamic(move || {
                    let live = selected_live_state.get();
                    desktop_elapsed_el(
                        ui,
                        live.started_at,
                        live.finished_at,
                        live.visual_state == AgentRunVisualState::Running,
                    )
                    .unwrap_or_else(|| view().into_element())
                }))
                .child(when(
                    move || selected_step_count.get() > 0,
                    move || {
                        muted(move || {
                            let n = selected_step_count.get();
                            if n == 1 {
                                "1 tool".to_owned()
                            } else {
                                format!("{n} tools")
                            }
                        })
                        .font_family(MONO_FONT)
                        .text_size(px(10.5))
                        .tabular_nums()
                        .flex_shrink_0()
                    },
                ));

            let mut meta_row = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1p5()
                .child(left_meta);

            if let Some(ref wt) = run.worktree {
                meta_row = meta_row.child(render_worker_worktree_actions(ui, wt.clone()));
            }
            col = col.child(meta_row);
        }

        col.into_element()
    });

    let loading_initial: Memo<bool> = computed(move || {
        orch.transcript_data
            .with(|d| d.loading && d.items.is_empty())
    });
    let error_memo: Memo<String> = computed(move || orch.transcript_data.with(|d| d.error.clone()));
    let target_thread_memo: Memo<Option<String>> =
        computed(move || orch.transcript_data.with(|d| d.target_thread_id.clone()));
    let load_older_memo: Memo<(bool, bool)> =
        computed(move || orch.transcript_data.with(|d| (d.has_more, d.loading_older)));
    let nested_children_memo: Memo<Vec<HeaderRunSummary>> = computed(move || {
        if !is_swarm {
            return Vec::new();
        }
        orch.transcript_data.with(|data| {
            data.nested_runs
                .iter()
                .filter(|r| r.parent_run_id.as_deref() == Some(data.selected_run_id.as_str()))
                .map(header_run_summary)
                .collect()
        })
    });
    let projected_messages: Memo<Vec<ChatMessage>> = computed(move || {
        orch.transcript_data.with(|data| {
            let run_is_active = data
                .run
                .as_ref()
                .map(|r| r.status.is_active())
                .or_else(|| {
                    data.nested_runs
                        .iter()
                        .find(|r| r.id == data.selected_run_id)
                        .map(|r| r.status.is_active())
                })
                .unwrap_or(false);
            project_transcript_to_messages(
                &data.selected_run_id,
                &tid_body,
                &data.items,
                run_is_active,
            )
        })
    });
    let msg_ids: Memo<Vec<String>> =
        computed(move || projected_messages.with(|ms| ms.iter().map(|m| m.id.clone()).collect()));

    let tid_open = tid.clone();
    let tid_rows = tid;
    let items_scroll = scroll()
        .element_ref(&scroll_ref)
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .on_scroll(move |ev: &ScrollEvent| {
            let dist = ev.content_size.height.0 - ev.offset.y.0 - ev.size.height.0;
            let cur_follow = orch.transcript_follow.with(|f| *f);
            let near_bottom = canban_types::next_chat_follow_state(cur_follow, dist, 48.0);
            if near_bottom != cur_follow {
                orch.transcript_follow.replace(near_bottom);
            }
            let want_pill = !near_bottom && ev.content_size.height.0 > ev.size.height.0 + 48.0;
            if show_latest.get_untracked() != want_pill {
                show_latest.set(want_pill);
            }
        })
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .px_3()
                .py_2()
                .gap_0()
                .on_layout(move |bounds: &Bounds<Points>| {
                    let next_h = bounds.size.height.0;
                    let prev_h = last_layout_height.with(|h| *h);
                    if (next_h - prev_h).abs() > 0.5 {
                        last_layout_height.replace(next_h);
                        if orch.transcript_follow.with(|f| *f) {
                            scroll_ref.scroll_to_end(false);
                        }
                    }
                })
                .child(when(
                    move || loading_initial.get(),
                    || muted("Loading…").text_size(px(12.)),
                ))
                .child(dynamic(move || {
                    if loading_initial.get() {
                        return view().into_element();
                    }
                    let err = error_memo.get();
                    if err.is_empty() {
                        return view().into_element();
                    }
                    view()
                        .pb_2()
                        .child(label(err).text_size(px(12.)).text_color(ATTENTION))
                        .into_element()
                }))
                .child(dynamic(move || {
                    if loading_initial.get() {
                        return view().into_element();
                    }
                    let Some(target_tid) = target_thread_memo.get() else {
                        return view().into_element();
                    };
                    let open_tid = qualify_thread_id_for_parent(ui, &tid_open, &target_tid);
                    view()
                        .pb_2()
                        .child(compact_action(
                            "Open Bot Thread →",
                            Variant::Secondary,
                            move |_| {
                                state::open_thread(ui, open_tid.clone());
                            },
                        ))
                        .into_element()
                }))
                .child(dynamic(move || {
                    if loading_initial.get() {
                        return view().into_element();
                    }
                    let (has_more, loading_older) = load_older_memo.get();
                    if !has_more {
                        return view().into_element();
                    }
                    let label_text = if loading_older {
                        "Loading…"
                    } else {
                        "↑ Load older"
                    };
                    view()
                        .w_full()
                        .pb_2()
                        .gap_1p5()
                        .child(
                            compact_action(label_text, Variant::Quiet, move |_| {
                                load_older_transcript_items(ui);
                            })
                            .disabled(loading_older),
                        )
                        .child(hairline_sep())
                        .into_element()
                }))
                .child(each(
                    move || msg_ids.get(),
                    |id| id.clone(),
                    move |msg_id_sig, _| {
                        let msg_id = msg_id_sig.get_untracked();
                        let row_memo: Memo<Option<TranscriptMessageRow>> = computed(move || {
                            projected_messages.with(|ms| {
                                let pos = ms.iter().position(|m| m.id == msg_id)?;
                                let msg = &ms[pos];
                                let prev = pos.checked_sub(1).and_then(|i| ms.get(i));
                                let is_first = prev.is_none();
                                let grouped = prev.is_some_and(|p| {
                                    crate::chats::view::is_grouped_with_prev(p, msg)
                                });
                                let is_new_turn = prev.is_some_and(|p| {
                                    p.sender_kind != ChatSenderKind::User
                                        && msg.sender_kind == ChatSenderKind::User
                                });
                                Some(TranscriptMessageRow {
                                    msg: msg.clone(),
                                    is_first,
                                    grouped,
                                    is_new_turn,
                                })
                            })
                        });
                        let tid_msg = tid_rows.clone();
                        dynamic(move || match row_memo.get() {
                            Some(row) => crate::chats::view::render_transcript_message(
                                ui,
                                &tid_msg,
                                row.msg,
                                ui.now_ms(),
                                crate::chats::presenters::MessageLayoutFlags {
                                    is_first: row.is_first,
                                    grouped: row.grouped,
                                    is_new_turn: row.is_new_turn,
                                },
                            ),
                            None => view().into_element(),
                        })
                    },
                ))
                .child(dynamic(move || {
                    if loading_initial.get() {
                        return view().into_element();
                    }
                    let children = nested_children_memo.get();
                    if children.is_empty() {
                        return view().into_element();
                    }
                    let mut nested_col = view().w_full().min_w(px(0.)).pt_2().gap_1();
                    for ch in children {
                        let cid = ch.id;
                        let (glyph, color) = agent_run_glyph(ch.visual_state);
                        nested_col = nested_col.child(
                            press_target()
                                .self_start()
                                .pl_3()
                                .py_0p5()
                                .px_1p5()
                                .rounded(px(RADIUS_SM))
                                .hover(|s| s.bg(INSET))
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .on_press(move || select_transcript_worker(ui, cid.clone()))
                                .child(muted("└─").text_size(px(11.)))
                                .child(text(glyph).text_size(px(11.)).text_color(color))
                                .child(
                                    label(format!("Nested · {}", ch.display_label))
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .child(muted("▸").text_size(px(10.5))),
                        );
                    }
                    nested_col.into_element()
                })),
        );

    // Capability-gated Steer footer (Level 2A Swarm: Steer only; Standalone Subagent: full controls)
    // keyed on derived InteractiveControlCaps (NOT raw AgentRunStatus) so Running <-> Waiting
    // transitions never remount the Steer input or drop keyboard focus.
    let tid_caps = thread_id.to_owned();
    let footer_key: Memo<Option<TranscriptFooterKey>> = computed(move || {
        let from_td = orch.transcript_data.with(|td| {
            td.run.as_ref().cloned().or_else(|| {
                td.nested_runs
                    .iter()
                    .find(|w| w.id == td.selected_run_id)
                    .cloned()
            })
        });
        let run = from_td.or_else(|| {
            if !is_swarm {
                return None;
            }
            let selected_id = orch.transcript_data.with(|td| td.selected_run_id.clone());
            orch.swarm_data
                .with(|sw| sw.roster.iter().find(|w| w.id == selected_id).cloned())
        })?;
        let runtime_caps = runtime_orchestration_caps_for_thread(ui, &tid_caps);
        let has_child_session = run
            .provider_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let caps = control_caps_for_run(runtime_caps, run.status, has_child_session);
        let worker_label = run_display_label(&run);
        Some(TranscriptFooterKey {
            run_id: run.id,
            worker_label,
            steer: caps.steer,
            interrupt: caps.interrupt,
            kill: caps.kill,
            resume: caps.resume,
        })
    });
    let has_footer = computed(move || {
        footer_key.get().is_some_and(|k| {
            if is_swarm {
                k.steer
            } else {
                k.steer || k.interrupt || k.kill || k.resume
            }
        })
    });
    let control_footer = dynamic(move || {
        let Some(k) = footer_key.get() else {
            return view().into_element();
        };
        if is_swarm {
            if !k.steer {
                return view().into_element();
            }
        } else if !(k.steer || k.interrupt || k.kill || k.resume) {
            return view().into_element();
        }
        let run_id = k.run_id;
        let worker_label = k.worker_label;
        let rid_busy = run_id.clone();
        let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));

        let footer = view()
            .w_full()
            .px_2p5()
            .py_1p5()
            .bg(BACKGROUND)
            .border_t_1()
            .border_color(BORDER)
            .gap_1p5()
            .flex_shrink_0()
            .child(when(
                move || !orch.control_error.with(String::is_empty),
                move || {
                    label(move || orch.control_error.get())
                        .text_size(px(11.5))
                        .text_color(ATTENTION)
                },
            ));
        let mut row = view().w_full().flex_row().items_center().gap_1p5();
        if k.steer {
            let tid_enter = tid_footer.clone();
            let rid_enter = run_id.clone();
            let tid_s = tid_footer.clone();
            let rid_s = run_id.clone();
            let placeholder = if is_swarm {
                format!("Steer {worker_label}…")
            } else {
                "Steer worker…".to_owned()
            };
            row = row
                .child(
                    nsh_base::input()
                        .value(move || orch.steer_draft.get())
                        .on_change(move |v: &str| orch.steer_draft.set(v.to_owned()))
                        .on_submit(move |_: &str| {
                            let text = orch.steer_draft.get_untracked();
                            if !busy.get_untracked() && !text.trim().is_empty() {
                                send_run_control(
                                    ui,
                                    tid_enter.clone(),
                                    rid_enter.clone(),
                                    AgentRunControlAction::Steer { text },
                                );
                            }
                        })
                        .placeholder(placeholder)
                        .flex_1()
                        .min_w(px(0.))
                        .h(px(26.))
                        .px_2()
                        .rounded(px(RADIUS_SM))
                        .bg(INSET)
                        .text_size(px(11.5))
                        .text_color(TEXT),
                )
                .child(
                    compact_action("Send", Variant::Primary, move |_| {
                        let text = orch.steer_draft.get_untracked();
                        if !text.trim().is_empty() {
                            send_run_control(
                                ui,
                                tid_s.clone(),
                                rid_s.clone(),
                                AgentRunControlAction::Steer { text },
                            );
                        }
                    })
                    .disabled(move || busy.get() || orch.steer_draft.with(|s| s.trim().is_empty())),
                );
        } else {
            row = row.child(view().flex_1().min_w(px(0.)));
        }
        if !is_swarm {
            if k.interrupt {
                let tid_i = tid_footer.clone();
                let rid_i = run_id.clone();
                row = row.child(
                    compact_action("Interrupt", Variant::Quiet, move |_| {
                        send_run_control(
                            ui,
                            tid_i.clone(),
                            rid_i.clone(),
                            AgentRunControlAction::Interrupt,
                        );
                    })
                    .disabled(move || busy.get()),
                );
            }
            if k.kill {
                let tid_k = tid_footer.clone();
                let rid_k = run_id.clone();
                row = row.child(
                    compact_action("Stop", Variant::Quiet, move |_| {
                        send_run_control(
                            ui,
                            tid_k.clone(),
                            rid_k.clone(),
                            AgentRunControlAction::Cancel,
                        );
                    })
                    .disabled(move || busy.get()),
                );
            }
            if k.resume {
                let tid_r = tid_footer.clone();
                let rid_r = run_id.clone();
                row = row.child(
                    compact_action("Resume", Variant::Secondary, move |_| {
                        send_run_control(
                            ui,
                            tid_r.clone(),
                            rid_r.clone(),
                            AgentRunControlAction::Resume { text: None },
                        );
                    })
                    .disabled(move || busy.get()),
                );
            }
        }
        footer.child(row).into_element()
    });

    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(selector_bar)
        .child(items_scroll)
        .child(when(
            move || show_latest.get(),
            move || {
                let bottom_offset = if has_footer.get_untracked() {
                    px(52.)
                } else {
                    px(12.)
                };
                view()
                    .absolute()
                    .bottom(bottom_offset)
                    .right(px(12.))
                    .child(compact_action(
                        "↓ Latest",
                        Variant::Secondary,
                        move |_| {
                            show_latest.set(false);
                            orch.transcript_follow.replace(true);
                            scroll_ref.scroll_to_end(false);
                        },
                    ))
            },
        ))
        .child(control_footer)
}
