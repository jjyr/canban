//! Mobile Chat UI for Subagents & Swarms (PWA WebAssembly + Native iOS):
//! - Compact inline `Subagent` rows, parallel groups, and `SwarmAnchor` blocks (`44pt` touch targets,
//!   flat `1px` hairlines, `2px` semantic left rails, zero nested borders).
//! - Pushed `MobileRoute::Swarm` (`nav_page` with edge swipe-back + `mobile_segmented_control`
//!   `Roster | Board | Transcript`, NO competing horizontal carousel).
//! - `MobileSheet::AgentRun` (`Large` detent Sheet for standalone subagent transcript peek without
//!   losing chat scroll anchor).

use super::{
    MobileSheet, MobileState,
    chrome::{
        MOBILE_BODY, hairline_divider, ios_header_reconnect_item, is_ios, mobile_footnote,
        mobile_inline_button, mobile_live_dot, mobile_pushed_header, mobile_segmented_control,
        mobile_title, trigger_haptic,
    },
};
use crate::chats::{
    orchestration::{
        self, AgentRunVisualState, InspectorTab, agent_run_glyph, agent_run_rail_color,
        agent_run_status_label, board_unread_count, build_nested_run_trail,
        classify_agent_run_enum, classify_agent_run_status, control_caps_for_run,
        format_mobile_swarm_counts, format_subagent_group_header, format_subagent_steps_label,
        format_swarm_collapsed_summary, is_subagent_group_expanded, is_subagent_row_expanded,
        is_swarm_anchor_expanded, load_older_board_messages, load_older_transcript_items,
        lookup_inline_pending_action, open_subagent_inspector, open_swarm_inspector,
        pending_action_matches_thread, qualify_thread_id_for_parent, run_display_label,
        runtime_orchestration_caps_for_thread, select_inspector_tab, select_transcript_worker,
        send_run_control, should_show_subagent_steps, should_show_transcript_action,
        swarm_rail_color, swarm_status_label, toggle_pinned_expansion_in_set, truncate_inline,
    },
    state as chat_state,
};
use crate::presenter::Ui;
use canban_types::{
    ActionCardOption, AgentRunControlAction, AgentRunRecord, AgentRunStatus, ChatContentPart,
    ChildTranscriptItem, PendingAction, PendingActionStatus, SwarmBoardPreview, SwarmPlanProgress,
    SwarmStatus, SwarmWorkerSummary,
};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{Haptic, prelude::*};
use std::collections::BTreeSet;

fn disclosure_chevron(open: Memo<bool>) -> AnyElement {
    dynamic(move || {
        icon_tinted(
            if open.get() {
                Icon::ChevronDown
            } else {
                Icon::Forward
            },
            MUTED,
        )
        .w(px(12.))
        .h(px(12.))
        .flex_shrink_0()
        .into_element()
    })
    .into_element()
}

fn step_status_icon(status: &str) -> AnyElement {
    match status.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "ok" => icon_tinted(Icon::Check, SUCCESS)
            .w(px(12.))
            .h(px(12.))
            .flex_shrink_0()
            .into_element(),
        "failed" | "error" => icon_tinted(Icon::TriangleAlert, ATTENTION)
            .w(px(12.))
            .h(px(12.))
            .flex_shrink_0()
            .into_element(),
        "running" | "in_progress" | "pending" | "" => status_dot(ACCENT).into_element(),
        _ => status_dot(MUTED).into_element(),
    }
}

fn mobile_status_indicator(state: AgentRunVisualState) -> AnyElement {
    match state {
        AgentRunVisualState::Running => mobile_live_dot(ACCENT).into_element(),
        AgentRunVisualState::Waiting => status_dot(MUTED).into_element(),
        AgentRunVisualState::WaitingPermission => status_dot(ATTENTION).into_element(),
        AgentRunVisualState::Completed => icon_tinted(Icon::Check, SUCCESS)
            .w(px(12.5))
            .h(px(12.5))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Failed => icon_tinted(Icon::TriangleAlert, ATTENTION)
            .w(px(12.5))
            .h(px(12.5))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Stopped => icon_tinted(Icon::CirclePause, MUTED)
            .w(px(12.5))
            .h(px(12.5))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Delegated => icon_tinted(Icon::Forward, MUTED)
            .w(px(12.5))
            .h(px(12.5))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Cancelled => icon_tinted(Icon::Close, MUTED)
            .w(px(12.5))
            .h(px(12.5))
            .flex_shrink_0()
            .into_element(),
    }
}

