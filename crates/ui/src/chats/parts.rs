//! Shared Desktop & Mobile chat content-part view-models and density-parameterized renderers.
//!
//! Unifies:
//! - Workflow Briefs & Outcome Reports (`WorkflowBriefViewModel`, `OutcomeReportData`)
//! - Action Cards & Inline Approval Cards (`render_action_card`, `render_inline_approval`)
//! - Diff Summaries (`render_diff_summary`)
//! - Card Embeds (`CardEmbedViewModel`, `resolve_card_embed_vm`, `render_card_embed`)
//! - Tool-Call Activity Groups (`ToolGroupHeader`, `render_tool_status_indicator`, `format_json_mono`)
//!
//! All items in this module are Wasm-compatible (`wasm32-unknown-unknown`) and obey the
//! flat-hierarchy, zero-nested-borders, English-only UI design rules.

use crate::chats::diff_summary::{
    INITIAL_VISIBLE_FILES, StatSegment, file_status, files_toggle_label, show_more_label,
    split_path, stat_bar_segments, title as diff_summary_title,
};
use crate::chats::state;
use crate::mobile::chrome::mobile_inline_button;
use crate::presenter::Ui;
use canban_types::{
    ActionCard, ActionCardOption, ChatContentPart, ChatMessage, ChatSenderKind, DiffFileStat,
    PendingAction, PendingActionStatus, ResourceRef, RichEmbed,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::rc::Rc;

// ---------------------------------------------------------------------------
// Surface Density
// ---------------------------------------------------------------------------

/// Layout & interaction density shared across Desktop native and Mobile/Web chat surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatDensity {
    Desktop,
    Mobile,
}

/// Alias matching the shared surface terminology.
pub type ChatSurface = ChatDensity;

impl ChatDensity {
    pub const fn is_mobile(self) -> bool {
        matches!(self, Self::Mobile)
    }

    pub const fn is_desktop(self) -> bool {
        matches!(self, Self::Desktop)
    }
}

/// Density-aware inline action button (Desktop `compact_action`, Mobile 44px `mobile_inline_button`).
pub fn density_action_button(
    density: ChatDensity,
    label_text: impl Into<SharedString>,
    variant: Variant,
    on_press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    let text_str: SharedString = label_text.into();
    match density {
        ChatDensity::Desktop => compact_action(text_str, variant, on_press),
        ChatDensity::Mobile => mobile_inline_button(text_str, variant, on_press).min_h(px(44.)),
    }
}

/// Density-aware status badge (Desktop `status`, Mobile rounded pill).
pub fn density_status_badge(
    density: ChatDensity,
    label_text: impl Into<SharedString>,
    tone: Tone,
) -> AnyElement {
    let text_str: SharedString = label_text.into();
    match density {
        ChatDensity::Desktop => status(text_str, tone).into_element(),
        ChatDensity::Mobile => {
            let (bg, fg) = tone_colors(tone);
            view()
                .px_1p5()
                .py_0p5()
                .rounded_full()
                .bg(bg)
                .flex_shrink_0()
                .child(
                    text(text_str)
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg),
                )
                .into_element()
        }
    }
}

/// Normalize whitespace in a single-line inline string.
pub fn normalize_inline_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncate a string to at most `max_chars` characters, appending an ellipsis when truncated.
pub fn truncate_inline_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Title-case a snake_case or hyphenated status string (e.g. `in_progress` -> `In Progress`).
pub fn humanize_status_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// 1. Workflow Briefs
// ---------------------------------------------------------------------------

/// Returns true if `msg` is a collapsible workflow/schedule/merge-batch brief message.
pub fn is_workflow_task_start_message(msg: &ChatMessage) -> bool {
    if msg.sender_kind == ChatSenderKind::System {
        let sender = state::strip_host_prefix(msg.sender_id.trim());
        let is_brief_sender = sender.starts_with("workflow:")
            || sender.starts_with("schedule:")
            || sender.starts_with("merge_batch:");
        let is_brief_key = msg
            .client_request_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| {
                k.starts_with("wf:")
                    || k.starts_with("schedule:")
                    || k.starts_with("sched:")
                    || k.starts_with("merge_batch:")
            });
        if is_brief_sender || is_brief_key {
            return true;
        }
    }
    msg.parts.iter().any(|part| {
        matches!(
            part,
            ChatContentPart::RichEmbed(embed) if embed.kind.eq_ignore_ascii_case("task_step_start")
        )
    })
}

/// Extract the workflow step name from `wf:<run>:<kind>:<step>` client request keys.
pub fn extract_workflow_step_label(client_request_key: Option<&str>) -> Option<String> {
    let key = client_request_key?.trim();
    let rest = key.strip_prefix("wf:")?;
    let mut parts = rest.split(':');
    let _run = parts.next()?;
    let _kind = parts.next()?;
    let step = parts.next()?.trim();
    if step.is_empty() {
        None
    } else {
        Some(step.to_owned())
    }
}

/// Strip leading Markdown headings, blockquote markers, and unordered list bullets.
pub fn strip_markdown_prefix(line: &str) -> &str {
    let mut s = line.trim();
    loop {
        let mut next = s;
        let hashes = next.bytes().take_while(|&b| b == b'#').count();
        if hashes > 0 {
            let after = &next[hashes..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                next = after.trim_start();
            }
        }
        if let Some(after) = next.strip_prefix('>') {
            next = after.trim_start();
        }
        let next = next
            .strip_prefix("- ")
            .or_else(|| next.strip_prefix("* "))
            .or_else(|| next.strip_prefix("+ "))
            .unwrap_or(next);
        if next.len() == s.len() {
            break;
        }
        s = next.trim_start();
    }
    s
}

/// Returns true if `line` is a Markdown horizontal rule (`---`, `***`, `___`, `===`).
pub fn is_horizontal_rule_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3
        && (trimmed.bytes().all(|b| b == b'-')
            || trimmed.bytes().all(|b| b == b'*')
            || trimmed.bytes().all(|b| b == b'_')
            || trimmed.bytes().all(|b| b == b'='))
}

/// Extract a concise single-line summary from a raw workflow/task brief prompt.
pub fn extract_workflow_brief_summary(raw: &str) -> String {
    let mut in_fence = false;
    let mut after_task_heading = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() || is_horizontal_rule_line(trimmed) {
            continue;
        }
        let stripped = strip_markdown_prefix(trimmed);
        let lower = stripped.to_ascii_lowercase();
        if after_task_heading {
            if !trimmed.starts_with('#') && !trimmed.starts_with('<') && !stripped.is_empty() {
                return normalize_inline_text(stripped);
            }
            after_task_heading = false;
        }
        if trimmed.starts_with('#') && matches!(lower.as_str(), "task" | "goal" | "objective") {
            after_task_heading = true;
            continue;
        }
        for prefix in ["task:", "card:", "title:"] {
            if lower.starts_with(prefix) {
                let rest = stripped[prefix.len()..].trim();
                if !rest.is_empty() {
                    return normalize_inline_text(rest);
                }
            }
        }
    }

    in_fence = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence
            || trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with('<')
            || is_horizontal_rule_line(trimmed)
        {
            continue;
        }
        let stripped = strip_markdown_prefix(trimmed);
        if stripped.is_empty() {
            continue;
        }
        let lower = stripped.to_ascii_lowercase();
        let is_instruction = [
            "you are ",
            "follow ",
            "do not ",
            "always ",
            "never ",
            "important:",
            "note:",
            "instructions:",
            "rules:",
            "system:",
        ]
        .iter()
        .any(|p| lower.starts_with(p));
        if !is_instruction {
            return normalize_inline_text(stripped);
        }
    }

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") || is_horizontal_rule_line(trimmed) {
            continue;
        }
        let stripped = strip_markdown_prefix(trimmed);
        if !stripped.is_empty() {
            return normalize_inline_text(stripped);
        }
    }

    "Workflow prompt".to_owned()
}

/// Resolve the bot/runtime display label for a `task_step_start` brief embed.
pub fn resolve_brief_actor(
    ui: Ui,
    embed_start: Option<&RichEmbed>,
    bot_names: &BTreeMap<String, String>,
) -> Option<String> {
    let embed = embed_start?;
    if let Some(bot_ref) = embed.payload["bot_id"]
        .as_str()
        .or_else(|| embed.payload["bot"].as_str())
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
    {
        let bare = state::strip_host_prefix(bot_ref);
        if let Some(name) = bot_names.get(bot_ref).or_else(|| bot_names.get(bare)) {
            return Some(name.clone());
        }
        if let Some(name) = ui.snapshot.with_untracked(|s| {
            s.bots
                .iter()
                .find(|b| {
                    b.id == bot_ref
                        || state::strip_host_prefix(&b.id) == bare
                        || b.slug.trim() == bare
                })
                .map(state::bot_display_name)
        }) {
            return Some(name);
        }
    }
    embed.payload["runtime"]
        .as_str()
        .or_else(|| embed.payload["runtime_id"].as_str())
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
        .map(|s| {
            canban_runtimes::display_name(s)
                .map(str::to_owned)
                .unwrap_or_else(|| s.to_owned())
        })
}

