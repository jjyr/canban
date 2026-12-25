use super::model::*;
use super::rpc::*;
use crate::chats::state;
use crate::presenter::Ui;
use canban_runtimes::InteractiveControlCaps;
use canban_types::{
    AgentRunControlAction, AgentRunStatus, ChatContentPart, PendingAction, SwarmBoardPreview,
    SwarmPlanProgress, SwarmStatus, SwarmWorkerSummary,
};
use canban_ui_kit::tokens::*;
use canban_ui_kit::*;
use nsh_core::prelude::*;
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Desktop Native Rendering (flat 2px left rail + 1px hairlines, zero nested borders)
// ---------------------------------------------------------------------------

pub(super) fn desktop_status_indicator(state: AgentRunVisualState) -> AnyElement {
    match state {
        AgentRunVisualState::Running => live_dot(ACCENT).into_element(),
        AgentRunVisualState::Waiting => status_dot(MUTED).into_element(),
        AgentRunVisualState::WaitingPermission => status_dot(ATTENTION).into_element(),
        _ => {
            let (glyph, color) = agent_run_glyph(state);
            text(glyph)
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .flex_shrink_0()
                .into_element()
        }
    }
}

pub(crate) fn desktop_elapsed_el(
    ui: Ui,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    is_running: bool,
) -> Option<AnyElement> {
    match (started_at, finished_at) {
        (Some(start), Some(end)) if start > 0 => Some(
            muted(state::format_elapsed_streaming(start, end))
                .text_size(px(11.))
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        (Some(start), None) if start > 0 && is_running => Some(
            text(move || {
                let now = ui.runtime_clock.get().max(ui.now_ms());
                state::format_elapsed_streaming(start, now)
            })
            .text_size(px(11.))
            .text_color(MUTED)
            .tabular_nums()
            .flex_shrink_0()
            .into_element(),
        ),
        (Some(start), None) if start > 0 => {
            let now = ui.runtime_clock.get_untracked().max(ui.now_ms());
            Some(
                muted(state::format_elapsed_streaming(start, now))
                    .text_size(px(11.))
                    .tabular_nums()
                    .flex_shrink_0()
                    .into_element(),
            )
        }
        _ => None,
    }
}

pub(super) fn desktop_live_relative_time_el(ui: Ui, ts_ms: u64) -> Option<AnyElement> {
    if ts_ms == 0 {
        return None;
    }
    Some(
        text(move || {
            let now = ui.runtime_clock.get().max(ui.now_ms());
            state::format_message_timestamp(ts_ms, now)
        })
        .text_size(px(11.))
        .text_color(MUTED)
        .tabular_nums()
        .flex_shrink_0()
        .into_element(),
    )
}

pub(super) fn hairline_sep() -> View {
    view().w_full().h(px(1.)).bg(BORDER).flex_shrink_0()
}

pub(super) fn inset_chip(label_text: String, color: ThemeColor) -> View {
    view()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .bg(INSET)
        .flex_shrink_0()
        .child(
            text(label_text)
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color),
        )
}