fn mobile_elapsed_el(
    ui: Ui,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    is_running: bool,
) -> Option<AnyElement> {
    match (started_at, finished_at) {
        (Some(start), Some(end)) if start > 0 => Some(
            mobile_footnote(chat_state::format_elapsed_streaming(start, end))
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        (Some(start), None) if start > 0 && is_running => Some(
            text(move || {
                let now = ui.runtime_clock.get().max(ui.now_ms());
                chat_state::format_elapsed_streaming(start, now)
            })
            .text_size(px(11.5))
            .text_color(MUTED)
            .tabular_nums()
            .flex_shrink_0()
            .into_element(),
        ),
        (Some(start), None) if start > 0 => Some(
            mobile_footnote(chat_state::format_elapsed_streaming(start, ui.now_ms()))
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        _ => None,
    }
}

fn resolve_mobile_pending_action(
    ui: Ui,
    action: Option<&PendingAction>,
    action_id: &str,
    approve: bool,
) {
    let (option_id, decision_label) = if let Some(act) = action {
        let options: Vec<ActionCardOption> = act
            .payload
            .get("options")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        if approve {
            options
                .iter()
                .find(|o| {
                    let id = o.id.to_ascii_lowercase();
                    id.contains("allow") || id.contains("approve") || id == "yes"
                })
                .or_else(|| options.first())
                .map(|o| (o.id.clone(), o.label.clone()))
                .unwrap_or_else(|| ("approve".to_owned(), "Approve".to_owned()))
        } else {
            options
                .iter()
                .find(|o| {
                    let id = o.id.to_ascii_lowercase();
                    id.contains("deny")
                        || id.contains("reject")
                        || id.contains("cancel")
                        || id == "no"
                })
                .or_else(|| options.last())
                .map(|o| (o.id.clone(), o.label.clone()))
                .unwrap_or_else(|| ("reject".to_owned(), "Reject".to_owned()))
        }
    } else if approve {
        ("approve".to_owned(), "Approve".to_owned())
    } else {
        ("reject".to_owned(), "Reject".to_owned())
    };
    chat_state::resolve_action(ui, action_id.to_owned(), option_id, decision_label);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineApprovalOutcome {
    Approved,
    Denied,
    Superseded,
    Expired,
}

fn classify_option_is_reject(id: &str, label: &str, style: Option<&str>) -> bool {
    if style.is_some_and(|s| s.eq_ignore_ascii_case("danger") || s.starts_with("reject")) {
        return true;
    }
    let id_l = id.trim().to_ascii_lowercase();
    let lbl_l = label.trim().to_ascii_lowercase();
    id_l.contains("reject")
        || id_l.contains("deny")
        || id_l.contains("cancel")
        || id_l == "no"
        || lbl_l.contains("reject")
        || lbl_l.contains("deny")
}

fn inline_approval_outcome(action: &PendingAction) -> Option<InlineApprovalOutcome> {
    match action.status {
        PendingActionStatus::Open => None,
        PendingActionStatus::Superseded => Some(InlineApprovalOutcome::Superseded),
        PendingActionStatus::Expired => Some(InlineApprovalOutcome::Expired),
        PendingActionStatus::Cancelled => Some(InlineApprovalOutcome::Denied),
        PendingActionStatus::Resolved => {
            let res_str = action
                .resolution
                .as_ref()
                .and_then(|v| {
                    v.get("option_id")
                        .or_else(|| v.get("decision"))
                        .or_else(|| v.get("kind"))
                        .or_else(|| v.get("outcome"))
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| v.as_str())
                })
                .unwrap_or("");
            if classify_option_is_reject(res_str, res_str, None) {
                Some(InlineApprovalOutcome::Denied)
            } else {
                Some(InlineApprovalOutcome::Approved)
            }
        }
    }
}

fn inline_approval_option_variant(opt: &ActionCardOption) -> Variant {
    let style_l = opt
        .style
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let id_l = opt.id.trim().to_ascii_lowercase();
    if style_l == "primary" || style_l.starts_with("allow") || id_l == "allow_once" {
        Variant::Primary
    } else if style_l == "danger"
        || style_l.starts_with("reject")
        || id_l.starts_with("reject")
        || id_l == "deny"
    {
        Variant::Danger
    } else {
        Variant::Secondary
    }
}

fn inline_approval_tool_preview(payload: &serde_json::Value) -> Option<String> {
    let tc = payload.get("tool_call")?;
    let cmd = tc
        .get("command")
        .or_else(|| tc.get("cmd"))
        .or_else(|| tc.get("path"))
        .or_else(|| tc.get("file_path"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(c) = cmd {
        return Some(c.to_owned());
    }
    if let Some(raw) = tc
        .get("rawInput")
        .or_else(|| tc.get("arguments"))
        .or_else(|| tc.get("args"))
    {
        if let Some(s) = raw.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_owned());
        }
        if !raw.is_null() {
            let formatted = serde_json::to_string(raw).unwrap_or_default();
            if !formatted.is_empty() && formatted != "{}" && formatted != "[]" {
                return Some(formatted);
            }
        }
    }
    tc.get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn render_mobile_inline_approval(
    ui: Ui,
    action_id: String,
    pending_action: Option<PendingAction>,
) -> View {
    let title = pending_action
        .as_ref()
        .map(|a| a.title.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Approval required".to_owned());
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
    let tool_preview: Option<String> = if body.is_none() {
        pending_action
            .as_ref()
            .and_then(|a| inline_approval_tool_preview(&a.payload))
    } else {
        None
    };
    let parsed_options: Vec<ActionCardOption> = pending_action
        .as_ref()
        .and_then(|a| a.payload.get("options"))
        .and_then(|v| serde_json::from_value::<Vec<ActionCardOption>>(v.clone()).ok())
        .filter(|opts| !opts.is_empty())
        .unwrap_or_else(|| {
            vec![
                ActionCardOption {
                    id: "approve".to_owned(),
                    label: "Approve".to_owned(),
                    style: Some("primary".to_owned()),
                },
                ActionCardOption {
                    id: "reject".to_owned(),
                    label: "Deny".to_owned(),
                    style: Some("danger".to_owned()),
                },
            ]
        });
    let init_offline = pending_action.as_ref().is_some_and(|a| a.host_offline);
    let had_snapshot_action = pending_action.is_some();
    let locally_resolved = signal(Option::<InlineApprovalOutcome>::None);
    let aid_state = action_id.clone();
    let live_state = computed(move || {
        let snap = ui.snapshot.with(|s| {
            s.pending_actions
                .iter()
                .find(|a| a.id == aid_state)
                .map(|a| {
                    (
                        a.status.is_open(),
                        inline_approval_outcome(a),
                        a.host_offline,
                    )
                })
        });
        match snap {
            Some((open, outcome, offline)) => (open, outcome, offline),
            None => match locally_resolved.get() {
                Some(outcome) => (false, Some(outcome), init_offline),
                None => (
                    !had_snapshot_action,
                    Some(InlineApprovalOutcome::Approved),
                    init_offline,
                ),
            },
        }
    });
    let aid_busy = action_id.clone();
    let busy = computed(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy)));
    let was_busy = stored(false);
    let aid_err = action_id.clone();
    effect(move || {
        let now_busy = busy.get();
        let prev_busy = was_busy.replace(now_busy);
        if prev_busy && !now_busy && locally_resolved.get_untracked().is_some() {
            let failed = ui
                .chats
                .resolution_keys
                .try_with(|map| map.keys().any(|(id, _)| id == &aid_err))
                .unwrap_or(false);
            if failed {
                locally_resolved.set(None);
            }
        }
    });

    view().w_full().min_w(px(0.)).child(dynamic(move || {
        let (is_open, outcome, host_offline) = live_state.get();
        if !is_open {
            let (glyph, label_text, color) = match outcome {
                Some(InlineApprovalOutcome::Denied) => ("×", "Denied", DANGER),
                Some(InlineApprovalOutcome::Superseded) => ("—", "Superseded", MUTED),
                Some(InlineApprovalOutcome::Expired) => ("—", "Expired", MUTED),
                Some(InlineApprovalOutcome::Approved) | None => ("✓", "Approved", SUCCESS),
            };
            return view()
                .w_full()
                .min_w(px(0.))
                .pt_1()
                .gap_1p5()
                .child(hairline_divider())
                .child(
                    view().flex_row().items_center().gap_1p5().child(
                        text(format!("{glyph} {label_text}"))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(color),
                    ),
                )
                .into_element();
        }
        let mut header = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                text(title.clone())
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(TEXT)
                    .flex_1()
                    .min_w(px(0.)),
            );
        if host_offline {
            header = header.child(status("Offline", Tone::Neutral));
        }
        let mut block = view()
            .w_full()
            .min_w(px(0.))
            .pt_1()
            .gap_1p5()
            .child(hairline_divider())
            .child(header);
        if let Some(ref b) = body {
            block = block.child(mobile_footnote(truncate_inline(b, 140)));
        } else if let Some(ref preview) = tool_preview {
            block = block.child(
                text(truncate_inline(preview, 140))
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .text_color(MUTED)
                    .w_full()
                    .min_w(px(0.)),
            );
        }
        let mut btn_row = view().flex_row().flex_wrap().items_center().gap_2();
        for opt in &parsed_options {
            let aid = action_id.clone();
            let opt_id = opt.id.clone();
            let opt_label = opt.label.clone();
            let variant = inline_approval_option_variant(opt);
            let is_reject = classify_option_is_reject(&opt.id, &opt.label, opt.style.as_deref());
            let pa_opt = pending_action.clone();
            let has_explicit_opts = pending_action
                .as_ref()
                .and_then(|a| a.payload.get("options"))
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            btn_row = btn_row.child(
                mobile_inline_button(opt.label.clone(), variant, move |_| {
                    locally_resolved.set(Some(if is_reject {
                        InlineApprovalOutcome::Denied
                    } else {
                        InlineApprovalOutcome::Approved
                    }));
                    if has_explicit_opts {
                        chat_state::resolve_action(
                            ui,
                            aid.clone(),
                            opt_id.clone(),
                            opt_label.clone(),
                        );
                    } else {
                        resolve_mobile_pending_action(ui, pa_opt.as_ref(), &aid, !is_reject);
                    }
                })
                .disabled(move || host_offline || busy.get()),
            );
        }
        block.child(btn_row).into_element()
    }))
}

// ---------------------------------------------------------------------------
// Inline Mobile Subagent Group, Single Subagent & SwarmAnchor (#8 D1)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_mobile_subagent_group(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    parent_msg_streaming: bool,
    pending_actions: &[PendingAction],
    expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
    if parts.len() == 1 {
        let key = format!("{msg_id}:subagent:{start_idx}");
        return render_mobile_single_subagent(
            ui,
            state,
            thread_id,
            msg_id,
            &key,
            &parts[0],
            pending_actions,
            expanded_tools,
        );
    }

    let (header_label, group_state) = format_subagent_group_header(parts);
    let group_key = format!("{msg_id}:subagent-group:{start_idx}");
    let group_key_check = group_key.clone();
    let group_key_toggle = group_key.clone();
    let parts_for_eval = parts.to_vec();
    let expanded = computed(move || {
        expanded_tools.with(|set| {
            is_subagent_group_expanded(&group_key_check, &parts_for_eval, parent_msg_streaming, set)
        })
    });
    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();
    let msg_id_owned = msg_id.to_owned();
    let thread_id_owned = thread_id.to_owned();
    let pending_owned = pending_actions.to_vec();

    let mut list = view().w_full().min_w(px(0.)).pt_1p5().gap_2().pl_1();
    for (part_idx, part) in &owned_parts {
        let key = format!("{msg_id_owned}:subagent:{part_idx}");
        list = list.child(render_mobile_single_subagent(
            ui,
            state,
            &thread_id_owned,
            &msg_id_owned,
            &key,
            part,
            &pending_owned,
            expanded_tools,
        ));
    }

    view()
        .w_full()
        .min_w(px(0.))
        .child(
            nsh_base::collapsible()
                .open(expanded)
                .reveal(move || !motion::reduced())
                .child(
                    press_target()
                        .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                        .self_start()
                        .min_h(px(44.))
                        .py_1()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .active(|s| s.bg(CARD_HOVER))
                        .child(mobile_status_indicator(group_state))
                        .child(
                            text(header_label)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(
                                    if matches!(
                                        group_state,
                                        AgentRunVisualState::Running
                                            | AgentRunVisualState::WaitingPermission
                                    ) {
                                        TEXT
                                    } else {
                                        MUTED
                                    },
                                ),
                        )
                        .child(disclosure_chevron(expanded))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            let cur = expanded.get_untracked();
                            toggle_pinned_expansion_in_set(expanded_tools, &group_key_toggle, cur);
                        }),
                )
                .content(list),
        )
        .into_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_mobile_single_subagent(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
    msg_id: &str,
    part_key: &str,
    part: &ChatContentPart,
    pending_actions: &[PendingAction],
    expanded_tools: Signal<BTreeSet<String>>,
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
        expanded_tools.with(|set| is_subagent_row_expanded(&row_key_check, &status_owned, set))
    });

    let steps_key = format!("{row_key}:steps");
    let toggle_steps_key = steps_key.clone();
    let steps_key_check = steps_key.clone();
    let steps_expanded =
        computed(move || expanded_tools.with(|set| set.contains(&steps_key_check)));

    let visual = classify_agent_run_status(status);
    let accent = agent_run_rail_color(visual);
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

    let elapsed_el = mobile_elapsed_el(
        ui,
        *started_at,
        *finished_at,
        visual == AgentRunVisualState::Running,
    );

    let (preview_text, preview_is_error) = if visual == AgentRunVisualState::Failed {
        if let Some(err) = error.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(err, 80)), true)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 80)), false)
        } else {
            (None, false)
        }
    } else if visual == AgentRunVisualState::Completed {
        if let Some(sum) = summary.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(sum, 80)), false)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 80)), false)
        } else if !task.trim().is_empty() {
            (Some(truncate_inline(task, 80)), false)
        } else {
            (None, false)
        }
    } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
        (Some(truncate_inline(act, 80)), false)
    } else if !task.trim().is_empty() {
        (Some(truncate_inline(task, 80)), false)
    } else {
        (None, false)
    };

    let mut top_line = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(mobile_status_indicator(visual))
        .child(
            text(role_text.clone())
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .truncate()
                .flex_1()
                .min_w(px(0.)),
        );
    if let Some(elapsed) = elapsed_el {
        top_line = top_line.child(elapsed);
    }
    if visual == AgentRunVisualState::WaitingPermission {
        top_line = top_line.child(
            view()
                .px_1p5()
                .py(px(1.))
                .rounded(px(4.))
                .bg(ATTENTION_SURFACE)
                .flex_shrink_0()
                .child(
                    text("Approval")
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ATTENTION),
                ),
        );
    }
    top_line = top_line.child(disclosure_chevron(expanded));

    let has_meta_line = model_text.is_some() || *nested_run_count > 0;
    let meta_line = has_meta_line.then(|| {
        let mut row = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1p5();
        if let Some(m) = model_text {
            row = row.child(
                view()
                    .px_1p5()
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(INSET)
                    .flex_shrink_0()
                    .child(text(m).text_size(px(10.5)).text_color(MUTED)),
            );
        }
        if *nested_run_count > 0 {
            row = row.child(
                view()
                    .px_1p5()
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(INSET)
                    .flex_shrink_0()
                    .child(
                        text(format!("+{nested_run_count} nested"))
                            .text_size(px(10.5))
                            .text_color(MUTED),
                    ),
            );
        }
        row
    });

    let mut header_press = press_target()
        .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
        .flex_1()
        .min_w(px(0.))
        .min_h(px(44.))
        .py_1()
        .justify_center()
        .gap_0p5()
        .active(|s| s.bg(CARD_HOVER))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            let cur = expanded.get_untracked();
            toggle_pinned_expansion_in_set(expanded_tools, &row_key_toggle, cur);
        })
        .child(top_line)
        .children(meta_line);

    if let Some(preview) = preview_text {
        header_press = header_press.child(
            text(preview)
                .text_size(px(12.))
                .text_color(if preview_is_error { ATTENTION } else { MUTED })
                .truncate()
                .min_w(px(0.)),
        );
    }

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_2()
        .child(header_press);

    if let Some(tid) = target_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let open_tid = qualify_thread_id_for_parent(ui, thread_id, tid);
        header_row = header_row.child(
            press_target()
                .min_h(px(44.))
                .px_2p5()
                .rounded(px(8.))
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .active(|s| s.opacity(0.72))
                .child(
                    text("Open →")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ACCENT),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    state.push_chat(open_tid.clone());
                }),
        );
    }

    let canonical_run_id = run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!id.trim().is_empty()).then_some(id.trim()))
        .map(str::to_owned);
    let show_transcript = should_show_transcript_action(*visibility_tier, *has_transcript)
        && canonical_run_id.is_some();
    let transcript_run_id = canonical_run_id.unwrap_or_default();
    let transcript_tid = thread_id.to_owned();
    let transcript_role = role_text;
    let transcript_mid = (!msg_id.is_empty()).then(|| msg_id.to_owned());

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
            if visual != AgentRunVisualState::WaitingPermission {
                return None;
            }
            let aid = aid_check.as_deref()?;
            ui.snapshot
                .with(|s| lookup_inline_pending_action(&s.pending_actions, aid))
        })
    };

    let mut detail = view().w_full().min_w(px(0.)).pt_1().gap_1p5();
    if !task_owned.is_empty() {
        detail = detail.child(mobile_footnote(task_owned.clone()));
    }
    if let Some(ref aid) = pending_action_id_owned {
        let aid_render = aid.clone();
        detail = detail.child(dynamic(move || match inline_approval_state.get() {
            Some(pa) => render_mobile_inline_approval(ui, aid_render.clone(), pa).into_element(),
            None => view().into_element(),
        }));
    }
    if show_steps {
        let toggle_steps = toggle_steps_key.clone();
        let steps_data = steps_owned.clone();
        let label_copy = steps_label.clone();
        let mut col = view().w_full().min_w(px(0.)).pl_2().pt_1().gap_1();
        for step in &steps_data {
            let mut step_row = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(step_status_icon(&step.status))
                .child(
                    text(step.name.clone())
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(TEXT)
                        .flex_shrink_0(),
                );
            if let Some(step_detail) = step
                .detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                step_row = step_row.child(
                    text(truncate_inline(step_detail, 72))
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .truncate()
                        .min_w(px(0.))
                        .flex_1(),
                );
            }
            col = col.child(step_row);
        }
        detail = detail.child(
            nsh_base::collapsible()
                .open(steps_expanded)
                .reveal(move || !motion::reduced())
                .child(
                    press_target()
                        .self_start()
                        .min_h(px(44.))
                        .py_1()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .active(|s| s.opacity(0.72))
                        .child(
                            text(label_copy)
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED),
                        )
                        .child(disclosure_chevron(steps_expanded))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            expanded_tools.update(|set| {
                                if !set.remove(&toggle_steps) {
                                    set.insert(toggle_steps.clone());
                                }
                            });
                        }),
                )
                .content(col),
        );
    }
    if let Some(sum) = summary_owned.as_deref() {
        detail = detail.child(
            text(sum.to_owned())
                .text_size(px(13.))
                .text_color(TEXT)
                .select_text(),
        );
    }
    if let Some(err) = error_owned.as_deref() {
        detail = detail.child(
            text(err.to_owned())
                .text_size(px(12.5))
                .text_color(ATTENTION)
                .select_text(),
        );
    }
    if show_transcript {
        let tid = transcript_tid.clone();
        let rid = transcript_run_id.clone();
        let role = transcript_role.clone();
        let mid = transcript_mid.clone();
        detail = detail.child(
            press_target()
                .self_start()
                .min_h(px(44.))
                .py_1()
                .flex_row()
                .items_center()
                .gap_1()
                .active(|s| s.opacity(0.72))
                .child(
                    text("Transcript ›")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ACCENT),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    open_subagent_inspector(
                        ui,
                        tid.clone(),
                        rid.clone(),
                        role.clone(),
                        mid.clone(),
                    );
                    state.open_sheet(MobileSheet::AgentRun {
                        thread_id: tid.clone(),
                        run_id: rid.clone(),
                        role: role.clone(),
                    });
                }),
        );
    }

    view()
        .w_full()
        .min_w(px(0.))
        .pl_2p5()
        .py_0p5()
        .border_l(px(2.))
        .border_color(accent)
        .child(
            nsh_base::collapsible()
                .open(expanded)
                .reveal(move || !motion::reduced())
                .child(header_row)
                .content(detail),
        )
        .into_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_mobile_swarm_anchor(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
    part_key: &str,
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
    expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
    let anchor_key = format!("{part_key}:swarm:{swarm_id}");
    let anchor_key_check = anchor_key.clone();
    let anchor_key_toggle = anchor_key.clone();
    let status_owned = status.to_owned();
    let expanded = computed(move || {
        expanded_tools.with(|set| {
            is_swarm_anchor_expanded(&anchor_key_check, &status_owned, attention_count, set)
        })
    });

    let swarm_status = SwarmStatus::from_str_lossy(status);
    let rail_color = swarm_rail_color(swarm_status, attention_count);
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
    let counts_line = format_mobile_swarm_counts(roster, attention_count);
    let collapsed_meta = format_swarm_collapsed_summary(roster, board_message_count, plan_progress);
    let elapsed_el = mobile_elapsed_el(
        ui,
        started_at,
        finished_at,
        swarm_status == SwarmStatus::Active,
    );

    let mut top = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(mobile_status_indicator(indicator_state))
        .child(
            text(format!("Swarm · {clean_title}"))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .truncate()
                .flex_1()
                .min_w(px(0.)),
        );
    if let Some(plan) = plan_progress
        && plan.total > 0
    {
        top = top.child(
            mobile_footnote(format!("{}/{}", plan.done, plan.total))
                .tabular_nums()
                .flex_shrink_0(),
        );
    }
    if let Some(elapsed) = elapsed_el {
        top = top.child(elapsed);
    }
    top = top.child(disclosure_chevron(expanded));

    let tid_push = thread_id.to_owned();
    let sid_push = swarm_id.to_owned();
    let title_push = clean_title;
    let preview_owned = latest_board_preview.cloned();

    let mut body = view().w_full().min_w(px(0.)).pt_1().gap_1();
    body = body.child(
        text(counts_line.clone())
            .text_size(px(12.))
            .text_color(if attention_count > 0 {
                ATTENTION
            } else {
                MUTED
            })
            .tabular_nums(),
    );
    if let Some(ref prev) = preview_owned {
        body = body.child(
            mobile_footnote(format!(
                "#{} @{}: {}",
                prev.seq,
                prev.sender.trim_start_matches('@'),
                truncate_inline(&prev.text, 72)
            ))
            .truncate(),
        );
    }
    let tid = tid_push.clone();
    let sid = sid_push.clone();
    let title = title_push.clone();
    body = body.child(
        press_target()
            .self_start()
            .min_h(px(44.))
            .py_1()
            .flex_row()
            .items_center()
            .gap_1()
            .active(|s| s.opacity(0.72))
            .child(
                text("Inspect ›")
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(ACCENT),
            )
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                open_swarm_inspector(
                    ui,
                    tid.clone(),
                    sid.clone(),
                    title.clone(),
                    InspectorTab::Roster,
                    None,
                );
                state.push_swarm(tid.clone(), sid.clone(), title.clone());
            }),
    );

    view()
        .w_full()
        .min_w(px(0.))
        .pl_2p5()
        .py_1()
        .border_l(px(2.))
        .border_color(rail_color)
        .child(
            nsh_base::collapsible()
                .open(expanded)
                .reveal(move || !motion::reduced())
                .child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(44.))
                        .justify_center()
                        .gap_0p5()
                        .active(|s| s.opacity(0.72))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            let cur = expanded.get_untracked();
                            toggle_pinned_expansion_in_set(expanded_tools, &anchor_key_toggle, cur);
                        })
                        .child(top)
                        .child(when(
                            {
                                let meta_check = collapsed_meta.clone();
                                move || !expanded.get() && !meta_check.is_empty()
                            },
                            {
                                let meta = collapsed_meta.clone();
                                move || mobile_footnote(meta.clone()).truncate()
                            },
                        )),
                )
                .content(body),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Pushed MobileRoute::Swarm Page (`nav_page` + `mobile_segmented_control`)