/// Parsed view-model for a collapsible workflow/schedule/merge-batch brief.
#[derive(Clone, Debug)]
pub struct WorkflowBriefViewModel {
    pub expand_key: String,
    pub header_meta: String,
    pub summary_line: String,
    pub raw_prompt: String,
}

/// Build a `WorkflowBriefViewModel` from a chat message.
pub fn build_workflow_brief_vm(
    ui: Ui,
    msg: &ChatMessage,
    timestamp: &str,
    bot_names: &BTreeMap<String, String>,
) -> WorkflowBriefViewModel {
    let embed_start = msg.parts.iter().find_map(|part| match part {
        ChatContentPart::RichEmbed(embed) if embed.kind.eq_ignore_ascii_case("task_step_start") => {
            Some(embed)
        }
        _ => None,
    });
    let raw_prompt = {
        let text_parts: Vec<&str> = msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } if !text.trim().is_empty() => Some(text.trim()),
                _ => None,
            })
            .collect();
        if !text_parts.is_empty() {
            text_parts.join("\n\n")
        } else if let Some(embed) = embed_start {
            embed.payload["prompt"]
                .as_str()
                .or_else(|| embed.payload["body"].as_str())
                .or(embed.subtitle.as_deref())
                .unwrap_or(embed.title.as_str())
                .trim()
                .to_owned()
        } else {
            String::new()
        }
    };

    let sender_bare = state::strip_host_prefix(msg.sender_id.trim());
    let req_key = msg
        .client_request_key
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let is_worker_brief = req_key.starts_with("wf:worker:brief");
    let is_schedule = sender_bare.starts_with("schedule:")
        || req_key.starts_with("schedule:")
        || req_key.starts_with("sched:");
    let is_merge_batch =
        sender_bare.starts_with("merge_batch:") || req_key.starts_with("merge_batch:");

    let step_name = if is_worker_brief {
        None
    } else {
        extract_workflow_step_label(msg.client_request_key.as_deref()).or_else(|| {
            embed_start.and_then(|e| {
                e.payload["step"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        })
    };
    let agent_handle = resolve_brief_actor(ui, embed_start, bot_names);

    let mut meta_parts: Vec<String> = Vec::new();
    if is_worker_brief {
        meta_parts.push("Brief".to_owned());
    } else if is_schedule {
        let sched_label = sender_bare
            .strip_prefix("schedule:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.rsplit(':').next().unwrap_or(s));
        match sched_label {
            Some(name) if !name.is_empty() => meta_parts.push(format!("Schedule · {name}")),
            _ => meta_parts.push("Schedule".to_owned()),
        }
    } else if is_merge_batch {
        let batch_label = sender_bare
            .strip_prefix("merge_batch:")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match batch_label {
            Some(name) => meta_parts.push(format!("Merge Batch · {name}")),
            None => meta_parts.push("Merge Batch".to_owned()),
        }
    } else {
        match step_name {
            Some(step) => meta_parts.push(format!("Step · {step}")),
            None => meta_parts.push("Workflow Step".to_owned()),
        }
    }
    if let Some(agent) = agent_handle {
        meta_parts.push(agent);
    }
    if !timestamp.is_empty() {
        meta_parts.push(timestamp.to_owned());
    }
    let header_meta = meta_parts.join(" · ");
    let summary_line = extract_workflow_brief_summary(&raw_prompt);

    WorkflowBriefViewModel {
        expand_key: format!("wf-prompt:{}", msg.id),
        header_meta,
        summary_line,
        raw_prompt,
    }
}

/// Density-parameterized renderer for collapsible workflow/task brief blocks.
pub fn render_task_brief_block(
    density: ChatDensity,
    header_meta: String,
    summary_line: String,
    raw_prompt: String,
    is_open: Memo<bool>,
    on_toggle: impl Fn() + 'static,
) -> View {
    let has_body = !raw_prompt.trim().is_empty();
    let meta_size = if density.is_mobile() { 12. } else { 11.5 };
    let summary_size = if density.is_mobile() { 13.5 } else { 12.5 };

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            text(header_meta)
                .text_size(px(meta_size))
                .font_weight(FontWeight::MEDIUM)
                .text_color(MUTED)
                .tabular_nums()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .truncate(),
        );

    if has_body {
        let toggle_btn = match density {
            ChatDensity::Desktop => press_target()
                .px_1p5()
                .py_0p5()
                .rounded(px(RADIUS_SM))
                .hover(|s| s.bg(INSET))
                .flex_shrink_0()
                .on_press(move |_: &()| on_toggle())
                .child(
                    muted(move || {
                        if is_open.get() {
                            "Prompt ▾"
                        } else {
                            "Prompt ▸"
                        }
                    })
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM),
                ),
            ChatDensity::Mobile => press_target()
                .px_2()
                .py_1()
                .rounded(px(RADIUS_MD))
                .flex_row()
                .items_center()
                .gap_1()
                .active(|s| s.bg(INSET).opacity(0.72))
                .flex_shrink_0()
                .on_press(move |_: &()| on_toggle())
                .child(
                    text("Prompt")
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED),
                )
                .child(dynamic(move || {
                    icon_tinted(
                        if is_open.get() {
                            Icon::ChevronDown
                        } else {
                            Icon::Forward
                        },
                        MUTED,
                    )
                    .w(px(11.))
                    .h(px(11.))
                    .into_element()
                })),
        };
        header_row = header_row.child(toggle_btn);
    }

    let head = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1()
        .child(header_row)
        .child(
            text(summary_line)
                .text_size(px(summary_size))
                .font_weight(FontWeight::MEDIUM)
                .text_color(TEXT)
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .truncate(),
        );

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2p5()
        .py_1p5()
        .border_l(px(2.))
        .border_color(ACCENT);

    if has_body {
        match density {
            ChatDensity::Desktop => {
                let prompt_body = raw_prompt;
                block = block.gap_1().child(head).child(when(
                    move || is_open.get(),
                    move || {
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .mt_1()
                            .pt_2()
                            .border_t_1()
                            .border_color(BORDER)
                            .child(
                                label(prompt_body.clone())
                                    .text_size(px(12.))
                                    .text_color(TEXT)
                                    .select_text(),
                            )
                    },
                ));
            }
            ChatDensity::Mobile => {
                let body = view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .mt_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .child(text(raw_prompt).text_size(px(13.)).text_color(TEXT));
                block = block.child(
                    nsh_base::collapsible()
                        .open(is_open)
                        .reveal(move || !motion::reduced())
                        .child(head)
                        .content(body),
                );
            }
        }
    } else {
        block = block.child(head);
    }

    block
}

// ---------------------------------------------------------------------------
// 2. Outcome Reports
// ---------------------------------------------------------------------------

/// Shared parsed view-model for workflow/agent outcome reports across Desktop and Mobile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutcomeReportData {
    pub outcome: String,
    pub summary: String,
    pub stage_or_step: Option<String>,
    pub commit_or_diff: Option<String>,
    pub card_id: Option<String>,
}

/// Visual tokens for rendering an outcome report header.
#[derive(Clone, Debug)]
pub struct OutcomeVisualStyle {
    pub glyph: &'static str,
    pub icon: Icon,
    pub title: String,
    pub color: ThemeColor,
}

/// Parse a JSON object value directly or from a JSON-encoded string.
pub fn parse_json_value_or_string(val: &Value) -> Option<Value> {
    match val {
        Value::Object(_) => Some(val.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s.trim()).ok(),
        _ => None,
    }
}

