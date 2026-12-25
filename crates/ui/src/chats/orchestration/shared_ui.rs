//! Shared Wasm-safe Orchestration Inspector view-models and layout-parameterized renderers
//! (`OrchestrationLayout::Desktop` vs `OrchestrationLayout::Compact`).
//!
//! Used by both Desktop (`chats/orchestration/{inline,inspector_*}.rs`) and Mobile
//! (`mobile/orchestration.rs`) so Mobile orchestration remains a thin navigation/sheet wrapper.

use super::model::*;
use crate::chats::state as chat_state;
use crate::presenter::Ui;
use canban_types::{
    AgentRunRecord, ChildTranscriptItem, SwarmBoardMessageRecord, SwarmPlanProgress, SwarmPlanStep,
    SwarmStatus, SwarmWorkerSummary,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

/// Layout mode shared across Desktop workbench inspector and Mobile/Web compact sheets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrchestrationLayout {
    Desktop,
    Compact,
}

impl OrchestrationLayout {
    pub const fn is_compact(self) -> bool {
        matches!(self, Self::Compact)
    }

    pub const fn is_desktop(self) -> bool {
        matches!(self, Self::Desktop)
    }
}

/// Animated disclosure chevron (`Icon::ChevronDown` when open, `Icon::Forward` when collapsed).
pub fn disclosure_chevron(open: Memo<bool>) -> AnyElement {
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

/// Semantic icon/dot for a subagent step or transcript tool-call status string.
pub fn step_status_icon(status: &str) -> AnyElement {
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

/// Shared visual state indicator for agent runs and swarm anchors.
pub fn status_indicator(layout: OrchestrationLayout, state: AgentRunVisualState) -> AnyElement {
    let icon_size = if layout.is_compact() { 12.5 } else { 12. };
    match state {
        AgentRunVisualState::Running => live_dot(ACCENT).flex_shrink_0().into_element(),
        AgentRunVisualState::Waiting => status_dot(MUTED).into_element(),
        AgentRunVisualState::WaitingPermission => status_dot(ATTENTION).into_element(),
        AgentRunVisualState::Completed => icon_tinted(Icon::Check, SUCCESS)
            .w(px(icon_size))
            .h(px(icon_size))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Failed => icon_tinted(Icon::TriangleAlert, ATTENTION)
            .w(px(icon_size))
            .h(px(icon_size))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Stopped => icon_tinted(Icon::CirclePause, MUTED)
            .w(px(icon_size))
            .h(px(icon_size))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Delegated => icon_tinted(Icon::Forward, MUTED)
            .w(px(icon_size))
            .h(px(icon_size))
            .flex_shrink_0()
            .into_element(),
        AgentRunVisualState::Cancelled => icon_tinted(Icon::Close, MUTED)
            .w(px(icon_size))
            .h(px(icon_size))
            .flex_shrink_0()
            .into_element(),
    }
}

/// Elapsed duration indicator driven by `ui.runtime_clock` when running.
pub fn elapsed_el(
    ui: Ui,
    layout: OrchestrationLayout,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    is_running: bool,
) -> Option<AnyElement> {
    let text_size = if layout.is_compact() { 11.5 } else { 11. };
    match (started_at, finished_at) {
        (Some(start), Some(end)) if start > 0 => Some(
            text(chat_state::format_elapsed_streaming(start, end))
                .text_size(px(text_size))
                .text_color(MUTED)
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        (Some(start), None) if start > 0 && is_running => Some(
            text(move || {
                let now = ui.runtime_clock.get().max(ui.now_ms());
                chat_state::format_elapsed_streaming(start, now)
            })
            .text_size(px(text_size))
            .text_color(MUTED)
            .tabular_nums()
            .flex_shrink_0()
            .into_element(),
        ),
        (Some(start), None) if start > 0 => Some(
            text(chat_state::format_elapsed_streaming(start, ui.now_ms()))
                .text_size(px(text_size))
                .text_color(MUTED)
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        _ => None,
    }
}

/// Short human-readable title for a `SwarmStatus`.
pub fn swarm_status_title(status: SwarmStatus) -> &'static str {
    match status {
        SwarmStatus::Active => "Active",
        SwarmStatus::Waiting => "Waiting",
        SwarmStatus::Completed => "Done",
        SwarmStatus::Failed => "Failed",
        SwarmStatus::Cancelled => "Cancelled",
    }
}

/// Compact summary string for a swarm anchor row (e.g. `2 active · 3/5`).
pub fn format_compact_swarm_anchor_summary(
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
                    parts.push(swarm_status_title(swarm_status).to_owned());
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

/// Concise single-line overview summary and semantic color for a worker row.
pub fn worker_overview_summary(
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

/// Summary view-model for the Swarm Board entry point (count, unread count, latest preview).
#[derive(Clone, PartialEq, Eq)]
pub struct BoardEntrySummary {
    pub count: u64,
    pub unread: u64,
    pub preview: Option<(String, String)>,
}

/// Build a narrow reactive `Memo<BoardEntrySummary>` without triggering any eager RPC.
pub fn compute_board_entry_summary(ui: Ui) -> Memo<BoardEntrySummary> {
    let orch = ui.chats.orchestration;
    computed(move || {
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
    })
}

/// Active worker navigation header state (current worker label/state + pager position).
#[derive(Clone, PartialEq, Eq)]
pub struct WorkerHeaderState {
    pub current: Option<(AgentRunVisualState, String)>,
    pub index: usize,
    pub total: usize,
}

/// Look up a roster worker's `run_id` by normalized handle or role name.
pub fn find_roster_run_id_by_handle(ui: Ui, sender_handle: &str) -> Option<String> {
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

/// Thin horizontal progress bar for swarm plan/worker completion.
pub fn render_plan_progress_bar(
    done: u16,
    total: u16,
    has_approvals: bool,
    swarm_status: SwarmStatus,
) -> View {
    let ratio = (done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
    let fill_color = if has_approvals {
        ATTENTION
    } else if swarm_status == SwarmStatus::Failed {
        DANGER
    } else if swarm_status == SwarmStatus::Completed || (done >= total && total > 0) {
        SUCCESS
    } else {
        ACCENT
    };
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
        )
}

/// Single plan step row shared across Desktop and Mobile overview screens.
pub fn render_plan_step_row(layout: OrchestrationLayout, step: &SwarmPlanStep) -> View {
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
                .text_size(px(if layout.is_compact() { 13. } else { 12. }))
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
            text(format!("@{}", owner.trim_start_matches('@')))
                .text_size(px(if layout.is_compact() { 12. } else { 11. }))
                .text_color(MUTED)
                .flex_shrink_0(),
        );
    }
    row
}

/// Shared board message row parameterized by `OrchestrationLayout`.
pub fn render_board_message_row(
    ui: Ui,
    layout: OrchestrationLayout,
    msg: &SwarmBoardMessageRecord,
    on_sender_press: impl Fn() + 'static,
) -> View {
    let rail_color = board_message_rail_color(msg);
    let sender_clean = msg.sender.trim().trim_start_matches('@').to_owned();
    let sender_handle = normalize_handle(&msg.sender);
    let sender_is_coord = sender_handle == "coordinator";
    let is_done = board_message_is_done(msg);
    let is_attn = board_message_is_attention(msg);
    let kind_clean = msg.kind.trim();
    let show_kind_chip = !kind_clean.is_empty()
        && !kind_clean.eq_ignore_ascii_case("message")
        && !kind_clean.eq_ignore_ascii_case("post")
        && !is_done;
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

    let mut sender_btn = press_target()
        .flex_row()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .on_press(move |_: &()| on_sender_press())
        .child(
            text(format!("#{}", msg.seq))
                .font_family(MONO_FONT)
                .text_size(px(if layout.is_compact() { 11.5 } else { 10.5 }))
                .text_color(MUTED)
                .tabular_nums()
                .flex_shrink_0(),
        )
        .child(
            text(sender_display)
                .text_size(px(if layout.is_compact() { 13. } else { 12. }))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if sender_is_coord { ACCENT } else { TEXT })
                .truncate()
                .min_w(px(0.)),
        );
    sender_btn = if layout.is_compact() {
        sender_btn
            .min_h(px(44.))
            .flex_1()
            .active(|s| s.opacity(0.72))
    } else {
        sender_btn
            .px_1()
            .py(px(1.))
            .rounded(px(4.))
            .hover(|s| s.bg(INSET))
            .focus(|s| s.border_1().border_color(ACCENT))
    };

    if is_done {
        sender_btn = sender_btn.child(
            view()
                .px_1p5()
                .py(px(1.))
                .rounded(px(4.))
                .bg(SUCCESS_SURFACE)
                .flex_shrink_0()
                .child(
                    text("done")
                        .text_size(px(if layout.is_compact() { 10.5 } else { 10. }))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(SUCCESS),
                ),
        );
    } else if show_kind_chip && layout.is_desktop() {
        sender_btn = sender_btn.child(
            view()
                .px_1p5()
                .py(px(1.))
                .rounded(px(4.))
                .bg(INSET)
                .flex_shrink_0()
                .child(
                    text(kind_clean.to_owned())
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_attn { ATTENTION } else { MUTED }),
                ),
        );
    }

    let msg_body = view()
        .flex_1()
        .min_w(px(0.))
        .pl_3()
        .pr(px(if layout.is_compact() { 16. } else { 12. }))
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
                .child(sender_btn)
                .children((!ts.is_empty()).then(|| {
                    text(ts)
                        .text_size(px(if layout.is_compact() { 12. } else { 11. }))
                        .text_color(MUTED)
                        .tabular_nums()
                        .flex_shrink_0()
                })),
        )
        .child(
            text(msg.text.clone())
                .text_size(px(if layout.is_compact() { 13.5 } else { 12.5 }))
                .text_color(TEXT)
                .select_text(),
        );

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
        .child(msg_body)
}

/// Shared child-run transcript item renderer parameterized by `OrchestrationLayout`.
pub fn render_transcript_item(layout: OrchestrationLayout, item: &ChildTranscriptItem) -> View {
    let kind = item.kind.trim().to_ascii_lowercase();
    let mono_size = if layout.is_compact() { 12.5 } else { 12. };
    let body_size = if layout.is_compact() { 13.5 } else { 12.5 };
    let muted_size = if layout.is_compact() { 12. } else { 11.5 };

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
                    .text_size(px(mono_size))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(TEXT)
                    .flex_shrink_0(),
            );
        if let Some(d) = detail {
            row = row.child(
                text(d)
                    .text_size(px(muted_size))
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
                .text_size(px(body_size))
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
                    .text_size(px(if layout.is_compact() { 12.5 } else { 12. }))
                    .text_color(MUTED)
                    .select_text(),
            );
    }
    view()
}