// ---------------------------------------------------------------------------

pub fn swarm_pushed_page(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    swarm_id: String,
    title: String,
) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    // Ensure Inspector data is loaded for this pushed Swarm route.
    let needs_open = orch.target.with_untracked(|t| {
        !matches!(
            t,
            Some(orchestration::InspectorTarget::Swarm {
                swarm_id: cur_sid,
                ..
            }) if cur_sid == &swarm_id
        )
    });
    if needs_open {
        open_swarm_inspector(
            ui,
            thread_id.clone(),
            swarm_id.clone(),
            title.clone(),
            InspectorTab::Roster,
            None,
        );
    }

    let clean_title = if title.trim().is_empty() {
        "Swarm".to_owned()
    } else {
        title.trim().to_owned()
    };
    let page_title = format!("Swarm · {clean_title}");
    let page_key = format!("mobile-swarm:{swarm_id}");

    let mut page = nav_page()
        .key(page_key)
        .title(page_title.clone())
        .header_large_title(false)
        .header_shadow_visible(false)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .hides_bottom_bar_when_pushed(true)
        .on_dismiss(move |_: &()| {
            orchestration::close_inspector(ui);
            state.pop();
        });

    if is_ios() {
        page = page.header_right_items(move || {
            ios_header_reconnect_item(ui, state, None)
                .into_iter()
                .collect::<Vec<_>>()
        });
    } else {
        page = page.header(mobile_pushed_header(
            ui,
            state,
            None,
            move || SharedString::from(state.back_label()),
            move || {
                orchestration::close_inspector(ui);
                state.pop();
            },
            mobile_title(page_title).truncate().min_w(px(0.)),
            None,
        ));
    }

    let board_unread = computed(move || {
        let tab = orch.tab.get();
        let head = orch.swarm_data.with(|s| s.board_head_seq);
        let seen = orch.board_data.with(|b| b.last_seen_seq);
        board_unread_count(tab, head, seen)
    });

    let segmented_bar = view()
        .w_full()
        .px_4()
        .py_2()
        .border_b_1()
        .border_color(BORDER)
        .flex_shrink_0()
        .gap_1()
        .child(mobile_segmented_control(
            &["Roster", "Board", "Transcript"],
            move || orch.tab.get().index(),
            move |idx| select_inspector_tab(ui, InspectorTab::from_index(idx)),
        ))
        .child(when(
            move || board_unread.get() > 0,
            move || {
                press_target()
                    .self_start()
                    .min_h(px(44.))
                    .px_2p5()
                    .rounded(px(6.))
                    .bg(INSET)
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .active(|s| s.opacity(0.72))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        select_inspector_tab(ui, InspectorTab::Board);
                    })
                    .child(status_dot(ACCENT))
                    .child(
                        text(move || format!("Board ({} new)", board_unread.get()))
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ACCENT),
                    )
            },
        ));

    let tid_body = thread_id;
    page.child(
        view()
            .size_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex_col()
            .bg(BACKGROUND)
            .child(segmented_bar)
            .child(
                view()
                    .flex_1()
                    .min_h(px(0.))
                    .min_w(px(0.))
                    .flex_col()
                    .child(dynamic(move || match orch.tab.get() {
                        InspectorTab::Roster => {
                            render_mobile_swarm_roster(ui, &tid_body).into_element()
                        }
                        InspectorTab::Board => render_mobile_swarm_board(ui).into_element(),
                        InspectorTab::Transcript => {
                            render_mobile_transcript_view(ui, state, &tid_body, true).into_element()
                        }
                    })),
            ),
    )
}