/// Extract the first non-empty trimmed string field from `obj` matching `keys`.
pub fn json_str_field<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// Parse an `OutcomeReportData` from an outcome-reporting tool call.
pub fn outcome_data_from_tool_call(
    arguments: &Value,
    status: &str,
    output: Option<&Value>,
    error: Option<&str>,
    fallback_card_id: Option<&str>,
) -> OutcomeReportData {
    let args_obj = parse_json_value_or_string(arguments).unwrap_or(Value::Null);
    let out_obj = output
        .and_then(parse_json_value_or_string)
        .unwrap_or(Value::Null);

    let outcome = json_str_field(&args_obj, &["outcome", "state", "status"])
        .or_else(|| json_str_field(&out_obj, &["outcome", "state", "status"]))
        .or_else(|| {
            let trimmed = status.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or("completed")
        .to_owned();

    let summary = json_str_field(&args_obj, &["summary", "message", "body", "reason"])
        .or_else(|| json_str_field(&out_obj, &["summary", "message", "body", "reason"]))
        .or_else(|| {
            output
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with('{'))
        })
        .or_else(|| error.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_owned();

    let stage_or_step = json_str_field(&args_obj, &["stage", "step"])
        .or_else(|| json_str_field(&out_obj, &["stage", "step"]))
        .map(str::to_owned);

    let commit_or_diff = json_str_field(&args_obj, &["commit", "diff_summary", "branch"])
        .or_else(|| json_str_field(&out_obj, &["commit", "diff_summary", "branch"]))
        .map(str::to_owned);

    let card_id = json_str_field(&args_obj, &["card_id"])
        .or_else(|| json_str_field(&out_obj, &["card_id"]))
        .or(fallback_card_id)
        .map(str::to_owned);

    OutcomeReportData {
        outcome,
        summary,
        stage_or_step,
        commit_or_diff,
        card_id,
    }
}

/// Parse an `OutcomeReportData` from a `RichEmbed`.
pub fn outcome_data_from_embed(
    embed: &RichEmbed,
    fallback_card_id: Option<&str>,
) -> OutcomeReportData {
    let outcome = json_str_field(&embed.payload, &["outcome", "state", "status"])
        .or_else(|| {
            embed
                .status
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("completed")
        .to_owned();

    let summary = json_str_field(&embed.payload, &["summary", "message", "body", "reason"])
        .or_else(|| {
            embed
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            let trimmed = embed.title.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or("")
        .to_owned();

    let stage_or_step = json_str_field(&embed.payload, &["stage", "step"]).map(str::to_owned);
    let commit_or_diff =
        json_str_field(&embed.payload, &["commit", "diff_summary", "branch"]).map(str::to_owned);
    let card_id = json_str_field(&embed.payload, &["card_id"])
        .or_else(|| {
            embed
                .resource_ref
                .as_ref()
                .filter(|r| r.kind == "card")
                .map(|r| r.id.as_str())
        })
        .or(fallback_card_id)
        .map(str::to_owned);

    OutcomeReportData {
        outcome,
        summary,
        stage_or_step,
        commit_or_diff,
        card_id,
    }
}

/// Map an outcome status string to its visual glyph, icon, title, and semantic color.
pub fn outcome_visual_style(outcome: &str) -> OutcomeVisualStyle {
    match outcome.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "succeeded" | "ok" => OutcomeVisualStyle {
            glyph: "✓",
            icon: Icon::Check,
            title: "Completed".to_owned(),
            color: SUCCESS,
        },
        "blocked" | "needs_input" | "waiting" | "paused" => OutcomeVisualStyle {
            glyph: "!",
            icon: Icon::TriangleAlert,
            title: "Blocked · Needs input".to_owned(),
            color: ATTENTION,
        },
        "failed" | "error" | "aborted" | "cancelled" | "canceled" => OutcomeVisualStyle {
            glyph: "×",
            icon: Icon::Close,
            title: "Failed".to_owned(),
            color: DANGER,
        },
        "backlog" | "returned" | "requeued" => OutcomeVisualStyle {
            glyph: "↩",
            icon: Icon::Undo,
            title: "Returned to Backlog".to_owned(),
            color: MUTED,
        },
        other if !other.is_empty() => {
            let mut chars = other.chars();
            let title = match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Outcome".to_owned(),
            };
            OutcomeVisualStyle {
                glyph: "•",
                icon: Icon::Info,
                title,
                color: ACCENT,
            }
        }
        _ => OutcomeVisualStyle {
            glyph: "•",
            icon: Icon::Info,
            title: "Outcome".to_owned(),
            color: ACCENT,
        },
    }
}

/// Density-parameterized renderer for workflow/agent outcome reports.
pub fn render_outcome_report(
    density: ChatDensity,
    data: OutcomeReportData,
    timestamp: &str,
    render_summary: impl FnOnce(&str) -> AnyElement,
    render_card_actions: impl FnOnce(String) -> AnyElement,
) -> View {
    let style = outcome_visual_style(&data.outcome);
    let title_size = if density.is_mobile() { 13.5 } else { 12.5 };
    let stage_size = if density.is_mobile() { 12. } else { 11.5 };

    let leading_icon: AnyElement = match density {
        ChatDensity::Desktop => text(style.glyph)
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(style.color)
            .flex_shrink_0()
            .into_element(),
        ChatDensity::Mobile => icon_tinted(style.icon, style.color)
            .w(px(14.))
            .h(px(14.))
            .flex_shrink_0()
            .into_element(),
    };

    let mut header_left = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(leading_icon)
        .child(
            text(style.title)
                .text_size(px(title_size))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_shrink_0(),
        );
    if let Some(stage) = data.stage_or_step {
        header_left = header_left.child(
            text(format!("· {stage}"))
                .text_size(px(stage_size))
                .text_color(MUTED)
                .truncate()
                .min_w(px(0.)),
        );
    }

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(header_left);
    if !timestamp.is_empty() {
        let ts_size = if density.is_mobile() { 12. } else { 11. };
        header_row = header_row.child(
            text(timestamp.to_owned())
                .text_size(px(ts_size))
                .text_color(MUTED)
                .tabular_nums()
                .flex_shrink_0(),
        );
    }

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2p5()
        .py_2()
        .border_l(px(2.))
        .border_color(style.color)
        .gap_1p5()
        .child(header_row);

    if !data.summary.trim().is_empty() {
        block = block.child(
            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .child(render_summary(&data.summary)),
        );
    }

    if data.commit_or_diff.is_some() || data.card_id.is_some() {
        let mut footer = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .pt_0p5();

        if let Some(commit) = data.commit_or_diff {
            footer = footer.child(
                text(commit)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .text_color(MUTED)
                    .flex_1()
                    .min_w(px(0.))
                    .truncate(),
            );
        } else {
            footer = footer.child(view().flex_1().min_w(px(0.)));
        }

        if let Some(cid) = data.card_id {
            footer = footer.child(render_card_actions(cid));
        }

        block = block.child(footer);
    }

    block
}

// ---------------------------------------------------------------------------
// 3. Action Cards & Inline Approval Cards
// ---------------------------------------------------------------------------

/// Terminal presentation for a resolved/expired/superseded/cancelled action card.
#[derive(Clone, Debug)]
pub struct ActionTerminalPresentation {
    pub rail_color: ThemeColor,
    pub glyph: &'static str,
    pub label: String,
    pub tone: Tone,
}

/// Classify a terminal action status (combining card status + optional live `PendingAction`).
pub fn action_terminal_presentation(
    card_status: &str,
    live_action: Option<&PendingAction>,
) -> ActionTerminalPresentation {
    let raw_l = card_status.trim().to_ascii_lowercase();
    let live_status = live_action.map(|a| a.status);
    let res_str = live_action
        .and_then(|a| a.resolution.as_ref())
        .and_then(|v| {
            v.get("option_id")
                .or_else(|| v.get("decision"))
                .or_else(|| v.get("kind"))
                .or_else(|| v.get("outcome"))
                .and_then(Value::as_str)
                .or_else(|| v.as_str())
        })
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_rejected = raw_l == "rejected"
        || raw_l == "denied"
        || raw_l == "declined"
        || raw_l == "cancelled"
        || raw_l == "canceled"
        || live_status == Some(PendingActionStatus::Cancelled)
        || res_str.contains("reject")
        || res_str.contains("deny")
        || res_str.contains("cancel");
    if is_rejected {
        return ActionTerminalPresentation {
            rail_color: DANGER,
            glyph: "×",
            label: "Denied".to_owned(),
            tone: Tone::Danger,
        };
    }
    if live_status == Some(PendingActionStatus::Superseded) || raw_l == "superseded" {
        return ActionTerminalPresentation {
            rail_color: MUTED,
            glyph: "—",
            label: "Superseded".to_owned(),
            tone: Tone::Neutral,
        };
    }
    if live_status == Some(PendingActionStatus::Expired) || raw_l == "expired" {
        return ActionTerminalPresentation {
            rail_color: MUTED,
            glyph: "—",
            label: "Expired".to_owned(),
            tone: Tone::Neutral,
        };
    }
    if matches!(
        raw_l.as_str(),
        "approved" | "completed" | "allowed" | "accepted" | "resolved"
    ) || live_status == Some(PendingActionStatus::Resolved)
    {
        return ActionTerminalPresentation {
            rail_color: SUCCESS,
            glyph: "✓",
            label: "Approved".to_owned(),
            tone: Tone::Success,
        };
    }
    let fallback = humanize_status_id(card_status);
    ActionTerminalPresentation {
        rail_color: MUTED,
        glyph: "—",
        label: if fallback.is_empty() {
            "Resolved".to_owned()
        } else {
            fallback
        },
        tone: Tone::Neutral,
    }
}

/// Extract a concise command/path/argument preview from an action card payload when `body` is empty.
pub fn extract_action_card_preview(body: &str, payload: &Value) -> Option<String> {
    if !body.trim().is_empty() {
        return None;
    }
    let pick_str = |obj: &serde_json::Map<String, Value>, keys: &[&str]| {
        keys.iter().find_map(|k| {
            obj.get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
    };
    if let Some(tc) = payload.get("tool_call").and_then(Value::as_object) {
        for nested_key in ["rawInput", "input", "arguments"] {
            if let Some(nested) = tc.get(nested_key).and_then(Value::as_object)
                && let Some(found) =
                    pick_str(nested, &["command", "cmd", "path", "file_path", "filePath"])
            {
                return Some(found);
            }
        }
        if let Some(found) = pick_str(tc, &["command", "cmd", "path", "file_path", "filePath"]) {
            return Some(found);
        }
        for nested_key in ["rawInput", "input", "arguments"] {
            if let Some(nested) = tc.get(nested_key) {
                if let Some(s) = nested.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(s.to_owned());
                }
                let compact = state::format_json_compact(nested);
                if !compact.is_empty() && compact != "{}" && compact != "[]" {
                    return Some(compact);
                }
            }
        }
        if let Some(found) = pick_str(tc, &["title", "name"]) {
            return Some(found);
        }
    }
    if let Some(obj) = payload.as_object()
        && let Some(found) = pick_str(
            obj,
            &[
                "command",
                "cmd",
                "path",
                "file_path",
                "filePath",
                "body",
                "summary",
            ],
        )
    {
        return Some(found);
    }
    None
}

/// Map an `ActionCardOption` to its UI button `Variant`.
pub fn action_option_variant(opt: &ActionCardOption) -> Variant {
    match opt
        .style
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("primary" | "allow_once" | "allow_always") => Variant::Primary,
        Some("danger" | "reject_once" | "reject_always") => Variant::Danger,
        Some("quiet") => Variant::Quiet,
        Some("secondary") => Variant::Secondary,
        _ => match opt.id.trim().to_ascii_lowercase().as_str() {
            "allow_once" | "approve" => Variant::Primary,
            "reject_once" | "reject_always" | "deny" => Variant::Danger,
            "reject" | "cancel" => Variant::Quiet,
            _ => Variant::Secondary,
        },
    }
}

/// Returns true if an approval option represents a denial/rejection.
pub fn classify_option_is_reject(id: &str, label: &str, style: Option<&str>) -> bool {
    let id_l = id.trim().to_ascii_lowercase();
    let label_l = label.trim().to_ascii_lowercase();
    let style_l = style.unwrap_or("").trim().to_ascii_lowercase();
    id_l.contains("reject")
        || id_l.contains("deny")
        || id_l.contains("cancel")
        || style_l.contains("danger")
        || style_l.contains("reject")
        || label_l.starts_with("deny")
        || label_l.starts_with("reject")
}

/// Resolved terminal outcome for inline orchestration approval blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineApprovalOutcome {
    Approved,
    Denied,
    Superseded,
    Expired,
}

/// Derive an `InlineApprovalOutcome` from a `PendingAction` once it is no longer open.
pub fn inline_approval_outcome(action: &PendingAction) -> Option<InlineApprovalOutcome> {
    if action.status.is_open() {
        return None;
    }
    match action.status {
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
                        .and_then(Value::as_str)
                        .or_else(|| v.as_str())
                })
                .unwrap_or("")
                .to_ascii_lowercase();
            if res_str.contains("reject") || res_str.contains("deny") || res_str.contains("cancel")
            {
                Some(InlineApprovalOutcome::Denied)
            } else {
                Some(InlineApprovalOutcome::Approved)
            }
        }
        PendingActionStatus::Open => None,
    }
}

