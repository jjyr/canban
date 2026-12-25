//! Mobile Chat UI for Subagents & Swarms (PWA WebAssembly + Native iOS):
//! - Compact inline `Subagent` rows, parallel groups, and Level 0 abstract `SwarmAnchor` rows
//!   (`44pt` touch targets, flat `1px` hairlines, `2px` semantic left rails, zero nested borders).
//! - Pushed `MobileRoute::Swarm` (`nav_page` with edge swipe-back) using 3-level progressive
//!   disclosure: Level 1 Overview (`InspectorTab::Roster`) → Level 2A Worker Detail
//!   (`InspectorTab::Transcript`) or Level 2B Board Detail (`InspectorTab::Board`), with explicit
//!   `44pt` `‹ Overview` back strips.
//! - `MobileSheet::AgentRun` (`Large` detent Sheet for standalone subagent transcript peek without
//!   losing chat scroll anchor).

use super::{
    MobileSheet, MobileState,
    chrome::{
        MOBILE_BODY, hairline_divider, ios_header_reconnect_item, is_ios, mobile_footnote,
        mobile_inline_button, mobile_live_dot, mobile_pushed_header, mobile_title, trigger_haptic,
    },
};
use crate::chats::{
    orchestration::{
        self, AgentRunVisualState, InspectorTab, agent_run_glyph, agent_run_rail_color,
        agent_run_status_label, board_message_is_done, board_message_matches_worker_filter,
        board_message_rail_color, board_unread_count, build_nested_run_trail,
        classify_agent_run_enum, classify_agent_run_status, compute_swarm_plan_progress,
        control_caps_for_run, format_subagent_group_header, format_subagent_steps_label,
        is_subagent_group_expanded, is_subagent_row_expanded, load_older_board_messages,
        load_older_transcript_items, lookup_inline_pending_action, normalize_handle,
        open_subagent_inspector, open_swarm_inspector, pending_action_matches_thread,
        pending_action_source_tag, plan_step_glyph_and_color, qualify_thread_id_for_parent,
        run_display_label, runtime_orchestration_caps_for_thread, seed_swarm_board_preview,
        select_inspector_tab, select_transcript_worker, send_run_control,
        should_show_subagent_steps, should_show_transcript_action, swarm_rail_color,
        toggle_pinned_expansion_in_set, truncate_inline,
    },
    state as chat_state,
};
use crate::presenter::Ui;
use canban_types::{
    ActionCardOption, AgentRunControlAction, AgentRunRecord, AgentRunStatus, ChatContentPart,
    ChildTranscriptItem, PendingAction, PendingActionStatus, SwarmBoardMessageRecord,
    SwarmBoardPreview, SwarmPlanProgress, SwarmStatus, SwarmWorkerSummary,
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
    show_top_divider: bool,
) -> View {
    let raw_title = pending_action
        .as_ref()
        .map(|a| a.title.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Approval required".to_owned());
    let title = crate::tool_display::clean_action_card_title(&raw_title);
    let approval_fields = pending_action
        .as_ref()
        .map(|a| crate::tool_display::extract_approval_fields(&a.payload))
        .unwrap_or_default();
    let target_hint = pending_action
        .as_ref()
        .and_then(|a| crate::tool_display::extract_approval_target_hint(&a.payload))
        .filter(|h| !title.contains(h.as_str()));
    let body: Option<String> = if approval_fields.is_empty() {
        pending_action.as_ref().and_then(|a| {
            a.payload
                .get("body")
                .or_else(|| a.payload.get("command"))
                .or_else(|| a.payload.get("summary"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !crate::tool_display::is_internal_policy_reason(s))
                .map(str::to_owned)
        })
    } else {
        None
    };
    let tool_preview: Option<String> = if approval_fields.is_empty() && body.is_none() {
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
            let collapsed_label = match &target_hint {
                Some(hint) => format!("{title} · {hint}"),
                None => title.clone(),
            };
            let mut resolved = view().w_full().min_w(px(0.)).gap_1p5();
            if show_top_divider {
                resolved = resolved.pt_1().child(hairline_divider());
            }
            return resolved
                .child(
                    view()
                        .w_full()
                        .pl_2()
                        .border_l(px(2.))
                        .border_color(color)
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .child(
                            text(glyph)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .flex_shrink_0(),
                        )
                        .child(
                            mobile_footnote(collapsed_label)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .child(mobile_footnote(label_text).flex_shrink_0()),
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
        let mut block = view().w_full().min_w(px(0.)).gap_1p5();
        if show_top_divider {
            block = block.pt_1().child(hairline_divider());
        }
        block = block.child(header);
        if !approval_fields.is_empty() {
            block = block.child(super::chats::render_mobile_approval_fields(
                &approval_fields,
            ));
        } else if let Some(ref b) = body {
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
                .disabled(move || busy.get()),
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
            Some(pa) => {
                render_mobile_inline_approval(ui, aid_render.clone(), pa, true).into_element()
            }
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

fn mobile_swarm_status_title(status: SwarmStatus) -> &'static str {
    match status {
        SwarmStatus::Active => "Active",
        SwarmStatus::Waiting => "Waiting",
        SwarmStatus::Completed => "Done",
        SwarmStatus::Failed => "Failed",
        SwarmStatus::Cancelled => "Cancelled",
    }
}

fn format_mobile_swarm_anchor_summary(
    swarm_status: SwarmStatus,
    roster: &[SwarmWorkerSummary],
    plan_progress: Option<SwarmPlanProgress>,
    board_message_count: u32,
) -> String {
    let mut active = 0usize;
    let mut waiting_workers = 0usize;
    let mut done_workers = 0usize;
    let mut failed_workers = 0usize;
    for w in roster {
        match classify_agent_run_status(&w.status) {
            AgentRunVisualState::Running | AgentRunVisualState::WaitingPermission => active += 1,
            AgentRunVisualState::Waiting => waiting_workers += 1,
            AgentRunVisualState::Completed => done_workers += 1,
            AgentRunVisualState::Failed => failed_workers += 1,
            _ => {}
        }
    }
    let total_workers = roster.len();
    let mut parts = Vec::new();
    match swarm_status {
        SwarmStatus::Completed => {
            if let Some(plan) = plan_progress
                && plan.total > 0
            {
                parts.push(format!("{}/{} done", plan.done, plan.total));
            } else if total_workers > 0 {
                parts.push(format!("{done_workers}/{total_workers} done"));
            } else {
                parts.push("Done".to_owned());
            }
        }
        SwarmStatus::Active | SwarmStatus::Waiting => {
            if active > 0 {
                parts.push(format!("{active} active"));
            } else if waiting_workers > 0 {
                parts.push(format!("{waiting_workers} waiting"));
            } else if done_workers > 0 && total_workers > 0 {
                parts.push(format!("{done_workers}/{total_workers} done"));
            }
            if let Some(plan) = plan_progress
                && plan.total > 0
            {
                parts.push(format!("{}/{}", plan.done, plan.total));
            } else if total_workers > 0 && (active > 0 || waiting_workers > 0) {
                parts.push(format!("{done_workers}/{total_workers}"));
            }
            if parts.is_empty() {
                if board_message_count > 0 {
                    parts.push(format!("{board_message_count} board"));
                } else {
                    parts.push(mobile_swarm_status_title(swarm_status).to_owned());
                }
            }
        }
        SwarmStatus::Failed | SwarmStatus::Cancelled => {
            if let Some(plan) = plan_progress
                && plan.total > 0
            {
                parts.push(format!("{}/{}", plan.done, plan.total));
            } else if total_workers > 0 {
                parts.push(format!("{done_workers}/{total_workers}"));
            }
            if failed_workers > 0 {
                parts.push(format!("{failed_workers} failed"));
            } else if swarm_status == SwarmStatus::Cancelled {
                parts.push("Cancelled".to_owned());
            } else if parts.is_empty() {
                parts.push("Failed".to_owned());
            }
        }
    }
    parts.join(" · ")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_mobile_swarm_anchor(
    ui: Ui,
    state: MobileState,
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
    _expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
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
    let summary_text = format_mobile_swarm_anchor_summary(
        swarm_status,
        roster,
        plan_progress,
        board_message_count,
    );
    let elapsed_el = mobile_elapsed_el(
        ui,
        started_at,
        finished_at,
        swarm_status == SwarmStatus::Active,
    );

    let has_subtitle = !summary_text.is_empty() || elapsed_el.is_some();
    let subtitle_row = has_subtitle.then(|| {
        let mut row = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .gap_1();
        if !summary_text.is_empty() {
            row = row.child(
                mobile_footnote(summary_text.clone())
                    .tabular_nums()
                    .truncate()
                    .min_w(px(0.)),
            );
        }
        if let Some(elapsed) = elapsed_el {
            if !summary_text.is_empty() {
                row = row.child(mobile_footnote("·").flex_shrink_0());
            }
            row = row.child(elapsed);
        }
        row
    });

    let main_row = view()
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
                .gap_0p5()
                .child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(mobile_status_indicator(indicator_state))
                        .child(
                            text(clean_title.clone())
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        ),
                )
                .children(subtitle_row),
        )
        .child(
            icon_tinted(Icon::Forward, MUTED)
                .w(px(12.))
                .h(px(12.))
                .flex_shrink_0(),
        );

    let tid_push = thread_id.to_owned();
    let sid_push = swarm_id.to_owned();
    let title_push = clean_title;
    let preview_owned = latest_board_preview.cloned();

    let mut anchor_press = press_target()
        .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
        .w_full()
        .min_w(px(0.))
        .min_h(px(44.))
        .py_1()
        .justify_center()
        .gap_1()
        .active(|s| s.bg(CARD_HOVER))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            open_swarm_inspector(
                ui,
                tid_push.clone(),
                sid_push.clone(),
                title_push.clone(),
                InspectorTab::Roster,
                None,
            );
            seed_swarm_board_preview(ui, &sid_push, preview_owned.clone(), board_message_count);
            state.push_swarm(tid_push.clone(), sid_push.clone(), title_push.clone());
        })
        .child(main_row);

    let show_attention = attention_count > 0 || swarm_status == SwarmStatus::Failed;
    if show_attention {
        let attention_color = if attention_count > 0 {
            ATTENTION
        } else {
            DANGER
        };
        let attention_label = match (attention_count, swarm_status == SwarmStatus::Failed) {
            (1, true) => "1 approval needed · Failed".to_owned(),
            (1, false) => "1 approval needed".to_owned(),
            (n, true) if n > 1 => format!("{n} approvals needed · Failed"),
            (n, false) if n > 1 => format!("{n} approvals needed"),
            _ => "Failed".to_owned(),
        };
        anchor_press = anchor_press.child(hairline_divider()).child(
            view()
                .w_full()
                .min_w(px(0.))
                .pt_0p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(attention_label)
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(attention_color)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(
                    text("Review ›")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(attention_color)
                        .flex_shrink_0(),
                ),
        );
    }

    view()
        .w_full()
        .min_w(px(0.))
        .pl_2p5()
        .py_0p5()
        .border_l(px(2.))
        .border_color(rail_color)
        .child(anchor_press)
        .into_element()
}

// ---------------------------------------------------------------------------
// Pushed MobileRoute::Swarm Page (3-Level Progressive Disclosure)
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
                thread_id: cur_tid,
                swarm_id: cur_sid,
                ..
            }) if cur_sid == &swarm_id && cur_tid == &thread_id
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
    let page_key = format!("mobile-swarm:{swarm_id}");

    let mut page = nav_page()
        .key(page_key)
        .title(clean_title.clone())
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
            mobile_title(clean_title).truncate().min_w(px(0.)),
            None,
        ));
    }

    let tid_body = thread_id;
    page.child(
        view()
            .size_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex_col()
            .bg(BACKGROUND)
            .child(dynamic(move || match orch.tab.get() {
                InspectorTab::Roster => render_mobile_swarm_overview(ui, &tid_body).into_element(),
                InspectorTab::Board => render_mobile_swarm_board(ui).into_element(),
                InspectorTab::Transcript => {
                    render_mobile_worker_detail(ui, state, &tid_body).into_element()
                }
            })),
    )
}