pub(super) fn attention_chip(label_text: &'static str) -> View {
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

pub(super) fn approval_title_or_default(pending_action: Option<&PendingAction>) -> String {
    pending_action
        .map(|a| a.title.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Approval required".to_owned())
}

pub(super) fn render_approval_action_buttons(
    ui: Ui,
    action_id: String,
    pending_action: Option<&PendingAction>,
) -> View {
    let options: Vec<canban_types::ActionCardOption> = pending_action
        .and_then(|a| a.payload.get("options"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let effective_options = if options.is_empty() {
        vec![
            canban_types::ActionCardOption {
                id: "approve".into(),
                label: "Approve".into(),
                style: Some("primary".into()),
            },
            canban_types::ActionCardOption {
                id: "reject".into(),
                label: "Reject".into(),
                style: Some("secondary".into()),
            },
        ]
    } else {
        options
    };
    let aid_busy = action_id.clone();
    let busy = computed(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy)));
    let mut btn_row = view().flex_row().flex_wrap().items_center().gap_1p5();
    for opt in effective_options {
        let aid = action_id.clone();
        let opt_id = opt.id.clone();
        let opt_label = opt.label.clone();
        let variant = crate::chats::view::action_option_variant(&opt);
        btn_row = btn_row.child(
            compact_action(opt.label, variant, move |_| {
                state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .disabled(move || busy.get()),
        );
    }
    btn_row
}

fn render_inline_approval_block(
    ui: Ui,
    action_id: String,
    pending_action: Option<PendingAction>,
) -> View {
    let raw_title = approval_title_or_default(pending_action.as_ref());
    let title = crate::tool_display::clean_action_card_title(&raw_title);
    let effective_status = pending_action
        .as_ref()
        .map(|a| a.status.as_str())
        .unwrap_or("open");

    if effective_status != "open" {
        let (rail_color, glyph, status_label) =
            crate::chats::view::action_terminal_presentation(effective_status);
        let target_hint = pending_action
            .as_ref()
            .and_then(|a| crate::tool_display::extract_approval_target_hint(&a.payload))
            .filter(|h| !title.contains(h.as_str()));
        let collapsed_label = match target_hint {
            Some(hint) => format!("{title} · {hint}"),
            None => title,
        };
        return view()
            .w_full()
            .min_w(px(0.))
            .pt_1()
            .gap_1()
            .child(hairline_sep())
            .child(
                view()
                    .w_full()
                    .pl_2()
                    .border_l(px(2.))
                    .border_color(rail_color)
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.))
                    .child(
                        text(glyph)
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rail_color)
                            .flex_shrink_0(),
                    )
                    .child(
                        muted(collapsed_label)
                            .text_size(px(11.5))
                            .truncate()
                            .min_w(px(0.))
                            .flex_1(),
                    )
                    .child(muted(status_label).text_size(px(11.)).flex_shrink_0()),
            );
    }

    let host_offline = pending_action.as_ref().is_some_and(|a| a.host_offline);
    let approval_fields = pending_action
        .as_ref()
        .map(|a| crate::tool_display::extract_approval_fields(&a.payload))
        .unwrap_or_default();
    let preview: Option<String> = if approval_fields.is_empty() {
        pending_action
            .as_ref()
            .and_then(|a| crate::chats::view::extract_action_card_preview("", &a.payload))
    } else {
        None
    };

    let mut header = view()
        .flex_row()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .child(
            label(title)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(TEXT)
                .truncate()
                .min_w(px(0.))
                .flex_1()
                .select_text(),
        );
    if host_offline {
        header = header.child(status("Offline", Tone::Neutral));
    }

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .pt_1()
        .gap_1p5()
        .child(hairline_sep())
        .child(header);
    if !approval_fields.is_empty() {
        block = block.child(crate::chats::view::render_approval_fields_rows(
            &approval_fields,
        ));
    } else if let Some(p) = preview {
        block = block.child(
            muted(truncate_inline(&p, 180))
                .font_family(MONO_FONT)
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_subagent_group(
    ui: Ui,
    thread_id: &str,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    parent_msg_streaming: bool,
    pending_actions: &[PendingAction],
    expanded_keys: Signal<BTreeSet<String>>,
) -> AnyElement {
    if parts.len() == 1 {
        let key = format!("{msg_id}:subagent:{start_idx}");
        return render_single_subagent_row(
            ui,
            thread_id,
            msg_id,
            &key,
            &parts[0],
            pending_actions,
            expanded_keys,
        );
    }

    let group_key = format!("{msg_id}:subagent-group:{start_idx}");
    let group_key_check = group_key.clone();
    let group_key_toggle = group_key.clone();
    let parts_for_eval = parts.to_vec();
    let expanded = computed(move || {
        expanded_keys.with(|set| {
            is_subagent_group_expanded(&group_key_check, &parts_for_eval, parent_msg_streaming, set)
        })
    });
    let (header_label, group_state) = format_subagent_group_header(parts);
    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();
    let msg_id_owned = msg_id.to_owned();
    let thread_id_owned = thread_id.to_owned();
    let pending_owned = pending_actions.to_vec();

    let header_btn = press_target()
        .self_start()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1p5()
        .rounded(px(5.))
        .hover(|s| s.bg(INSET))
        .on_press(move || {
            let cur = expanded.get_untracked();
            toggle_pinned_expansion(ui, &group_key_toggle, cur);
        })
        .child(desktop_status_indicator(group_state))
        .child(
            label(header_label)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(
                    if matches!(
                        group_state,
                        AgentRunVisualState::Running | AgentRunVisualState::WaitingPermission
                    ) {
                        TEXT
                    } else {
                        MUTED
                    },
                ),
        )
        .child(muted(move || if expanded.get() { "▾" } else { "▸" }).text_size(px(11.)));

    view()
        .w_full()
        .min_w(px(0.))
        .gap_1p5()
        .child(header_btn)
        .child(when(
            move || expanded.get(),
            move || {
                let mut list = view().w_full().min_w(px(0.)).gap_1p5().pl_2();
                for (part_idx, part) in &owned_parts {
                    let key = format!("{msg_id_owned}:subagent:{part_idx}");
                    list = list.child(render_single_subagent_row(
                        ui,
                        &thread_id_owned,
                        &msg_id_owned,
                        &key,
                        part,
                        &pending_owned,
                        expanded_keys,
                    ));
                }
                list
            },
        ))
        .into_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_single_subagent_row(
    ui: Ui,
    thread_id: &str,
    msg_id: &str,
    part_key: &str,
    part: &ChatContentPart,
    pending_actions: &[PendingAction],
    expanded_keys: Signal<BTreeSet<String>>,
) -> AnyElement {
    let ChatContentPart::Subagent {
        id,
        role,
        model,
        status,
        task,
        latest_activity,
        steps,
        summary,
        error,
        started_at,
        finished_at,
        target_thread_id,
        run_id,
        nested_run_count,
        child_session_id,
        step_count,
        has_transcript,
        pending_action_id,
        visibility_tier,
        ..
    } = part
    else {
        return view().into_element();
    };

    let row_key = if id.is_empty() {
        part_key.to_owned()
    } else {
        format!("{part_key}:{id}")
    };
    let status_owned = status.clone();
    let row_key_check = row_key.clone();
    let row_key_toggle = row_key.clone();
    let expanded = computed(move || {
        expanded_keys.with(|set| is_subagent_row_expanded(&row_key_check, &status_owned, set))
    });

    let steps_key = format!("{row_key}:steps");
    let toggle_steps_key = steps_key.clone();
    let steps_key_check = steps_key.clone();
    let steps_expanded = computed(move || expanded_keys.with(|s| s.contains(&steps_key_check)));

    let run_status = AgentRunStatus::from_str_lossy(status);
    let visual_state = classify_agent_run_enum(run_status);
    let accent = agent_run_rail_color(visual_state);
    let role_text = if role.trim().is_empty() {
        "Subagent".to_owned()
    } else {
        role.trim().to_owned()
    };
    let model_text = model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let elapsed_el = desktop_elapsed_el(
        ui,
        *started_at,
        *finished_at,
        visual_state == AgentRunVisualState::Running,
    );

    let (preview_text, preview_is_error) = if visual_state == AgentRunVisualState::Failed {
        if let Some(err) = error.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(err, 96)), true)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 96)), false)
        } else {
            (None, false)
        }
    } else if visual_state == AgentRunVisualState::Completed {
        if let Some(sum) = summary.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(sum, 96)), false)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 96)), false)
        } else if !task.trim().is_empty() {
            (Some(truncate_inline(task, 96)), false)
        } else {
            (None, false)
        }
    } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
        (Some(truncate_inline(act, 96)), false)
    } else if !task.trim().is_empty() {
        (Some(truncate_inline(task, 96)), false)
    } else {
        (None, false)
    };

    let row_hovered = signal(false);
    let mut header_press = press_target()
        .flex_1()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1()
        .rounded(px(4.))
        .hover(|s| s.bg(INSET))
        .on_press(move || {
            let cur = expanded.get_untracked();
            toggle_pinned_expansion(ui, &row_key_toggle, cur);
        })
        .child(desktop_status_indicator(visual_state))
        .child(
            label(role_text.clone())
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_shrink_0(),
        );

    if *nested_run_count > 0 {
        header_press = header_press.child(inset_chip(format!("+{nested_run_count} nested"), MUTED));
    }
    if visual_state == AgentRunVisualState::WaitingPermission {
        header_press = header_press.child(attention_chip("Approval"));
    }

    if let Some(preview) = preview_text {
        let preview_label = label(preview)
            .text_size(px(11.5))
            .text_color(if preview_is_error { DANGER } else { MUTED })
            .truncate()
            .min_w(px(0.))
            .flex_1();
        header_press = header_press.child(preview_label);
    } else {
        header_press = header_press.child(view().flex_1().min_w(px(0.)));
    }

    if model_text.is_some() || elapsed_el.is_some() {
        let mut right_meta = view().flex_row().items_center().gap_1().flex_shrink_0();
        if let Some(m) = model_text {
            right_meta = right_meta.child(
                muted(m)
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .flex_shrink_0(),
            );
            if elapsed_el.is_some() {
                right_meta = right_meta.child(muted("·").text_size(px(11.)).flex_shrink_0());
            }
        }
        if let Some(elapsed) = elapsed_el {
            right_meta = right_meta.child(elapsed);
        }
        header_press = header_press.child(right_meta);
    }

    header_press = header_press.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .on_mouse_enter(move |_: &MouseEvent| row_hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| row_hovered.set(false))
        .child(header_press);

    let canonical_run_id = run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!id.trim().is_empty()).then_some(id.trim()))
        .map(str::to_owned);

    if should_show_transcript_action(*visibility_tier, *has_transcript)
        && let Some(rid) = canonical_run_id.clone()
    {
        let open_tid = thread_id.to_owned();
        let open_role = role_text.clone();
        let open_mid = (!msg_id.is_empty()).then(|| msg_id.to_owned());
        header_row = header_row.child(
            view()
                .flex_shrink_0()
                .opacity(move || {
                    if row_hovered.get() || expanded.get() {
                        1.0_f32
                    } else {
                        0.0_f32
                    }
                })
                .pointer_events(move || {
                    if row_hovered.get() || expanded.get() {
                        PointerEvents::Auto
                    } else {
                        PointerEvents::None
                    }
                })
                .child(compact_action(
                    "Transcript ↗",
                    Variant::Quiet,
                    move |_| {
                        open_subagent_inspector(
                            ui,
                            open_tid.clone(),
                            rid.clone(),
                            open_role.clone(),
                            open_mid.clone(),
                        );
                    },
                )),
        );
    }

    if let Some(tid) = target_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let open_tid = qualify_thread_id_for_parent(ui, thread_id, tid);
        header_row = header_row.child(compact_action("Open →", Variant::Quiet, move |_| {
            state::open_thread(ui, open_tid.clone());
        }));
    }

    let task_owned = task.trim().to_owned();
    let steps_owned = steps.clone();
    let show_steps = should_show_subagent_steps(*visibility_tier, *step_count, steps.len());
    let steps_label = format_subagent_steps_label(*step_count, steps.len());
    let summary_owned = summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let error_owned = error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let pending_action_id_owned = pending_action_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let _ = pending_actions;
    let inline_approval_state: Memo<Option<Option<PendingAction>>> = {
        let aid_check = pending_action_id_owned.clone();
        computed(move || {
            if visual_state != AgentRunVisualState::WaitingPermission {
                return None;
            }
            let aid = aid_check.as_deref()?;
            ui.snapshot
                .with(|s| lookup_inline_pending_action(&s.pending_actions, aid))
        })
    };

    let runtime_caps = runtime_orchestration_caps_for_thread(ui, thread_id);
    let ctrl_caps = control_caps_for_run(
        runtime_caps,
        run_status,
        child_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
    );
    let ctrl_run_id = canonical_run_id;
    let ctrl_thread_id = thread_id.to_owned();

    let effective_thread_id = ui.snapshot.with_untracked(|s| {
        let parent_host = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| s.host_of(thread_id));
        let Some(raw_tid) = target_thread_id
            .as_deref()
            .map(str::trim)
            .filter(|tid| !tid.is_empty())
        else {
            return thread_id.to_owned();
        };
        let candidate =
            if parent_host != "local" && canban_types::split_qualified_host_id(raw_tid).is_none() {
                canban_types::qualify_host_id(parent_host, raw_tid)
            } else {
                raw_tid.to_owned()
            };
        let candidate_host = canban_types::split_qualified_host_id(&candidate)
            .map(|(h, _)| h)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| s.host_of(&candidate));
        if candidate_host == parent_host && s.chat_threads.iter().any(|t| t.id == candidate) {
            candidate
        } else {
            thread_id.to_owned()
        }
    });

    view()
        .w_full()
        .min_w(px(0.))
        .pl_2p5()
        .py_0p5()
        .border_l(px(2.))
        .border_color(accent)
        .gap_0p5()
        .child(header_row)
        .child(when(
            move || expanded.get(),
            move || {
                let mut detail = view()
                    .w_full()
                    .min_w(px(0.))
                    .pl_1()
                    .pt_1()
                    .pb_0p5()
                    .gap_1p5();
                if !task_owned.is_empty() {
                    detail =
                        detail.child(muted(task_owned.clone()).text_size(px(12.)).select_text());
                }
                if let Some(ref aid) = pending_action_id_owned {
                    let aid_render = aid.clone();
                    detail = detail.child(dynamic(move || match inline_approval_state.get() {
                        Some(pa) => {
                            render_inline_approval_block(ui, aid_render.clone(), pa).into_element()
                        }
                        None => view().into_element(),
                    }));
                }
                if show_steps {
                    let toggle_steps = toggle_steps_key.clone();
                    let steps_list_data = steps_owned.clone();
                    let label_copy = steps_label.clone();
                    detail = detail
                        .child(
                            press_target()
                                .self_start()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .py_0p5()
                                .px_1()
                                .rounded(px(4.))
                                .hover(|s| s.bg(INSET))
                                .on_press(move || {
                                    state::toggle_tool_expanded(ui, toggle_steps.clone());
                                })
                                .child(
                                    muted(label_copy)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .child(
                                    muted(move || if steps_expanded.get() { "▾" } else { "▸" })
                                        .text_size(px(10.5)),
                                ),
                        )
                        .child(when(
                            move || steps_expanded.get(),
                            move || {
                                let mut col = view().w_full().min_w(px(0.)).pl_2().gap_1();
                                for step in &steps_list_data {
                                    let (glyph, color) =
                                        match step.status.trim().to_ascii_lowercase().as_str() {
                                            "completed" | "done" | "ok" => ("✓", SUCCESS),
                                            "failed" | "error" => ("!", ATTENTION),
                                            "running" | "in_progress" | "pending" | "" => {
                                                ("●", ACCENT)
                                            }
                                            _ => ("○", MUTED),
                                        };
                                    let mut step_row = view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            text(glyph)
                                                .text_size(px(11.))
                                                .text_color(color)
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            label(step.name.clone())
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .flex_shrink_0(),
                                        );
                                    if let Some(step_detail) = step
                                        .detail
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        step_row = step_row.child(
                                            muted(truncate_inline(step_detail, 96))
                                                .text_size(px(11.5))
                                                .truncate()
                                                .min_w(px(0.))
                                                .flex_1(),
                                        );
                                    }
                                    col = col.child(step_row);
                                }
                                col
                            },
                        ));
                }
                if let Some(sum) = summary_owned.as_deref() {
                    detail = detail.child(crate::chats::view::chat_rich_reader_pub(
                        ui,
                        &effective_thread_id,
                        sum,
                    ));
                }
                if let Some(err) = error_owned.as_deref() {
                    detail = detail.child(
                        label(err.to_owned())
                            .text_size(px(12.))
                            .text_color(ATTENTION)
                            .select_text(),
                    );
                }
                if ctrl_caps.any()
                    && let Some(ref rid) = ctrl_run_id
                {
                    detail = detail.child(render_inline_control_bar(
                        ui,
                        ctrl_thread_id.clone(),
                        rid.clone(),
                        ctrl_caps,
                    ));
                }
                detail
            },
        ))
        .into_element()
}