/// Structured key-value approval fields (Command / Path / Tool / etc.), parameterized by density.
pub fn render_approval_fields_rows(density: ChatDensity, fields: &[(String, String)]) -> View {
    let value_size = if density.is_mobile() { 12.5 } else { 12. };
    let mono_size = if density.is_mobile() { 12. } else { 11.5 };
    let mut rows = view().w_full().min_w(px(0.)).gap_1();
    for (field_label, field_value) in fields {
        let mut val_el = text(field_value.clone())
            .text_size(px(value_size))
            .text_color(TEXT)
            .truncate()
            .min_w(px(0.))
            .flex_1();
        if density.is_desktop() {
            val_el = val_el.select_text();
        }
        if crate::tool_display::field_uses_mono(field_label) {
            val_el = val_el.font_family(MONO_FONT).text_size(px(mono_size));
        }
        rows = rows.child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    text(field_label.clone())
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .w(px(64.))
                        .flex_shrink_0(),
                )
                .child(val_el),
        );
    }
    rows
}

/// Collapsed single-line terminal row for a resolved/expired/superseded action card.
pub fn render_collapsed_action_row(
    density: ChatDensity,
    rail_color: ThemeColor,
    glyph: &'static str,
    title: &str,
    target_hint: Option<String>,
    status_label: String,
    open_action: Option<AnyElement>,
) -> View {
    let collapsed_label = match target_hint {
        Some(hint) => format!("{title} · {hint}"),
        None => title.to_owned(),
    };
    let glyph_size = if density.is_mobile() { 12.5 } else { 12. };
    let label_size = 12.;
    let status_size = if density.is_mobile() { 12. } else { 11. };

    let mut row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2p5()
        .py_1()
        .border_l(px(2.))
        .border_color(rail_color)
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
                .child(
                    text(glyph)
                        .text_size(px(glyph_size))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rail_color)
                        .flex_shrink_0(),
                )
                .child(
                    text(collapsed_label)
                        .text_size(px(label_size))
                        .text_color(MUTED)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(
                    text(status_label)
                        .text_size(px(status_size))
                        .text_color(MUTED)
                        .flex_shrink_0(),
                ),
        );
    if let Some(btn) = open_action {
        row = row.child(btn);
    }
    row
}

/// Default Approve/Reject options when an action card provides no explicit `options`.
pub fn default_action_options(density: ChatDensity) -> Vec<ActionCardOption> {
    match density {
        ChatDensity::Desktop => vec![
            ActionCardOption {
                id: "approve".into(),
                label: "Approve".into(),
                style: Some("primary".into()),
            },
            ActionCardOption {
                id: "reject".into(),
                label: "Reject".into(),
                style: Some("quiet".into()),
            },
        ],
        ChatDensity::Mobile => vec![
            ActionCardOption {
                id: "approve".into(),
                label: "Approve".into(),
                style: Some("primary".into()),
            },
            ActionCardOption {
                id: "deny".into(),
                label: "Deny".into(),
                style: Some("danger".into()),
            },
        ],
    }
}