fn render_mobile_overview_back_button(
    ui: Ui,
    on_before_back: Option<Signal<bool>>,
) -> impl IntoElement {
    press_target()
        .min_h(px(44.))
        .px_2()
        .rounded(px(8.))
        .flex_row()
        .items_center()
        .gap_0p5()
        .flex_shrink_0()
        .active(|s| s.opacity(0.72))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            if let Some(flag) = on_before_back {
                flag.set(false);
            }
            select_inspector_tab(ui, InspectorTab::Roster);
        })
        .child(
            icon_tinted(Icon::Back, ACCENT)
                .w(px(14.))
                .h(px(14.))
                .flex_shrink_0(),
        )
        .child(
            text("Overview")
                .text_size(px(13.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ACCENT),
        )
}

fn worker_overview_summary(
    worker: &AgentRunRecord,
    st: AgentRunVisualState,
) -> (String, ThemeColor) {
    if st == AgentRunVisualState::Failed
        && let Some(err) = worker
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return (truncate_inline(err, 64), DANGER);
    }
    if let Some(act) = worker
        .latest_activity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return (truncate_inline(act, 64), MUTED);
    }
    if st == AgentRunVisualState::Completed
        && let Some(sum) = worker
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return (truncate_inline(sum, 64), MUTED);
    }
    if !worker.task.trim().is_empty() {
        return (truncate_inline(&worker.task, 64), MUTED);
    }
    let color = if st == AgentRunVisualState::WaitingPermission {
        ATTENTION
    } else if st == AgentRunVisualState::Failed {
        DANGER
    } else {
        MUTED
    };
    (agent_run_status_label(st).to_owned(), color)
}