fn render_mobile_swarm_roster(ui: Ui, thread_id: &str) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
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
        .child(dynamic(move || {
            let data = orch.swarm_data.get();
            let pending_actions = thread_actions.get();
            let mut col = view().w_full().min_w(px(0.)).px_4().py_3().gap_2();

            if data.loading && data.swarm.is_none() {
                return col.child(mobile_footnote("Loading…")).into_element();
            }
            if !data.error.is_empty() {
                col = col.child(
                    text(data.error.clone())
                        .text_size(px(13.))
                        .text_color(ATTENTION),
                );
            }
            if let Some(ref sw) = data.swarm {
                let elapsed = if sw.started_at > 0 {
                    chat_state::format_elapsed_streaming(
                        sw.started_at,
                        sw.finished_at.unwrap_or_else(|| ui.now_ms()),
                    )
                } else {
                    String::new()
                };
                let plan_done = data
                    .plan_steps
                    .iter()
                    .filter(|s| matches!(s.status.as_str(), "done" | "completed"))
                    .count();
                let mut parts = vec![swarm_status_label(sw.status).to_owned()];
                if !elapsed.is_empty() {
                    parts.push(elapsed);
                }
                if !data.plan_steps.is_empty() {
                    parts.push(format!("{plan_done}/{} plan", data.plan_steps.len()));
                }
                col = col
                    .child(
                        text(parts.join(" · "))
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED)
                            .tabular_nums(),
                    )
                    .child(hairline_divider());
            }

            for (idx, worker) in data.roster.iter().enumerate() {
                if idx > 0 {
                    col = col.child(hairline_divider());
                }
                let st = classify_agent_run_enum(worker.status);
                let wid = worker.id.clone();
                let elapsed = if worker.started_at > 0 {
                    chat_state::format_elapsed_streaming(
                        worker.started_at,
                        worker.finished_at.unwrap_or_else(|| ui.now_ms()),
                    )
                } else {
                    String::new()
                };
                let subtitle_parts: Vec<String> = [
                    worker.model.clone().filter(|m| !m.trim().is_empty()),
                    worker
                        .latest_activity
                        .clone()
                        .filter(|a| !a.trim().is_empty())
                        .map(|a| truncate_inline(&a, 64)),
                ]
                .into_iter()
                .flatten()
                .collect();

                let mut w_col = view().w_full().min_w(px(0.)).py_1().gap_1p5();
                w_col = w_col.child(
                    press_target()
                        .w_full()
                        .min_h(px(44.))
                        .py_1()
                        .gap_0p5()
                        .active(|s| s.opacity(0.72))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_transcript_worker(ui, wid.clone());
                        })
                        .child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .child(mobile_status_indicator(st))
                                        .child(
                                            text(run_display_label(worker))
                                                .text_size(px(14.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(TEXT)
                                                .truncate()
                                                .min_w(px(0.)),
                                        ),
                                )
                                .child(if st == AgentRunVisualState::WaitingPermission {
                                    view()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(ATTENTION_SURFACE)
                                        .child(
                                            text("Approval")
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(ATTENTION),
                                        )
                                        .into_element()
                                } else {
                                    mobile_footnote(if elapsed.is_empty() {
                                        agent_run_status_label(st).to_owned()
                                    } else {
                                        elapsed
                                    })
                                    .tabular_nums()
                                    .flex_shrink_0()
                                    .into_element()
                                }),
                        )
                        .child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    mobile_footnote(if subtitle_parts.is_empty() {
                                        agent_run_status_label(st).to_owned()
                                    } else {
                                        subtitle_parts.join(" · ")
                                    })
                                    .truncate()
                                    .flex_1()
                                    .min_w(px(0.)),
                                )
                                .child(icon_tinted(Icon::Forward, MUTED).w(px(13.)).h(px(13.))),
                        ),
                );

                if st == AgentRunVisualState::WaitingPermission
                    && let Some(ref aid) = worker.pending_action_id
                    && let Some(pa) = lookup_inline_pending_action(&pending_actions, aid)
                {
                    w_col = w_col.child(render_mobile_inline_approval(ui, aid.clone(), pa));
                }
                col = col.child(w_col);
            }

            if !data.plan_steps.is_empty() {
                let done_count = data
                    .plan_steps
                    .iter()
                    .filter(|s| matches!(s.status.as_str(), "done" | "completed"))
                    .count();
                col = col.child(hairline_divider()).child(
                    text(format!("PLAN · {done_count}/{}", data.plan_steps.len()))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(MUTED),
                );
                for step in &data.plan_steps {
                    col = col.child(
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .py_0p5()
                            .child(step_status_icon(&step.status))
                            .child(
                                text(step.label.clone())
                                    .text_size(px(13.))
                                    .text_color(TEXT)
                                    .flex_1()
                                    .min_w(px(0.)),
                            ),
                    );
                }
            }
            col.into_element()
        }))
}