/// Density-parameterized Action Card renderer shared by Desktop (`chats/view.rs`) and Mobile (`mobile/chats.rs`).
pub fn render_action_card(
    ui: Ui,
    density: ChatDensity,
    card: &ActionCard,
    live: Option<&PendingAction>,
    on_before_resolve: Option<Rc<dyn Fn()>>,
    on_open_resource: Rc<dyn Fn(&ResourceRef)>,
) -> View {
    let host_offline = live.is_some_and(|a| a.host_offline);
    let effective_status = live.map(|a| a.status).unwrap_or_else(|| {
        match card.status.trim().to_ascii_lowercase().as_str() {
            "" | "open" => PendingActionStatus::Open,
            "approved" | "rejected" | "denied" | "declined" | "completed" | "allowed"
            | "accepted" | "resolved" => PendingActionStatus::Resolved,
            "expired" => PendingActionStatus::Expired,
            "superseded" => PendingActionStatus::Superseded,
            "cancelled" | "canceled" => PendingActionStatus::Cancelled,
            _ => PendingActionStatus::Resolved,
        }
    });
    let is_open = effective_status.is_open();
    let display_title = crate::tool_display::clean_action_card_title(&card.title);
    let preview_payload = live.map(|a| &a.payload).unwrap_or(&card.payload);
    let resource_ref = card
        .resource_ref
        .clone()
        .or_else(|| live.and_then(|a| a.resource_ref.clone()));

    if !is_open {
        let term = action_terminal_presentation(&card.status, live);
        let target_hint = crate::tool_display::extract_approval_target_hint(preview_payload)
            .filter(|h| !display_title.contains(h.as_str()));
        let open_btn = resource_ref.map(|res| {
            let open_cb = on_open_resource.clone();
            let btn_label = if density.is_mobile() {
                "Open ↗"
            } else {
                "Open"
            };
            density_action_button(density, btn_label, Variant::Quiet, move |_| {
                open_cb(&res);
            })
            .into_element()
        });
        return render_collapsed_action_row(
            density,
            term.rail_color,
            term.glyph,
            &display_title,
            target_hint,
            term.label,
            open_btn,
        );
    }

    // Desktop keeps Card review/merge gates calm in Chats: status + entry only, opening the Card page.
    let card_only_entry = density.is_desktop()
        && card.resource_ref.as_ref().is_some_and(|r| r.kind == "card")
        && !matches!(
            card.kind.as_str(),
            "permission" | "mcp_approval" | "card_proposal"
        );
    if card_only_entry {
        let res_open = card.resource_ref.clone();
        return view()
            .w_full()
            .pl_3()
            .pr_2p5()
            .py_2()
            .bg(INSET)
            .border_l(px(2.))
            .border_color(if host_offline { MUTED } else { ATTENTION })
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(0.))
                    .flex_1()
                    .child(
                        label(display_title)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.5))
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .child(if host_offline {
                        status("Offline", Tone::Neutral)
                    } else {
                        status("Open", Tone::Attention)
                    }),
            )
            .children(res_open.map(|res| {
                let open_cb = on_open_resource.clone();
                compact_action("Task ↗", Variant::Quiet, move |_| {
                    open_cb(&res);
                })
            }));
    }

    let action_id = card.action_id.clone();
    let open_badge_label = if matches!(card.kind.as_str(), "permission" | "mcp_approval") {
        "Approval"
    } else if density.is_mobile() {
        "Needs You"
    } else {
        "Open"
    };
    let badge = if host_offline {
        density_status_badge(density, "Offline", Tone::Neutral)
    } else {
        density_status_badge(density, open_badge_label, Tone::Attention)
    };

    let header = match density {
        ChatDensity::Desktop => {
            let mut row = view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            label(display_title)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(13.))
                                .truncate()
                                .min_w(px(0.)),
                        )
                        .child(badge),
                );
            if let Some(res) = resource_ref.clone() {
                let open_cb = on_open_resource.clone();
                row = row.child(compact_action("Open", Variant::Quiet, move |_| {
                    open_cb(&res);
                }));
            }
            row
        }
        ChatDensity::Mobile => view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_start()
            .justify_between()
            .gap_2()
            .child(
                text(display_title)
                    .text_size(px(14.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(TEXT)
                    .flex_1()
                    .min_w(px(0.)),
            )
            .child(badge),
    };

    let mut box_view = view()
        .w_full()
        .min_w(px(0.))
        .pl_3()
        .pr_3()
        .py_2p5()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(if host_offline { MUTED } else { ATTENTION })
        .gap_2()
        .child(header);

    let approval_fields = crate::tool_display::extract_approval_fields(preview_payload);
    if !approval_fields.is_empty() {
        box_view = box_view.child(render_approval_fields_rows(density, &approval_fields));
    } else if !card.body.trim().is_empty()
        && !crate::tool_display::is_internal_policy_reason(&card.body)
    {
        if density.is_mobile() {
            box_view = box_view.child(
                text(card.body.clone())
                    .text_size(px(12.))
                    .text_color(MUTED)
                    .w_full()
                    .min_w(px(0.)),
            );
        } else {
            box_view = box_view.child(read_text(card.body.clone()));
        }
    } else if let Some(preview) = extract_action_card_preview("", preview_payload) {
        let preview_el = if density.is_mobile() {
            text(preview)
                .font_family(MONO_FONT)
                .text_size(px(12.))
                .line_height(px(17.5))
                .text_color(MUTED)
                .w_full()
                .min_w(px(0.))
        } else {
            label(preview)
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .text_color(TEXT)
                .select_text()
        };
        box_view = box_view.child(preview_el);
    }

    let options = if card.options.is_empty() {
        default_action_options(density)
    } else {
        card.options.clone()
    };

    let mut btn_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .flex_wrap()
        .items_center();
    btn_row = if density.is_mobile() {
        btn_row.gap_2()
    } else {
        btn_row.gap_1p5()
    };

    for opt in options {
        let aid = action_id.clone();
        let aid_busy = action_id.clone();
        let opt_id = opt.id.clone();
        let opt_label = opt.label.clone();
        let variant = action_option_variant(&opt);
        let hook = on_before_resolve.clone();
        btn_row = btn_row.child(
            density_action_button(density, opt.label.clone(), variant, move |_| {
                if let Some(ref cb) = hook {
                    cb();
                }
                state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .disabled(move || {
                ui.chats
                    .actions_and_folds
                    .resolving_actions
                    .with(|s| s.contains(&aid_busy))
            }),
        );
    }

    if density.is_mobile()
        && let Some(res) = resource_ref
    {
        let open_cb = on_open_resource.clone();
        btn_row = btn_row.child(density_action_button(
            density,
            "Open ↗",
            Variant::Quiet,
            move |_| {
                open_cb(&res);
            },
        ));
    }

    box_view.child(btn_row)
}

/// Shared inline approval block for Desktop & Mobile orchestration rows (`inline.rs` & `mobile/orchestration.rs`).
pub fn render_inline_approval(
    ui: Ui,
    density: ChatDensity,
    action_id: String,
    pending_action: Option<PendingAction>,
    show_top_divider: bool,
    on_before_resolve: Option<Rc<dyn Fn()>>,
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
                .and_then(Value::as_str)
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
            .and_then(|a| extract_action_card_preview("", &a.payload))
    } else {
        None
    };
    let parsed_options: Vec<ActionCardOption> = pending_action
        .as_ref()
        .and_then(|a| a.payload.get("options"))
        .and_then(|v| serde_json::from_value::<Vec<ActionCardOption>>(v.clone()).ok())
        .filter(|opts| !opts.is_empty())
        .unwrap_or_else(|| default_action_options(density));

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
    let busy = computed(move || {
        ui.chats
            .actions_and_folds
            .resolving_actions
            .with(|s| s.contains(&aid_busy))
    });
    let was_busy = stored(false);
    let aid_err = action_id.clone();
    effect(move || {
        let now_busy = busy.get();
        let prev_busy = was_busy.replace(now_busy);
        if prev_busy && !now_busy && locally_resolved.get_untracked().is_some() {
            let failed = ui
                .chats
                .actions_and_folds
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
            let mut resolved = view().w_full().min_w(px(0.)).gap_1();
            if show_top_divider {
                resolved = resolved.pt_1().child(view().w_full().h(px(1.)).bg(BORDER));
            }
            return resolved
                .child(render_collapsed_action_row(
                    density,
                    color,
                    glyph,
                    &title,
                    target_hint.clone(),
                    label_text.to_owned(),
                    None,
                ))
                .into_element();
        }

        let mut header = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1p5();
        let title_el = if density.is_mobile() {
            text(title.clone())
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_1()
                .min_w(px(0.))
                .truncate()
        } else {
            label(title.clone())
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(TEXT)
                .truncate()
                .min_w(px(0.))
                .flex_1()
                .select_text()
        };
        header = header.child(title_el);
        if host_offline {
            header = header.child(density_status_badge(density, "Offline", Tone::Neutral));
        }

        let mut block = view().w_full().min_w(px(0.)).gap_1p5();
        if show_top_divider {
            block = block.pt_1().child(view().w_full().h(px(1.)).bg(BORDER));
        }
        block = block.child(header);

        if !approval_fields.is_empty() {
            block = block.child(render_approval_fields_rows(density, &approval_fields));
        } else if let Some(ref body_text) = body {
            block = block.child(
                text(truncate_inline_chars(body_text, 240))
                    .text_size(px(if density.is_mobile() { 12.5 } else { 11.5 }))
                    .text_color(MUTED)
                    .w_full()
                    .min_w(px(0.)),
            );
        } else if let Some(ref preview_text) = tool_preview {
            let mut p_el = text(truncate_inline_chars(preview_text, 180))
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .text_color(MUTED);
            if density.is_desktop() {
                p_el = p_el.select_text();
            }
            block = block.child(p_el);
        }

        let mut btn_row = view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .flex_wrap()
            .items_center();
        btn_row = if density.is_mobile() {
            btn_row.gap_2()
        } else {
            btn_row.gap_1p5()
        };
        for opt in &parsed_options {
            let aid = action_id.clone();
            let opt_id = opt.id.clone();
            let opt_label = opt.label.clone();
            let is_reject = classify_option_is_reject(&opt.id, &opt.label, opt.style.as_deref());
            let variant = action_option_variant(opt);
            let hook = on_before_resolve.clone();
            btn_row = btn_row.child(
                density_action_button(density, opt.label.clone(), variant, move |_| {
                    if let Some(ref cb) = hook {
                        cb();
                    }
                    locally_resolved.set(Some(if is_reject {
                        InlineApprovalOutcome::Denied
                    } else {
                        InlineApprovalOutcome::Approved
                    }));
                    state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
                })
                .disabled(move || busy.get()),
            );
        }

        block.child(btn_row).into_element()
    }))
}