#[derive(Clone, PartialEq, Eq)]
struct BoardEntrySummary {
    count: u64,
    unread: u64,
    preview: Option<(String, String)>,
}

#[derive(Clone, PartialEq, Eq)]
struct WorkerHeaderState {
    current: Option<(AgentRunVisualState, String)>,
    index: usize,
    total: usize,
}

fn find_roster_run_id_by_handle(ui: Ui, sender_handle: &str) -> Option<String> {
    if sender_handle.is_empty() {
        return None;
    }
    ui.chats.orchestration.swarm_data.with_untracked(|d| {
        if let Some(w) = d.roster.iter().find(|w| {
            w.roster_name
                .as_deref()
                .map(normalize_handle)
                .is_some_and(|k| k == sender_handle)
        }) {
            return Some(w.id.clone());
        }
        d.roster
            .iter()
            .find(|w| normalize_handle(&w.role) == sender_handle)
            .map(|w| w.id.clone())
    })
}

fn render_mobile_swarm_overview(ui: Ui, thread_id: &str) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let tid = thread_id.to_owned();
    let plan_expanded = signal(false);

    let thread_actions: Memo<Vec<PendingAction>> = computed(move || {
        ui.snapshot.with(|s| {
            s.pending_actions
                .iter()
                .filter(|a| pending_action_matches_thread(&a.thread_id, &tid))
                .cloned()
                .collect()
        })
    });

    // Narrow memo for Board Top Entry — reads only already-loaded `board_data` and seeded
    // `swarm_data.latest_board_preview` (by higher `seq`), never triggers RPC.
    let board_entry_state: Memo<BoardEntrySummary> = computed(move || {
        let (swarm_id, head_seq, sw_preview) = orch.swarm_data.with(|s| {
            (
                s.swarm_id.clone(),
                s.board_head_seq,
                s.latest_board_preview.clone(),
            )
        });
        let tab = orch.tab.get();
        orch.board_data.with(|b| {
            let same_swarm = !swarm_id.is_empty() && b.swarm_id == swarm_id;
            let loaded_len = if same_swarm {
                b.messages.len() as u64
            } else {
                0
            };
            let effective_head = if same_swarm {
                head_seq.max(b.head_seq)
            } else {
                head_seq
            };
            let count = effective_head.max(loaded_len);
            let seen = if same_swarm { b.last_seen_seq } else { 0 };
            let unread = board_unread_count(tab, effective_head, seen);
            let b_last = same_swarm
                .then(|| {
                    b.messages
                        .last()
                        .map(|m| (m.seq, m.sender.as_str(), m.text.as_str()))
                })
                .flatten();
            let sw_preview = (!swarm_id.is_empty()).then_some(sw_preview).flatten();
            let preview = match (b_last, sw_preview.as_ref()) {
                (Some((b_seq, b_sender, b_text)), Some(sw)) => {
                    if sw.seq > b_seq {
                        Some((
                            sw.sender.trim().trim_start_matches('@').to_owned(),
                            truncate_inline(&sw.text, 72),
                        ))
                    } else {
                        Some((
                            b_sender.trim().trim_start_matches('@').to_owned(),
                            truncate_inline(b_text, 72),
                        ))
                    }
                }
                (Some((_, b_sender, b_text)), None) => Some((
                    b_sender.trim().trim_start_matches('@').to_owned(),
                    truncate_inline(b_text, 72),
                )),
                (None, Some(sw)) => Some((
                    sw.sender.trim().trim_start_matches('@').to_owned(),
                    truncate_inline(&sw.text, 72),
                )),
                (None, None) => None,
            };
            BoardEntrySummary {
                count,
                unread,
                preview,
            }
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
            let mut col = view().w_full().min_w(px(0.)).bg(BACKGROUND);

            if data.loading && data.swarm.is_none() {
                return col
                    .px_4()
                    .py_3()
                    .child(mobile_footnote("Loading…"))
                    .into_element();
            }
            if !data.error.is_empty() {
                col = col.child(
                    view()
                        .w_full()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(
                            text(data.error.clone())
                                .text_size(px(13.))
                                .text_color(DANGER),
                        ),
                );
                if data.swarm.is_none() && data.roster.is_empty() {
                    return col.into_element();
                }
            }

            // Collect pending approvals for conditional section & progress strip color.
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

            // 1. Progress Strip (1-line summary + 3px progress bar + collapsed-by-default Plan).
            let swarm_status = data
                .swarm
                .as_ref()
                .map(|sw| sw.status)
                .unwrap_or(SwarmStatus::Active);
            let started_at = data
                .swarm
                .as_ref()
                .and_then(|sw| (sw.started_at > 0).then_some(sw.started_at));
            let finished_at = data.swarm.as_ref().and_then(|sw| sw.finished_at);
            let active_count = data
                .roster
                .iter()
                .filter(|w| {
                    matches!(
                        classify_agent_run_enum(w.status),
                        AgentRunVisualState::Running | AgentRunVisualState::WaitingPermission
                    )
                })
                .count();
            let done_workers = data
                .roster
                .iter()
                .filter(|w| classify_agent_run_enum(w.status) == AgentRunVisualState::Completed)
                .count();
            let plan = compute_swarm_plan_progress(&data.plan_steps);

            let mut summary_parts = Vec::new();
            if let Some(p) = plan
                && p.total > 0
            {
                summary_parts.push(format!("{}/{} steps", p.done, p.total));
            } else if !data.roster.is_empty() {
                summary_parts.push(format!("{done_workers}/{} done", data.roster.len()));
            }
            if active_count > 0 {
                summary_parts.push(format!("{active_count} active"));
            } else if summary_parts.is_empty() {
                summary_parts.push(mobile_swarm_status_title(swarm_status).to_owned());
            }

            let summary_line_text = summary_parts.join(" · ");
            let elapsed_el = mobile_elapsed_el(
                ui,
                started_at,
                finished_at,
                swarm_status == SwarmStatus::Active,
            );

            let mut progress_summary_row = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(
                    text(summary_line_text.clone())
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(TEXT)
                        .tabular_nums()
                        .truncate()
                        .min_w(px(0.)),
                );
            if let Some(el) = elapsed_el {
                progress_summary_row = progress_summary_row
                    .child(mobile_footnote("·").flex_shrink_0())
                    .child(el);
            }

            let mut progress_section = view()
                .w_full()
                .min_w(px(0.))
                .px_4()
                .py_2p5()
                .border_b_1()
                .border_color(BORDER)
                .gap_2()
                .child(progress_summary_row);

            let bar_counts = if let Some(p) = plan
                && p.total > 0
            {
                Some((p.done, p.total))
            } else if !data.roster.is_empty() {
                Some((
                    done_workers.min(u16::MAX as usize) as u16,
                    data.roster.len().min(u16::MAX as usize) as u16,
                ))
            } else {
                None
            };
            if let Some((bar_done, bar_total)) = bar_counts {
                let ratio = (bar_done as f32 / bar_total.max(1) as f32).clamp(0.0, 1.0);
                let fill_color = if !approvals.is_empty() {
                    ATTENTION
                } else if swarm_status == SwarmStatus::Failed {
                    DANGER
                } else if swarm_status == SwarmStatus::Completed
                    || (bar_done >= bar_total && bar_total > 0)
                {
                    SUCCESS
                } else {
                    ACCENT
                };
                progress_section = progress_section.child(
                    view()
                        .w_full()
                        .h(px(3.))
                        .rounded(px(1.5))
                        .bg(INSET)
                        .overflow_hidden()
                        .flex_row()
                        .child(
                            view()
                                .flex_grow(ratio)
                                .basis(px(0.))
                                .h_full()
                                .bg(fill_color),
                        )
                        .child(
                            view()
                                .flex_grow((1.0 - ratio).max(0.0))
                                .basis(px(0.))
                                .h_full(),
                        ),
                );
            }

            if !data.plan_steps.is_empty() {
                let plan_done = plan.map(|p| p.done).unwrap_or(0);
                let plan_total = data.plan_steps.len();
                let active_step_label = data
                    .plan_steps
                    .iter()
                    .find(|s| {
                        matches!(
                            s.status.trim().to_ascii_lowercase().as_str(),
                            "running" | "in_progress"
                        )
                    })
                    .map(|s| s.label.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let toggle_label = match active_step_label {
                    Some(lbl) => format!("Current: {}", truncate_inline(&lbl, 64)),
                    None => format!("Plan · {plan_done}/{plan_total} done"),
                };
                let steps_owned = data.plan_steps.clone();
                progress_section = progress_section
                    .child(
                        press_target()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .py_1()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .active(|s| s.opacity(0.72))
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                plan_expanded.update(|open| *open = !*open);
                            })
                            .child(
                                text(move || if plan_expanded.get() { "▾" } else { "▸" })
                                    .text_size(px(11.5))
                                    .text_color(MUTED)
                                    .flex_shrink_0(),
                            )
                            .child(
                                text(toggle_label)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED)
                                    .truncate()
                                    .flex_1()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(when(
                        move || plan_expanded.get(),
                        move || {
                            let mut list = view().w_full().min_w(px(0.)).pl_3().pb_1().gap_1p5();
                            for step in &steps_owned {
                                let (glyph, color) = plan_step_glyph_and_color(&step.status);
                                let mut row = view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        text(glyph)
                                            .text_size(px(11.5))
                                            .text_color(color)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text(step.label.clone())
                                            .text_size(px(13.))
                                            .text_color(TEXT)
                                            .flex_1()
                                            .min_w(px(0.)),
                                    );
                                if let Some(owner) = step
                                    .owner
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    row = row.child(
                                        mobile_footnote(format!(
                                            "@{}",
                                            owner.trim_start_matches('@')
                                        ))
                                        .flex_shrink_0(),
                                    );
                                }
                                list = list.child(row);
                            }
                            list
                        },
                    ));
            }
            col = col.child(progress_section);

            // 2. Approvals Section (conditional: pinned ONLY when pending approvals > 0).
            if !approvals.is_empty() {
                let mut approvals_body = view()
                    .flex_1()
                    .min_w(px(0.))
                    .pl_3()
                    .pr_4()
                    .py_2p5()
                    .gap_2()
                    .child(
                        text(format!("APPROVALS · {}", approvals.len()))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ATTENTION)
                            .tabular_nums(),
                    );
                for (idx, (worker_tag, aid, pa)) in approvals.into_iter().enumerate() {
                    if idx > 0 {
                        approvals_body = approvals_body.child(hairline_divider());
                    }
                    let mut item = view().w_full().min_w(px(0.)).gap_1();
                    if let Some(tag) = worker_tag {
                        item = item.child(
                            view()
                                .self_start()
                                .px_1p5()
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(ATTENTION_SURFACE)
                                .child(
                                    text(tag)
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ATTENTION),
                                ),
                        );
                    }
                    item = item.child(render_mobile_inline_approval(ui, aid, pa, false));
                    approvals_body = approvals_body.child(item);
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

            // 3. Board Top Entry (MUST be ABOVE Workers; no eager `swarm.board.list` fetch).
            col = col.child(
                press_target()
                    .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                    .w_full()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .px_4()
                    .py_2p5()
                    .border_b_1()
                    .border_color(BORDER)
                    .justify_center()
                    .active(|s| s.bg(CARD_HOVER))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        select_inspector_tab(ui, InspectorTab::Board);
                    })
                    .child(dynamic(move || {
                        let BoardEntrySummary {
                            count,
                            unread,
                            preview,
                        } = board_entry_state.get();
                        let mut left = view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                text(format!("BOARD · {count}"))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if unread > 0 { TEXT } else { MUTED })
                                    .tabular_nums(),
                            );
                        if unread > 0 {
                            left = left.child(status_dot(ACCENT)).child(
                                text(format!("{unread} new"))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ACCENT)
                                    .tabular_nums(),
                            );
                        }
                        let top_line = view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(left)
                            .child(
                                icon_tinted(Icon::Forward, MUTED)
                                    .w(px(13.))
                                    .h(px(13.))
                                    .flex_shrink_0(),
                            );
                        let mut entry = view().w_full().min_w(px(0.)).gap_1().child(top_line);
                        if let Some((sender, msg_text)) = preview {
                            let preview_line = if sender.is_empty() {
                                msg_text
                            } else {
                                format!("@{sender}: {msg_text}")
                            };
                            entry =
                                entry.child(mobile_footnote(preview_line).truncate().min_w(px(0.)));
                        }
                        entry.into_element()
                    })),
            );

            // 4. Workers List (`WORKERS · N`): 1 compact scannable row per worker.
            col = col.child(
                view()
                    .w_full()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(
                        text(format!("WORKERS · {}", data.roster.len()))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED)
                            .tabular_nums(),
                    ),
            );

            for worker in &data.roster {
                let st = classify_agent_run_enum(worker.status);
                let rail_color = agent_run_rail_color(st);
                let wid = worker.id.clone();
                let (summary_text, summary_color) = worker_overview_summary(worker, st);

                col = col.child(
                    press_target()
                        .app_class(canban_ui_kit::motion::COLOR_TRANSITION)
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(44.))
                        .flex_row()
                        .items_stretch()
                        .border_b_1()
                        .border_color(BORDER)
                        .active(|s| s.bg(CARD_HOVER))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_transcript_worker(ui, wid.clone());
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
                                .pl_3()
                                .pr_4()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(mobile_status_indicator(st))
                                .child(
                                    text(run_display_label(worker))
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .truncate()
                                        .max_w(px(136.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(summary_text)
                                        .text_size(px(12.5))
                                        .text_color(summary_color)
                                        .truncate()
                                        .flex_1()
                                        .min_w(px(0.)),
                                )
                                .child(
                                    icon_tinted(Icon::Forward, MUTED)
                                        .w(px(13.))
                                        .h(px(13.))
                                        .flex_shrink_0(),
                                ),
                        ),
                );
            }

            col.into_element()
        }))
}