fn render_mobile_swarm_board(ui: Ui) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    scroll()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .child(dynamic(move || {
            let data = orch.board_data.get();
            let mut col = view().w_full().min_w(px(0.)).px_4().py_3().gap_2();
            if data.loading && data.messages.is_empty() {
                return col.child(mobile_footnote("Loading…")).into_element();
            }
            if !data.error.is_empty() {
                col = col.child(
                    text(data.error.clone())
                        .text_size(px(13.))
                        .text_color(ATTENTION),
                );
            }
            if data.has_more {
                let oldest = data.messages.first().map(|m| m.seq).unwrap_or(1);
                let label_text = if data.loading_older {
                    "Loading…".to_owned()
                } else if oldest > 1 {
                    format!("↑ Load older (#1–#{})", oldest - 1)
                } else {
                    "↑ Load older".to_owned()
                };
                col = col
                    .child(
                        mobile_inline_button(label_text, Variant::Quiet, move |_| {
                            load_older_board_messages(ui);
                        })
                        .disabled(data.loading_older),
                    )
                    .child(hairline_divider());
            }
            for (idx, msg) in data.messages.iter().enumerate() {
                if idx > 0 {
                    col = col.child(hairline_divider());
                }
                let ts = if msg.created_at > 0 {
                    chat_state::format_message_timestamp(msg.created_at, ui.now_ms())
                } else {
                    String::new()
                };
                col =
                    col.child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .py_1()
                            .gap_1()
                            .child(
                                view()
                                    .w_full()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .child(
                                                text(format!("#{}", msg.seq))
                                                    .font_family(MONO_FONT)
                                                    .text_size(px(11.5))
                                                    .text_color(MUTED)
                                                    .flex_shrink_0(),
                                            )
                                            .child(
                                                text(format!(
                                                    "@{}",
                                                    msg.sender.trim_start_matches('@')
                                                ))
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(TEXT)
                                                .truncate()
                                                .min_w(px(0.)),
                                            ),
                                    )
                                    .children((!ts.is_empty()).then(|| {
                                        mobile_footnote(ts).tabular_nums().flex_shrink_0()
                                    })),
                            )
                            .child(
                                text(msg.text.clone())
                                    .text_size(px(13.5))
                                    .text_color(TEXT)
                                    .select_text(),
                            ),
                    );
            }
            col.into_element()
        }))
}