// ---------------------------------------------------------------------------
// 4. Diff Summaries
// ---------------------------------------------------------------------------

/// Borrowed payload of `ChatContentPart::DiffSummary`.
#[derive(Clone, Copy)]
pub struct DiffSummaryData<'a> {
    pub summary: &'a str,
    pub files_changed: u32,
    pub insertions: u32,
    pub deletions: u32,
    pub files: &'a [DiffFileStat],
}

/// Interactive state and action callbacks for [`render_diff_summary`].
pub struct DiffSummaryInteraction {
    pub expanded: Memo<bool>,
    pub show_all: Memo<bool>,
    pub on_toggle_expand: Rc<dyn Fn()>,
    pub on_toggle_show_all: Rc<dyn Fn()>,
    pub on_open_diff: Option<Rc<dyn Fn()>>,
    pub on_open_file: Rc<dyn Fn(String)>,
}

/// Density-parameterized renderer for `ChatContentPart::DiffSummary`.
pub fn render_diff_summary(
    density: ChatDensity,
    data: DiffSummaryData<'_>,
    interaction: DiffSummaryInteraction,
) -> AnyElement {
    let DiffSummaryData {
        summary,
        files_changed,
        insertions,
        deletions,
        files,
    } = data;
    let DiffSummaryInteraction {
        expanded,
        show_all,
        on_toggle_expand,
        on_toggle_show_all,
        on_open_diff,
        on_open_file,
    } = interaction;
    let files_len = files.len();
    let has_files = !files.is_empty();

    let mut stat_bar = view()
        .flex_row()
        .items_center()
        .gap(px(if density.is_mobile() { 1.5 } else { 2. }))
        .flex_shrink_0();
    for seg in stat_bar_segments(insertions, deletions) {
        let color = match seg {
            StatSegment::Added => SUCCESS,
            StatSegment::Deleted => DANGER,
            StatSegment::Neutral => BORDER,
        };
        let (w, h, r) = if density.is_mobile() {
            (4., 5., 1.)
        } else {
            (6., 6., 1.5)
        };
        stat_bar = stat_bar.child(view().w(px(w)).h(px(h)).rounded(px(r)).bg(color));
    }

    let header_left = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(
            icon_tinted(Icon::Branch, MUTED)
                .w(px(13.))
                .h(px(13.))
                .flex_shrink_0(),
        )
        .child(
            text(diff_summary_title(summary, files_changed, files_len))
                .text_size(px(if density.is_mobile() { 13. } else { 12.5 }))
                .font_weight(FontWeight::MEDIUM)
                .text_color(TEXT)
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .truncate(),
        );

    let count_size = if density.is_mobile() { 12. } else { 11.5 };
    let header_el: AnyElement = match density {
        ChatDensity::Desktop => {
            let mut right_actions = view().flex_row().items_center().gap_1().flex_shrink_0();
            if has_files {
                let toggle_cb = on_toggle_expand.clone();
                right_actions = right_actions.child(
                    press_target()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(RADIUS_SM))
                        .hover(|s| s.bg(CARD_HOVER))
                        .flex_shrink_0()
                        .on_press(move |_: &()| toggle_cb())
                        .child(
                            muted(move || {
                                files_toggle_label(files_changed, files_len, expanded.get())
                            })
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM),
                        ),
                );
            }
            if let Some(open_diff) = on_open_diff {
                right_actions =
                    right_actions.child(compact_action("Open Diff", Variant::Quiet, move |_| {
                        open_diff();
                    }));
            }
            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2p5()
                .py_1p5()
                .child(header_left)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(
                                    text(format!("+{insertions}"))
                                        .font_family(MONO_FONT)
                                        .text_size(px(count_size))
                                        .text_color(SUCCESS)
                                        .tabular_nums(),
                                )
                                .child(
                                    text(format!("-{deletions}"))
                                        .font_family(MONO_FONT)
                                        .text_size(px(count_size))
                                        .text_color(DANGER)
                                        .tabular_nums(),
                                ),
                        )
                        .child(stat_bar),
                )
                .child(right_actions)
                .into_element()
        }
        ChatDensity::Mobile => {
            let mut header_right = view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .child(
                    text(format!("+{insertions}"))
                        .font_family(MONO_FONT)
                        .text_size(px(count_size))
                        .text_color(SUCCESS)
                        .tabular_nums(),
                )
                .child(
                    text(format!("-{deletions}"))
                        .font_family(MONO_FONT)
                        .text_size(px(count_size))
                        .text_color(DANGER)
                        .tabular_nums(),
                )
                .child(stat_bar);
            if has_files {
                header_right = header_right.child(
                    text(move || files_toggle_label(files_changed, files_len, expanded.get()))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED)
                        .flex_shrink_0(),
                );
            }
            if has_files {
                let toggle_cb = on_toggle_expand.clone();
                press_target()
                    .w_full()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .active(|s| s.bg(INSET).opacity(0.8))
                    .on_press(move |_: &()| toggle_cb())
                    .child(header_left)
                    .child(header_right)
                    .into_element()
            } else {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(header_left)
                    .child(header_right)
                    .into_element()
            }
        }
    };

    let files_owned = files.to_vec();
    let mut container = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .bg(SURFACE)
        .rounded(px(if density.is_mobile() { 8. } else { 6. }))
        .child(header_el);

    if has_files {
        container = container.child(dynamic(move || {
            if !expanded.get() {
                return view().into_element();
            }
            let showing_all = show_all.get() || files_owned.len() <= INITIAL_VISIBLE_FILES;
            let visible_count = if showing_all {
                files_owned.len()
            } else {
                INITIAL_VISIBLE_FILES
            };
            let mut ledger = view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .child(view().w_full().h(px(1.)).bg(BORDER));

            let mut list = view().w_full().min_w(px(0.)).py_1();
            let path_size = if density.is_mobile() { 12. } else { 11.5 };
            for file in files_owned.iter().take(visible_count) {
                let (badge, badge_color) = file_status(file.insertions, file.deletions);
                let (dir, name) = split_path(&file.path);
                let click_path = file.path.clone();
                let open_file_cb = on_open_file.clone();

                let mut path_row = view()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center();
                if dir.is_empty() {
                    path_row = path_row.child(
                        text(name.to_owned())
                            .text_size(px(path_size))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(TEXT)
                            .min_w(px(0.))
                            .overflow_hidden()
                            .truncate(),
                    );
                } else {
                    path_row = path_row
                        .child(
                            text(dir.to_owned())
                                .text_size(px(path_size))
                                .text_color(MUTED)
                                .flex_shrink(1.0)
                                .min_w(px(0.))
                                .overflow_hidden()
                                .truncate(),
                        )
                        .child(
                            text(name.to_owned())
                                .text_size(px(path_size))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .flex_shrink_0(),
                        );
                }

                let mut row_btn = press_target()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .on_press(move |_: &()| open_file_cb(click_path.clone()))
                    .child(
                        text(badge)
                            .font_family(MONO_FONT)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(11.))
                            .text_color(badge_color)
                            .w(px(12.))
                            .flex_shrink_0(),
                    )
                    .child(path_row)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .flex_shrink_0()
                            .child(
                                text(format!("+{}", file.insertions))
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.))
                                    .text_color(SUCCESS)
                                    .tabular_nums(),
                            )
                            .child(
                                text(format!("-{}", file.deletions))
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.))
                                    .text_color(DANGER)
                                    .tabular_nums(),
                            ),
                    );
                row_btn = if density.is_mobile() {
                    row_btn
                        .min_h(px(44.))
                        .px_3()
                        .py_1p5()
                        .accessibility_label(Some(SharedString::from(format!(
                            "Preview {}",
                            file.path
                        ))))
                        .active(|s| s.bg(INSET).opacity(0.8))
                } else {
                    row_btn.px_2p5().py_1().hover(|s| s.bg(CARD_HOVER))
                };
                list = list.child(row_btn);
            }

            if !showing_all {
                let remaining = files_owned.len().saturating_sub(INITIAL_VISIBLE_FILES);
                let show_all_cb = on_toggle_show_all.clone();
                let mut more_btn = press_target()
                    .w_full()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .on_press(move |_: &()| show_all_cb())
                    .child(
                        text(show_more_label(remaining))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(MUTED),
                    );
                more_btn = if density.is_mobile() {
                    more_btn
                        .min_h(px(44.))
                        .px_3()
                        .py_1p5()
                        .active(|s| s.bg(INSET).opacity(0.8))
                } else {
                    more_btn.px_2p5().py_1().hover(|s| s.bg(CARD_HOVER))
                };
                list = list.child(more_btn);
            }

            ledger = ledger.child(list);
            ledger.into_element()
        }));
    }

    container.into_element()
}