pub(super) fn render_inline_control_bar(
    ui: Ui,
    thread_id: String,
    run_id: String,
    caps: InteractiveControlCaps,
) -> View {
    let orch = ui.chats.orchestration;
    let rid_busy = run_id.clone();
    let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));
    let rid_steer_check = run_id.clone();
    let steer_open = computed(move || {
        orch.inline_steer_open
            .with(|open| open.as_deref() == Some(rid_steer_check.as_str()))
    });

    let mut actions = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .pt_0p5();

    let mut left = view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_1()
        .min_w(px(0.));
    if caps.steer {
        let rid_toggle = run_id.clone();
        left = left.child(
            compact_action("Steer…", Variant::Secondary, move |_| {
                orch.inline_steer_open.update(|cur| {
                    if cur.as_deref() == Some(rid_toggle.as_str()) {
                        *cur = None;
                    } else {
                        *cur = Some(rid_toggle.clone());
                    }
                });
            })
            .disabled(move || busy.get()),
        );
    }
    if caps.resume {
        let tid = thread_id.clone();
        let rid = run_id.clone();
        left = left.child(
            compact_action("Resume", Variant::Secondary, move |_| {
                send_run_control(
                    ui,
                    tid.clone(),
                    rid.clone(),
                    AgentRunControlAction::Resume { text: None },
                );
            })
            .disabled(move || busy.get()),
        );
    }
    actions = actions.child(left);

    let mut right = view().flex_row().items_center().gap_1().flex_shrink_0();
    if caps.interrupt {
        let tid = thread_id.clone();
        let rid = run_id.clone();
        right = right.child(
            compact_action("Interrupt", Variant::Quiet, move |_| {
                send_run_control(
                    ui,
                    tid.clone(),
                    rid.clone(),
                    AgentRunControlAction::Interrupt,
                );
            })
            .disabled(move || busy.get()),
        );
    }
    if caps.kill {
        let tid = thread_id.clone();
        let rid = run_id.clone();
        right = right.child(
            compact_action("Stop", Variant::Quiet, move |_| {
                send_run_control(ui, tid.clone(), rid.clone(), AgentRunControlAction::Cancel);
            })
            .disabled(move || busy.get()),
        );
    }
    actions = actions.child(right);

    let tid_send = thread_id;
    let rid_send = run_id;
    view()
        .w_full()
        .min_w(px(0.))
        .gap_1()
        .child(actions)
        .child(when(
            move || steer_open.get(),
            move || {
                let tid = tid_send.clone();
                let rid = rid_send.clone();
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        nsh_base::input()
                            .value(move || orch.inline_steer_draft.get())
                            .on_change(move |v: &str| orch.inline_steer_draft.set(v.to_owned()))
                            .placeholder("Steer worker…")
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(28.))
                            .px_2()
                            .rounded(px(6.))
                            .bg(INSET)
                            .text_size(px(12.))
                            .text_color(TEXT),
                    )
                    .child(
                        compact_action("Send", Variant::Primary, move |_| {
                            let text = orch.inline_steer_draft.get_untracked();
                            if !text.trim().is_empty() {
                                send_run_control(
                                    ui,
                                    tid.clone(),
                                    rid.clone(),
                                    AgentRunControlAction::Steer { text },
                                );
                            }
                        })
                        .disabled(move || {
                            busy.get() || orch.inline_steer_draft.with(|s| s.trim().is_empty())
                        }),
                    )
            },
        ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_swarm_anchor(
    ui: Ui,
    thread_id: &str,
    _part_key: &str,
    swarm_id: &str,
    title: &str,
    status: &str,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    roster: &[SwarmWorkerSummary],
    board_message_count: u32,
    latest_board_preview: Option<&SwarmBoardPreview>,
    attention_count: u16,
    plan_progress: Option<SwarmPlanProgress>,
    _expanded_keys: Signal<BTreeSet<String>>,
) -> AnyElement {
    let swarm_status = SwarmStatus::from_str_lossy(status);
    let rail_color = if attention_count > 0 {
        ATTENTION
    } else if swarm_status == SwarmStatus::Failed {
        DANGER
    } else {
        swarm_rail_color(swarm_status, attention_count)
    };
    let clean_title = if title.trim().is_empty() {
        "Swarm".to_owned()
    } else {
        title.trim().to_owned()
    };
    let indicator_state = if attention_count > 0 {
        AgentRunVisualState::WaitingPermission
    } else {
        match swarm_status {
            SwarmStatus::Active => AgentRunVisualState::Running,
            SwarmStatus::Waiting => AgentRunVisualState::Waiting,
            SwarmStatus::Completed => AgentRunVisualState::Completed,
            SwarmStatus::Failed => AgentRunVisualState::Failed,
            SwarmStatus::Cancelled => AgentRunVisualState::Cancelled,
        }
    };
    let elapsed_el = desktop_elapsed_el(
        ui,
        started_at,
        finished_at,
        swarm_status == SwarmStatus::Active,
    );
    let summary_text = format_swarm_anchor_summary(roster, plan_progress, swarm_status);

    let open_tid = thread_id.to_owned();
    let open_sid = swarm_id.to_owned();
    let open_title = clean_title.clone();
    let preview_owned = latest_board_preview.cloned();

    let mut main_row = press_target()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_1()
        .px_1p5()
        .rounded(px(4.))
        .hover(|s| s.bg(INSET))
        .focus(|s| s.border_1().border_color(ACCENT))
        .on_press(move || {
            open_swarm_inspector(
                ui,
                open_tid.clone(),
                open_sid.clone(),
                open_title.clone(),
                InspectorTab::Roster,
                None,
            );
            seed_swarm_board_preview(ui, &open_sid, preview_owned.clone(), board_message_count);
        })
        .child(desktop_status_indicator(indicator_state))
        .child(
            label(clean_title.clone())
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .truncate()
                .min_w(px(0.))
                .flex_1(),
        );

    if !summary_text.is_empty() {
        main_row = main_row.child(
            muted(summary_text)
                .text_size(px(11.5))
                .tabular_nums()
                .flex_shrink_0(),
        );
    }
    if let Some(elapsed) = elapsed_el {
        main_row = main_row.child(elapsed);
    }
    main_row = main_row.child(muted("›").text_size(px(12.)).flex_shrink_0());

    let sub_row: Option<AnyElement> = if attention_count > 0 {
        let waiting_worker = roster
            .iter()
            .find(|w| {
                classify_agent_run_status(&w.status) == AgentRunVisualState::WaitingPermission
                    || w.attention_count > 0
            })
            .map(|w| format!("@{}", w.name.trim_start_matches('@')));
        let attn_text = match (attention_count, waiting_worker) {
            (1, Some(worker)) => format!("1 approval needed · {worker}"),
            (1, None) => "1 approval needed".to_owned(),
            (n, Some(worker)) => format!("{n} approvals needed · {worker}"),
            (n, None) => format!("{n} approvals needed"),
        };
        let sub_tid = thread_id.to_owned();
        let sub_sid = swarm_id.to_owned();
        let sub_title = clean_title;
        let sub_preview = latest_board_preview.cloned();
        Some(
            press_target()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .py_0p5()
                .px_1p5()
                .rounded(px(4.))
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .on_press(move || {
                    open_swarm_inspector(
                        ui,
                        sub_tid.clone(),
                        sub_sid.clone(),
                        sub_title.clone(),
                        InspectorTab::Roster,
                        None,
                    );
                    seed_swarm_board_preview(
                        ui,
                        &sub_sid,
                        sub_preview.clone(),
                        board_message_count,
                    );
                })
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(status_dot(ATTENTION))
                        .child(
                            text(attn_text)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ATTENTION)
                                .truncate()
                                .min_w(px(0.)),
                        ),
                )
                .child(
                    text("Review ›")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ATTENTION)
                        .flex_shrink_0(),
                )
                .into_element(),
        )
    } else if swarm_status == SwarmStatus::Failed {
        let failed_worker = roster
            .iter()
            .find(|w| classify_agent_run_status(&w.status) == AgentRunVisualState::Failed);
        let fail_text = match failed_worker {
            Some(w) => {
                let w_name = format!("@{}", w.name.trim_start_matches('@'));
                if let Some(act) = w
                    .latest_activity
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    format!("Failed · {w_name} · {}", truncate_inline(act, 64))
                } else {
                    format!("Failed · {w_name}")
                }
            }
            None => "Swarm failed".to_owned(),
        };
        let sub_tid = thread_id.to_owned();
        let sub_sid = swarm_id.to_owned();
        let sub_title = clean_title;
        let sub_preview = latest_board_preview.cloned();
        Some(
            press_target()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .py_0p5()
                .px_1p5()
                .rounded(px(4.))
                .hover(|s| s.bg(INSET))
                .focus(|s| s.border_1().border_color(ACCENT))
                .on_press(move || {
                    open_swarm_inspector(
                        ui,
                        sub_tid.clone(),
                        sub_sid.clone(),
                        sub_title.clone(),
                        InspectorTab::Roster,
                        None,
                    );
                    seed_swarm_board_preview(
                        ui,
                        &sub_sid,
                        sub_preview.clone(),
                        board_message_count,
                    );
                })
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            text("×")
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(DANGER)
                                .flex_shrink_0(),
                        )
                        .child(
                            text(fail_text)
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(DANGER)
                                .truncate()
                                .min_w(px(0.)),
                        ),
                )
                .child(
                    text("Review ›")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(DANGER)
                        .flex_shrink_0(),
                )
                .into_element(),
        )
    } else {
        None
    };

    let mut container = view()
        .w_full()
        .min_w(px(0.))
        .pl_2()
        .py_0p5()
        .border_l(px(2.))
        .border_color(rail_color)
        .gap_0p5()
        .child(main_row);
    if let Some(sub) = sub_row {
        container = container.child(sub);
    }
    container.into_element()
}
