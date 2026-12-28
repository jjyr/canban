//! Platform-agnostic chat presentation models, derived labels, and shared render contexts
//! used across both Desktop (`chats::view`, `chats::orchestration`) and Mobile
//! (`mobile::chats`, `mobile::chat_messages`, `mobile::chat_config`, `mobile::orchestration`).
use super::state::{self, is_main_bot_id, strip_host_prefix};
use canban_types::{
    AcpSessionState, ActionCardOption, ChannelPlatform, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, ExternalChannelMeta, PendingAction, Snapshot,
    SwarmBoardPreview, SwarmPlanProgress, SwarmWorkerSummary,
};
use nsh_core::prelude::Signal;
use std::collections::{BTreeMap, BTreeSet};

/// Shared render context for inline Subagent groups and rows.
#[derive(Clone, Copy)]
pub(crate) struct SubagentRenderContext<'a> {
    pub ui: crate::presenter::Ui,
    pub thread_id: &'a str,
    pub msg_id: &'a str,
    pub pending_actions: &'a [PendingAction],
    pub expanded_keys: Signal<BTreeSet<String>>,
}

/// Borrowed view of a `ChatContentPart::SwarmAnchor` payload passed to Desktop and Mobile renderers.
#[derive(Clone, Copy)]
pub(crate) struct SwarmAnchorData<'a> {
    pub swarm_id: &'a str,
    pub title: &'a str,
    pub status: &'a str,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub roster: &'a [SwarmWorkerSummary],
    pub board_message_count: u32,
    pub latest_board_preview: Option<&'a SwarmBoardPreview>,
    pub attention_count: u16,
    pub plan_progress: Option<SwarmPlanProgress>,
}

/// Shared layout flags describing a message's position inside a grouped feed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MessageLayoutFlags {
    pub is_first: bool,
    pub grouped: bool,
    pub is_new_turn: bool,
}

/// Shared presentation summary for a `PendingAction` shown in a sticky "Needs You" bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingActionBannerVm {
    pub display_title: String,
    pub pairing_platform: Option<ChannelPlatform>,
    pub host_offline: bool,
    pub options: Vec<ActionCardOption>,
}

/// Resolves the canonical host owning `thread_id` (qualified ID -> entity host -> owning Bot ->
/// owning Card -> `"local"`).
pub(crate) fn resolve_thread_host_id(s: &Snapshot, thread_id: &str) -> String {
    if let Some((host, _)) = canban_types::split_qualified_host_id(thread_id)
        && !host.is_empty()
    {
        return host.to_owned();
    }
    let direct = s.host_of(thread_id);
    if !direct.is_empty() && direct != "local" {
        return direct.to_owned();
    }
    if let Some(bot) = state::bot_for_thread(s, thread_id) {
        let bh = s.host_of(&bot.id);
        if !bh.is_empty() && bh != "local" {
            return bh.to_owned();
        }
    }
    if let Some(card) = state::card_for_thread(s, thread_id) {
        let ch = s.card_host(&card.id);
        if !ch.is_empty() && ch != "local" {
            return ch.to_owned();
        }
    }
    if !direct.is_empty() {
        return direct.to_owned();
    }
    "local".to_owned()
}

/// Resolves or qualifies a `bot_id` against `host_id` in `s`.
pub(crate) fn qualify_bot_id_for_host(s: &Snapshot, host_id: &str, raw_bot_id: &str) -> String {
    let bare = strip_host_prefix(raw_bot_id);
    if let Some(found) = s
        .bots
        .iter()
        .find(|b| b.id == raw_bot_id && s.host_of(&b.id) == host_id)
        .or_else(|| {
            s.bots
                .iter()
                .find(|b| s.host_of(&b.id) == host_id && strip_host_prefix(&b.id) == bare)
        })
    {
        return found.id.clone();
    }
    if !host_id.is_empty()
        && host_id != "local"
        && canban_types::split_qualified_host_id(raw_bot_id).is_none()
    {
        canban_types::qualify_host_id(host_id, bare)
    } else {
        raw_bot_id.to_owned()
    }
}