// ---------------------------------------------------------------------------
// Level 2A: Worker Detail (`InspectorTab::Transcript` inside `swarm_pushed_page`)
// ---------------------------------------------------------------------------

fn render_mobile_worker_detail(ui: Ui, state: MobileState, thread_id: &str) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let switcher_open = signal(false);

    let header_state: Memo<WorkerHeaderState> = computed(move || {
        let (selected_id, run_info) = orch.transcript_data.with(|td| {
            (
                td.selected_run_id.clone(),
                td.run
                    .as_ref()
                    .map(|r| (classify_agent_run_enum(r.status), run_display_label(r))),
            )
        });
        orch.swarm_data.with(|sw| {
            let total = sw.roster.len();
            let index = sw
                .roster
                .iter()
                .position(|w| w.id == selected_id)
                .map(|i| i + 1)
                .unwrap_or(0);
            let current = run_info.or_else(|| {
                sw.roster
                    .iter()
                    .find(|w| w.id == selected_id)
                    .map(|w| (classify_agent_run_enum(w.status), run_display_label(w)))
            });
            WorkerHeaderState {
                current,
                index,
                total,
            }
        })
    });

    let sub_nav = view()
        .w_full()
        .min_w(px(0.))
        .min_h(px(44.))
        .px_2()
        .border_b_1()
        .border_color(BORDER)
        .bg(BACKGROUND)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(render_mobile_overview_back_button(ui, Some(switcher_open)))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1p5()
                .child(dynamic(move || match header_state.get().current {
                    Some((st, name)) => view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .child(mobile_status_indicator(st))
                        .child(
                            text(name)
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT)
                                .truncate()
                                .min_w(px(0.)),
                        )
                        .into_element(),
                    None => text("Worker")
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .into_element(),
                })),
        )
        .child(dynamic(move || {
            let state_snap = header_state.get();
            if state_snap.total <= 1 {
                return view().w(px(44.)).flex_shrink_0().into_element();
            }
            let open = switcher_open.get();
            let count_label = if state_snap.index > 0 {
                format!("{}/{}", state_snap.index, state_snap.total)
            } else {
                format!("{}", state_snap.total)
            };
            press_target()
                .min_h(px(44.))
                .px_2()
                .rounded(px(8.))
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .active(|s| s.opacity(0.72))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    switcher_open.update(|v| *v = !*v);
                })
                .child(
                    text(count_label)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if open { ACCENT } else { MUTED })
                        .tabular_nums(),
                )
                .child(
                    text(if open { "▴" } else { "▾" })
                        .text_size(px(11.))
                        .text_color(if open { ACCENT } else { MUTED }),
                )
                .into_element()
        }));

    let switcher_drawer = when(
        move || switcher_open.get(),
        move || {
            dynamic(move || {
                let selected_id = orch.transcript_data.with(|td| td.selected_run_id.clone());
                let roster = orch.swarm_data.with(|sw| sw.roster.clone());
                if roster.len() <= 1 {
                    return view().into_element();
                }
                let mut list = view().w_full().min_w(px(0.)).bg(BACKGROUND);
                for (idx, w) in roster.iter().enumerate() {
                    if idx > 0 {
                        list = list.child(hairline_divider());
                    }
                    let selected = w.id == selected_id;
                    let wid = w.id.clone();
                    let st = classify_agent_run_enum(w.status);
                    list = list.child(
                        press_target()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .px_4()
                            .py_1p5()
                            .bg(if selected { SELECTED } else { BACKGROUND })
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .active(|s| s.bg(CARD_HOVER))
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                switcher_open.set(false);
                                select_transcript_worker(ui, wid.clone());
                            })
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(mobile_status_indicator(st))
                                    .child(
                                        text(run_display_label(w))
                                            .text_size(px(13.5))
                                            .font_weight(if selected {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.)),
                                    ),
                            )
                            .children(selected.then(|| {
                                icon_tinted(Icon::Check, ACCENT)
                                    .w(px(14.))
                                    .h(px(14.))
                                    .flex_shrink_0()
                            })),
                    );
                }
                scroll()
                    .w_full()
                    .max_h(px(264.))
                    .bg(BACKGROUND)
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_shrink_0()
                    .child(list)
                    .into_element()
            })
        },
    );

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(sub_nav)
        .child(switcher_drawer)
        .child(render_mobile_transcript_view(ui, state, thread_id, true))
}

