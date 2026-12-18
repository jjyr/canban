use super::inline::{
    approval_title_or_default, desktop_elapsed_el, desktop_status_indicator, hairline_sep,
    inset_chip, render_approval_action_buttons,
};
use super::model::*;
use super::rpc::*;
use super::{render_worker_worktree_actions, resolve_worker_worktree};
use crate::presenter::Ui;
use canban_types::{AgentRunControlAction, PendingAction};
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

fn render_roster_approval_row(
    ui: Ui,
    worker_label: Option<String>,
    action_id: String,
    pending_action: Option<PendingAction>,
) -> View {
    let title = approval_title_or_default(pending_action.as_ref());
    let body: Option<String> = pending_action.as_ref().and_then(|a| {
        a.payload
            .get("body")
            .or_else(|| a.payload.get("command"))
            .or_else(|| a.payload.get("summary"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });

    let mut header = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5();
    if let Some(w_lbl) = worker_label {
        header = header.child(attention_chip_owned(w_lbl));
    }
    header = header.child(
        label(title)
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(TEXT)
            .truncate()
            .flex_1()
            .min_w(px(0.)),
    );

    let mut block = view().w_full().min_w(px(0.)).gap_1().child(header);
    if let Some(b) = body {
        block = block.child(
            muted(truncate_inline(&b, 180))
                .text_size(px(11.5))
                .select_text(),
        );
    }
    block.child(render_approval_action_buttons(
        ui,
        action_id,
        pending_action.as_ref(),
    ))
}

pub(super) fn attention_chip_owned(label_text: String) -> View {
    view()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .bg(ATTENTION_SURFACE)
        .flex_shrink_0()
        .child(
            text(label_text)
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ATTENTION),
        )
}

pub(super) fn render_inspector_roster_tab(ui: Ui, thread_id: &str) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
    let tid_render = thread_id.to_owned();
    let thread_actions: Memo<Vec<PendingAction>> = computed(move || {
        ui.snapshot.with(|s| {
            s.pending_actions
                .iter()
                .filter(|a| pending_action_matches_thread(&a.thread_id, &tid))
                .cloned()
                .collect()
        })
    });
    scroll()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .child(dynamic(move || {
            let data = orch.swarm_data.get();
            let pending_actions = thread_actions.get();
            let runtime_caps = runtime_orchestration_caps_for_thread(ui, &tid_render);
            let mut col = view().w_full().min_w(px(0.)).bg(BACKGROUND);

            if data.loading && data.swarm.is_none() {
                return col
                    .px_3()
                    .py_2p5()
                    .child(muted("Loading…").text_size(px(12.)))
                    .into_element();
            }
            if !data.error.is_empty() {
                col = col.child(
                    view()
                        .w_full()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(
                            label(data.error.clone())
                                .text_size(px(12.))
                                .text_color(DANGER),
                        ),
                );
            }

            // 1. Pinned Approvals Section (ONLY when attention_count > 0; 2px ATTENTION left rail).
            let mut approvals: Vec<(Option<String>, String, Option<PendingAction>)> = Vec::new();
            let mut seen_action_ids: BTreeSet<String> = BTreeSet::new();
            for worker in &data.roster {
                if classify_agent_run_enum(worker.status) == AgentRunVisualState::WaitingPermission
                    && let Some(ref aid) = worker.pending_action_id
                    && let Some(pa) = lookup_inline_pending_action(&pending_actions, aid)
                    && seen_action_ids.insert(aid.clone())
                {
                    approvals.push((Some(run_display_label(worker)), aid.clone(), pa));
                }
            }
            for pa in &pending_actions {
                if pa.status.is_open()
                    && seen_action_ids.insert(pa.id.clone())
                    && let Some(tag) = pending_action_source_tag(pa)
                {
                    approvals.push((Some(tag), pa.id.clone(), Some(pa.clone())));
                }
            }

            if !approvals.is_empty() {
                let mut approvals_body = view()
                    .flex_1()
                    .min_w(px(0.))
                    .pl_2p5()
                    .pr_3()
                    .py_2()
                    .gap_2()
                    .child(
                        text(format!("APPROVALS · {}", approvals.len()))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ATTENTION),
                    );
                for (idx, (worker_tag, aid, pa)) in approvals.into_iter().enumerate() {
                    if idx > 0 {
                        approvals_body = approvals_body.child(hairline_sep());
                    }
                    approvals_body =
                        approvals_body.child(render_roster_approval_row(ui, worker_tag, aid, pa));
                }
                col = col.child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_stretch()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(
                            view()
                                .w(px(2.))
                                .flex_shrink_0()
                                .self_stretch()
                                .bg(ATTENTION),
                        )
                        .child(approvals_body),
                );
            }

            // 2. Flat High-Density Worker Rows (1px hairlines, 2px semantic left rails).
            col = col.child(
                view()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        muted(format!("WORKERS · {}", data.roster.len()))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .tabular_nums(),
                    ),
            );

            for worker in &data.roster {
                let st = classify_agent_run_enum(worker.status);
                let rail_color = agent_run_rail_color(st);
                let worker_label = run_display_label(worker);
                let wid_open = worker.id.clone();
                let wid_trace = worker.id.clone();
                let elapsed_el = desktop_elapsed_el(
                    ui,
                    (worker.started_at > 0).then_some(worker.started_at),
                    worker.finished_at,
                    st == AgentRunVisualState::Running,
                );
                let model_chip = worker
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let ws_mode_chip = worker
                    .workspace_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("inherit"))
                    .map(str::to_owned);

                // Line 1: live dot + @name + model chip + workspace_mode chip + live elapsed + step_count
                let mut line1 = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        press_target()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w(px(0.))
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .on_press(move || select_transcript_worker(ui, wid_open.clone()))
                            .child(desktop_status_indicator(st))
                            .child(
                                label(worker_label)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(TEXT)
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    );
                if let Some(m) = model_chip {
                    line1 = line1.child(inset_chip(m, MUTED));
                }
                if let Some(mode) = ws_mode_chip {
                    line1 = line1.child(inset_chip(mode, ACCENT));
                }
                if worker.depth > 1 {
                    line1 = line1.child(inset_chip(format!("d{}", worker.depth), MUTED));
                }
                line1 = line1.child(view().flex_1().min_w(px(0.)));
                if let Some(el) = elapsed_el {
                    line1 = line1.child(el);
                }
                if worker.step_count > 0 {
                    let steps_txt = if worker.step_count == 1 {
                        "1 tool".to_owned()
                    } else {
                        format!("{} tools", worker.step_count)
                    };
                    line1 = line1.child(
                        muted(steps_txt)
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }

                // Line 2: error (DANGER when failed) OR latest_activity OR task summary
                let line2: Option<AnyElement> = if st == AgentRunVisualState::Failed
                    && let Some(err) = worker
                        .error
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    Some(
                        label(truncate_inline(err, 180))
                            .text_size(px(11.5))
                            .text_color(DANGER)
                            .select_text()
                            .into_element(),
                    )
                } else if let Some(act) = worker
                    .latest_activity
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(
                        muted(truncate_inline(act, 140))
                            .text_size(px(11.5))
                            .truncate()
                            .min_w(px(0.))
                            .into_element(),
                    )
                } else if !worker.task.trim().is_empty() {
                    Some(
                        muted(truncate_inline(&worker.task, 140))
                            .text_size(px(11.5))
                            .truncate()
                            .min_w(px(0.))
                            .into_element(),
                    )
                } else {
                    Some(
                        muted(agent_run_status_label(st))
                            .text_size(px(11.5))
                            .into_element(),
                    )
                };

                // Line 3: Trace › + capability-gated Steer/Stop/Resume + Cross-Workbench Worktree buttons
                let has_child_session = worker
                    .provider_session_id
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let ctrl_caps =
                    control_caps_for_run(runtime_caps, worker.status, has_child_session);
                let rid_busy = worker.id.clone();
                let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));

                let mut left_actions = view()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || select_transcript_worker(ui, wid_trace.clone()))
                            .child(
                                text("Trace ›")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(ACCENT),
                            ),
                    );

                if ctrl_caps.steer {
                    let rid_toggle = worker.id.clone();
                    left_actions = left_actions.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                if busy.get_untracked() {
                                    return;
                                }
                                orch.inline_steer_open.update(|cur| {
                                    if cur.as_deref() == Some(rid_toggle.as_str()) {
                                        *cur = None;
                                    } else {
                                        *cur = Some(rid_toggle.clone());
                                    }
                                });
                            })
                            .child(
                                text("Steer")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED),
                            ),
                    );
                }
                if ctrl_caps.kill {
                    let tid_k = tid_render.clone();
                    let rid_k = worker.id.clone();
                    left_actions = left_actions.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                if !busy.get_untracked() {
                                    send_run_control(
                                        ui,
                                        tid_k.clone(),
                                        rid_k.clone(),
                                        AgentRunControlAction::Cancel,
                                    );
                                }
                            })
                            .child(
                                text("Stop")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED),
                            ),
                    );
                }
                if ctrl_caps.resume {
                    let tid_r = tid_render.clone();
                    let rid_r = worker.id.clone();
                    left_actions = left_actions.child(
                        press_target()
                            .h(px(20.))
                            .px_1p5()
                            .rounded(px(4.))
                            .hover(|s| s.bg(INSET))
                            .focus(|s| s.border_1().border_color(ACCENT))
                            .items_center()
                            .justify_center()
                            .on_press(move || {
                                if !busy.get_untracked() {
                                    send_run_control(
                                        ui,
                                        tid_r.clone(),
                                        rid_r.clone(),
                                        AgentRunControlAction::Resume { text: None },
                                    );
                                }
                            })
                            .child(
                                text("Resume")
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED),
                            ),
                    );
                }

                let mut actions_row = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(left_actions);

                if let Some(wt) = resolve_worker_worktree(ui, &tid_render, worker) {
                    actions_row = actions_row.child(render_worker_worktree_actions(ui, wt));
                }

                let mut worker_body = view()
                    .flex_1()
                    .min_w(px(0.))
                    .pl_2p5()
                    .pr_3()
                    .py_2()
                    .gap_1()
                    .child(line1)
                    .children(line2)
                    .child(actions_row);

                if ctrl_caps.steer {
                    let rid_check = worker.id.clone();
                    let tid_send = tid_render.clone();
                    let rid_send = worker.id.clone();
                    let steer_open = computed(move || {
                        orch.inline_steer_open
                            .with(|open| open.as_deref() == Some(rid_check.as_str()))
                    });
                    worker_body = worker_body.child(when(
                        move || steer_open.get(),
                        move || {
                            let tid_submit = tid_send.clone();
                            let rid_submit = rid_send.clone();
                            let tid_btn = tid_send.clone();
                            let rid_btn = rid_send.clone();
                            view()
                                .w_full()
                                .pt_0p5()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    nsh_base::input()
                                        .value(move || orch.inline_steer_draft.get())
                                        .on_change(move |v: &str| {
                                            orch.inline_steer_draft.set(v.to_owned())
                                        })
                                        .on_submit(move |_: &str| {
                                            let txt = orch.inline_steer_draft.get_untracked();
                                            if !busy.get_untracked() && !txt.trim().is_empty() {
                                                send_run_control(
                                                    ui,
                                                    tid_submit.clone(),
                                                    rid_submit.clone(),
                                                    AgentRunControlAction::Steer { text: txt },
                                                );
                                            }
                                        })
                                        .placeholder("Steer worker…")
                                        .flex_1()
                                        .min_w(px(0.))
                                        .h(px(26.))
                                        .px_2()
                                        .rounded(px(5.))
                                        .bg(INSET)
                                        .text_size(px(11.5))
                                        .text_color(TEXT),
                                )
                                .child(
                                    compact_action("Send", Variant::Primary, move |_| {
                                        let txt = orch.inline_steer_draft.get_untracked();
                                        if !txt.trim().is_empty() {
                                            send_run_control(
                                                ui,
                                                tid_btn.clone(),
                                                rid_btn.clone(),
                                                AgentRunControlAction::Steer { text: txt },
                                            );
                                        }
                                    })
                                    .disabled(move || {
                                        busy.get()
                                            || orch.inline_steer_draft.with(|s| s.trim().is_empty())
                                    }),
                                )
                        },
                    ));
                }

                let worker_row = view()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_stretch()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(
                        view()
                            .w(px(2.))
                            .flex_shrink_0()
                            .self_stretch()
                            .bg(rail_color),
                    )
                    .child(worker_body);

                col = col.child(worker_row);
            }

            // 3. Plan Checklist (1px top hairline, parity with backend compute_plan_progress).
            if let Some(plan) = compute_swarm_plan_progress(&data.plan_steps) {
                let mut owner_to_run_id: BTreeMap<String, String> = BTreeMap::new();
                for w in &data.roster {
                    if let Some(ref rn) = w.roster_name {
                        let key = normalize_handle(rn);
                        if !key.is_empty() {
                            owner_to_run_id.insert(key, w.id.clone());
                        }
                    }
                    let role_key = normalize_handle(&w.role);
                    if !role_key.is_empty() {
                        owner_to_run_id
                            .entry(role_key)
                            .or_insert_with(|| w.id.clone());
                    }
                }

                let mut plan_sec = view().w_full().min_w(px(0.)).px_3().py_2().gap_1p5().child(
                    muted(format!("PLAN · {}/{}", plan.done, plan.total))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .tabular_nums(),
                );
                for step in &data.plan_steps {
                    let (glyph, color) = plan_step_glyph_and_color(&step.status);
                    let is_muted_step = matches!(
                        step.status.trim().to_ascii_lowercase().as_str(),
                        "done" | "completed" | "skipped"
                    );
                    let mut step_row = view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            text(glyph)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .flex_shrink_0(),
                        )
                        .child(
                            label(step.label.clone())
                                .text_size(px(12.))
                                .text_color(if is_muted_step { MUTED } else { TEXT })
                                .flex_1()
                                .min_w(px(0.)),
                        );
                    if let Some(owner) = step
                        .owner
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let owner_display = format!("@{}", owner.trim_start_matches('@'));
                        if let Some(run_id) = owner_to_run_id.get(&normalize_handle(owner)).cloned()
                        {
                            step_row = step_row.child(
                                press_target()
                                    .px_1()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .hover(|s| s.bg(INSET))
                                    .focus(|s| s.border_1().border_color(ACCENT))
                                    .flex_shrink_0()
                                    .on_press(move || select_transcript_worker(ui, run_id.clone()))
                                    .child(
                                        muted(owner_display)
                                            .font_family(MONO_FONT)
                                            .text_size(px(10.5)),
                                    ),
                            );
                        } else {
                            step_row = step_row.child(
                                muted(owner_display)
                                    .font_family(MONO_FONT)
                                    .text_size(px(10.5))
                                    .flex_shrink_0(),
                            );
                        }
                    }
                    plan_sec = plan_sec.child(step_row);
                }
                col = col.child(plan_sec);
            }

            col.into_element()
        }))
}