/// Normalizes a bot display title (stripping legacy `* ` prefixes and renaming legacy main-bot names).
pub(crate) fn format_bot_title(name: &str, is_main: bool) -> String {
    let raw = name.trim();
    let trimmed = raw.strip_prefix("* ").map(str::trim).unwrap_or(raw);
    if is_main {
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("chief")
            || trimmed.eq_ignore_ascii_case("mentat")
        {
            "Bot".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else if trimmed.is_empty() {
        "Bot".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn format_external_trigger_label(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "always" => "Always",
        _ => "Mention only",
    }
}

pub(crate) fn external_channel_header_lines(
    ext: &ExternalChannelMeta,
    fallback_title: &str,
) -> (String, String) {
    let raw_title = ext
        .chat_title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_title.trim());
    let line1 = if raw_title.is_empty() {
        "#group".to_owned()
    } else {
        format!("#{}", raw_title.trim_start_matches('#'))
    };
    let trigger = format_external_trigger_label(&ext.trigger_mode);
    let line2 = match ext
        .account_handle
        .as_deref()
        .map(|h| h.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
    {
        Some(handle) => format!("{trigger} · @{handle}"),
        None => trigger.to_owned(),
    };
    (line1, line2)
}

/// Strips markdown block/inline markers into a single-line plain preview truncated to `max_chars`.
pub(crate) fn format_plain_preview(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    for line in raw.lines() {
        let mut s = line.trim();
        if s.is_empty() {
            continue;
        }
        loop {
            let mut trimmed = s;
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if hashes > 0 {
                let after = &trimmed[hashes..];
                if after.is_empty() || after.starts_with(char::is_whitespace) {
                    trimmed = after.trim_start();
                }
            }
            if let Some(after) = trimmed.strip_prefix('>') {
                trimmed = after.trim_start();
            }
            let trimmed = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| trimmed.strip_prefix("+ "))
                .unwrap_or(trimmed);
            if trimmed.len() == s.len() {
                break;
            }
            s = trimmed.trim_start();
        }
        if s.is_empty() {
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push(' ');
        }
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '`' | '*' | '~' => {}
                '[' => {
                    let mut label = String::new();
                    let mut closed = false;
                    for nc in chars.by_ref() {
                        if nc == ']' {
                            closed = true;
                            break;
                        }
                        if nc != '`' && nc != '*' && nc != '~' {
                            label.push(nc);
                        }
                    }
                    if closed && chars.peek() == Some(&'(') {
                        cleaned.push_str(&label);
                        chars.next();
                        for nc in chars.by_ref() {
                            if nc == ')' {
                                break;
                            }
                        }
                    } else {
                        cleaned.push('[');
                        cleaned.push_str(&label);
                        if closed {
                            cleaned.push(']');
                        }
                    }
                }
                _ if c.is_whitespace() => {
                    if !cleaned.ends_with(' ') {
                        cleaned.push(' ');
                    }
                }
                _ => cleaned.push(c),
            }
        }
    }
    let single = cleaned.trim();
    if single.chars().count() <= max_chars {
        return single.to_owned();
    }
    let mut out: String = single.chars().take(max_chars.saturating_sub(1)).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    out
}