// ---------------------------------------------------------------------------
// 5. Card Embeds
// ---------------------------------------------------------------------------

/// Live reactive view-model for a `RichEmbed` referencing a Kanban card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardEmbedViewModel {
    pub card_id: String,
    pub number: Option<u64>,
    pub title: String,
    pub project_name: String,
    pub stage: String,
    pub exec_status: Option<(String, Tone, bool)>,
    pub pr_view: Option<crate::components::pr_status::CardPrView>,
}

/// Extract the referenced card ID from a `RichEmbed`.
pub fn card_embed_id(embed: &RichEmbed) -> String {
    embed
        .resource_ref
        .as_ref()
        .filter(|r| r.kind == "card" && !r.id.is_empty())
        .map(|r| r.id.clone())
        .or_else(|| {
            embed.payload["card_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// Build a reactive `Memo<CardEmbedViewModel>` hydrated against live `ui.snapshot`.
pub fn resolve_card_embed_vm(
    ui: Ui,
    embed: &RichEmbed,
    include_rich_exec_status: bool,
) -> Memo<CardEmbedViewModel> {
    let card_id = card_embed_id(embed);
    let fallback_number = embed.payload["number"].as_u64().filter(|&n| n > 0);
    let fallback_title = embed.payload["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(embed.title.as_str())
        .to_owned();
    let fallback_stage = embed
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            embed.payload["stage"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(humanize_status_id)
        .unwrap_or_default();
    let fallback_project = embed.payload["project_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            embed
                .resource_ref
                .as_ref()
                .and_then(|r| r.scope_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            embed.payload["project_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            embed
                .subtitle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(|p| {
            if state::is_global_project(p) {
                "General".to_owned()
            } else {
                p.to_owned()
            }
        })
        .unwrap_or_default();

    computed(move || {
        if card_id.is_empty() {
            return CardEmbedViewModel {
                card_id: String::new(),
                number: fallback_number,
                title: fallback_title.clone(),
                project_name: fallback_project.clone(),
                stage: fallback_stage.clone(),
                exec_status: None,
                pr_view: None,
            };
        }
        ui.snapshot.with(|s| {
            let card = s.cards.iter().find(|c| {
                c.id == card_id
                    || state::strip_host_prefix(&c.id) == state::strip_host_prefix(&card_id)
            });
            let number = card
                .and_then(|c| (c.number > 0).then_some(c.number))
                .or(fallback_number);
            let title = card
                .map(|c| c.title.clone())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| fallback_title.clone());
            let project_name = if let Some(c) = card {
                if state::is_global_project(&c.project_id) {
                    "General".to_owned()
                } else {
                    s.projects
                        .iter()
                        .find(|p| p.id == c.project_id)
                        .map(|p| p.name.clone())
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| fallback_project.clone())
                }
            } else if !fallback_project.is_empty() {
                if state::is_global_project(&fallback_project) {
                    "General".to_owned()
                } else {
                    s.projects
                        .iter()
                        .find(|p| p.id == fallback_project)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| fallback_project.clone())
                }
            } else {
                String::new()
            };
            let stage = card
                .map(|c| {
                    s.projects
                        .iter()
                        .find(|p| p.id == c.project_id)
                        .and_then(|p| p.workflow.stages.iter().find(|st| st.id == c.stage))
                        .map(|st| st.name.clone())
                        .unwrap_or_else(|| humanize_status_id(&c.stage))
                })
                .unwrap_or_else(|| fallback_stage.clone());

            let lookup_cid = card.map(|c| c.id.as_str()).unwrap_or(card_id.as_str());
            let expected_tid = canban_types::resource_thread_id("card", lookup_cid);
            let tid = s
                .chat_threads
                .iter()
                .find(|t| {
                    t.id == expected_tid
                        || (t.owner.owner_kind() == "card" && t.owner.owner_id() == lookup_cid)
                })
                .map(|t| t.id.as_str())
                .unwrap_or(expected_tid.as_str());
            let acp_state = s
                .acp_sessions
                .iter()
                .find(|a| a.thread_id == tid && a.state.is_active())
                .map(|a| a.state)
                .or_else(|| {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .and_then(|t| t.active_acp_state)
                        .filter(|st| st.is_active())
                });

            let exec_status = if include_rich_exec_status {
                if let Some(c) = card {
                    let active_run = s
                        .workflow_runs
                        .iter()
                        .find(|r| r.active() && r.card_id.as_deref() == Some(c.id.as_str()));
                    let active_agent = s
                        .terminals
                        .iter()
                        .filter(|t| t.origin_card_id.as_deref() == Some(c.id.as_str()))
                        .find_map(|t| {
                            let a = t.agent.as_ref()?;
                            let finished = a.observed.as_ref().is_some_and(|v| {
                                matches!(v["state"].as_str(), Some("finished" | "missing"))
                            });
                            (!finished
                                || matches!(
                                    a.state.as_str(),
                                    "failed" | "blocked" | "needs_report"
                                ))
                            .then_some(a)
                        });
                    if c.merged() {
                        Some(("Merged".to_owned(), Tone::Success, false))
                    } else if c.resolved() {
                        Some(("Resolved".to_owned(), Tone::Success, false))
                    } else if let Some(st) = acp_state {
                        match st {
                            canban_types::AcpSessionState::WaitingPermission => {
                                Some(("Needs you".to_owned(), Tone::Attention, true))
                            }
                            canban_types::AcpSessionState::Starting => {
                                Some(("Starting".to_owned(), Tone::Info, true))
                            }
                            _ => Some(("Running".to_owned(), Tone::Info, true)),
                        }
                    } else if c.human_gate.is_some()
                        || c.attention.as_deref().is_some_and(|a| !a.trim().is_empty())
                    {
                        Some(("Needs you".to_owned(), Tone::Attention, false))
                    } else if let Some(run) = active_run {
                        if matches!(run.state.as_str(), "waiting_approval" | "stale") {
                            Some(("Needs you".to_owned(), Tone::Attention, false))
                        } else if run.state == "failed" || run.error.is_some() {
                            Some(("Failed".to_owned(), Tone::Danger, false))
                        } else if let Some(agent) = active_agent {
                            let actor =
                                crate::sessions::bot_or_runtime_label(&s.bots, &agent.profile.id);
                            Some((format!("Running {actor}"), Tone::Info, true))
                        } else {
                            Some(("Running".to_owned(), Tone::Info, true))
                        }
                    } else if let Some(agent) = active_agent {
                        match agent.state.as_str() {
                            "blocked" | "needs_report" => {
                                Some(("Needs you".to_owned(), Tone::Attention, true))
                            }
                            "failed" => Some(("Failed".to_owned(), Tone::Danger, false)),
                            _ => {
                                let actor = crate::sessions::bot_or_runtime_label(
                                    &s.bots,
                                    &agent.profile.id,
                                );
                                Some((format!("Running {actor}"), Tone::Info, true))
                            }
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                acp_state.map(|st| {
                    let (lbl, tone) = match st {
                        canban_types::AcpSessionState::Starting => ("Starting", Tone::Info),
                        canban_types::AcpSessionState::WaitingPermission => {
                            ("Needs approval", Tone::Attention)
                        }
                        _ => ("Running", Tone::Info),
                    };
                    (lbl.to_owned(), tone, false)
                })
            };

            let pr_view = if include_rich_exec_status {
                card.and_then(|c| {
                    ui.index
                        .with(|idx| crate::components::pr_status::from_card(s, idx, c))
                })
            } else {
                None
            };

            CardEmbedViewModel {
                card_id: card
                    .map(|c| c.id.clone())
                    .unwrap_or_else(|| card_id.clone()),
                number,
                title,
                project_name,
                stage,
                exec_status,
                pr_view,
            }
        })
    })
}

/// Density-parameterized renderer for a live card embed row.
pub fn render_card_embed(
    ui: Ui,
    density: ChatDensity,
    live_info: Memo<CardEmbedViewModel>,
    tappable: bool,
    on_press: impl Fn() + 'static,
) -> View {
    if density.is_mobile() {
        let mut card_btn = press_target()
            .w_full()
            .min_w(px(0.))
            .min_h(px(44.))
            .rounded(px(RADIUS))
            .overflow_hidden()
            .bg(SURFACE)
            .flex_row()
            .items_stretch()
            .active(|s| s.opacity(0.72))
            .child(view().w(px(3.)).self_stretch().bg(ACCENT).flex_shrink_0())
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .px_3()
                    .py_2p5()
                    .gap_1p5()
                    .child(dynamic(move || {
                        let vm = live_info.get();
                        let mut title_row = view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_start()
                            .justify_between()
                            .gap_2();
                        let mut left = view()
                            .flex_1()
                            .min_w(px(0.))
                            .flex_row()
                            .items_baseline()
                            .gap_1p5();
                        if let Some(num) = vm.number {
                            left = left.child(
                                text(format!("#{num}"))
                                    .text_size(px(12.5))
                                    .font_family(MONO_FONT)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED)
                                    .tabular_nums()
                                    .flex_shrink_0(),
                            );
                        }
                        left = left.child(
                            text(vm.title)
                                .text_size(px(14.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT)
                                .flex_1()
                                .min_w(px(0.)),
                        );
                        title_row = title_row.child(left);
                        if tappable {
                            title_row =
                                title_row.child(crate::mobile::chrome::disclosure_chevron());
                        }

                        let mut meta_row = view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5();
                        if !vm.project_name.is_empty() {
                            meta_row = meta_row
                                .child(crate::mobile::chrome::mobile_footnote(vm.project_name));
                        }
                        if !vm.stage.is_empty() {
                            meta_row = meta_row.child(density_status_badge(
                                ChatDensity::Mobile,
                                vm.stage,
                                Tone::Neutral,
                            ));
                        }
                        if let Some((lbl, tone, is_live)) = vm.exec_status {
                            if is_live {
                                meta_row = meta_row.child(live_status(lbl, tone));
                            } else {
                                meta_row = meta_row.child(density_status_badge(
                                    ChatDensity::Mobile,
                                    lbl,
                                    tone,
                                ));
                            }
                        }
                        if let Some(pr) = &vm.pr_view
                            && let Some(pr_pill) = crate::components::pr_status::pill(ui, pr, true)
                        {
                            meta_row = meta_row.child(pr_pill);
                        }

                        view()
                            .w_full()
                            .min_w(px(0.))
                            .gap_1p5()
                            .child(title_row)
                            .child(meta_row)
                            .into_element()
                    })),
            );

        if tappable {
            card_btn = card_btn.cursor_pointer().on_press(move |_: &()| on_press());
        }

        return view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .child(card_btn);
    }

    let mut target = press_target()
        .w_full()
        .pl_3()
        .pr_2p5()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .hover(|s| s.bg(SELECTED));
    if tappable {
        target = target.on_press(move |_: &()| on_press());
    }

    view().w_full().child(target.child(dynamic(move || {
        let vm = live_info.get();
        let mut left = view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .min_w(px(0.))
            .flex_1()
            .overflow_hidden();
        if let Some(num) = vm.number {
            left = left.child(
                text(format!("#{num}"))
                    .text_size(px(12.))
                    .text_color(MUTED)
                    .tabular_nums()
                    .flex_shrink_0(),
            );
        }
        left = left.child(
            text(vm.title)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(12.5))
                .text_color(TEXT)
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        );
        if !vm.project_name.is_empty() {
            left = left.child(
                text(vm.project_name)
                    .text_size(px(11.5))
                    .text_color(MUTED)
                    .flex_shrink_0(),
            );
        }
        let mut right = view().flex_row().items_center().gap_1p5().flex_shrink_0();
        if let Some((exec_lbl, tone, _)) = vm.exec_status {
            right = right.child(density_status_badge(density, exec_lbl, tone));
        }
        if !vm.stage.is_empty() {
            right = right.child(density_status_badge(density, vm.stage, Tone::Neutral));
        }
        if tappable {
            right = right.child(
                icon_tinted(Icon::Forward, MUTED)
                    .w(px(12.))
                    .h(px(12.))
                    .flex_shrink_0(),
            );
        }
        view()
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left)
            .child(right)
            .into_element()
    })))
}

// ---------------------------------------------------------------------------
// 6. Tool-Call Activity Group Primitives
// ---------------------------------------------------------------------------

/// Format a JSON value into a readable monospace string, returning `None` for empty/null payloads.
pub fn format_json_mono(val: &Value) -> Option<String> {
    if val.is_null() {
        return None;
    }
    let s = val
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| serde_json::to_string_pretty(val).unwrap_or_default());
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed == "{}" || trimmed == "[]" {
        None
    } else {
        Some(s)
    }
}

/// Prepared view-model for a contiguous tool-call + thinking activity group.
pub struct ToolGroupModel {
    pub group_key: String,
    pub summary: state::ToolGroupSummary,
    pub owned_parts: Vec<(usize, ChatContentPart)>,
}

/// Compute stable expansion key, summary, and filtered parts for a tool-call activity group.
pub fn prepare_tool_group(
    msg_id: &str,
    key_prefix: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    msg_is_streaming: bool,
    trailing_in_streaming_msg: bool,
) -> ToolGroupModel {
    let first_tool_id = parts.iter().find_map(|p| match p {
        ChatContentPart::ToolCall { id, .. } if !id.trim().is_empty() => Some(id.trim()),
        _ => None,
    });
    let group_key = match first_tool_id {
        Some(tid) => format!("{msg_id}:{key_prefix}:{tid}"),
        None => format!("{msg_id}:{key_prefix}:{start_idx}"),
    };
    let summary =
        state::summarize_tool_call_group(parts, msg_is_streaming, trailing_in_streaming_msg);
    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .filter(|(_, p)| match p {
            ChatContentPart::ToolCall { .. } => true,
            ChatContentPart::Thinking { text } => !text.trim().is_empty(),
            _ => false,
        })
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();

    ToolGroupModel {
        group_key,
        summary,
        owned_parts,
    }
}

/// Density-parameterized status indicator for a tool-call row or group header.
pub fn render_tool_status_indicator(
    density: ChatDensity,
    status_str: &str,
    msg_is_streaming: bool,
) -> AnyElement {
    let effective = state::effective_tool_call_status(status_str, msg_is_streaming);
    if !state::is_tool_call_done(effective) {
        return live_dot(ACCENT).flex_shrink_0().into_element();
    }
    if state::is_tool_call_failed(effective) {
        return match density {
            ChatDensity::Desktop => text("×")
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(DANGER)
                .flex_shrink_0()
                .into_element(),
            ChatDensity::Mobile => icon_tinted(Icon::Close, DANGER)
                .w(px(12.))
                .h(px(12.))
                .flex_shrink_0()
                .into_element(),
        };
    }
    if matches!(
        effective.trim().to_ascii_lowercase().as_str(),
        "interrupted" | "stopped"
    ) {
        return text("—")
            .text_size(px(12.))
            .text_color(MUTED)
            .flex_shrink_0()
            .into_element();
    }
    match density {
        ChatDensity::Desktop => text("✓")
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(SUCCESS)
            .flex_shrink_0()
            .into_element(),
        ChatDensity::Mobile => icon_tinted(Icon::Check, SUCCESS)
            .w(px(12.))
            .h(px(12.))
            .flex_shrink_0()
            .into_element(),
    }
}

/// Density-parameterized status indicator for a tool-group summary header.
pub fn render_tool_group_status_indicator(
    density: ChatDensity,
    is_running: bool,
    last_tool_failed: bool,
) -> AnyElement {
    if is_running {
        live_dot(ACCENT).flex_shrink_0().into_element()
    } else if last_tool_failed {
        render_tool_status_indicator(density, "failed", false)
    } else {
        render_tool_status_indicator(density, "completed", false)
    }
}