fn render_mobile_transcript_view(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
    is_swarm: bool,
) -> View {
    let orch = ui.chats.orchestration;
    let tid_body = thread_id.to_owned();
    let tid_footer = thread_id.to_owned();

    let selector = view()
        .w_full()
        .px_4()
        .py_2()
        .border_b_1()
        .border_color(BORDER)
        .flex_shrink_0()
        .child(dynamic(move || {
            let td = orch.transcript_data.get();
            let sw = orch.swarm_data.get();
            let mut col = view().w_full().min_w(px(0.)).gap_1p5();

            if is_swarm && !sw.roster.is_empty() {
                let mut pills = view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5();
                for w in &sw.roster {
                    let selected = w.id == td.selected_run_id;
                    let wid = w.id.clone();
                    let (glyph, color) = agent_run_glyph(classify_agent_run_enum(w.status));
                    pills = pills.child(
                        press_target()
                            .min_h(px(44.))
                            .px_2p5()
                            .rounded(px(8.))
                            .bg(if selected { SELECTED } else { INSET })
                            .active(|s| s.opacity(0.72))
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                select_transcript_worker(ui, wid.clone());
                            })
                            .child(text(glyph).text_size(px(11.)).text_color(color))
                            .child(
                                text(run_display_label(w))
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if selected { TEXT } else { MUTED }),
                            ),
                    );
                }
                col = col.child(pills);
            }

            let trail = build_nested_run_trail(&td.nested_runs, &td.selected_run_id);
            let children: Vec<&AgentRunRecord> = td
                .nested_runs
                .iter()
                .filter(|r| r.parent_run_id.as_deref() == Some(td.selected_run_id.as_str()))
                .collect();
            let show_nested_bar =
                (!is_swarm && td.nested_runs.len() > 1) || trail.len() > 1 || !children.is_empty();
            if show_nested_bar {
                let mut crumb = view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap_1();
                for (i, r) in trail.iter().enumerate() {
                    if i > 0 {
                        crumb = crumb.child(mobile_footnote("›"));
                    }
                    let rid = r.id.clone();
                    let active = r.id == td.selected_run_id;
                    crumb = crumb.child(
                        press_target()
                            .min_h(px(44.))
                            .px_2p5()
                            .rounded(px(6.))
                            .bg(if active { SELECTED } else { INSET })
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.72))
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                select_transcript_worker(ui, rid.clone());
                            })
                            .child(
                                text(run_display_label(r))
                                    .text_size(px(12.))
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
                    let mut row = view()
                        .w_full()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5();
                    for ch in children {
                        let cid = ch.id.clone();
                        let (glyph, color) = agent_run_glyph(classify_agent_run_enum(ch.status));
                        row = row.child(
                            press_target()
                                .min_h(px(44.))
                                .px_2p5()
                                .rounded(px(6.))
                                .bg(INSET)
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .active(|s| s.opacity(0.72))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    select_transcript_worker(ui, cid.clone());
                                })
                                .child(text(glyph).text_size(px(11.)).text_color(color))
                                .child(
                                    text(format!("Nested · {}", run_display_label(ch)))
                                        .text_size(px(12.))
                                        .text_color(TEXT),
                                ),
                        );
                    }
                    col = col.child(row);
                }
            }

            if let Some(ref run) = td.run {
                let mut meta = Vec::new();
                if let Some(ref m) = run.model
                    && !m.trim().is_empty()
                {
                    meta.push(m.clone());
                }
                meta.push(agent_run_status_label(classify_agent_run_enum(run.status)).to_owned());
                if run.started_at > 0 {
                    meta.push(chat_state::format_elapsed_streaming(
                        run.started_at,
                        run.finished_at.unwrap_or_else(|| ui.now_ms()),
                    ));
                }
                col = col.child(mobile_footnote(meta.join(" · ")).tabular_nums());
            }
            col.into_element()
        }));

    let body_content = dynamic(move || {
        let data = orch.transcript_data.get();
        let mut col = view().w_full().min_w(px(0.)).px_4().py_3().gap_2();
        if data.loading && data.items.is_empty() {
            return col.child(mobile_footnote("Loading…")).into_element();
        }
        if !data.error.is_empty() {
            col = col.child(
                text(data.error.clone())
                    .text_size(px(13.))
                    .text_color(ATTENTION),
            );
        }
        if let Some(ref target_tid) = data.target_thread_id {
            let open_tid = qualify_thread_id_for_parent(ui, &tid_body, target_tid);
            col = col.child(mobile_inline_button(
                "Open Bot Thread →",
                Variant::Secondary,
                move |_| {
                    orchestration::close_inspector(ui);
                    state.close_sheet();
                    state.push_chat(open_tid.clone());
                },
            ));
        }
        if data.has_more {
            let label_text = if data.loading_older {
                "Loading…"
            } else {
                "↑ Load older"
            };
            col = col
                .child(
                    mobile_inline_button(label_text, Variant::Quiet, move |_| {
                        load_older_transcript_items(ui);
                    })
                    .disabled(data.loading_older),
                )
                .child(hairline_divider());
        }
        for item in &data.items {
            col = col.child(render_mobile_transcript_item(item));
        }
        if is_swarm {
            let children: Vec<&AgentRunRecord> = data
                .nested_runs
                .iter()
                .filter(|r| r.parent_run_id.as_deref() == Some(data.selected_run_id.as_str()))
                .collect();
            for ch in children {
                let cid = ch.id.clone();
                let (glyph, color) = agent_run_glyph(classify_agent_run_enum(ch.status));
                col = col.child(
                    press_target()
                        .self_start()
                        .min_h(px(44.))
                        .px_2p5()
                        .rounded(px(6.))
                        .bg(INSET)
                        .active(|s| s.opacity(0.72))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_transcript_worker(ui, cid.clone());
                        })
                        .child(mobile_footnote("└─"))
                        .child(text(glyph).text_size(px(11.)).text_color(color))
                        .child(
                            text(format!("Nested · {}", run_display_label(ch)))
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT),
                        ),
                );
            }
        }
        col.into_element()
    });
    let body: AnyElement = if is_swarm {
        scroll()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .child(body_content)
            .into_element()
    } else {
        view()
            .w_full()
            .min_w(px(0.))
            .child(body_content)
            .into_element()
    };

    let footer_key: Memo<Option<(String, AgentRunStatus, bool)>> = computed(move || {
        orch.transcript_data.with(|td| {
            td.run.as_ref().map(|run| {
                (
                    run.id.clone(),
                    run.status,
                    run.provider_session_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                )
            })
        })
    });
    let footer = dynamic(move || {
        let Some((run_id, run_status, has_child_session)) = footer_key.get() else {
            return view().into_element();
        };
        let runtime_caps = runtime_orchestration_caps_for_thread(ui, &tid_footer);
        let caps = control_caps_for_run(runtime_caps, run_status, has_child_session);
        if !caps.any() {
            return view().into_element();
        }
        let rid_busy = run_id.clone();
        let busy = computed(move || orch.control_busy.with(|s| s.contains(&rid_busy)));

        let mut bar = view()
            .w_full()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(BORDER)
            .gap_2()
            .flex_shrink_0()
            .child(when(
                move || !orch.control_error.with(String::is_empty),
                move || {
                    text(move || orch.control_error.get())
                        .text_size(px(12.))
                        .text_color(ATTENTION)
                },
            ));
        if caps.steer {
            let tid_s = tid_footer.clone();
            let rid_s = run_id.clone();
            bar = bar.child(
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        nsh_base::input()
                            .value(move || orch.steer_draft.get())
                            .on_change(move |v: &str| orch.steer_draft.set(v.to_owned()))
                            .placeholder("Steer worker…")
                            .flex_1()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .px_3()
                            .rounded(px(8.))
                            .bg(INSET)
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT),
                    )
                    .child(
                        mobile_inline_button("Send", Variant::Primary, move |_| {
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
                        .disabled(move || {
                            busy.get() || orch.steer_draft.with(|s| s.trim().is_empty())
                        }),
                    ),
            );
        }
        let mut ctrl_row = view().w_full().flex_row().items_center().gap_2();
        if caps.interrupt {
            let tid_i = tid_footer.clone();
            let rid_i = run_id.clone();
            ctrl_row = ctrl_row.child(
                mobile_inline_button("Interrupt", Variant::Secondary, move |_| {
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
        if caps.kill {
            let tid_k = tid_footer.clone();
            let rid_k = run_id.clone();
            ctrl_row = ctrl_row.child(
                mobile_inline_button("Stop", Variant::Secondary, move |_| {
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
        if caps.resume {
            let tid_r = tid_footer.clone();
            let rid_r = run_id.clone();
            ctrl_row = ctrl_row.child(
                mobile_inline_button("Resume", Variant::Secondary, move |_| {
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
        bar.child(ctrl_row).into_element()
    });

    let mut root = view().w_full().min_w(px(0.)).flex_col();
    if is_swarm {
        root = root.flex_1().min_h(px(0.));
    }
    root.child(selector).child(body).child(footer)
}

fn render_mobile_transcript_item(item: &ChildTranscriptItem) -> View {
    let kind = item.kind.trim().to_ascii_lowercase();
    if kind == "tool_call" || kind == "step" || item.name.is_some() {
        let status_str = item.status.as_deref().unwrap_or("");
        let name = item
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(item.kind.as_str())
            .to_owned();
        let detail = item
            .detail
            .as_deref()
            .or(item.text.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_inline(s, 96));
        let mut row = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(step_status_icon(status_str))
            .child(
                text(name)
                    .font_family(MONO_FONT)
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(TEXT)
                    .flex_shrink_0(),
            );
        if let Some(d) = detail {
            row = row.child(
                text(d)
                    .text_size(px(12.))
                    .text_color(MUTED)
                    .truncate()
                    .min_w(px(0.))
                    .flex_1(),
            );
        }
        return row;
    }

    let body = item
        .text
        .as_deref()
        .or(item.detail.as_deref())
        .map(str::trim)
        .unwrap_or("");
    if body.is_empty() {
        return view();
    }
    view().w_full().min_w(px(0.)).py_0p5().child(
        text(body.to_owned())
            .text_size(px(13.5))
            .text_color(TEXT)
            .select_text(),
    )
}

// ---------------------------------------------------------------------------
// Mobile Large Sheet for Standalone Subagent Transcript (`MobileSheet::AgentRun`)
// ---------------------------------------------------------------------------

pub fn agent_run_sheet_body(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    run_id: String,
    role: String,
) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let needs_open = orch.target.with_untracked(|t| {
        !matches!(
            t,
            Some(orchestration::InspectorTarget::Subagent {
                run_id: cur_rid,
                ..
            }) if cur_rid == &run_id
        )
    });
    if needs_open {
        open_subagent_inspector(ui, thread_id.clone(), run_id, role, None);
    }

    view()
        .w_full()
        .min_w(px(0.))
        .flex_col()
        .child(render_mobile_transcript_view(ui, state, &thread_id, false))
}