/// Resolves the action buttons for a `PendingAction`, parsing explicit payload options or falling
/// back to the caller-provided default reject option.
pub(crate) fn resolve_pending_action_options(
    act: &PendingAction,
    fallback_reject: ActionCardOption,
) -> Vec<ActionCardOption> {
    if let Some(arr) = act
        .payload
        .get("options")
        .and_then(serde_json::Value::as_array)
    {
        let parsed: Vec<ActionCardOption> = arr
            .iter()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    vec![
        ActionCardOption {
            id: "approve".to_owned(),
            label: "Approve".to_owned(),
            style: Some("primary".to_owned()),
        },
        fallback_reject,
    ]
}

/// Builds the shared display model for a `PendingAction` strip row.
pub(crate) fn build_pending_action_banner_vm(
    act: &PendingAction,
    fallback_reject: ActionCardOption,
) -> PendingActionBannerVm {
    let clean_title = crate::tool_display::clean_action_card_title(&act.title);
    let display_title = match super::orchestration::pending_action_source_tag(act) {
        Some(tag) => format!("{tag} · {clean_title}"),
        None => clean_title,
    };
    let pairing_platform = (act.kind == "channel_pairing").then(|| {
        act.payload
            .get("platform")
            .and_then(serde_json::Value::as_str)
            .map(ChannelPlatform::from_str_lossy)
            .unwrap_or(ChannelPlatform::Telegram)
    });
    PendingActionBannerVm {
        display_title,
        pairing_platform,
        host_offline: act.host_offline,
        options: resolve_pending_action_options(act, fallback_reject),
    }
}

/// Resolves the display name of a chat message sender across User, Bot, Agent, System, and External.
pub(crate) fn resolve_message_sender_label(
    msg: &ChatMessage,
    bot_names: &BTreeMap<String, String>,
    main_name: &str,
) -> String {
    match msg.sender_kind {
        ChatSenderKind::User => "You".to_owned(),
        ChatSenderKind::Bot => {
            let bare = strip_host_prefix(&msg.sender_id);
            if let Some(name) = bot_names
                .get(&msg.sender_id)
                .or_else(|| bot_names.get(bare))
            {
                name.clone()
            } else if is_main_bot_id(bare) {
                if main_name.trim().is_empty() {
                    "Bot".to_owned()
                } else {
                    main_name.to_owned()
                }
            } else {
                "Bot".to_owned()
            }
        }
        ChatSenderKind::Agent => {
            if msg.sender_id == "agent" {
                "Agent".to_owned()
            } else {
                "Task Agent".to_owned()
            }
        }
        ChatSenderKind::System => "System".to_owned(),
        ChatSenderKind::External => msg
            .external_sender
            .as_ref()
            .map(|meta| meta.display_name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| msg.sender_id.clone()),
    }
}

/// Returns `true` when `msg` contains at least one non-empty renderable content part.
pub(crate) fn message_has_visible_content(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|p| match p {
        ChatContentPart::Text { text } | ChatContentPart::Thinking { text } => {
            !text.trim().is_empty()
        }
        ChatContentPart::Plan { steps } => !steps.is_empty(),
        _ => true,
    })
}

/// Formats the current streaming phase label from session state and active streaming message.
pub(crate) fn streaming_phase_label(
    active_state: Option<AcpSessionState>,
    messages: &[ChatMessage],
) -> String {
    match active_state {
        Some(AcpSessionState::Starting) => return "Starting…".to_owned(),
        Some(AcpSessionState::WaitingPermission) => return "Awaiting approval".to_owned(),
        _ => {}
    }
    if let Some(msg) = messages
        .iter()
        .rev()
        .find(|m| m.status == ChatMessageStatus::Streaming)
    {
        return state::streaming_phase_for_message(msg);
    }
    "Thinking…".to_owned()
}

/// Formats a snake_case or lowercase status string into a clean Title Case display label.
pub(crate) fn title_case_status(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "external" => "External".to_owned(),
        "open" => "Open".to_owned(),
        "merged" => "Merged".to_owned(),
        "closed" => "Closed".to_owned(),
        "running" | "in_progress" => "Running".to_owned(),
        "completed" | "done" | "succeeded" | "ok" => "Completed".to_owned(),
        "failed" | "error" => "Failed".to_owned(),
        "approved" | "resolved" => "Approved".to_owned(),
        "rejected" | "denied" => "Denied".to_owned(),
        "superseded" => "Superseded".to_owned(),
        "expired" => "Expired".to_owned(),
        "cancelled" | "canceled" => "Cancelled".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}