// ---------------------------------------------------------------------------
// Level 2B: Board Detail (`InspectorTab::Board` inside `swarm_pushed_page`)
// ---------------------------------------------------------------------------

fn render_mobile_swarm_board(ui: Ui) -> impl IntoElement {
    let orch = ui.chats.orchestration;
    let filter_open = signal(false);

    let filter_header: Memo<(bool, Option<String>)> = computed(move || {
        let has_roster = orch.swarm_data.with(|sw| !sw.roster.is_empty());
        let active_filter = orch.board_worker_filter.get();
        (has_roster, active_filter)
    });

    let sub_nav = view()
        .w_full()
        .min_w(px(0.))
        .min_h(px(44.))
        .px_2()
        .border_b_1()
        .border_color(BORDER)
        .bg(BACKGROUND)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .flex_shrink_0()
        .child(render_mobile_overview_back_button(ui, Some(filter_open)))
        .child(
            text("Board")
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_1()
                .min_w(px(0.))
                .text_center(),
        )
        .child(dynamic(move || {
            let (has_roster, active_filter) = filter_header.get();
            if !has_roster && active_filter.is_none() {
                return view().w(px(44.)).flex_shrink_0().into_element();
            }
            let open = filter_open.get();
            let is_filtered = active_filter.is_some();
            let filter_label = match active_filter {
                Some(ref handle) => format!("@{handle}"),
                None => "All".to_owned(),
            };
            press_target()
                .min_h(px(44.))
                .max_w(px(124.))
                .px_2()
                .rounded(px(8.))
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .active(|s| s.opacity(0.72))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    filter_open.update(|v| *v = !*v);
                })
                .child(
                    text(filter_label)
                        .text_size(px(12.5))
                        .font_weight(if is_filtered {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if is_filtered || open { ACCENT } else { MUTED })
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(
                    text(if open { "▴" } else { "▾" })
                        .text_size(px(11.))
                        .text_color(if is_filtered || open { ACCENT } else { MUTED })
                        .flex_shrink_0(),
                )
                .into_element()
        }));

    let filter_drawer = when(
        move || filter_open.get(),
        move || {
            dynamic(move || {
                let roster = orch.swarm_data.with(|sw| sw.roster.clone());
                let active_filter = orch.board_worker_filter.get();
                let all_active = active_filter.is_none();
                let mut list = view().w_full().min_w(px(0.)).bg(BACKGROUND).child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(44.))
                        .px_4()
                        .py_1p5()
                        .bg(if all_active { SELECTED } else { BACKGROUND })
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .active(|s| s.bg(CARD_HOVER))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            orch.board_worker_filter.set(None);
                            filter_open.set(false);
                        })
                        .child(
                            text("All")
                                .text_size(px(13.5))
                                .font_weight(if all_active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(TEXT),
                        )
                        .children(all_active.then(|| {
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(14.))
                                .h(px(14.))
                                .flex_shrink_0()
                        })),
                );
                for w in &roster {
                    let st = classify_agent_run_enum(w.status);
                    let display = run_display_label(w);
                    let handle = normalize_handle(&display);
                    let selected = active_filter.as_deref() == Some(handle.as_str());
                    let handle_set = handle.clone();
                    list = list.child(hairline_divider()).child(
                        press_target()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .px_4()
                            .py_1p5()
                            .bg(if selected { SELECTED } else { BACKGROUND })
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .active(|s| s.bg(CARD_HOVER))
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                orch.board_worker_filter.set(Some(handle_set.clone()));
                                filter_open.set(false);
                            })
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(mobile_status_indicator(st))
                                    .child(
                                        text(display)
                                            .text_size(px(13.5))
                                            .font_weight(if selected {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.)),
                                    ),
                            )
                            .children(selected.then(|| {
                                icon_tinted(Icon::Check, ACCENT)
                                    .w(px(14.))
                                    .h(px(14.))
                                    .flex_shrink_0()
                            })),
                    );
                }
                scroll()
                    .w_full()
                    .max_h(px(264.))
                    .bg(BACKGROUND)
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_shrink_0()
                    .child(list)
                    .into_element()
            })
        },
    );

    let messages_scroll = scroll()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .bg(BACKGROUND)
        .child(dynamic(move || {
            let data = orch.board_data.get();
            let worker_filter = orch.board_worker_filter.get();
            let mut col = view().w_full().min_w(px(0.)).bg(BACKGROUND);
            if data.loading && data.messages.is_empty() {
                return col
                    .px_4()
                    .py_3()
                    .child(mobile_footnote("Loading…"))
                    .into_element();
            }
            if !data.error.is_empty() {
                col = col.child(
                    view()
                        .w_full()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(
                            text(data.error.clone())
                                .text_size(px(13.))
                                .text_color(DANGER),
                        ),
                );
                if data.messages.is_empty() {
                    return col.into_element();
                }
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
                col = col.child(
                    view()
                        .w_full()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(BORDER)
                        .child(
                            mobile_inline_button(label_text, Variant::Quiet, move |_| {
                                load_older_board_messages(ui);
                            })
                            .disabled(data.loading_older),
                        ),
                );
            }

            let filtered: Vec<&SwarmBoardMessageRecord> = data
                .messages
                .iter()
                .filter(|m| board_message_matches_worker_filter(m, worker_filter.as_deref()))
                .collect();

            if filtered.is_empty() {
                return col
                    .px_4()
                    .py_4()
                    .child(mobile_footnote("No messages"))
                    .into_element();
            }

            for msg in filtered {
                let rail_color = board_message_rail_color(msg);
                let sender_clean = msg.sender.trim().trim_start_matches('@').to_owned();
                let sender_handle = normalize_handle(&msg.sender);
                let sender_is_coord = sender_handle == "coordinator";
                let is_done = board_message_is_done(msg);
                let ts = if msg.created_at > 0 {
                    chat_state::format_message_timestamp(msg.created_at, ui.now_ms())
                } else {
                    String::new()
                };

                let sender_display = if sender_clean.is_empty() {
                    "unknown".to_owned()
                } else {
                    format!("@{sender_clean}")
                };

                let mut sender_left = press_target()
                    .min_h(px(44.))
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .flex_1()
                    .min_w(px(0.))
                    .active(|s| s.opacity(0.72))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        filter_open.set(false);
                        if let Some(rid) = find_roster_run_id_by_handle(ui, &sender_handle) {
                            select_transcript_worker(ui, rid);
                        } else if !sender_handle.is_empty() {
                            orch.board_worker_filter.update(|cur| {
                                if cur.as_deref() == Some(sender_handle.as_str()) {
                                    *cur = None;
                                } else {
                                    *cur = Some(sender_handle.clone());
                                }
                            });
                        }
                    })
                    .child(
                        text(format!("#{}", msg.seq))
                            .font_family(MONO_FONT)
                            .text_size(px(11.5))
                            .text_color(MUTED)
                            .tabular_nums()
                            .flex_shrink_0(),
                    )
                    .child(
                        text(sender_display)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if sender_is_coord { ACCENT } else { TEXT })
                            .truncate()
                            .min_w(px(0.)),
                    );
                if is_done {
                    sender_left = sender_left.child(
                        view()
                            .px_1p5()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(SUCCESS_SURFACE)
                            .flex_shrink_0()
                            .child(
                                text("done")
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(SUCCESS),
                            ),
                    );
                }

                let msg_body = view()
                    .flex_1()
                    .min_w(px(0.))
                    .pl_3()
                    .pr_4()
                    .pb_2p5()
                    .gap_0p5()
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(sender_left)
                            .children(
                                (!ts.is_empty())
                                    .then(|| mobile_footnote(ts).tabular_nums().flex_shrink_0()),
                            ),
                    )
                    .child(
                        text(msg.text.clone())
                            .text_size(px(13.5))
                            .text_color(TEXT)
                            .select_text(),
                    );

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
                                .bg(rail_color),
                        )
                        .child(msg_body),
                );
            }
            col.into_element()
        }));

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .bg(BACKGROUND)
        .child(sub_nav)
        .child(filter_drawer)
        .child(messages_scroll)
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

    let selector = dynamic(move || {
        let td = orch.transcript_data.get();
        let trail = build_nested_run_trail(&td.nested_runs, &td.selected_run_id);
        let children: Vec<&AgentRunRecord> = td
            .nested_runs
            .iter()
            .filter(|r| r.parent_run_id.as_deref() == Some(td.selected_run_id.as_str()))
            .collect();
        let show_nested_bar =
            (!is_swarm && td.nested_runs.len() > 1) || trail.len() > 1 || !children.is_empty();
        if !show_nested_bar && td.run.is_none() {
            return view().into_element();
        }
        let mut col = view()
            .w_full()
            .min_w(px(0.))
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(BORDER)
            .flex_shrink_0()
            .gap_1p5();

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
            let visual = classify_agent_run_enum(run.status);
            let mut meta_row = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5();
            let mut prefix_parts = Vec::new();
            if let Some(ref m) = run.model
                && !m.trim().is_empty()
            {
                prefix_parts.push(m.trim().to_owned());
            }
            prefix_parts.push(agent_run_status_label(visual).to_owned());
            meta_row = meta_row.child(mobile_footnote(prefix_parts.join(" · ")).tabular_nums());
            if let Some(elapsed) = mobile_elapsed_el(
                ui,
                (run.started_at > 0).then_some(run.started_at),
                run.finished_at,
                visual == AgentRunVisualState::Running,
            ) {
                meta_row = meta_row
                    .child(mobile_footnote("·").flex_shrink_0())
                    .child(elapsed);
            }
            if run.step_count > 0 {
                let steps_txt = if run.step_count == 1 {
                    "1 step".to_owned()
                } else {
                    format!("{} steps", run.step_count)
                };
                meta_row = meta_row
                    .child(mobile_footnote("·").flex_shrink_0())
                    .child(mobile_footnote(steps_txt).tabular_nums().flex_shrink_0());
            }
            col = col.child(meta_row);
        }
        col.into_element()
    });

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
    if !body.is_empty() {
        return view().w_full().min_w(px(0.)).py_0p5().child(
            text(body.to_owned())
                .text_size(px(13.5))
                .text_color(TEXT)
                .select_text(),
        );
    }
    if let Some(thinking) = item
        .payload
        .get("thinking")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return view()
            .w_full()
            .min_w(px(0.))
            .pl_2()
            .py_0p5()
            .border_l(px(2.))
            .border_color(BORDER)
            .child(
                text(thinking.to_owned())
                    .text_size(px(12.5))
                    .text_color(MUTED)
                    .select_text(),
            );
    }
    view()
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
