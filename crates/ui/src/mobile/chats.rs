//! Mobile Chats root tab & pushed Chat thread view:
//! - Root list: pinned `Bot` (`MAIN_THREAD_ID`), decoupled ACP runtime cold-start check,
//!   and per-`Machine` `General` + `Project` Conversation sections with instant `+` creation.
//! - Pushed thread (`MobileRoute::Chat { thread_id }`): ultra-minimal flat canvas with unified
//!   ACP engine/model pill, collapsible sticky `Needs You (N)` bar (global for `Bot`,
//!   per-thread filtered for Conversations), rich Markdown rendering (Copy action),
//!   inline `ActionCard` buttons wired to `action.resolve`, collapsible Tool Calls, Diff summaries,
//!   animated streaming indicator, in-flight `Queue` + `Stop` (with queue bar `Steer`),
//!   and Conversation / Bot Settings (`Switch Engine/Model`, `Rename`, `Archive`, `Delete`).
use super::{
    CardSegment, MobileRoute, MobileSheet, MobileState, MobileTab,
    chrome::{
        MOBILE_BODY, MOBILE_SECTION, disclosure_chevron, empty_state, hairline_divider,
        hairline_list_inset, ios_header_reconnect_item, is_ios, is_mobile_os, mobile_button,
        mobile_field, mobile_footnote, mobile_header_reconnect_indicator, mobile_inline_button,
        mobile_sheet, mobile_title, section_header, tab_scroll_bottom_pad, trigger_haptic,
    },
};
use crate::chats::{
    commands as chat_commands,
    state::{
        self as chat_state, AcpRuntimesState, ThreadMessagesState, bot_acp_pill_label,
        bot_effective_acp_agent, has_available_acp_runtime, is_main_bot, is_main_bot_id,
        is_main_thread_id, strip_host_prefix,
    },
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, AppEvent, BotCommandInfo, ChatContentPart,
    ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThread, ChatThreadSummary,
    ExternalChannelMeta, GLOBAL_PROJECT_ID, MAIN_BOT_ID, OrchestratorConfig, PendingAction,
    PendingActionStatus, RichEmbed, ThreadOwner, is_orchestrator_model_id,
    legacy_agy_orchestrator_preset, next_chat_follow_state,
};
#[cfg(target_arch = "wasm32")]
use canban_types::{ChatCacheMergeOutcome, ChatSyncPlan, MAX_MESSAGES_PER_THREAD};
use canban_ui_kit::{tokens::*, *};
use nsh_base::nav_page;
use nsh_core::{
    Haptic,
    element::{desktop::MenuItem, header::HeaderItem},
    prelude::*,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MobileImageAttachment {
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Returns `true` when any event in `batch` indicates that an open mobile chat
/// thread should refresh its message list (including non-streaming / background
/// Bot replies, completed messages, and in-place message updates).
pub fn should_refresh_chat_on_events(batch: &[AppEvent]) -> bool {
    batch.iter().any(|ev| {
        matches!(
            ev,
            AppEvent::Changed {
                topic: "resync" | "chat",
                ..
            }
        )
    })
}

fn is_global_project(project_id: &str) -> bool {
    let bare = canban_types::unqualified_entity_id(project_id.trim());
    canban_types::is_global_project_id(bare) || bare == "__global__"
}

#[cfg(not(target_arch = "wasm32"))]
fn pick_mobile_images(ui: Ui, attached_images: Signal<Vec<MobileImageAttachment>>) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use nsh_core::file_dialog::OpenDialog;
    const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
    ui.spawn(async move {
        let result = pick_paths(
            OpenDialog::files()
                .multiple(true)
                .title("Attach images")
                .button_label("Attach"),
        )
        .await;
        match result {
            Ok(Some(paths)) => {
                let mut added = Vec::new();
                for path in paths {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "image.png".to_owned());
                    let Ok(data) = std::fs::read(&path) else {
                        continue;
                    };
                    if data.len() > MAX_IMAGE_BYTES {
                        let _ = ui
                            .operation_error
                            .try_set(format!("{name} exceeds 8 MiB image limit"));
                        continue;
                    }
                    let mime = nsh_core::platform::clipboard::Image::sniff(&data)
                        .map(|img| img.mime.to_owned())
                        .or_else(|| {
                            let ext = path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(str::to_ascii_lowercase)?;
                            match ext.as_str() {
                                "png" => Some("image/png".to_owned()),
                                "jpg" | "jpeg" => Some("image/jpeg".to_owned()),
                                "gif" => Some("image/gif".to_owned()),
                                "webp" => Some("image/webp".to_owned()),
                                _ => None,
                            }
                        });
                    let Some(mime_type) = mime else {
                        continue;
                    };
                    added.push(MobileImageAttachment {
                        name,
                        mime_type,
                        data_base64: STANDARD.encode(&data),
                    });
                }
                if !added.is_empty()
                    && let Some(mut list) = attached_images.try_get()
                {
                    list.extend(added);
                    let _ = attached_images.try_set(list);
                }
            }
            Ok(None) => {}
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        }
    });
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedMobileMessage {
    id: u64,
    text: String,
    images: Vec<MobileImageAttachment>,
}

fn format_bot_title(name: &str, is_main: bool) -> String {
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

fn format_plain_preview(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    for line in raw.lines() {
        let mut s = line.trim();
        if s.is_empty() {
            continue;
        }
        // Strip leading markdown block markers (headings `# `, quotes `> `, list bullets).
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
        // Strip inline markdown links `[label](url)` -> `label` (preserving standalone `[Image: ...]`)
        // and emphasis/code punctuation.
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

fn conversation_matches_query(
    row: &ConversationRow,
    extra_scope: Option<&str>,
    query: &str,
) -> bool {
    if query.is_empty() {
        return true;
    }
    let mut fields = vec![row.title.clone(), row.group_label.clone()];
    if let Some(scope) = extra_scope
        && !scope.is_empty()
    {
        fields.push(scope.to_owned());
    }
    if let Some(preview) = &row.preview {
        fields.push(preview.clone());
    }
    canban_ui_kit::search::score(&fields, query).is_some()
}

fn status_pill(label_text: impl Into<SharedString>, tone: Tone) -> View {
    let (bg, fg) = tone_colors(tone);
    view()
        .px_1p5()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .flex_shrink_0()
        .child(
            text(label_text.into())
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        )
}

fn compact_age(now_ms: u64, ts: u64) -> String {
    crate::components::activity::compact_duration(now_ms.saturating_sub(ts))
}

enum MarkdownSegment {
    Prose(String),
    CodeBlock { lang: String, code: String },
}

fn split_markdown_fences(source: &str) -> Vec<MarkdownSegment> {
    let mut segments = Vec::new();
    let mut prose_lines: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let mut fence_lang = String::new();
    let mut code_lines: Vec<&str> = Vec::new();

    for line in source.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                if !prose_lines.is_empty() {
                    let prose = prose_lines.join("\n");
                    if !prose.trim().is_empty() {
                        segments.push(MarkdownSegment::Prose(prose));
                    }
                    prose_lines.clear();
                }
                in_fence = true;
                fence_lang = rest.trim().to_owned();
                code_lines.clear();
            } else {
                segments.push(MarkdownSegment::CodeBlock {
                    lang: std::mem::take(&mut fence_lang),
                    code: code_lines.join("\n"),
                });
                code_lines.clear();
                in_fence = false;
            }
        } else if in_fence {
            code_lines.push(line);
        } else {
            prose_lines.push(line);
        }
    }

    if in_fence {
        segments.push(MarkdownSegment::CodeBlock {
            lang: fence_lang,
            code: code_lines.join("\n"),
        });
    } else if !prose_lines.is_empty() {
        let prose = prose_lines.join("\n");
        if !prose.trim().is_empty() {
            segments.push(MarkdownSegment::Prose(prose));
        }
    }

    segments
}

fn render_mobile_markdown(ui: Ui, source: &str) -> View {
    let mut container = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .app_class("canban-chat-prose")
        .gap_2();
    for segment in split_markdown_fences(source) {
        match segment {
            MarkdownSegment::Prose(prose) => {
                container = container.child(
                    canban_ui_kit::markdown::reader(move || prose.clone())
                        .text_size(px(MOBILE_BODY))
                        .on_link_press(move |e: &nsh_base::TextViewLinkPressEvent| {
                            crate::links::open_mobile_chat_link(ui, &e.url)
                        }),
                );
            }
            MarkdownSegment::CodeBlock { lang, code } => {
                let lang_label = if lang.trim().is_empty() {
                    "code".to_owned()
                } else {
                    lang.trim().to_owned()
                };
                let copy_code = code.clone();
                let block = view()
                    .w_full()
                    .min_w(px(0.))
                    .rounded(px(8.))
                    .bg(SURFACE)
                    .overflow_hidden()
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .pl_3()
                            .pr_1()
                            .border_b_1()
                            .border_color(BORDER)
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                text(lang_label)
                                    .font_family(MONO_FONT)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED)
                                    .truncate()
                                    .min_w(px(0.))
                                    .flex_1(),
                            )
                            .child(
                                press_target()
                                    .w(px(44.))
                                    .h(px(44.))
                                    .flex_shrink_0()
                                    .rounded(px(8.))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.bg(INSET).opacity(0.72))
                                    .accessibility_label(Some(SharedString::from("Copy code")))
                                    .child(icon_tinted(Icon::Copy, MUTED).w(px(15.)).h(px(15.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        drop(set_clipboard_text(&copy_code));
                                        ui.notify("Copied");
                                    }),
                            ),
                    )
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .px_3()
                            .py_2p5()
                            .child(
                                text(code)
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.5))
                                    .text_color(TEXT),
                            ),
                    );
                container = container.child(block);
            }
        }
    }
    container
}

/// Clean flat preview block ready to be wired directly into `ChatContentPart::Image`.
pub(crate) fn render_image_preview(name: &str, mime_type: &str, data_base64: &str) -> View {
    let display_name = if name.trim().is_empty() {
        "image".to_owned()
    } else {
        name.trim().to_owned()
    };
    let approx_kb = (data_base64.len() * 3 / 4).div_ceil(1024);
    let meta = if approx_kb > 0 {
        format!("{mime_type} · {approx_kb} KB")
    } else {
        mime_type.to_owned()
    };
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2p5()
        .py_1p5()
        .border_l(px(2.))
        .border_color(ACCENT)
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
                .child(icon_tinted(Icon::Paperclip, ACCENT).w(px(14.)).h(px(14.)))
                .child(
                    text(display_name)
                        .text_size(px(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(TEXT)
                        .truncate(),
                ),
        )
        .child(mobile_footnote(meta))
}

fn normalize_inline_text(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn streaming_phase_label(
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
        let active_subagent = msg.parts.iter().rev().find_map(|part| match part {
            ChatContentPart::Subagent { role, status, .. }
                if !crate::chats::state::is_subagent_terminal(status) =>
            {
                let name = normalize_inline_text(role);
                Some(if name.is_empty() {
                    "Running subagent…".to_owned()
                } else {
                    format!("Running {name}…")
                })
            }
            _ => None,
        });
        match msg.parts.last() {
            Some(ChatContentPart::Subagent { role, status, .. })
                if !crate::chats::state::is_subagent_terminal(status) =>
            {
                let name = normalize_inline_text(role);
                return if name.is_empty() {
                    "Running subagent…".to_owned()
                } else {
                    format!("Running {name}…")
                };
            }
            Some(ChatContentPart::ToolCall { name, .. }) => {
                let normalized = normalize_inline_text(name);
                if !normalized.is_empty() {
                    return format!("Running {normalized}…");
                }
            }
            Some(ChatContentPart::Thinking { .. }) => {
                return active_subagent.unwrap_or_else(|| "Thinking…".to_owned());
            }
            Some(ChatContentPart::Text { text }) if !text.trim().is_empty() => {
                return "Writing…".to_owned();
            }
            _ => {
                if let Some(phase) = active_subagent {
                    return phase;
                }
            }
        }
    }
    "Thinking…".to_owned()
}

fn pulsing_dots() -> View {
    let dot = |opacity: f32| {
        view()
            .w(px(6.))
            .h(px(6.))
            .rounded_full()
            .bg(ACCENT)
            .opacity(opacity)
            .animate_pulse()
    };
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .child(dot(1.0))
        .child(dot(0.65))
        .child(dot(0.35))
}

fn chat_thread_loading_skeleton() -> View {
    let bar = |width_pct: f32, height: f32| {
        view()
            .w(Percentage(width_pct))
            .h(px(height))
            .rounded(px(6.))
            .bg(INSET)
    };
    let assistant_block_one = view()
        .w_full()
        .gap_2()
        .animate_pulse()
        .child(view().w(px(68.)).h(px(12.)).rounded_full().bg(INSET))
        .child(bar(0.88, 14.))
        .child(bar(0.64, 14.));
    let user_block = view()
        .w_full()
        .flex_row()
        .justify_end()
        .animate_pulse()
        .child(
            view()
                .w(Percentage(0.62))
                .h(px(44.))
                .rounded(px(12.))
                .bg(INSET),
        );
    let assistant_block_two = view()
        .w_full()
        .gap_2()
        .animate_pulse()
        .child(view().w(px(76.)).h(px(12.)).rounded_full().bg(INSET))
        .child(bar(0.92, 14.))
        .child(bar(0.76, 14.))
        .child(bar(0.48, 14.));

    view()
        .w_full()
        .py_1()
        .gap_5()
        .child(assistant_block_one)
        .child(user_block)
        .child(assistant_block_two)
}

fn images_json(images: &[MobileImageAttachment]) -> Vec<Value> {
    images
        .iter()
        .map(|img| {
            json!({
                "name": img.name,
                "mime_type": img.mime_type,
                "data_base64": img.data_base64,
            })
        })
        .collect()
}

/// Total actionable badge count for the mobile `Chats` tab, aligned with desktop (`needs_you.max(unread)`).
pub(crate) fn badge_count(ui: Ui) -> usize {
    let hosts = ui.hosts.get();
    ui.snapshot.with(|s| {
        let operating_host = chat_state::operating_host_id(&hosts, s);
        let needs_you = chat_state::needs_you_count_for_host(s, &operating_host);
        let unread = chat_state::visible_chats_unread_count_for_host(s, &operating_host);
        needs_you.max(unread)
    })
}

#[derive(Clone, PartialEq)]
struct ConversationRow {
    thread_id: String,
    title: String,
    group_label: String,
    preview: Option<String>,
    last_message_at: u64,
    created_at: u64,
    unread: u64,
    needs_you: usize,
    active_state: Option<AcpSessionState>,
}

#[derive(Clone, PartialEq)]
struct ConversationGroup {
    project_id: String,
    label: String,
    heading: String,
    is_general: bool,
    creating: bool,
    conversations: Vec<ConversationRow>,
}

type MachineChatSection = chat_state::MachineChatGroup<ConversationGroup, ConversationGroup>;

#[derive(Clone, PartialEq)]
struct ChatsListModel {
    has_acp_runtime: bool,
    installed_acp_count: usize,
    show_onboarding: bool,
    search_active: bool,
    bots: Vec<super::bots::BotListRow>,
    machines: Vec<MachineChatSection>,
    archived_conversations: Vec<ConversationRow>,
}

fn thread_conversation_project_id(thread: &ChatThreadSummary) -> Option<&str> {
    if let Some(sid) = thread
        .scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(sid);
    }
    match &thread.owner {
        ThreadOwner::Resource(r) => r
            .scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        ThreadOwner::Bot { .. } => None,
    }
}

fn build_chats_list_model(ui: Ui) -> ChatsListModel {
    let profiles = ui.runtimes.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    let installed_acp_count = runtimes.runtimes.iter().filter(|r| r.installed).count();
    let query = ui.chats.bot_search.get().trim().to_owned();
    let search_active = !query.is_empty();
    let hosts = ui.hosts.get();
    let creating_scopes = chat_state::creating_conversation_scopes(ui);
    ui.snapshot.with(|s| {
        let operating_host = chat_state::operating_host_id(&hosts, s);
        let bots = super::bots::build_bots_list(s, &runtimes, &operating_host, &query);

        let mut general_by_host: BTreeMap<String, Vec<ConversationRow>> = BTreeMap::new();
        let mut by_project: BTreeMap<String, Vec<ConversationRow>> = BTreeMap::new();
        let mut archived_conversations: Vec<ConversationRow> = Vec::new();

        for thread in s.chat_threads.iter() {
            if !thread.owner.is_conversation() {
                continue;
            }
            let thread_host = s.host_of(&thread.id);
            let raw_pid = thread_conversation_project_id(thread);
            let matched_project = raw_pid
                .filter(|pid| !is_global_project(pid))
                .and_then(|pid| {
                    s.projects.iter().find(|p| {
                        p.id == pid
                            || (s.host_of(&p.id) == thread_host
                                && strip_host_prefix(&p.id) == strip_host_prefix(pid))
                    })
                });
            let group_label = matched_project.map(|p| p.name.clone()).unwrap_or_else(|| {
                if thread.archived {
                    chat_state::general_display_name(s, thread_host)
                } else {
                    "General".to_owned()
                }
            });
            let title = if thread.title.trim().is_empty() {
                "New conversation".to_owned()
            } else {
                thread.title.clone()
            };
            let active_state = s
                .acp_sessions
                .iter()
                .find(|a| a.thread_id == thread.id && a.state.is_active())
                .map(|a| a.state)
                .or(thread.active_acp_state);
            let needs_you = s
                .pending_actions
                .iter()
                .filter(|a| a.status.is_open() && a.thread_id == thread.id)
                .count();
            let row = ConversationRow {
                thread_id: thread.id.clone(),
                title,
                group_label,
                preview: thread.last_preview.clone(),
                last_message_at: thread.last_message_at,
                created_at: thread.created_at,
                unread: thread.unread_count,
                needs_you,
                active_state,
            };
            if thread.archived {
                archived_conversations.push(row);
            } else if let Some(proj) = matched_project {
                by_project.entry(proj.id.clone()).or_default().push(row);
            } else {
                general_by_host
                    .entry(thread_host.to_owned())
                    .or_default()
                    .push(row);
            }
        }

        let sort_convs = |list: &mut Vec<ConversationRow>| {
            list.sort_by(|a, b| {
                b.last_message_at
                    .cmp(&a.last_message_at)
                    .then_with(|| b.created_at.cmp(&a.created_at))
                    .then_with(|| a.thread_id.cmp(&b.thread_id))
            });
        };

        for list in general_by_host.values_mut() {
            sort_convs(list);
        }
        for list in by_project.values_mut() {
            sort_convs(list);
        }
        sort_convs(&mut archived_conversations);

        let mut extra_host_ids: Vec<String> = general_by_host.keys().cloned().collect();
        for scope in &creating_scopes {
            if is_global_project(scope)
                && let Some((host, _)) = canban_types::split_qualified_host_id(scope)
                && !host.trim().is_empty()
            {
                extra_host_ids.push(host.trim().to_owned());
            }
        }

        let machines = chat_state::group_chat_machines(
            s,
            &hosts,
            extra_host_ids,
            |host_id, machine_name| {
                let scope_id = chat_state::general_scope_for_host(host_id);
                let mut convs = general_by_host.remove(host_id).unwrap_or_default();
                let creating = creating_scopes.contains(&scope_id);
                if search_active {
                    convs.retain(|row| conversation_matches_query(row, Some(machine_name), &query));
                    if convs.is_empty() && !creating {
                        return None;
                    }
                }
                Some(ConversationGroup {
                    project_id: scope_id,
                    label: "General".to_owned(),
                    heading: "General".to_owned(),
                    is_general: true,
                    creating,
                    conversations: convs,
                })
            },
            |project, machine_name| {
                let mut convs = by_project.remove(&project.id).unwrap_or_default();
                let creating = creating_scopes.contains(&project.id);
                if search_active {
                    convs.retain(|row| conversation_matches_query(row, Some(machine_name), &query));
                    if convs.is_empty() && !creating {
                        return None;
                    }
                }
                Some(ConversationGroup {
                    project_id: project.id.clone(),
                    label: project.name.clone(),
                    heading: project.name.clone(),
                    is_general: false,
                    creating,
                    conversations: convs,
                })
            },
        );

        let show_onboarding = !has_acp_runtime;

        ChatsListModel {
            has_acp_runtime,
            installed_acp_count,
            show_onboarding,
            search_active,
            bots,
            machines,
            archived_conversations,
        }
    })
}

fn onboarding_checklist(m: &ChatsListModel, state: MobileState) -> View {
    let acp_status = if m.has_acp_runtime {
        format!("{} installed", m.installed_acp_count.max(1))
    } else {
        "None detected".to_owned()
    };

    let row =
        view()
            .w_full()
            .min_h(px(54.))
            .px_4()
            .py_2p5()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                view()
                    .flex_1()
                    .min_w(px(0.))
                    .gap_0p5()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(view().w(px(7.)).h(px(7.)).rounded_full().bg(
                                if m.has_acp_runtime {
                                    SUCCESS
                                } else {
                                    ATTENTION
                                },
                            ))
                            .child(mobile_title("ACP Runtime").truncate()),
                    )
                    .child(mobile_footnote(acp_status).truncate()),
            )
            .child(mobile_inline_button(
                "ACP Runtimes",
                if m.has_acp_runtime {
                    Variant::Quiet
                } else {
                    Variant::Primary
                },
                move |_| {
                    trigger_haptic(Haptic::Selection);
                    state.select_tab(MobileTab::Settings);
                },
            ))
            .into_element();

    view()
        .w_full()
        .gap_1()
        .child(view().px_3().child(section_header("SETUP", None)))
        .child(hairline_divider())
        .child(hairline_list_inset(vec![row], 16.0))
        .child(hairline_divider())
}

fn remote_host_for_entity(ui: Ui, entity_id: &str) -> Option<String> {
    if let Some((host, _)) = canban_types::split_qualified_host_id(entity_id) {
        return (host != "local" && !host.is_empty()).then(|| host.to_owned());
    }
    ui.snapshot.with_untracked(|s| {
        let host = s.host_of(entity_id);
        (host != "local" && !host.is_empty()).then(|| host.to_owned())
    })
}

fn seed_empty_thread_cache(ui: Ui, thread_id: &str) {
    ui.chats.threads.update(|map| {
        map.entry(thread_id.to_owned())
            .or_insert_with(|| ThreadMessagesState {
                messages: Vec::new(),
                loading: false,
                initialized: true,
                highwater_sequence: 0,
                error: String::new(),
            });
    });
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::init_chat_cache();
        crate::backend_web::store_chat_full_page(thread_id, Vec::new());
    }
}

fn create_and_open_conversation(ui: Ui, state: MobileState, project_id: String) {
    let scope_key = chat_state::resolve_conversation_scope(ui, &project_id);
    if chat_state::is_creating_conversation_untracked(ui, &scope_key) {
        return;
    }
    let target_host = chat_state::conversation_scope_host(ui, &scope_key);
    let is_general = is_global_project(&scope_key);
    let rpc_project_id = if is_general {
        GLOBAL_PROJECT_ID.to_owned()
    } else {
        scope_key.clone()
    };
    trigger_haptic(Haptic::Selection);
    if !ui.has_rpc_dispatcher() {
        let now_ms = ui.now_ms();
        let conv_id = ui.chats.next_request_key("conv", now_ms);
        let thread_id = format!("thread:{conv_id}");
        let summary = ChatThreadSummary {
            id: thread_id.clone(),
            owner: ThreadOwner::conversation(conv_id, rpc_project_id.clone()),
            scope_id: Some(rpc_project_id),
            bot_id: Some(MAIN_BOT_ID.to_owned()),
            title: "New conversation".to_owned(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now_ms,
            last_sequence: 0,
            last_read_sequence: 0,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            created_at: now_ms,
        };
        ui.snapshot.update(|s| {
            if !target_host.is_empty() {
                s.entity_hosts
                    .insert(thread_id.clone(), target_host.clone());
            }
            s.chat_threads.push(summary);
        });
        seed_empty_thread_cache(ui, &thread_id);
        state.open_tab_route(MobileTab::Chats, MobileRoute::Chat { thread_id });
        return;
    }

    if !chat_state::start_creating_conversation(ui, &scope_key) {
        return;
    }

    let mut params = json!({ "project_id": rpc_project_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }

    dispatch_complete_concurrent(ui, "chat.thread.create", params, move |res| {
        chat_state::finish_creating_conversation(ui, &scope_key);
        match res {
            Ok(val) => {
                let offline_queued = val["offline_queued"] == true;
                let created_thread =
                    serde_json::from_value::<ChatThread>(val["thread"].clone()).ok();
                let raw_tid_opt = created_thread
                    .as_ref()
                    .map(|t| t.id.as_str())
                    .or_else(|| val["thread"]["id"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(raw_tid) = raw_tid_opt {
                    let tid = raw_tid.to_owned();
                    if let Some(th) = created_thread
                        && let Some(mut snap) = ui.snapshot.try_get()
                    {
                        let mut changed = false;
                        if !target_host.is_empty() && !snap.entity_hosts.contains_key(&tid) {
                            snap.entity_hosts.insert(tid.clone(), target_host.clone());
                            changed = true;
                        }
                        if !snap.chat_threads.iter().any(|t| t.id == tid) {
                            snap.chat_threads.push(ChatThreadSummary {
                                id: tid.clone(),
                                owner: th.owner,
                                scope_id: th.scope_id,
                                bot_id: th.bot_id,
                                title: th.title,
                                acp_agent: th.acp_agent,
                                acp_model: th.acp_model,
                                reasoning_effort: th.reasoning_effort,
                                orchestrator: th.orchestrator,
                                pinned: th.pinned,
                                last_message_at: th.last_message_at,
                                last_sequence: th.last_sequence,
                                last_read_sequence: 0,
                                unread_count: 0,
                                has_unread_error: false,
                                last_error: None,
                                last_preview: None,
                                active_acp_state: None,
                                active_orchestration: None,
                                archived: th.archived,
                                external_channel: th.external_channel,
                                created_at: th.created_at,
                            });
                            changed = true;
                        }
                        if changed {
                            let _ = ui.snapshot.try_set(snap);
                        }
                    }
                    seed_empty_thread_cache(ui, &tid);
                    state.open_tab_route(MobileTab::Chats, MobileRoute::Chat { thread_id: tid });
                } else if offline_queued {
                    if ui.toast.with_untracked(String::is_empty) {
                        ui.notify("Queued for reconnect");
                    }
                } else {
                    let _ = ui
                        .operation_error
                        .try_set("Failed to create conversation: missing thread ID".to_owned());
                }
            }
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        }
    });
}

fn creating_conversation_row() -> AnyElement {
    view()
        .w_full()
        .min_h(px(48.))
        .py_2()
        .pl_8()
        .pr_4()
        .flex_row()
        .items_center()
        .gap_2p5()
        .opacity(0.75)
        .child(loading_spinner(15., ACCENT))
        .child(
            text("Creating…")
                .text_size(px(14.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(MUTED)
                .truncate()
                .flex_1()
                .min_w(px(0.)),
        )
        .into_element()
}

fn conversation_row(row: ConversationRow, now_ms: u64, state: MobileState) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_active = row.active_state.is_some_and(|st| st.is_active());
    let preview_text = row
        .preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 72))
        .filter(|s| !s.is_empty());
    let ts = if row.last_message_at > 0 {
        row.last_message_at
    } else {
        row.created_at
    };
    let age_text = (ts > 0).then(|| compact_age(now_ms, ts));

    let secondary_row: Option<AnyElement> = preview_text.map(|preview| {
        view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .min_w(px(0.))
            .child(
                view()
                    .w(px(2.))
                    .h(px(11.))
                    .rounded_full()
                    .bg(BORDER)
                    .flex_shrink_0(),
            )
            .child(
                text(preview)
                    .text_size(px(12.))
                    .text_color(MUTED)
                    .opacity(0.78)
                    .truncate()
                    .flex_1()
                    .min_w(px(0.)),
            )
            .into_element()
    });

    press_target()
        .w_full()
        .min_h(px(48.))
        .py_2()
        .pl_8()
        .pr_4()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .active(|s| s.bg(INSET).opacity(0.72))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .gap_0p5()
                .child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .children(is_active.then(|| super::chrome::mobile_live_dot(ACCENT)))
                        .child(
                            text(row.title)
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .children(
                            age_text.map(|age| mobile_footnote(age).tabular_nums().flex_shrink_0()),
                        ),
                )
                .children(secondary_row),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .children((row.needs_you > 0).then(|| {
                    view().px_2().py_0p5().rounded_full().bg(ACCENT_FILL).child(
                        text(format!("Needs You {}", row.needs_you))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ON_ACCENT)
                            .tabular_nums(),
                    )
                }))
                .children((row.needs_you == 0 && row.unread > 0).then(|| {
                    view().px_1p5().py_0p5().rounded_full().bg(INSET).child(
                        text(row.unread.to_string())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT)
                            .tabular_nums(),
                    )
                }))
                .child(icon_tinted(Icon::Forward, MUTED).w(px(14.)).h(px(14.))),
        )
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.push_chat(tid.clone());
        })
        .into_element()
}

fn acp_runtime_picker_list(
    ui: Ui,
    state: MobileState,
    selected_agent: Signal<String>,
    on_select: Option<Rc<dyn Fn(String)>>,
    on_open_settings: Option<Rc<dyn Fn()>>,
) -> View {
    let runtimes = computed(move || {
        let st = ui.chats.acp_runtimes.get();
        if st.runtimes.is_empty() {
            AcpRuntimesState::fallback_preview().runtimes
        } else {
            st.runtimes
        }
    });
    view().w_full().gap_1().child(dynamic(move || {
        let entries = runtimes.get();
        let current = selected_agent.get();
        let rows: Vec<AnyElement> = entries
            .into_iter()
            .map(|rt| {
                let rid = rt.id.clone();
                let is_sel = current.eq_ignore_ascii_case(&rid);
                let icon_kind = crate::runtimes::agent_icon(&rt.id);
                let title = if rt.name.trim().is_empty() {
                    rt.id.clone()
                } else {
                    rt.name.clone()
                };
                let detail = if rt.installed {
                    rt.binary.clone()
                } else {
                    format!("{} · Missing", rt.binary)
                };
                let on_select = on_select.clone();
                press_target()
                    .w_full()
                    .min_h(px(52.))
                    .py_2()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .active(|s| s.bg(INSET).opacity(0.72))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2p5()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                icon_tinted(
                                    icon_kind,
                                    if is_sel {
                                        ACCENT
                                    } else if rt.installed {
                                        TEXT
                                    } else {
                                        MUTED
                                    },
                                )
                                .w(px(17.))
                                .h(px(17.))
                                .flex_shrink_0(),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .gap_0p5()
                                    .child(
                                        text(title)
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if is_sel { ACCENT } else { TEXT })
                                            .truncate(),
                                    )
                                    .child(mobile_footnote(detail).truncate()),
                            ),
                    )
                    .children(
                        is_sel.then(|| icon_tinted(Icon::Check, ACCENT).w(px(16.)).h(px(16.))),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if selected_agent.with_untracked(|cur| cur.eq_ignore_ascii_case(&rid)) {
                            return;
                        }
                        selected_agent.set(rid.clone());
                        if let Some(cb) = &on_select {
                            cb(rid.clone());
                        }
                    })
                    .into_element()
            })
            .collect();

        let open_settings_cb = on_open_settings.clone();
        let manage_row = press_target()
            .w_full()
            .min_h(px(44.))
            .py_1p5()
            .flex_row()
            .items_center()
            .justify_between()
            .active(|s| s.opacity(0.72))
            .child(
                text("ACP Runtimes…")
                    .text_size(px(13.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ACCENT),
            )
            .child(icon_tinted(Icon::Forward, ACCENT).w(px(13.)).h(px(13.)))
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                if let Some(cb) = &open_settings_cb {
                    cb();
                }
                state.select_tab(MobileTab::Settings);
            });

        view()
            .w_full()
            .child(hairline_divider())
            .child(hairline_list_inset(rows, 0.0))
            .child(hairline_divider())
            .child(manage_row)
            .into_element()
    }))
}

fn restore_archived_conversation(ui: Ui, thread_id: String) {
    trigger_haptic(Haptic::Selection);
    if !ui.has_rpc_dispatcher() {
        let tid = thread_id.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
                t.archived = false;
            }
        });
        ui.notify("Conversation unarchived");
        return;
    }
    if ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let op_id = ui.begin_in_flight(
        thread_id.clone(),
        InFlightMutationKind::ThreadArchive { archived: false },
    );
    let mut params = json!({ "thread_id": thread_id, "archived": false });
    if let Some(host) = remote_host_for_entity(ui, &thread_id) {
        params["host_id"] = json!(host);
    }
    dispatch_complete(ui, "chat.thread.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Conversation unarchived");
        }
        Err(err) => {
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to unarchive conversation: {err}")),
            );
        }
    });
}

fn archived_conversation_row(
    ui: Ui,
    row: ConversationRow,
    now_ms: u64,
    state: MobileState,
    open: Signal<bool>,
) -> AnyElement {
    let tid_open = row.thread_id.clone();
    let tid_restore = row.thread_id.clone();
    let tid_dis = row.thread_id.clone();
    let preview_text = row
        .preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 72))
        .filter(|s| !s.is_empty());
    let ts = if row.last_message_at > 0 {
        row.last_message_at
    } else {
        row.created_at
    };
    let age_text = (ts > 0).then(|| compact_age(now_ms, ts));
    let meta = match age_text {
        Some(age) => format!("{} · {age}", row.group_label),
        None => row.group_label,
    };
    let a11y_title = row.title.clone();

    view()
        .w_full()
        .min_w(px(0.))
        .min_h(px(56.))
        .py_2()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2p5()
        .child(
            press_target()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(44.))
                .overflow_hidden()
                .justify_center()
                .gap_0p5()
                .active(|s| s.opacity(0.72))
                .accessibility_label(Some(SharedString::from(a11y_title)))
                .child(mobile_title(row.title).truncate().min_w(px(0.)))
                .child(
                    mobile_footnote(meta)
                        .tabular_nums()
                        .truncate()
                        .min_w(px(0.)),
                )
                .children(preview_text.map(|preview| {
                    text(preview)
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .opacity(0.78)
                        .truncate()
                        .min_w(px(0.))
                }))
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    let _ = open.try_set(false);
                    state.push_chat(tid_open.clone());
                }),
        )
        .child(
            mobile_inline_button("Restore", Variant::Secondary, move |_| {
                restore_archived_conversation(ui, tid_restore.clone());
            })
            .flex_shrink_0()
            .disabled(move || ui.is_entity_pending(&tid_dis)),
        )
        .into_element()
}

fn archived_conversations_sheet_body(
    ui: Ui,
    state: MobileState,
    model: Memo<ChatsListModel>,
    search: Signal<String>,
    open: Signal<bool>,
) -> impl IntoElement {
    let search_bar = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            mobile_field(search, "Search archived conversations…")
                .flex_1()
                .min_w(px(0.))
                .return_key_type(ReturnKeyType::Search),
        )
        .child(when(
            move || !search.with(String::is_empty),
            move || {
                press_target()
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(8.))
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .active(|s| s.opacity(0.72))
                    .accessibility_label(Some(SharedString::from("Clear search")))
                    .child(icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        search.set(String::new());
                    })
            },
        ));

    view()
        .w_full()
        .min_w(px(0.))
        .gap_3()
        .child(search_bar)
        .child(dynamic(move || {
            let m = model.get();
            let now_ms = ui.now_ms();
            let query = search.get();
            let q = query.trim();

            if m.archived_conversations.is_empty() {
                return empty_state(
                    Icon::Archive,
                    Tone::Neutral,
                    "No archived conversations",
                    "",
                    None,
                )
                .into_element();
            }

            let rows: Vec<AnyElement> = m
                .archived_conversations
                .into_iter()
                .filter(|row| conversation_matches_query(row, None, q))
                .map(|row| archived_conversation_row(ui, row, now_ms, state, open))
                .collect();

            if rows.is_empty() {
                return empty_state(
                    Icon::Search,
                    Tone::Neutral,
                    "No matching conversations",
                    "",
                    None,
                )
                .into_element();
            }

            view()
                .w_full()
                .min_w(px(0.))
                .child(hairline_divider())
                .child(hairline_list_inset(rows, 0.0))
                .child(hairline_divider())
                .into_element()
        }))
}

fn archived_conversations_entry_row(
    count: usize,
    archived_open: Signal<bool>,
    archived_search: Signal<String>,
) -> View {
    let row = press_target()
        .w_full()
        .min_w(px(0.))
        .min_h(px(48.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .active(|s| s.bg(INSET).opacity(0.72))
        .accessibility_label(Some(SharedString::from(format!(
            "Archived conversations, {count}"
        ))))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2p5()
                .flex_1()
                .min_w(px(0.))
                .child(
                    icon_tinted(Icon::Archive, MUTED)
                        .w(px(16.))
                        .h(px(16.))
                        .flex_shrink_0(),
                )
                .child(mobile_title("Archived").truncate().min_w(px(0.))),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .child(
                    view().px_1p5().py_0p5().rounded_full().bg(INSET).child(
                        text(count.to_string())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED)
                            .tabular_nums(),
                    ),
                )
                .child(disclosure_chevron()),
        )
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            archived_search.set(String::new());
            archived_open.set(true);
        });

    view()
        .w_full()
        .min_w(px(0.))
        .child(hairline_divider())
        .child(row)
        .child(hairline_divider())
}

/// Root `Chats` tab screen.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let model = computed(move || build_chats_list_model(ui));
    let archived_open = signal(false);
    let archived_search = signal(String::new());

    let list_view = scroll()
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(
            view()
                .w_full()
                .pt_2()
                .pb(px(tab_scroll_bottom_pad()))
                .gap_5()
                .child(
                    view().w_full().px_4().child(
                        view()
                            .w_full()
                            .min_h(px(44.))
                            .pl_3()
                            .pr_1()
                            .rounded(px(12.))
                            .bg(INSET)
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                icon_tinted(Icon::Search, MUTED)
                                    .w(px(16.))
                                    .h(px(16.))
                                    .flex_shrink_0(),
                            )
                            .child(
                                nsh_base::input()
                                    .value(move || ui.chats.bot_search.get())
                                    .on_change(move |v: &str| ui.chats.bot_search.set(v.to_owned()))
                                    .placeholder("Search chats…")
                                    .return_key_type(ReturnKeyType::Search)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .min_h(px(44.))
                                    .py_0()
                                    .text_size(px(MOBILE_BODY))
                                    .text_color(TEXT),
                            )
                            .child(when(
                                move || !ui.chats.bot_search.with(String::is_empty),
                                move || {
                                    press_target()
                                        .w(px(44.))
                                        .h(px(44.))
                                        .rounded(px(8.))
                                        .items_center()
                                        .justify_center()
                                        .flex_shrink_0()
                                        .active(|s| s.opacity(0.72))
                                        .accessibility_label(Some(SharedString::from(
                                            "Clear search",
                                        )))
                                        .child(
                                            icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)),
                                        )
                                        .on_press(move |_: &()| {
                                            trigger_haptic(Haptic::Selection);
                                            ui.chats.bot_search.set(String::new());
                                        })
                                },
                            )),
                    ),
                )
                .child(dynamic(move || {
                    let m = model.get();
                    let now_ms = ui.now_ms();
                    let mut col = view().w_full().gap_5();

                    if m.show_onboarding && !m.search_active {
                        col = col.child(onboarding_checklist(&m, state));
                    }

                    let has_machine_convs = m.machines.iter().any(|mach| {
                        mach.general
                            .as_ref()
                            .is_some_and(|g| !g.conversations.is_empty() || g.creating)
                            || mach
                                .projects
                                .iter()
                                .any(|p| !p.conversations.is_empty() || p.creating)
                    });
                    let archived_count = m.archived_conversations.len();

                    if m.search_active && m.bots.is_empty() && !has_machine_convs {
                        col = col.child(empty_state(
                            Icon::Search,
                            Tone::Neutral,
                            "No matching chats",
                            "",
                            None,
                        ));
                        if archived_count > 0 {
                            col = col.child(archived_conversations_entry_row(
                                archived_count,
                                archived_open,
                                archived_search,
                            ));
                        }
                        return col.into_element();
                    }

                    if !m.bots.is_empty() || !m.search_active {
                        col =
                            col.child(super::bots::render_bots_section(ui, state, m.bots, now_ms));
                    }

                    for machine in m.machines {
                        let machine_name = machine.machine_name.clone();
                        let mut mach_col = view().w_full().min_w(px(0.)).gap_2();
                        let is_reconnecting = matches!(
                            machine.offline_connection,
                            Some(
                                canban_types::HostConnectionState::Connecting
                                    | canban_types::HostConnectionState::Reconnecting { .. }
                            )
                        );
                        let can_retry = machine.offline
                            && !is_reconnecting
                            && !matches!(
                                machine.offline_connection,
                                Some(canban_types::HostConnectionState::KeyMismatch { .. })
                            )
                            && !machine
                                .offline_connection
                                .as_ref()
                                .is_some_and(chat_state::is_disabled_host_connection);
                        let offline_host_id = machine.host_id.clone();
                        let offline_conn = machine.offline_connection.clone();
                        let offline_retry_at = machine.next_retry_at;
                        let machine_header = view()
                            .w_full()
                            .min_w(px(0.))
                            .px_4()
                            .pt_1()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .min_w(px(0.))
                                    .flex_1()
                                    .child(
                                        view()
                                            .w(px(7.))
                                            .h(px(7.))
                                            .rounded_full()
                                            .bg(if !machine.offline {
                                                SUCCESS
                                            } else if is_reconnecting {
                                                ACCENT
                                            } else {
                                                MUTED
                                            })
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text(machine.machine_name.to_uppercase())
                                            .text_size(px(MOBILE_SECTION))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .letter_spacing(px(0.6))
                                            .text_color(MUTED)
                                            .truncate()
                                            .min_w(px(0.)),
                                    ),
                            )
                            .children(machine.offline.then(move || {
                                let conn = offline_conn.unwrap_or_else(|| {
                                    canban_types::HostConnectionState::Offline {
                                        error: String::new(),
                                        cached_at: None,
                                    }
                                });
                                let live_text = crate::hosts::live_offline_status_text(
                                    ui,
                                    conn,
                                    offline_retry_at,
                                );
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .flex_shrink_0()
                                    .child(status(
                                        live_text,
                                        if is_reconnecting {
                                            Tone::Info
                                        } else {
                                            Tone::Neutral
                                        },
                                    ))
                                    .children(can_retry.then(move || {
                                        let hid = offline_host_id.clone();
                                        press_target()
                                            .px_2p5()
                                            .min_h(px(44.))
                                            .min_w(px(44.))
                                            .rounded(px(6.))
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .active(|s| s.opacity(0.72))
                                            .accessibility_label(Some(SharedString::from(
                                                "Retry now",
                                            )))
                                            .child(
                                                text("Retry")
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(ACCENT),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                crate::hosts::reconnect_host(ui, Some(hid.clone()));
                                            })
                                    }))
                            }));
                        mach_col = mach_col.child(machine_header);

                        let mut projects_col = view().w_full().min_w(px(0.)).gap_3();
                        for group in machine.general.into_iter().chain(machine.projects) {
                            let pid = group.project_id.clone();
                            let group_creating = group.creating;
                            let a11y_label = if group.is_general {
                                if group_creating {
                                    chat_state::general_creating_button_label(&machine_name, false)
                                } else {
                                    chat_state::general_create_button_label(&machine_name)
                                }
                            } else if group_creating {
                                format!("Creating {} conversation", group.label)
                            } else {
                                format!("New {} conversation", group.label)
                            };
                            let new_conv_btn = press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded(px(8.))
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .disabled(group_creating)
                                .disabled_style(|s| s.opacity(0.4))
                                .accessibility_label(Some(SharedString::from(a11y_label)))
                                .child(if group_creating {
                                    loading_spinner(15., ACCENT).into_element()
                                } else {
                                    icon_tinted(Icon::Plus, ACCENT)
                                        .w(px(18.))
                                        .h(px(18.))
                                        .into_element()
                                })
                                .on_press(move |_: &()| {
                                    create_and_open_conversation(ui, state, pid.clone());
                                });

                            let group_icon = if group.is_general {
                                Icon::MessageSquare
                            } else {
                                Icon::Folder
                            };
                            let proj_header = view()
                                .w_full()
                                .min_w(px(0.))
                                .min_h(px(44.))
                                .pl_4()
                                .pr_2()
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
                                            icon_tinted(group_icon, MUTED)
                                                .w(px(15.))
                                                .h(px(15.))
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            text(group.heading)
                                                .text_size(px(15.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(TEXT)
                                                .truncate()
                                                .min_w(px(0.))
                                                .flex_1(),
                                        ),
                                )
                                .child(new_conv_btn);

                            if group_creating || !group.conversations.is_empty() {
                                let mut rows: Vec<AnyElement> = Vec::with_capacity(
                                    group.conversations.len() + usize::from(group_creating),
                                );
                                if group_creating {
                                    rows.push(creating_conversation_row());
                                }
                                rows.extend(
                                    group
                                        .conversations
                                        .into_iter()
                                        .map(|row| conversation_row(row, now_ms, state)),
                                );
                                projects_col = projects_col.child(
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .child(proj_header)
                                        .child(hairline_list_inset(rows, 32.0)),
                                );
                            } else {
                                projects_col = projects_col
                                    .child(view().w_full().min_w(px(0.)).child(proj_header));
                            }
                        }

                        mach_col = mach_col.child(projects_col).child(hairline_divider());
                        col = col.child(mach_col);
                    }

                    if archived_count > 0 {
                        col = col.child(archived_conversations_entry_row(
                            archived_count,
                            archived_open,
                            archived_search,
                        ));
                    }

                    col.into_element()
                })),
        );

    view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(list_view)
        .child(dynamic(move || {
            if archived_open.get() {
                let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                    let _ = archived_open.try_set(false);
                });
                mobile_sheet(
                    "Archived Conversations".to_owned(),
                    false,
                    close_cb,
                    archived_conversations_sheet_body(
                        ui,
                        state,
                        model,
                        archived_search,
                        archived_open,
                    ),
                )
                .into_element()
            } else {
                view().hidden().into_element()
            }
        }))
}

#[derive(Clone, PartialEq)]
struct ChatThreadViewModel {
    thread_id: String,
    bot_id: Option<String>,
    bot_acp_agent: String,
    bot_model: Option<String>,
    reasoning_effort: Option<String>,
    orchestrator: Option<OrchestratorConfig>,
    bot_enabled: bool,
    title: String,
    subtitle: Option<String>,
    acp_label: String,
    has_acp_runtime: bool,
    supports_image: bool,
    is_main: bool,
    is_conversation: bool,
    is_task_thread: bool,
    scope_id: Option<String>,
    card_id: Option<String>,
    last_sequence: u64,
    active_acp_state: Option<AcpSessionState>,
    open_actions: Vec<PendingAction>,
    shell_terminal_id: Option<String>,
    bot_names: BTreeMap<String, (String, bool)>,
    external_channel: Option<ExternalChannelMeta>,
}

fn format_external_trigger_label(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "always" => "Always",
        _ => "Mention only",
    }
}

fn external_channel_header_lines(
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

fn format_thread_acp_label(
    agent: &str,
    model: Option<&str>,
    orchestrator: Option<&OrchestratorConfig>,
    runtimes: &AcpRuntimesState,
) -> String {
    let caps = runtimes
        .runtime(agent)
        .and_then(|r| r.capabilities.as_ref());
    let eff_model = model.map(str::trim).filter(|s| !s.is_empty()).or_else(|| {
        caps.and_then(|c| c.current_model_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    if super::bots::runtime_supports_orchestrator(runtimes, agent)
        && eff_model.is_some_and(is_orchestrator_model_id)
    {
        return format!(
            "{agent} · {}",
            OrchestratorConfig::format_summary(orchestrator)
        );
    }
    match eff_model {
        Some(m) => format!("{agent} · {m}"),
        None => agent.to_owned(),
    }
}

fn build_thread_view_model(ui: Ui, thread_id: &str) -> ChatThreadViewModel {
    let profiles = ui.runtimes.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    ui.snapshot.with(|s| {
        let thread = s.chat_threads.iter().find(|t| t.id == thread_id);
        let card_id = chat_state::card_id_for_thread(s, thread_id);
        let is_task_thread = card_id.is_some();
        let is_conversation = !is_task_thread
            && (thread.is_some_and(|t| t.owner.is_conversation())
                || strip_host_prefix(thread_id).starts_with("thread:conv-"));
        let is_thread_configurable = is_conversation || is_task_thread;
        let owner_bot_id = thread.and_then(|t| match &t.owner {
            ThreadOwner::Bot { bot_id } => Some(bot_id.as_str()),
            _ => None,
        });
        let thread_bot_id = thread
            .and_then(|t| t.external_channel.as_ref().map(|e| e.bound_bot_id.as_str()))
            .or_else(|| thread.and_then(|t| t.bot_id.as_deref()))
            .or(owner_bot_id);
        let bot = thread_bot_id
            .and_then(|bid| {
                s.bots
                    .iter()
                    .find(|b| b.id == bid || strip_host_prefix(&b.id) == strip_host_prefix(bid))
            })
            .or_else(|| {
                if is_main_thread_id(thread_id) || is_conversation {
                    s.bots.iter().find(|b| is_main_bot(b))
                } else {
                    None
                }
            });
        let is_main = !is_conversation
            && !is_task_thread
            && (is_main_thread_id(thread_id) || bot.is_some_and(is_main_bot));
        let scope_id = thread
            .and_then(|t| thread_conversation_project_id(t).map(str::to_owned))
            .or_else(|| thread.and_then(|t| t.scope_id.clone()))
            .or_else(|| chat_state::card_for_thread(s, thread_id).map(|c| c.project_id.clone()))
            .or_else(|| bot.and_then(|b| b.scope_id.clone()));
        let subtitle = if is_conversation {
            let thread_host = s.host_of(thread_id);
            let label = match scope_id.as_deref() {
                None => chat_state::general_display_name(s, thread_host),
                Some(pid) if is_global_project(pid) => {
                    chat_state::general_display_name(s, thread_host)
                }
                Some(pid) => s
                    .projects
                    .iter()
                    .find(|p| {
                        p.id == pid
                            || (s.host_of(&p.id) == thread_host
                                && strip_host_prefix(&p.id) == strip_host_prefix(pid))
                    })
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| chat_state::general_display_name(s, thread_host)),
            };
            Some(label)
        } else {
            None
        };
        let title = if let Some(card) = chat_state::card_for_thread(s, thread_id) {
            if !card.title.trim().is_empty() {
                card.title.clone()
            } else {
                format!("Task #{}", card.number)
            }
        } else if is_conversation {
            thread
                .map(|t| t.title.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "New conversation".to_owned())
        } else if is_main {
            let raw = bot
                .map(|b| b.name.clone())
                .or_else(|| thread.map(|t| t.title.clone()))
                .unwrap_or_default();
            format_bot_title(&raw, true)
        } else {
            thread
                .map(|t| t.title.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "Chat".to_owned())
        };
        let fallback_agent = bot
            .map(|b| bot_effective_acp_agent(b, &runtimes))
            .unwrap_or_else(|| {
                if runtimes.default_acp_agent.trim().is_empty() {
                    "agy".to_owned()
                } else {
                    runtimes.default_acp_agent.clone()
                }
            });
        let bot_acp_agent = if is_thread_configurable {
            thread
                .and_then(|t| t.acp_agent.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or(fallback_agent)
        } else {
            fallback_agent
        };
        let bot_model = if is_thread_configurable {
            thread
                .and_then(|t| t.acp_model.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    if thread.is_some_and(|t| {
                        t.acp_agent
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|s| !s.is_empty())
                    }) {
                        None
                    } else {
                        bot.and_then(|b| b.model.clone())
                    }
                })
        } else {
            bot.and_then(|b| b.model.clone())
        };
        let reasoning_effort = if is_thread_configurable {
            thread
                .and_then(|t| t.reasoning_effort.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        } else {
            bot.and_then(|b| b.reasoning_effort.clone())
        };
        let orchestrator = {
            let bot_orch = bot.and_then(|b| b.orchestrator.clone());
            let merged = if is_thread_configurable {
                match (thread.and_then(|t| t.orchestrator.clone()), bot_orch) {
                    (Some(t_orch), Some(b_orch)) => Some(t_orch.merge_fallback(&b_orch)),
                    (Some(t_orch), None) => Some(t_orch.normalized()),
                    (None, Some(b_orch)) => Some(b_orch.normalized()),
                    (None, None) => None,
                }
            } else {
                bot_orch.map(|b| b.normalized())
            };
            merged.or_else(|| {
                bot_model
                    .as_deref()
                    .and_then(legacy_agy_orchestrator_preset)
            })
        };
        let acp_label = if is_thread_configurable {
            format_thread_acp_label(
                &bot_acp_agent,
                bot_model.as_deref(),
                orchestrator.as_ref(),
                &runtimes,
            )
        } else {
            bot.map(|b| bot_acp_pill_label(b, &runtimes))
                .unwrap_or_else(|| bot_acp_agent.clone())
        };
        let supports_image = match runtimes
            .runtime(&bot_acp_agent)
            .and_then(|r| r.capabilities.as_ref())
        {
            Some(caps) => caps.supports_image,
            None => chat_state::bot_supports_image(&runtimes, bot),
        };
        let bot_enabled = if is_thread_configurable {
            true
        } else {
            bot.map(|b| b.enabled).unwrap_or(true)
        };
        let active_acp_state = s
            .acp_sessions
            .iter()
            .find(|a| a.thread_id == thread_id && a.state.is_active())
            .map(|a| a.state)
            .or_else(|| thread.and_then(|t| t.active_acp_state));

        let hosts = ui.hosts.get();
        let operating_host = chat_state::operating_host_id(&hosts, s);
        let open_actions: Vec<PendingAction> = s
            .pending_actions
            .iter()
            .filter(|a| {
                chat_state::is_visible_pending_action_for_host(s, &operating_host, a)
                    && (is_main
                        || a.thread_id == thread_id
                        || card_id.as_deref().is_some_and(|cid| {
                            a.resource_ref
                                .as_ref()
                                .is_some_and(|r| r.kind == "card" && r.id == cid)
                        }))
            })
            .cloned()
            .collect();

        let shell_terminal_id = s
            .terminals
            .iter()
            .find(|t| {
                if let Some(cid) = card_id.as_deref() {
                    t.origin_card_id.as_deref() == Some(cid)
                } else if let Some(pid) = scope_id.as_deref() {
                    t.origin_card_id.as_deref().is_some_and(|cid| {
                        s.cards.iter().any(|c| c.id == cid && c.project_id == pid)
                    })
                } else {
                    false
                }
            })
            .map(|t| t.id.clone());

        let bot_names = s
            .bots
            .iter()
            .map(|b| (b.id.clone(), (b.name.clone(), is_main_bot(b))))
            .collect();

        let external_channel = thread.and_then(|t| t.external_channel.clone());

        ChatThreadViewModel {
            thread_id: thread_id.to_owned(),
            bot_id: bot
                .map(|b| b.id.clone())
                .or_else(|| thread_bot_id.map(str::to_owned)),
            bot_acp_agent,
            bot_model,
            reasoning_effort,
            orchestrator,
            bot_enabled,
            title,
            subtitle,
            acp_label,
            has_acp_runtime,
            supports_image,
            is_main,
            is_conversation,
            is_task_thread,
            scope_id,
            card_id,
            last_sequence: thread.map(|t| t.last_sequence).unwrap_or(0),
            active_acp_state,
            open_actions,
            shell_terminal_id,
            bot_names,
            external_channel,
        }
    })
}

fn open_thread_settings(
    ui: Ui,
    state: MobileState,
    m: &ChatThreadViewModel,
    bot_settings_open: Signal<bool>,
) {
    chat_state::refresh_acp_runtimes(ui);
    if m.is_conversation || m.is_task_thread {
        bot_settings_open.set(true);
    } else {
        let bid = m
            .external_channel
            .as_ref()
            .map(|ext| ext.bound_bot_id.clone())
            .or_else(|| m.bot_id.clone())
            .unwrap_or_else(|| MAIN_BOT_ID.to_owned());
        state.open_sheet(MobileSheet::BotSettings(bid));
    }
}

fn archive_conversation(ui: Ui, state: MobileState, thread_id: String, open: Signal<bool>) {
    trigger_haptic(Haptic::Selection);
    if !ui.has_rpc_dispatcher() {
        let tid = thread_id.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
                t.archived = true;
            }
        });
        let _ = open.try_set(false);
        ui.notify("Conversation archived");
        state.pop();
        return;
    }
    if ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let op_id = ui.begin_in_flight(
        thread_id.clone(),
        InFlightMutationKind::ThreadArchive { archived: true },
    );
    let _ = open.try_set(false);
    state.pop();
    let mut params = json!({ "thread_id": thread_id, "archived": true });
    if let Some(host) = remote_host_for_entity(ui, &thread_id) {
        params["host_id"] = json!(host);
    }
    dispatch_complete(ui, "chat.thread.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Conversation archived");
        }
        Err(err) => {
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to archive conversation: {err}")),
            );
        }
    });
}

fn thread_settings_sheet_body(
    ui: Ui,
    state: MobileState,
    m: ChatThreadViewModel,
    open: Signal<bool>,
) -> impl IntoElement {
    let (
        initial_model,
        initial_effort,
        init_planner_model,
        init_planner_effort,
        init_worker_model,
        init_worker_effort,
    ) = ui.chats.acp_runtimes.with_untracked(|raw_rt| {
        let rt_state = super::bots::effective_acp_runtimes(raw_rt);
        let (norm_model, norm_effort) = super::bots::normalize_legacy_model_and_effort(
            m.bot_model.as_deref(),
            m.reasoning_effort.as_deref(),
            &rt_state,
            &m.bot_acp_agent,
        );
        let valid_effort = super::bots::validated_effort_for_model(
            &rt_state,
            &m.bot_acp_agent,
            (!norm_model.is_empty()).then_some(norm_model.as_str()),
            norm_effort.as_deref(),
        );
        let (pm, pe_raw) = super::bots::normalize_legacy_model_and_effort(
            m.orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.as_deref()),
            m.orchestrator
                .as_ref()
                .and_then(|o| o.planner_effort.as_deref()),
            &rt_state,
            &m.bot_acp_agent,
        );
        let pe = super::bots::validated_effort_for_model(
            &rt_state,
            &m.bot_acp_agent,
            (!pm.is_empty()).then_some(pm.as_str()),
            pe_raw.as_deref(),
        );
        let (wm, we_raw) = super::bots::normalize_legacy_model_and_effort(
            m.orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.as_deref()),
            m.orchestrator
                .as_ref()
                .and_then(|o| o.worker_effort.as_deref()),
            &rt_state,
            &m.bot_acp_agent,
        );
        let we = super::bots::validated_effort_for_model(
            &rt_state,
            &m.bot_acp_agent,
            (!wm.is_empty()).then_some(wm.as_str()),
            we_raw.as_deref(),
        );
        (norm_model, valid_effort, pm, pe, wm, we)
    });
    let title_sig = signal(m.title.clone());
    let agent_sig = signal(m.bot_acp_agent.clone());
    let model_sig = signal(initial_model);
    let effort_sig: Signal<Option<String>> = signal(initial_effort);
    let planner_model_sig = signal(init_planner_model);
    let planner_effort_sig: Signal<Option<String>> = signal(init_planner_effort);
    let worker_model_sig = signal(init_worker_model);
    let worker_effort_sig: Signal<Option<String>> = signal(init_worker_effort);
    let saving = signal(false);
    let err_sig = signal(String::new());
    let confirm_delete = signal(false);

    let thread_id = m.thread_id.clone();

    let close_all = Rc::new(move || {
        let _ = open.try_set(false);
        let _ = ui.chats.drawer_open.try_set(false);
    });

    let is_task_thread = m.is_task_thread;
    if !m.is_conversation && !is_task_thread {
        return view().into_element();
    }

    let tid_save = thread_id.clone();
    let tid_archive = thread_id.clone();
    let tid_del = thread_id.clone();
    let close_save = close_all.clone();
    let close_for_rt = close_all.clone();
    let close_del = close_all;

    let save_conv = move || {
        let new_title = title_sig.get_untracked().trim().to_owned();
        if (!is_task_thread && new_title.is_empty()) || saving.get_untracked() {
            return;
        }
        let new_agent = agent_sig.get_untracked().trim().to_owned();
        let new_model = model_sig.get_untracked().trim().to_owned();
        let rt_state = ui
            .chats
            .acp_runtimes
            .with_untracked(super::bots::effective_acp_runtimes);
        let new_model_opt = (!new_model.is_empty()).then_some(new_model.as_str());
        let is_orch = super::bots::is_orchestrator_mode(&rt_state, &new_agent, new_model_opt);
        let new_effort = if is_orch {
            None
        } else {
            super::bots::validated_effort_for_model(
                &rt_state,
                &new_agent,
                new_model_opt,
                effort_sig.get_untracked().as_deref(),
            )
        };
        let new_orch = if is_orch {
            super::bots::build_orchestrator_config(
                &rt_state,
                &new_agent,
                &planner_model_sig.get_untracked(),
                planner_effort_sig.get_untracked().as_deref(),
                &worker_model_sig.get_untracked(),
                worker_effort_sig.get_untracked().as_deref(),
            )
        } else {
            None
        };
        trigger_haptic(Haptic::Selection);
        err_sig.set(String::new());

        if !ui.has_rpc_dispatcher() {
            let tid_local = tid_save.clone();
            ui.snapshot.update(|s| {
                if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_local) {
                    t.title = new_title.clone();
                    t.acp_agent = (!new_agent.is_empty()).then_some(new_agent.clone());
                    t.acp_model = (!new_model.is_empty()).then_some(new_model.clone());
                    t.reasoning_effort = new_effort.clone();
                    t.orchestrator = new_orch.clone();
                }
            });
            close_save();
            return;
        }

        if ui.is_entity_pending_untracked(&tid_save) {
            return;
        }
        saving.set(true);
        let op_id = ui.begin_in_flight(
            tid_save.clone(),
            InFlightMutationKind::ThreadRename {
                title: new_title.clone(),
            },
        );
        let mut params = json!({
            "thread_id": tid_save,
            "acp_model": if new_model.is_empty() { Value::Null } else { json!(new_model) },
            "reasoning_effort": match new_effort {
                Some(v) => json!(v),
                None => Value::Null,
            },
            "orchestrator": match new_orch {
                Some(cfg) => serde_json::to_value(&cfg).unwrap_or(Value::Null),
                None => Value::Null,
            },
        });
        if !is_task_thread {
            params["title"] = json!(new_title);
        }
        if !new_agent.is_empty() {
            params["acp_agent"] = json!(new_agent);
        }
        if let Some(host) = remote_host_for_entity(ui, &tid_save) {
            params["host_id"] = json!(host);
        }
        let close_done = close_save.clone();
        dispatch_complete(ui, "chat.thread.update", params, move |res| {
            let _ = saving.try_set(false);
            match res {
                Ok(_) => {
                    ui.finish_in_flight(op_id, true, None);
                    close_done();
                }
                Err(err) => {
                    let _ = err_sig.try_set(err.clone());
                    ui.finish_in_flight(
                        op_id,
                        false,
                        Some(format!("Failed to update conversation: {err}")),
                    );
                }
            }
        });
    };

    view()
        .w_full()
        .min_w(px(0.))
        .gap_4()
        .child(when(
            move || !err_sig.with(String::is_empty),
            move || notice(move || err_sig.get(), Tone::Danger),
        ))
        .child(when(
            move || !is_task_thread,
            move || {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .gap_1p5()
                    .child(section_header("TITLE", None))
                    .child(mobile_field(title_sig, "Conversation title"))
            },
        ))
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(section_header("ENGINE", None))
                .child(acp_runtime_picker_list(
                    ui,
                    state,
                    agent_sig,
                    Some(Rc::new(move |next_agent: String| {
                        model_sig.set(String::new());
                        super::bots::reconcile_effort_signal(ui, &next_agent, "", effort_sig);
                        planner_model_sig.set(String::new());
                        planner_effort_sig.set(None);
                        worker_model_sig.set(String::new());
                        worker_effort_sig.set(None);
                    })),
                    Some(close_for_rt),
                )),
        )
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_1p5()
                .child(section_header("MODEL", None))
                .child(super::bots::searchable_model_dropdown(
                    ui, agent_sig, model_sig, effort_sig, false,
                )),
        )
        .child(super::bots::model_effort_or_orchestrator_section(
            ui,
            agent_sig,
            model_sig,
            effort_sig,
            planner_model_sig,
            planner_effort_sig,
            worker_model_sig,
            worker_effort_sig,
            true,
        ))
        .child(
            mobile_button("Save", Variant::Primary, move |_| save_conv()).disabled(move || {
                saving.get() || (!is_task_thread && title_sig.with(|s| s.trim().is_empty()))
            }),
        )
        .child(when(
            move || !is_task_thread,
            move || {
                let tid_archive = tid_archive.clone();
                let tid_del = tid_del.clone();
                let close_del = close_del.clone();
                view()
                    .w_full()
                    .min_w(px(0.))
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child({
                        let tid_arch_dis = tid_archive.clone();
                        mobile_inline_button("Archive", Variant::Secondary, move |_| {
                            archive_conversation(ui, state, tid_archive.clone(), open);
                        })
                        .disabled(move || saving.get() || ui.is_entity_pending(&tid_arch_dis))
                    })
                    .child(dynamic(move || {
                        if confirm_delete.get() {
                            let tid_d = tid_del.clone();
                            let tid_d_dis = tid_del.clone();
                            let close_d = close_del.clone();
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(mobile_inline_button("Cancel", Variant::Quiet, move |_| {
                                    confirm_delete.set(false)
                                }))
                                .child(
                                    mobile_inline_button(
                                        "Confirm Delete",
                                        Variant::Danger,
                                        move |_| {
                                            if !ui.is_backend_connected() {
                                                let tid_local = tid_d.clone();
                                                ui.snapshot.update(|s| {
                                                    s.chat_threads.retain(|t| t.id != tid_local);
                                                });
                                                close_d();
                                                ui.notify("Conversation deleted");
                                                state.pop();
                                                return;
                                            }
                                            if ui.is_entity_pending_untracked(&tid_d) {
                                                return;
                                            }
                                            let op_id = ui.begin_in_flight(
                                                tid_d.clone(),
                                                InFlightMutationKind::ThreadDelete,
                                            );
                                            close_d();
                                            state.pop();
                                            let mut params = json!({ "thread_id": tid_d });
                                            if let Some(host) = remote_host_for_entity(ui, &tid_d) {
                                                params["host_id"] = json!(host);
                                            }
                                            let tid_done = tid_d.clone();
                                            dispatch_complete(
                                                ui,
                                                "chat.thread.delete",
                                                params,
                                                move |res| match res {
                                                    Ok(_) => {
                                                        if let Some(mut map) =
                                                            ui.chats.threads.try_get()
                                                        {
                                                            map.remove(&tid_done);
                                                            let _ = ui.chats.threads.try_set(map);
                                                        }
                                                        ui.finish_in_flight(op_id, true, None);
                                                        ui.notify("Conversation deleted");
                                                    }
                                                    Err(err) => {
                                                        let _ = err_sig.try_set(err.clone());
                                                        ui.finish_in_flight(
                                                            op_id,
                                                            false,
                                                            Some(format!(
                                                                "Failed to delete conversation: {err}"
                                                            )),
                                                        );
                                                    }
                                                },
                                            );
                                        },
                                    )
                                    .disabled(move || {
                                        saving.get() || ui.is_entity_pending(&tid_d_dis)
                                    }),
                                )
                                .into_element()
                        } else {
                            let tid_del_btn_dis = tid_del.clone();
                            mobile_inline_button("Delete", Variant::Danger, move |_| {
                                confirm_delete.set(true);
                            })
                            .disabled(move || saving.get() || ui.is_entity_pending(&tid_del_btn_dis))
                            .into_element()
                        }
                    }))
            },
        ))
        .into_element()
}

fn handle_workbench_action(
    ui: Ui,
    state: MobileState,
    m: &ChatThreadViewModel,
    action: &str,
    bot_settings_open: Signal<bool>,
) {
    trigger_haptic(Haptic::Selection);
    match action {
        "bot_settings" | "channel_bindings" | "switch_engine" | "rename" | "delete" => {
            open_thread_settings(ui, state, m, bot_settings_open);
        }
        "archive" => {
            if m.is_conversation {
                archive_conversation(ui, state, m.thread_id.clone(), bot_settings_open);
            }
        }
        "board" => {
            if let Some(pid) = m.scope_id.clone().filter(|p| !is_global_project(p)) {
                ui.project.set(pid);
            }
            state.select_tab(MobileTab::Board);
        }
        "diff" => {
            if let Some(cid) = m.card_id.clone() {
                state.push_card(cid, CardSegment::Diff);
            } else if let Some(pid) = m.scope_id.as_deref().filter(|p| !is_global_project(p)) {
                let first_card = ui.snapshot.with_untracked(|s| {
                    s.cards
                        .iter()
                        .find(|c| c.project_id == pid && c.active())
                        .map(|c| c.id.clone())
                });
                if let Some(cid) = first_card {
                    state.push_card(cid, CardSegment::Diff);
                } else {
                    ui.notify("No active Card diff");
                }
            } else {
                ui.notify("No active Card diff");
            }
        }
        "files" => {
            if let Some(cid) = m.card_id.clone() {
                state.push_card(cid, CardSegment::Diff);
            } else if let Some(pid) = m.scope_id.clone().filter(|p| !is_global_project(p)) {
                ui.project.set(pid);
                state.select_tab(MobileTab::Board);
            } else {
                state.open_sheet(MobileSheet::ProjectPicker);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        "shell" => {
            if let Some(tid) = m.shell_terminal_id.clone() {
                state.push_terminal(tid);
            } else if let Some(cid) = m.card_id.clone() {
                state.push_card(cid, CardSegment::Shell);
            } else {
                ui.notify("No active shell session");
            }
        }
        _ => {}
    }
}

/// Reusable mobile Conversation body (ACP engine bar, Needs You strip, streaming feed,
/// `/` slash command & skill picker, and unified Composer) shared by `pushed_page` and
/// `mobile/card.rs` (`CardSegment::Conversation`).
pub(super) fn embedded_thread_view(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    top_slot: Option<AnyElement>,
) -> View {
    let model = computed({
        let tid = thread_id.clone();
        move || build_thread_view_model(ui, &tid)
    });
    let bot_settings_open = signal(false);
    thread_view_inner(ui, state, thread_id, model, bot_settings_open, top_slot)
}

/// Pushed mobile Chat thread page (`MobileRoute::Chat { thread_id }`).
pub fn pushed_page(ui: Ui, state: MobileState, thread_id: String) -> impl IntoElement {
    let model = computed({
        let tid = thread_id.clone();
        move || build_thread_view_model(ui, &tid)
    });
    let initial_drawer_open = if ui.chats.drawer_open.get_untracked() {
        ui.chats.drawer_open.set(false);
        let m_init = model.get_untracked();
        if m_init.is_conversation || m_init.is_task_thread {
            true
        } else {
            open_thread_settings(ui, state, &m_init, signal(false));
            false
        }
    } else {
        false
    };
    let bot_settings_open = signal(initial_drawer_open);
    let body = thread_view_inner(ui, state, thread_id.clone(), model, bot_settings_open, None);
    pushed_page_shell(ui, state, thread_id, model, bot_settings_open, body)
}

fn thread_view_inner(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    model: Memo<ChatThreadViewModel>,
    bot_settings_open: Signal<bool>,
    top_slot: Option<AnyElement>,
) -> View {
    let needs_you_expanded = signal(true);
    #[cfg(target_arch = "wasm32")]
    let initial_msgs = if ui.is_backend_connected() {
        crate::backend_web::cached_chat_messages(&thread_id)
    } else {
        ui.chats.threads.with_untracked(|map| {
            map.get(&thread_id)
                .map(|st| st.messages.clone())
                .unwrap_or_default()
        })
    };
    #[cfg(not(target_arch = "wasm32"))]
    let initial_msgs = {
        chat_state::hydrate_thread_from_cache(ui, &thread_id);
        ui.chats.threads.with_untracked(|map| {
            map.get(&thread_id)
                .map(|st| st.messages.clone())
                .unwrap_or_default()
        })
    };
    let already_initialized_empty = ui.chats.threads.with_untracked(|map| {
        map.get(&thread_id)
            .is_some_and(|st| st.initialized && st.messages.is_empty())
    });
    let initially_hydrated = {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = already_initialized_empty;
            false
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            !initial_msgs.is_empty() || already_initialized_empty
        }
    };
    let messages: Signal<Vec<ChatMessage>> = signal(initial_msgs);
    #[cfg(target_arch = "wasm32")]
    let visible_limit = signal(1_usize);
    #[cfg(not(target_arch = "wasm32"))]
    let visible_limit = signal(10_usize);
    let hydrated = signal(initially_hydrated);
    if !initially_hydrated {
        #[cfg(target_arch = "wasm32")]
        let hydrate_delay_ms = 50_u64;
        #[cfg(not(target_arch = "wasm32"))]
        let hydrate_delay_ms = 16_u64;
        let hydrate_timer = set_timeout(Duration::from_millis(hydrate_delay_ms), move || {
            let _ = hydrated.try_set(true);
        });
        #[cfg(target_arch = "wasm32")]
        let expand_timers = [
            (115_u64, 2_usize),
            (180_u64, 3_usize),
            (245_u64, 4_usize),
            (315_u64, 6_usize),
            (385_u64, 8_usize),
            (455_u64, 10_usize),
        ]
        .map(|(delay_ms, target)| {
            set_timeout(Duration::from_millis(delay_ms), move || {
                if let Some(n) = visible_limit.try_get()
                    && n < target
                {
                    let _ = visible_limit.try_set(target);
                }
            })
        });
        cleanup(move || {
            drop(hydrate_timer);
            #[cfg(target_arch = "wasm32")]
            drop(expand_timers);
        });
    }
    let scroll_ref = element_ref();
    let follow = signal(true);
    let retry_tick = signal(0u64);
    let loading = signal(false);
    let load_error = signal(String::new());
    let draft = signal(String::new());
    let sending = signal(false);
    let attached_images: Signal<Vec<MobileImageAttachment>> = signal(Vec::new());
    let queued: Signal<Vec<QueuedMobileMessage>> = signal(Vec::new());
    let expanded_tools: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let fetch_epoch = stored(0u64);
    let bot_commands: Signal<Vec<BotCommandInfo>> = signal(Vec::new());
    let commands_epoch = stored(0u64);
    let commands_key = stored(Option::<(String, String, String)>::None);
    let commands_event_tick = signal(0u64);
    let last_commands_event_tick = stored(0u64);
    let send_seq = stored(0u64);
    let queue_seq = stored(0u64);
    let last_marked_read: Signal<Option<(String, u64)>> = signal(None);
    let last_scroll_tid = stored(String::new());
    effect(move || {
        let tid = model.with(|m| m.thread_id.clone());
        let msg_len = messages.with(Vec::len);
        #[cfg(target_arch = "wasm32")]
        let pending_len = crate::backend_web::pending_chat_outbox_for_thread(&tid).len();
        #[cfg(not(target_arch = "wasm32"))]
        let pending_len = 0usize;
        let is_hydrated = hydrated.get();
        if last_scroll_tid.replace(tid.clone()) != tid {
            follow.set(true);
        }
        if is_hydrated && (msg_len > 0 || pending_len > 0) && follow.get_untracked() {
            scroll_ref.scroll_to_end(false);
        }
    });
    #[cfg(target_arch = "wasm32")]
    let delta_gap_tick = signal(0u64);
    #[cfg(target_arch = "wasm32")]
    let last_fetch_state =
        stored(Option::<(String, u64, u64, u64, Option<AcpSessionState>, usize)>::None);

    #[cfg(target_arch = "wasm32")]
    let mark_read_timer = stored(None);
    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::init_chat_outbox();
        crate::backend_web::init_chat_cache();
        let (mut delta_rx, delta_sub) = crate::backend_web::subscribe_chat_deltas();
        cleanup(move || {
            drop(delta_sub);
        });
        let tid_delta = thread_id.clone();
        ui.spawn(async move {
            while let Some(first) = delta_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = delta_rx.try_recv() {
                    batch.push(more);
                }
                let mut matching = Vec::new();
                for ev in batch {
                    if ev.thread_id == tid_delta
                        || strip_host_prefix(&ev.thread_id) == strip_host_prefix(&tid_delta)
                    {
                        matching.push(ev.patch);
                    }
                }
                if matching.is_empty() {
                    continue;
                }
                let Some(mut list) = messages.try_get() else {
                    break;
                };
                let mut needs_fallback = false;
                let mut clear_pending_turn = false;
                let mut clear_stop_intent = false;
                for patch in matching {
                    match &patch {
                        canban_types::ChatDeltaPatch::FullMessage { message } => {
                            if message.sender_kind != ChatSenderKind::User {
                                clear_pending_turn = true;
                                if message.status != ChatMessageStatus::Streaming {
                                    clear_stop_intent = true;
                                }
                            }
                        }
                        _ => {
                            clear_pending_turn = true;
                        }
                    }
                    if patch.apply_to(&mut list) {
                        crate::backend_web::apply_cached_chat_delta(&tid_delta, &patch);
                    } else {
                        needs_fallback = true;
                    }
                }
                if !messages.try_set(list) {
                    break;
                }
                if clear_pending_turn {
                    ui.chats.pending_turns.update(|m| {
                        m.remove(&tid_delta);
                    });
                }
                if clear_stop_intent {
                    ui.chats.stopping_threads.update(|s| {
                        s.remove(&tid_delta);
                    });
                    ui.chats.queued_stop_threads.update(|s| {
                        s.remove(&tid_delta);
                    });
                }
                if needs_fallback {
                    let Some(cur) = delta_gap_tick.try_get() else {
                        break;
                    };
                    let _ = delta_gap_tick.try_set(cur.wrapping_add(1));
                }
            }
        });
    }

    let is_streaming = computed(move || {
        let m = model.get();
        let pending_turn = ui
            .chats
            .pending_turns
            .with(|map| map.contains_key(&m.thread_id));
        let acp_active = m.active_acp_state.is_some_and(AcpSessionState::is_active);
        let msg_active = messages.with(|list| {
            list.iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        });
        pending_turn || acp_active || msg_active
    });

    // Seed offline/Gallery preview queue when streaming and `ui.chats.draft` carries a queued sample.
    if !ui.is_backend_connected() && is_streaming.get_untracked() {
        let preview_q = ui.chats.draft.get_untracked();
        if !preview_q.trim().is_empty() {
            let qid = queue_seq.get().wrapping_add(1);
            queue_seq.replace(qid);
            queued.set(vec![QueuedMobileMessage {
                id: qid,
                text: preview_q.trim().to_owned(),
                images: Vec::new(),
            }]);
            ui.chats.draft.set(String::new());
        }
    }

    effect(move || {
        let m = model.get();
        let tid = m.thread_id.clone();
        let seq = m.last_sequence;
        let r_tick = retry_tick.get();
        let seeded_empty = seq == 0
            && r_tick == 0
            && ui.chats.threads.with_untracked(|map| {
                map.get(&tid)
                    .is_some_and(|st| st.initialized && st.messages.is_empty())
            });
        #[cfg(target_arch = "wasm32")]
        let sync_plan = {
            let gap_tick = delta_gap_tick.get();
            let fetch_key = (
                tid.clone(),
                gap_tick,
                r_tick,
                seq,
                m.active_acp_state,
                m.open_actions.len(),
            );
            let prev = last_fetch_state.with(|s| s.clone());
            let open_actions_changed = prev.as_ref().is_some_and(|p| p.5 != m.open_actions.len());
            let gap_tick_changed = prev.as_ref().is_some_and(|p| p.1 != gap_tick);
            let retry_triggered = prev.as_ref().is_some_and(|p| p.2 != r_tick);
            let local_max_seq = messages.with_untracked(|list| {
                list.iter()
                    .filter(|msg| !msg.id.starts_with("optimistic:") && msg.sequence != u64::MAX)
                    .map(|msg| msg.sequence)
                    .max()
                    .unwrap_or(0)
            });
            let key_changed = prev.as_ref() != Some(&fetch_key);
            let seq_behind = seq > local_max_seq;
            if seeded_empty && !gap_tick_changed && !retry_triggered {
                last_fetch_state.replace(Some(fetch_key));
                loading.set(false);
                load_error.set(String::new());
                hydrated.set(true);
                return;
            }
            let plan = crate::backend_web::plan_chat_thread_sync(
                &tid,
                seq,
                open_actions_changed,
                gap_tick_changed || retry_triggered,
            );
            if !key_changed && !seq_behind && matches!(plan, ChatSyncPlan::UpToDate) {
                return;
            }
            last_fetch_state.replace(Some(fetch_key));
            plan
        };
        #[cfg(not(target_arch = "wasm32"))]
        if seeded_empty {
            loading.set(false);
            load_error.set(String::new());
            hydrated.set(true);
            return;
        }

        let ticket = fetch_epoch.get().wrapping_add(1);
        fetch_epoch.replace(ticket);

        if !ui.is_backend_connected() {
            let seeded = ui.chats.threads.with(|map| {
                map.get(&tid)
                    .map(|st| st.messages.clone())
                    .unwrap_or_default()
            });
            if !seeded.is_empty() {
                messages.set(seeded);
            }
            return;
        }

        #[cfg(target_arch = "wasm32")]
        if matches!(sync_plan, ChatSyncPlan::UpToDate) {
            let last_seq = if messages.with_untracked(Vec::is_empty) {
                let cached = crate::backend_web::cached_chat_messages(&tid);
                let cached_last = cached
                    .iter()
                    .filter(|msg| !msg.id.starts_with("optimistic:") && msg.sequence != u64::MAX)
                    .map(|msg| msg.sequence)
                    .max()
                    .unwrap_or(if seq != u64::MAX { seq } else { 0 });
                if !cached.is_empty() {
                    messages.set(cached);
                }
                cached_last
            } else {
                messages.with_untracked(|list| {
                    list.iter()
                        .filter(|msg| {
                            !msg.id.starts_with("optimistic:") && msg.sequence != u64::MAX
                        })
                        .map(|msg| msg.sequence)
                        .max()
                        .unwrap_or(if seq != u64::MAX { seq } else { 0 })
                })
            };
            loading.set(false);
            load_error.set(String::new());
            let already_marked =
                last_marked_read
                    .get_untracked()
                    .is_some_and(|(marked_tid, marked_seq)| {
                        marked_tid == tid && marked_seq >= last_seq
                    });
            if last_seq > 0 && !already_marked {
                let tid_mark = tid.clone();
                let mark_host = remote_host_for_entity(ui, &tid_mark);
                mark_read_timer.replace(Some(set_timeout(Duration::from_millis(250), move || {
                    let still_needed = last_marked_read.try_get().flatten().is_none_or(
                        |(marked_tid, marked_seq)| marked_tid != tid_mark || marked_seq < last_seq,
                    );
                    if !still_needed {
                        return;
                    }
                    if !last_marked_read.try_set(Some((tid_mark.clone(), last_seq))) {
                        return;
                    }
                    let op_id =
                        ui.begin_in_flight(tid_mark.clone(), InFlightMutationKind::ThreadMarkRead);
                    let mut mark_params = json!({ "thread_id": tid_mark, "sequence": last_seq });
                    if let Some(ref h) = mark_host {
                        mark_params["host_id"] = json!(h);
                    }
                    ui.spawn(async move {
                        let res = ui
                            .call_routed_async("chat.mark_read", mark_params, None)
                            .await;
                        match res {
                            Ok(val) => {
                                ui.record_committed_write("chat.mark_read", &val, "");
                                ui.finish_in_flight(op_id, true, None);
                            }
                            Err(_) => ui.finish_in_flight(op_id, false, None),
                        }
                    });
                })));
            }
            return;
        }

        if messages.with_untracked(Vec::is_empty) {
            loading.set(true);
        }
        let remote_host = remote_host_for_entity(ui, &tid);
        ui.spawn(async move {
            #[cfg(target_arch = "wasm32")]
            let res: anyhow::Result<Vec<ChatMessage>> = match sync_plan {
                ChatSyncPlan::Incremental {
                    after_sequence,
                    limit,
                } => {
                    let mut req_params = json!({
                        "thread_id": tid.clone(),
                        "after_sequence": after_sequence,
                        "limit": limit,
                    });
                    if let Some(ref h) = remote_host {
                        req_params["host_id"] = json!(h);
                    }
                    match ui
                        .call_routed_async("chat.messages.list", req_params, None)
                        .await
                    {
                        Ok(val) => {
                            let fetched: Vec<ChatMessage> = val
                                .get("messages")
                                .cloned()
                                .and_then(|v| serde_json::from_value(v).ok())
                                .unwrap_or_default();
                            let (outcome, merged) = crate::backend_web::merge_chat_incremental_page(
                                &tid,
                                after_sequence,
                                fetched,
                            );
                            if matches!(outcome, ChatCacheMergeOutcome::GapDetected) {
                                let mut full_params = json!({
                                    "thread_id": tid.clone(),
                                    "limit": MAX_MESSAGES_PER_THREAD,
                                });
                                if let Some(ref h) = remote_host {
                                    full_params["host_id"] = json!(h);
                                }
                                match ui
                                    .call_routed_async("chat.messages.list", full_params, None)
                                    .await
                                {
                                    Ok(full_val) => {
                                        let full_msgs: Vec<ChatMessage> = full_val
                                            .get("messages")
                                            .cloned()
                                            .and_then(|v| serde_json::from_value(v).ok())
                                            .unwrap_or_default();
                                        crate::backend_web::store_chat_full_page(
                                            &tid,
                                            full_msgs.clone(),
                                        );
                                        Ok(full_msgs)
                                    }
                                    Err(err) => Err(err),
                                }
                            } else {
                                Ok(merged)
                            }
                        }
                        Err(err) => Err(err),
                    }
                }
                ChatSyncPlan::FullPage { limit } => {
                    let mut req_params = json!({ "thread_id": tid.clone(), "limit": limit });
                    if let Some(ref h) = remote_host {
                        req_params["host_id"] = json!(h);
                    }
                    match ui
                        .call_routed_async("chat.messages.list", req_params, None)
                        .await
                    {
                        Ok(val) => {
                            let parsed: Vec<ChatMessage> = val
                                .get("messages")
                                .cloned()
                                .and_then(|v| serde_json::from_value(v).ok())
                                .unwrap_or_default();
                            crate::backend_web::store_chat_full_page(&tid, parsed.clone());
                            Ok(parsed)
                        }
                        Err(err) => Err(err),
                    }
                }
                ChatSyncPlan::UpToDate => Ok(crate::backend_web::cached_chat_messages(&tid)),
            };

            #[cfg(not(target_arch = "wasm32"))]
            let res: anyhow::Result<Vec<ChatMessage>> = {
                let mut req_params = json!({ "thread_id": tid.clone(), "limit": 200 });
                if let Some(ref h) = remote_host {
                    req_params["host_id"] = json!(h);
                }
                ui.call_routed_async("chat.messages.list", req_params, None)
                    .await
                    .map(|val| {
                        val.get("messages")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default()
                    })
            };

            if fetch_epoch.try_with(|v| *v) != Some(ticket) {
                return;
            }
            let _ = loading.try_set(false);
            match res {
                Ok(parsed) => {
                    let last_seq = parsed
                        .iter()
                        .filter(|msg| {
                            !msg.id.starts_with("optimistic:") && msg.sequence != u64::MAX
                        })
                        .map(|msg| msg.sequence)
                        .max()
                        .unwrap_or(if seq != u64::MAX { seq } else { 0 });
                    let pending_turn = ui
                        .chats
                        .pending_turns
                        .with_untracked(|map| map.get(&tid).cloned());
                    let acp_active = ui.snapshot.with_untracked(|s| {
                        s.chat_threads
                            .iter()
                            .find(|t| t.id == tid)
                            .and_then(|t| t.active_acp_state)
                            .is_some_and(AcpSessionState::is_active)
                    });
                    let has_streaming_msg = parsed
                        .iter()
                        .any(|msg| msg.status == ChatMessageStatus::Streaming);
                    let mut clear_pending_turn = false;
                    let mut clear_stop_intent = false;
                    if let Some(ref pending) = pending_turn {
                        let saw_matching_or_newer_assistant = parsed.iter().any(|msg| {
                            if msg.sender_kind == ChatSenderKind::User {
                                return false;
                            }
                            let matches_id = pending
                                .assistant_message_id
                                .as_deref()
                                .is_some_and(|aid| msg.id == aid);
                            let strictly_newer = !msg.id.starts_with("optimistic:")
                                && msg.sequence != u64::MAX
                                && msg.sequence > pending.baseline_sequence;
                            matches_id || strictly_newer
                        });
                        let saw_terminal_assistant = parsed.iter().any(|msg| {
                            if msg.sender_kind == ChatSenderKind::User
                                || msg.status == ChatMessageStatus::Streaming
                            {
                                return false;
                            }
                            let matches_id = pending
                                .assistant_message_id
                                .as_deref()
                                .is_some_and(|aid| msg.id == aid);
                            let strictly_newer = !msg.id.starts_with("optimistic:")
                                && msg.sequence != u64::MAX
                                && msg.sequence > pending.baseline_sequence;
                            matches_id || strictly_newer
                        });
                        let saw_turn_user_msg = parsed.iter().any(|msg| {
                            msg.client_request_key.as_deref() == Some(pending.request_key.as_str())
                        });
                        let idle_after_turn_start = !acp_active
                            && !has_streaming_msg
                            && (pending.assistant_message_id.is_some() || saw_turn_user_msg);
                        if saw_matching_or_newer_assistant || idle_after_turn_start {
                            clear_pending_turn = true;
                        }
                        if saw_terminal_assistant || idle_after_turn_start {
                            clear_stop_intent = true;
                        }
                    } else if !acp_active && !has_streaming_msg {
                        clear_stop_intent = true;
                    }
                    if !messages.try_set(parsed) {
                        return;
                    }
                    if clear_pending_turn {
                        ui.chats.pending_turns.update(|map| {
                            map.remove(&tid);
                        });
                    }
                    if clear_stop_intent {
                        ui.chats.stopping_threads.update(|s| {
                            s.remove(&tid);
                        });
                        ui.chats.queued_stop_threads.update(|s| {
                            s.remove(&tid);
                        });
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    let _ = hydrated.try_set(true);
                    let _ = load_error.try_set(String::new());
                    let already_marked = last_marked_read.try_get().flatten().is_some_and(
                        |(marked_tid, marked_seq)| marked_tid == tid && marked_seq >= last_seq,
                    );
                    if last_seq > 0 && !already_marked {
                        let _ = last_marked_read.try_set(Some((tid.clone(), last_seq)));
                        let op_id =
                            ui.begin_in_flight(tid.clone(), InFlightMutationKind::ThreadMarkRead);
                        let tid_read = tid.clone();
                        let mut mark_params =
                            json!({ "thread_id": tid_read, "sequence": last_seq });
                        if let Some(ref h) = remote_host {
                            mark_params["host_id"] = json!(h);
                        }
                        let res = ui
                            .call_routed_async("chat.mark_read", mark_params, None)
                            .await;
                        match res {
                            Ok(val) => {
                                ui.record_committed_write("chat.mark_read", &val, "");
                                ui.finish_in_flight(op_id, true, None);
                            }
                            Err(_) => ui.finish_in_flight(op_id, false, None),
                        }
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    let has_cached = messages.try_get().is_some_and(|list| !list.is_empty());
                    if !has_cached && !msg.contains("Chat thread not found") {
                        let _ = load_error.try_set(msg);
                    }
                }
            }
        });
    });

    // Listen for `bot_commands` events so mobile slash/skill suggestions update live
    // for Bots, Conversations, and Task Conversations alike.
    if let Some(mut events_rx) = ui.subscribe_backend() {
        ui.spawn(async move {
            while let Some(first) = events_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = events_rx.try_recv() {
                    batch.push(more);
                }
                let Some(cur_tick) = commands_event_tick.try_get() else {
                    break;
                };
                let matched = batch.iter().any(|ev| {
                    matches!(
                        ev.app_event(),
                        Some(AppEvent::Changed {
                            topic: "bot_commands" | "resync",
                            ..
                        })
                    )
                });
                if matched {
                    let _ = commands_event_tick.try_set(cur_tick.wrapping_add(1));
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let app_events: Vec<AppEvent> = batch
                        .iter()
                        .filter_map(|ev| ev.app_event().cloned())
                        .collect();
                    if should_refresh_chat_on_events(&app_events)
                        && let Some(cur_gap) = delta_gap_tick.try_get()
                    {
                        let _ = delta_gap_tick.try_set(cur_gap.wrapping_add(1));
                    }
                }
            }
        });
    }

    // Fetch `acp.commands.list` whenever the active host, effective ACP runtime,
    // or workspace scope (project / card worktree) changes, or on push event.
    effect(move || {
        #[cfg(target_arch = "wasm32")]
        if !hydrated.get() {
            return;
        }
        let m = model.get();
        let (host, scope_key, project_id) = ui.snapshot.with(|s| {
            (
                s.host_of(&m.thread_id).to_owned(),
                chat_state::commands_scope_key_for_thread(s, &m.thread_id),
                chat_state::thread_scope_project_id(s, &m.thread_id),
            )
        });
        let next_key = (!m.bot_acp_agent.trim().is_empty())
            .then(|| (host, m.bot_acp_agent.clone(), scope_key));
        let ev_tick = commands_event_tick.get();
        let prev_key = commands_key.with(|k| k.clone());
        let prev_tick = last_commands_event_tick.get();
        let key_changed = prev_key != next_key;
        let event_bumped = ev_tick != prev_tick;

        if key_changed {
            commands_key.replace(next_key.clone());
        }
        if event_bumped {
            last_commands_event_tick.replace(ev_tick);
        }
        if !key_changed && !event_bumped {
            return;
        }

        let ticket = commands_epoch.get().wrapping_add(1);
        commands_epoch.replace(ticket);

        let Some((_host_id, agent, _scope)) = next_key else {
            bot_commands.set(Vec::new());
            return;
        };
        if key_changed {
            bot_commands.set(Vec::new());
        }
        if !ui.is_backend_connected() {
            return;
        }
        let tid_req = m.thread_id.clone();
        let remote_host = remote_host_for_entity(ui, &tid_req);
        ui.spawn(async move {
            let mut params = json!({
                "acp_agent": agent,
                "thread_id": tid_req,
            });
            if let Some(pid) = project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !canban_types::is_global_project_id(s))
            {
                params["project_id"] = json!(pid);
            }
            if let Some(h) = remote_host {
                params["host_id"] = json!(h);
            }
            let res = ui
                .call_routed_async("acp.commands.list", params, None)
                .await;
            if commands_epoch.try_with(|v| *v) != Some(ticket) {
                return;
            }
            if let Ok(val) = res {
                let parsed = chat_commands::parse_bot_commands_response(&val);
                let _ = bot_commands.try_set(parsed);
            }
        });
    });

    let dispatch_chat = {
        let tid_base = thread_id.clone();
        move |method: &'static str,
              text_val: String,
              images: Vec<MobileImageAttachment>,
              clear_composer: bool| {
            if text_val.trim().is_empty() && images.is_empty() {
                return;
            }
            follow.set(true);
            trigger_haptic(Haptic::Selection);
            let req_num = send_seq.get().wrapping_add(1);
            send_seq.replace(req_num);
            let client_request_key = format!("mob-chat:{tid_base}:{req_num}");

            if !ui.is_backend_connected() {
                let mut parts = Vec::new();
                if !text_val.trim().is_empty() {
                    parts.push(ChatContentPart::Text { text: text_val });
                }
                for img in images {
                    parts.push(ChatContentPart::Image {
                        name: img.name,
                        mime_type: img.mime_type,
                        data_base64: img.data_base64,
                        width: None,
                        height: None,
                    });
                }
                let now_ms = ui.now_ms();
                let local_msg = ChatMessage {
                    id: format!("local-{req_num}"),
                    thread_id: tid_base.clone(),
                    sequence: req_num,
                    client_request_key: Some(client_request_key),
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts,
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                messages.update(|list| list.push(local_msg));
                if clear_composer {
                    draft.set(String::new());
                    attached_images.set(Vec::new());
                }
                return;
            }

            #[cfg(target_arch = "wasm32")]
            if images.is_empty() && matches!(method, "chat.send" | "chat.steer") {
                if let Some(mut s) = ui.chats.cancelled_threads.try_get() {
                    s.remove(&tid_base);
                    let _ = ui.chats.cancelled_threads.try_set(s);
                }
                crate::backend_web::enqueue_chat_send(
                    tid_base.clone(),
                    text_val,
                    method == "chat.steer",
                );
                if clear_composer {
                    let _ = draft.try_set(String::new());
                    let _ = attached_images.try_set(Vec::new());
                }
                return;
            }

            sending.set(true);
            if let Some(mut s) = ui.chats.cancelled_threads.try_get() {
                s.remove(&tid_base);
                let _ = ui.chats.cancelled_threads.try_set(s);
            }
            ui.chats.stopping_threads.update(|s| {
                s.remove(&tid_base);
            });
            ui.chats.queued_stop_threads.update(|s| {
                s.remove(&tid_base);
            });
            let now_ms = ui.now_ms();
            let snap_last_seq = ui.snapshot.with_untracked(|s| {
                s.chat_threads
                    .iter()
                    .find(|t| t.id == tid_base)
                    .map_or(0, |t| t.last_sequence)
            });
            let baseline_sequence = messages
                .with_untracked(|list| {
                    list.iter()
                        .filter(|msg| {
                            !msg.id.starts_with("optimistic:") && msg.sequence != u64::MAX
                        })
                        .map(|msg| msg.sequence)
                        .max()
                        .unwrap_or(0)
                })
                .max(snap_last_seq);
            ui.chats.pending_turns.update(|m| {
                m.insert(
                    tid_base.clone(),
                    chat_state::PendingTurnState {
                        started_at_ms: now_ms,
                        request_key: client_request_key.clone(),
                        assistant_message_id: None,
                        baseline_sequence,
                    },
                );
            });
            let opt_id = format!("optimistic:{client_request_key}");
            let mut opt_parts = Vec::new();
            if !text_val.trim().is_empty() {
                opt_parts.push(ChatContentPart::Text {
                    text: text_val.trim().to_owned(),
                });
            }
            for img in &images {
                opt_parts.push(ChatContentPart::Image {
                    name: img.name.clone(),
                    mime_type: img.mime_type.clone(),
                    data_base64: img.data_base64.clone(),
                    width: None,
                    height: None,
                });
            }
            let opt_msg = ChatMessage {
                id: opt_id.clone(),
                thread_id: tid_base.clone(),
                sequence: u64::MAX,
                client_request_key: Some(client_request_key.clone()),
                sender_kind: ChatSenderKind::User,
                sender_id: "user".to_owned(),
                profile_id: None,
                external_sender: None,
                parts: opt_parts,
                status: ChatMessageStatus::Completed,
                created_at: now_ms,
                updated_at: now_ms,
            };
            messages.update(|list| list.push(opt_msg));
            let saved_text = text_val.clone();
            let saved_images = images.clone();
            if clear_composer {
                let _ = draft.try_set(String::new());
                let _ = attached_images.try_set(Vec::new());
            }
            let mut params = json!({
                "thread_id": tid_base,
                "text": text_val,
                "client_request_key": client_request_key,
            });
            if let Some(host_id) = remote_host_for_entity(ui, &tid_base) {
                params["host_id"] = json!(host_id);
            }
            if !images.is_empty() {
                params["images"] = Value::Array(images_json(&images));
            }
            let opt_id_cb = opt_id;
            let req_key_cb = client_request_key;
            let tid_cb = tid_base.clone();
            dispatch_complete_concurrent(ui, method, params, move |res| {
                let _ = sending.try_set(false);
                match res {
                    Ok(val) => {
                        let offline_queued = val["offline_queued"] == true;
                        if offline_queued {
                            ui.chats.pending_turns.update(|m| {
                                if m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb) {
                                    m.remove(&tid_cb);
                                }
                            });
                            ui.chats.offline_queued_messages.update(|m| {
                                let set = m.entry(tid_cb.clone()).or_default();
                                set.insert(opt_id_cb.clone());
                                set.insert(req_key_cb.clone());
                            });
                            return;
                        }
                        if let Some(mut list) = messages.try_get() {
                            if let Ok(msg) =
                                serde_json::from_value::<ChatMessage>(val["message"].clone())
                            {
                                list.retain(|m| m.id != opt_id_cb);
                                if !list.iter().any(|m| m.id == msg.id) {
                                    list.push(msg);
                                    list.sort_by_key(|m| m.sequence);
                                }
                            }
                            let _ = messages.try_set(list);
                        }
                        let assistant_id = val["assistant_message_id"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        if let Some(aid) = assistant_id {
                            ui.chats.pending_turns.update(|m| {
                                if let Some(pending) = m.get_mut(&tid_cb)
                                    && pending.request_key == req_key_cb
                                {
                                    pending.assistant_message_id = Some(aid);
                                }
                            });
                        } else {
                            ui.chats.pending_turns.update(|m| {
                                if m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb) {
                                    m.remove(&tid_cb);
                                }
                            });
                        }
                    }
                    Err(err) => {
                        ui.chats.pending_turns.update(|m| {
                            if m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb) {
                                m.remove(&tid_cb);
                            }
                        });
                        if let Some(mut list) = messages.try_get() {
                            list.retain(|m| m.id != opt_id_cb);
                            let _ = messages.try_set(list);
                        }
                        if clear_composer {
                            if draft.try_get().is_some_and(|d| d.trim().is_empty()) {
                                let _ = draft.try_set(saved_text);
                            }
                            if !saved_images.is_empty()
                                && attached_images.try_get().is_some_and(|v| v.is_empty())
                            {
                                let _ = attached_images.try_set(saved_images);
                            }
                        }
                        ui.notify_error(format!("Failed to send message: {err}"));
                    }
                }
            });
        }
    };

    // Auto-drain first queued message when streaming finishes naturally (unless cancelled).
    let was_streaming = stored(is_streaming.get_untracked());
    {
        let dispatch_drain = dispatch_chat.clone();
        let tid_drain = thread_id.clone();
        effect(move || {
            let now_streaming = is_streaming.get();
            let prev = was_streaming.replace(now_streaming);
            if prev && !now_streaming {
                let was_cancelled = ui
                    .chats
                    .cancelled_threads
                    .with_untracked(|s| s.contains(&tid_drain));
                if was_cancelled {
                    ui.chats.cancelled_threads.update(|s| {
                        s.remove(&tid_drain);
                    });
                    return;
                }
                let mut next_item: Option<QueuedMobileMessage> = None;
                queued.update(|list| {
                    if !list.is_empty() {
                        next_item = Some(list.remove(0));
                    }
                });
                if let Some(item) = next_item {
                    dispatch_drain("chat.send", item.text, item.images, false);
                }
            }
        });
    }

    let send_or_queue = {
        let dispatch_send = dispatch_chat.clone();
        move || {
            if !model.with_untracked(|m| m.bot_enabled) {
                return;
            }
            let text_val = draft.get_untracked().trim().to_owned();
            let imgs = attached_images.get_untracked();
            if text_val.is_empty() && imgs.is_empty() {
                return;
            }
            if is_streaming.get_untracked() {
                trigger_haptic(Haptic::Selection);
                let qid = queue_seq.get().wrapping_add(1);
                queue_seq.replace(qid);
                queued.update(|list| {
                    list.push(QueuedMobileMessage {
                        id: qid,
                        text: text_val,
                        images: imgs,
                    });
                });
                draft.set(String::new());
                attached_images.set(Vec::new());
            } else if !sending.get_untracked() {
                dispatch_send("chat.send", text_val, imgs, true);
            }
        }
    };

    let steer_now = {
        let dispatch_steer = dispatch_chat.clone();
        move || {
            if sending.get_untracked() {
                return;
            }
            let text_val = draft.get_untracked().trim().to_owned();
            let imgs = attached_images.get_untracked();
            if !text_val.is_empty() || !imgs.is_empty() {
                dispatch_steer("chat.steer", text_val, imgs, true);
                return;
            }
            let items = queued.get_untracked();
            if items.is_empty() {
                return;
            }
            queued.set(Vec::new());
            let combined_text = items
                .iter()
                .map(|item| item.text.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let combined_images: Vec<MobileImageAttachment> =
                items.into_iter().flat_map(|item| item.images).collect();
            dispatch_steer("chat.steer", combined_text, combined_images, false);
        }
    };

    view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(
            view()
                .w_full()
                .flex_shrink_0()
                .px_4()
                .py_1p5()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .flex_row()
                        .child(dynamic(move || {
                            let m = model.get();
                            let ic = crate::runtimes::agent_icon(&m.bot_acp_agent);
                            let (pill_bg, pill_fg) = tone_colors(Tone::Neutral);
                            press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .px_3()
                                .py_2()
                                .rounded_full()
                                .bg(pill_bg)
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(Some(SharedString::from(
                                    "Switch Engine or Model",
                                )))
                                .child(
                                    icon_tinted(ic, pill_fg)
                                        .w(px(14.))
                                        .h(px(14.))
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(m.acp_label)
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pill_fg)
                                        .truncate()
                                        .min_w(px(0.)),
                                )
                                .child(
                                    icon_tinted(Icon::ChevronDown, pill_fg)
                                        .w(px(12.))
                                        .h(px(12.))
                                        .flex_shrink_0(),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let m = model.get_untracked();
                                    open_thread_settings(ui, state, &m, bot_settings_open);
                                })
                                .into_element()
                        })),
                )
                .child(dynamic(move || {
                    let m = model.get();
                    if m.external_channel.is_some() {
                        return view().into_element();
                    }
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .flex_shrink_0()
                        .child(
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded(px(8.))
                                .items_center()
                                .justify_center()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .accessibility_label(Some(SharedString::from("Bot Settings")))
                                .child(icon_tinted(Icon::Settings, MUTED).w(px(18.)).h(px(18.)))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    let m = model.get_untracked();
                                    open_thread_settings(ui, state, &m, bot_settings_open);
                                }),
                        )
                        .into_element()
                })),
        )
        .child(dynamic(move || {
            let m = model.get();
            if m.open_actions.is_empty() {
                return view().into_element();
            }
            let count = m.open_actions.len();
            let expanded = needs_you_expanded.get();
            let mut strip = view()
                .w_full()
                .border_b_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .child(
                    press_target()
                        .w_full()
                        .min_h(px(44.))
                        .px_4()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .active(|s| s.bg(INSET).opacity(0.72))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(view().w(px(7.)).h(px(7.)).rounded_full().bg(ACCENT))
                                .child(
                                    text(format!("Needs You ({count})"))
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .tabular_nums(),
                                ),
                        )
                        .child(
                            icon_tinted(
                                if expanded {
                                    Icon::ChevronDown
                                } else {
                                    Icon::Forward
                                },
                                MUTED,
                            )
                            .w(px(13.))
                            .h(px(13.)),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            needs_you_expanded.update(|v| *v = !*v);
                        }),
                );

            if expanded {
                let rows: Vec<AnyElement> = m
                    .open_actions
                    .iter()
                    .map(|act| render_sticky_needs_you_row(ui, act).into_element())
                    .collect();
                strip = strip
                    .child(hairline_divider())
                    .child(hairline_list_inset(rows, 16.0));
            }
            strip.into_element()
        }))
        .child({
            let msg_env = computed(move || {
                model.with(|m| MessageRenderEnv {
                    bot_id: m.bot_id.clone(),
                    card_id: m.card_id.clone(),
                    bot_names: m.bot_names.clone(),
                    action_map: m
                        .open_actions
                        .iter()
                        .map(|a| (a.id.clone(), a.clone()))
                        .collect(),
                })
            });

            #[cfg(target_arch = "wasm32")]
            let pending_outbox_memo = computed(move || {
                let tid = model.with(|m| m.thread_id.clone());
                let existing_keys: BTreeSet<String> = messages.with(|list| {
                    list.iter()
                        .filter_map(|existing| existing.client_request_key.clone())
                        .collect()
                });
                crate::backend_web::pending_chat_outbox_for_thread(&tid)
                    .into_iter()
                    .filter(|(item, _)| !existing_keys.contains(item.client_request_key.as_str()))
                    .collect::<Vec<_>>()
            });
            #[cfg(not(target_arch = "wasm32"))]
            let pending_outbox_memo = computed(Vec::<(canban_types::QueuedChatSend, bool)>::new);

            scroll()
                .element_ref(&scroll_ref)
                .w_full()
                .flex_1()
                .min_h(px(0.))
                .on_scroll(move |e: &ScrollEvent| {
                    let dist = e.content_size.height.0 - e.offset.y.0 - e.size.height.0;
                    follow.set(next_chat_follow_state(follow.get_untracked(), dist, 48.));
                })
                .child(
                    view()
                        .w_full()
                        .px_4()
                        .py_3()
                        .gap_3()
                        .on_layout(move |_: &Bounds<Points>| {
                            if hydrated.get_untracked() && follow.get_untracked() {
                                scroll_ref.scroll_to_end(false);
                            }
                        })
                        .children(top_slot)
                        .child(when(
                            move || !load_error.with(String::is_empty),
                            move || {
                                let (bg, fg) = tone_colors(Tone::Danger);
                                view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .px_3()
                                    .py_2()
                                    .rounded(px(8.))
                                    .bg(bg)
                                    .flex_row()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        text(move || load_error.get())
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(13.))
                                            .text_color(fg),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                press_target()
                                                    .min_h(px(44.))
                                                    .min_w(px(44.))
                                                    .px_2p5()
                                                    .rounded(px(8.))
                                                    .items_center()
                                                    .justify_center()
                                                    .active(|s| s.opacity(0.72))
                                                    .child(
                                                        text("Retry")
                                                            .text_size(px(13.))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(fg),
                                                    )
                                                    .on_press(move |_: &()| {
                                                        trigger_haptic(Haptic::Selection);
                                                        load_error.set(String::new());
                                                        retry_tick
                                                            .update(|n| *n = n.wrapping_add(1));
                                                    }),
                                            )
                                            .child(when(
                                                move || model.with(|m| m.is_conversation),
                                                move || {
                                                    press_target()
                                                        .min_h(px(44.))
                                                        .min_w(px(44.))
                                                        .px_2p5()
                                                        .rounded(px(8.))
                                                        .items_center()
                                                        .justify_center()
                                                        .active(|s| s.opacity(0.72))
                                                        .child(
                                                            text("Archive")
                                                                .text_size(px(13.))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(fg),
                                                        )
                                                        .on_press(move |_: &()| {
                                                            let tid = model.with_untracked(|m| {
                                                                m.thread_id.clone()
                                                            });
                                                            archive_conversation(
                                                                ui,
                                                                state,
                                                                tid,
                                                                bot_settings_open,
                                                            );
                                                        })
                                                },
                                            )),
                                    )
                            },
                        ))
                        .child(when(
                            move || {
                                (!hydrated.get() || (loading.get() && messages.with(Vec::is_empty)))
                                    && pending_outbox_memo.with(Vec::is_empty)
                            },
                            chat_thread_loading_skeleton,
                        ))
                        .child(when(
                            move || {
                                hydrated.get()
                                    && messages.with(|list| list.len() > visible_limit.get())
                            },
                            move || {
                                press_target()
                                    .w_full()
                                    .min_h(px(44.))
                                    .rounded(px(10.))
                                    .bg(INSET)
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.72))
                                    .child(
                                        text("Load earlier")
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(ACCENT),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        visible_limit.update(|n| *n = n.saturating_add(20));
                                    })
                            },
                        ))
                        .child(each(
                            move || {
                                if !hydrated.get() {
                                    return Vec::new();
                                }
                                let limit = visible_limit.get();
                                messages.with(|list| {
                                    if list.len() > limit {
                                        list[list.len() - limit..].to_vec()
                                    } else {
                                        list.clone()
                                    }
                                })
                            },
                            |msg: &ChatMessage| msg.id.clone(),
                            move |msg_sig, idx_sig| {
                                view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .style_when(move || idx_sig.get() > 0, |s| s.pt_3())
                                    .child(dynamic(move || {
                                        let msg = msg_sig.get();
                                        let env = msg_env.get();
                                        let msg_ctx = MobileMessageCtx {
                                            ui,
                                            state,
                                            now_ms: ui.now_ms(),
                                            expanded_tools,
                                        };
                                        render_mobile_message(msg_ctx, &msg, true, &env)
                                    }))
                            },
                        ))
                        .child(each(
                            move || pending_outbox_memo.get(),
                            |(item, _): &(canban_types::QueuedChatSend, bool)| {
                                item.client_request_key.clone()
                            },
                            move |item_sig, idx_sig| {
                                dynamic(move || {
                                    let (item, in_flight) = item_sig.get();
                                    let is_first =
                                        messages.with(Vec::is_empty) && idx_sig.get() == 0;
                                    let mut row =
                                        view().w_full().min_w(px(0.)).gap_1p5().opacity(0.85);
                                    if !is_first {
                                        row = row.pt_3().border_t_1().border_color(BORDER);
                                    }
                                    let (badge_label, badge_tone) = if in_flight {
                                        ("Sending…", Tone::Info)
                                    } else {
                                        ("Queued", Tone::Neutral)
                                    };
                                    row.child(
                                        view()
                                            .w_full()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                text("You")
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(ACCENT),
                                            )
                                            .child(status_pill(badge_label, badge_tone)),
                                    )
                                    .child(render_mobile_markdown(ui, &item.content))
                                })
                            },
                        ))
                        .child(when(
                            move || {
                                hydrated.get()
                                    && !loading.get()
                                    && messages.with(Vec::is_empty)
                                    && pending_outbox_memo.with(Vec::is_empty)
                                    && msg_env.with(|env| env.action_map.is_empty())
                            },
                            || {
                                empty_state(
                                    Icon::MessageSquare,
                                    Tone::Neutral,
                                    "No messages",
                                    "",
                                    None,
                                )
                            },
                        ))
                        .child(when(
                            move || is_streaming.get(),
                            move || {
                                view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .pt_2()
                                    .border_t_1()
                                    .border_color(BORDER)
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(pulsing_dots())
                                            .child(
                                                text(move || {
                                                    let active_state =
                                                        model.with(|m| m.active_acp_state);
                                                    messages.with(|msgs| {
                                                        streaming_phase_label(active_state, msgs)
                                                    })
                                                })
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(ACCENT)
                                                .flex_1()
                                                .min_w(px(0.))
                                                .truncate(),
                                            ),
                                    )
                                    .child(mobile_inline_button(
                                        "Cancel",
                                        Variant::Quiet,
                                        move |_| {
                                            let tid_cancel =
                                                model.with_untracked(|m| m.thread_id.clone());
                                            chat_state::cancel_streaming(ui, tid_cancel);
                                        },
                                    ))
                            },
                        )),
                )
        })
        .child(dynamic({
            let steer_bar = steer_now.clone();
            move || {
                let items = queued.get();
                if items.is_empty() {
                    return view().into_element();
                }
                let count = items.len();
                let preview = items
                    .first()
                    .map(|q| {
                        if !q.text.trim().is_empty() {
                            q.text.clone()
                        } else {
                            format!("{} image(s)", q.images.len())
                        }
                    })
                    .unwrap_or_default();
                let first_id = items.first().map(|q| q.id).unwrap_or(0);
                let steer_btn = steer_bar.clone();
                crate::components::composer::mobile_queue_bar(
                    status_pill(format!("Queued ({count})"), Tone::Info),
                    preview,
                    move || sending.get(),
                    move |_| {
                        steer_btn();
                    },
                    move |_| {
                        trigger_haptic(Haptic::Selection);
                        queued.update(|list| list.retain(|q| q.id != first_id));
                    },
                )
                .into_element()
            }
        }))
        .child(dynamic(move || {
            let imgs = attached_images.get();
            if imgs.is_empty() {
                return view().into_element();
            }
            let mut row = view()
                .w_full()
                .px_3()
                .py_1p5()
                .border_t_1()
                .border_color(BORDER)
                .bg(BACKGROUND)
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5();
            for (idx, img) in imgs.into_iter().enumerate() {
                let chip_name = if img.name.trim().is_empty() {
                    "image".to_owned()
                } else {
                    img.name
                };
                row = row.child(
                    view()
                        .min_h(px(44.))
                        .pl_3()
                        .pr_0()
                        .rounded_full()
                        .bg(SURFACE)
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(icon_tinted(Icon::Paperclip, ACCENT).w(px(13.)).h(px(13.)))
                        .child(
                            text(chip_name)
                                .text_size(px(12.5))
                                .text_color(TEXT)
                                .truncate(),
                        )
                        .child(
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(Some(SharedString::from("Remove image")))
                                .child(icon_tinted(Icon::Close, MUTED).w(px(13.)).h(px(13.)))
                                .on_press(move |_: &()| {
                                    attached_images.update(|list| {
                                        if idx < list.len() {
                                            list.remove(idx);
                                        }
                                    });
                                }),
                        ),
                );
            }
            row.into_element()
        }))
        .child(dynamic(move || {
            let m = model.get();
            if !m.bot_enabled || !m.has_acp_runtime {
                return view().into_element();
            }
            let text_val = draft.get();
            let Some(trigger) = chat_commands::detect_slash_trigger(&text_val, None) else {
                return view().into_element();
            };
            let matches: Vec<BotCommandInfo> = bot_commands.with(|cmds| {
                chat_commands::filter_commands(
                    cmds,
                    &trigger.query,
                    chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                )
                .into_iter()
                .cloned()
                .collect()
            });
            if matches.is_empty() {
                return view().into_element();
            }
            let mut list = view().w_full().gap_0();
            for (idx, cmd) in matches.into_iter().enumerate() {
                let cmd_name = cmd.name.clone();
                let is_project_skill = chat_commands::is_project_skill(&cmd);
                let is_skill = cmd.kind.as_deref() == Some("skill");
                let hint = cmd
                    .input_hint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let mut row = press_target()
                    .w_full()
                    .min_h(px(44.))
                    .px_3()
                    .py_2()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .active(|s| s.bg(INSET).opacity(0.72))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        let cur = draft.get_untracked();
                        if let Some(active_trigger) =
                            chat_commands::detect_slash_trigger(&cur, None)
                        {
                            let updated = chat_commands::apply_slash_completion(
                                &cur,
                                &active_trigger,
                                &cmd_name,
                            );
                            draft.set(updated);
                        }
                    });
                if idx > 0 {
                    row = row.border_t_1().border_color(BORDER);
                }
                row = row.child(
                    text(format!("/{}", cmd.name))
                        .font_family(MONO_FONT)
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .flex_shrink_0(),
                );
                if let Some(h) = hint {
                    row = row.child(
                        text(h)
                            .font_family(MONO_FONT)
                            .text_size(px(12.))
                            .text_color(MUTED)
                            .flex_shrink_0(),
                    );
                }
                if is_skill {
                    row = row.child(
                        view()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(INSET)
                            .flex_shrink_0()
                            .child(
                                text(if is_project_skill {
                                    "project skill"
                                } else {
                                    "skill"
                                })
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED),
                            ),
                    );
                }
                if !cmd.description.trim().is_empty() {
                    row = row.child(
                        text(cmd.description)
                            .text_size(px(12.5))
                            .text_color(MUTED)
                            .truncate()
                            .min_w(px(0.))
                            .flex_1(),
                    );
                }
                list = list.child(row);
            }
            view()
                .w_full()
                .border_t_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .child(scroll().w_full().max_h(px(220.)).child(list))
                .into_element()
        }))
        .child({
            let send_submit = send_or_queue.clone();
            let tid_for_stop = thread_id.clone();
            let composer_mode = computed(move || {
                let m = model.get();
                (m.bot_enabled, m.has_acp_runtime, m.supports_image, m.bot_id)
            });
            dynamic(move || {
                let (bot_enabled, has_acp, supports_image, bot_id) = composer_mode.get();
                let bottom_pad = move || {
                    if is_mobile_os() {
                        px(keyboard_height().0.max(safe_area().bottom.0).max(10.0))
                    } else {
                        px(10.0)
                    }
                };

                if !bot_enabled {
                    let bid = bot_id.unwrap_or_else(|| MAIN_BOT_ID.to_owned());
                    return view()
                        .w_full()
                        .px_4()
                        .pt_2p5()
                        .pb(bottom_pad)
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(status_pill("Disabled", Tone::Neutral))
                        .child(
                            mobile_inline_button("Enable", Variant::Primary, move |_| {
                                trigger_haptic(Haptic::Selection);
                                chat_state::enable_bot(ui, bid.clone());
                            })
                            .disabled(move || ui.is_method_pending("bot.update")),
                        )
                        .into_element();
                }

                if !has_acp {
                    return view()
                        .w_full()
                        .px_4()
                        .pt_2p5()
                        .pb(bottom_pad)
                        .border_t_1()
                        .border_color(BORDER)
                        .bg(BACKGROUND)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(mobile_footnote("No ACP Runtime detected"))
                        .child(mobile_inline_button(
                            "ACP Runtimes",
                            Variant::Primary,
                            move |_| {
                                trigger_haptic(Haptic::Selection);
                                state.select_tab(MobileTab::Settings);
                            },
                        ))
                        .into_element();
                }

                let send_btn = send_submit.clone();
                let send_enter = send_submit.clone();
                let send_mod_enter = send_submit.clone();
                let composer_focused = signal(false);
                effect(move || {
                    if !composer_focused.get() {
                        return;
                    }
                    let send = send_mod_enter.clone();
                    on_key_with(
                        "mod+enter",
                        KeyOptions {
                            when: nsh_core::keymap::When::Always,
                            over_focused: nsh_core::keymap::OverFocused::Always,
                            ..Default::default()
                        },
                        move |_| send(),
                    );
                });
                let tid_cancel = tid_for_stop.clone();
                #[cfg(not(target_arch = "wasm32"))]
                let attach_btn = supports_image.then(|| {
                    press_target()
                        .w(px(44.))
                        .h(px(44.))
                        .rounded_full()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .active(|s| s.bg(INSET).opacity(0.72))
                        .accessibility_label(Some(SharedString::from("Attach images")))
                        .child(icon_tinted(Icon::Paperclip, MUTED).w(px(18.)).h(px(18.)))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            pick_mobile_images(ui, attached_images);
                        })
                });
                #[cfg(target_arch = "wasm32")]
                let attach_btn: Option<View> = None;
                view()
                    .app_class("canban-mobile-bottom-safe")
                    .label("Chat composer")
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pt_2()
                    .pb(bottom_pad)
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(BACKGROUND)
                    .flex_row()
                    .items_end()
                    .gap_2()
                    .children(attach_btn)
                    .child(
                        crate::components::composer::mobile_composer_card().child(
                            nsh_base::input()
                                .app_class("canban-composer-ta")
                                .value(move || draft.get())
                                .on_change(move |v: &str| draft.set(v.to_owned()))
                                .on_focus(move |_: &()| composer_focused.set(true))
                                .on_blur(move |_: &()| composer_focused.set(false))
                                .multiline(true)
                                .submit_behavior(SubmitBehavior::Submit)
                                .on_submit(move |_: &str| send_enter())
                                .placeholder(move || {
                                    let m = model.get();
                                    if let Some(ext) = m.external_channel {
                                        let handle = ext
                                            .account_handle
                                            .as_deref()
                                            .map(|h| h.trim().trim_start_matches('@'))
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or("bot");
                                        let chat = ext
                                            .chat_title
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or(&m.title);
                                        format!("Reply as @{handle} to {chat}…")
                                    } else {
                                        "Message #Task, #file, or /command…".to_owned()
                                    }
                                })
                                .w_full()
                                .min_w(px(0.))
                                .min_h(px(42.))
                                .max_h(px(110.))
                                .py_0()
                                .text_size(px(MOBILE_BODY))
                                .line_height(px(21.))
                                .text_color(TEXT),
                        ),
                    )
                    .child(dynamic(move || {
                        let send_cb = send_btn.clone();
                        let tid_stop = tid_cancel.clone();
                        let queued_stop =
                            ui.chats.queued_stop_threads.with(|s| s.contains(&tid_stop));
                        if queued_stop {
                            let can_send = move || {
                                !sending.get()
                                    && (!draft.with(|d| d.trim().is_empty())
                                        || !attached_images.with(Vec::is_empty))
                            };
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .flex_shrink_0()
                                .child(status("Stop queued", Tone::Attention))
                                .child(crate::components::composer::mobile_send_button(
                                    "Send",
                                    can_send,
                                    move |_| send_cb(),
                                ))
                                .into_element()
                        } else if is_streaming.get() {
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .flex_shrink_0()
                                .child(when(
                                    move || {
                                        !draft.with(|d| d.trim().is_empty())
                                            || !attached_images.with(Vec::is_empty)
                                    },
                                    move || {
                                        let send_q = send_cb.clone();
                                        crate::components::composer::mobile_queue_button(
                                            || false,
                                            move |_| send_q(),
                                        )
                                    },
                                ))
                                .child(crate::components::composer::mobile_stop_button(move |_| {
                                    trigger_haptic(Haptic::Selection);
                                    chat_state::cancel_streaming(ui, tid_stop.clone());
                                }))
                                .into_element()
                        } else {
                            let can_send = move || {
                                !sending.get()
                                    && (!draft.with(|d| d.trim().is_empty())
                                        || !attached_images.with(Vec::is_empty))
                            };
                            crate::components::composer::mobile_send_button(
                                "Send",
                                can_send,
                                move |_| send_cb(),
                            )
                            .into_element()
                        }
                    }))
                    .into_element()
            })
        })
        .child(dynamic(move || {
            if bot_settings_open.get() {
                let m = model.get_untracked();
                if m.is_conversation || m.is_task_thread {
                    let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                        let _ = bot_settings_open.try_set(false);
                        let _ = ui.chats.drawer_open.try_set(false);
                    });
                    let title = if m.is_task_thread {
                        "Task Engine & Model".to_owned()
                    } else {
                        "Conversation Settings".to_owned()
                    };
                    mobile_sheet(
                        title,
                        false,
                        close_cb,
                        thread_settings_sheet_body(ui, state, m, bot_settings_open),
                    )
                    .into_element()
                } else {
                    view().hidden().into_element()
                }
            } else {
                view().hidden().into_element()
            }
        }))
}

fn chat_actions_sheet_body(
    ui: Ui,
    state: MobileState,
    m: ChatThreadViewModel,
    bot_settings_open: Signal<bool>,
    actions_sheet_open: Signal<bool>,
) -> View {
    let mut actions: Vec<(&'static str, &'static str, Icon, bool)> = Vec::new();
    if !m.is_conversation {
        actions.push(("bot_settings", "Bot Settings", Icon::Settings, false));
    }
    actions.push(("switch_engine", "Switch Engine / Model", Icon::Agent, false));
    if m.is_conversation {
        actions.push(("rename", "Rename", Icon::Edit, false));
        actions.push(("archive", "Archive", Icon::Archive, false));
        actions.push(("delete", "Delete", Icon::Close, true));
    }
    actions.push(("board", "Board", Icon::Board, false));
    actions.push(("diff", "Diff", Icon::Compare, false));
    actions.push(("files", "Files", Icon::Folder, false));
    #[cfg(not(target_arch = "wasm32"))]
    actions.push(("shell", "Shell", Icon::Terminal, false));

    let rows: Vec<AnyElement> = actions
        .into_iter()
        .map(|(action_id, label_text, ic, destructive)| {
            let m_row = m.clone();
            let fg = if destructive { DANGER } else { TEXT };
            let ic_color = if destructive { DANGER } else { MUTED };
            press_target()
                .w_full()
                .min_h(px(48.))
                .px_4()
                .py_3()
                .bg(SURFACE)
                .flex_row()
                .items_center()
                .gap_3()
                .active(|s| s.bg(INSET).opacity(0.8))
                .accessibility_label(Some(SharedString::from(label_text)))
                .child(
                    icon_tinted(ic, ic_color)
                        .w(px(18.))
                        .h(px(18.))
                        .flex_shrink_0(),
                )
                .child(
                    text(label_text)
                        .text_size(px(MOBILE_BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .flex_1()
                        .min_w(px(0.)),
                )
                .on_press(move |_: &()| {
                    let _ = actions_sheet_open.try_set(false);
                    handle_workbench_action(ui, state, &m_row, action_id, bot_settings_open);
                })
                .into_element()
        })
        .collect();

    view()
        .w_full()
        .child(hairline_divider())
        .child(hairline_list_inset(rows, 16.0))
        .child(hairline_divider())
}

fn pushed_page_shell(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    model: Memo<ChatThreadViewModel>,
    bot_settings_open: Signal<bool>,
    body: View,
) -> impl IntoElement {
    let actions_sheet_open = signal(false);
    let page_body = view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .child(body)
        .child(dynamic(move || {
            if !actions_sheet_open.get() {
                return view().hidden().into_element();
            }
            let m = model.get();
            let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                let _ = actions_sheet_open.try_set(false);
            });
            mobile_sheet(
                "Actions".to_owned(),
                true,
                close_cb,
                chat_actions_sheet_body(ui, state, m, bot_settings_open, actions_sheet_open),
            )
            .into_element()
        }));

    let mut page = nav_page()
        .key(format!("chat:{thread_id}"))
        .header_visible(true)
        .header_large_title(false)
        .header_shadow_visible(false)
        .hides_bottom_bar_when_pushed(true)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .title(move || {
            let m = model.get();
            if let Some(ref ext) = m.external_channel {
                external_channel_header_lines(ext, &m.title).0
            } else {
                m.title
            }
        })
        .on_dismiss(move |_: &()| state.pop())
        .child(page_body);

    if is_ios() {
        page = page.header_right_items(move || {
            let m = model.get();
            if let Some(ext) = m.external_channel {
                let bound_bot_id = ext.bound_bot_id;
                let mut header_items = vec![
                    HeaderItem::symbol("gearshape")
                        .key("chat-bot-settings")
                        .label("Bot Settings")
                        .on_press(move || {
                            trigger_haptic(Haptic::Selection);
                            state.open_sheet(MobileSheet::BotSettings(bound_bot_id.clone()));
                        }),
                ];
                if let Some(item) = ios_header_reconnect_item(ui, state, None) {
                    header_items.push(item);
                }
                return header_items;
            }
            let is_conv = m.is_conversation;
            let mut items: Vec<MenuItem> = Vec::new();
            if !is_conv {
                let m_bot = m.clone();
                items.push(MenuItem::new("Bot Settings").symbol("gearshape").on_select(
                    move || {
                        handle_workbench_action(
                            ui,
                            state,
                            &m_bot,
                            "bot_settings",
                            bot_settings_open,
                        )
                    },
                ));
            }
            let m_eng = m.clone();
            items.push(
                MenuItem::new("Switch Engine / Model")
                    .symbol("slider.horizontal.3")
                    .on_select(move || {
                        handle_workbench_action(
                            ui,
                            state,
                            &m_eng,
                            "switch_engine",
                            bot_settings_open,
                        )
                    }),
            );
            if is_conv {
                let m_ren = m.clone();
                let m_arc = m.clone();
                let m_del = m.clone();
                items.push(MenuItem::new("Rename").symbol("pencil").on_select(move || {
                    handle_workbench_action(ui, state, &m_ren, "rename", bot_settings_open)
                }));
                items.push(
                    MenuItem::new("Archive")
                        .symbol("archivebox")
                        .on_select(move || {
                            handle_workbench_action(ui, state, &m_arc, "archive", bot_settings_open)
                        }),
                );
                items.push(MenuItem::new("Delete").symbol("trash").on_select(move || {
                    handle_workbench_action(ui, state, &m_del, "delete", bot_settings_open)
                }));
            }
            let m_board = m.clone();
            let m_diff = m.clone();
            let m_files = m.clone();
            items.push(
                MenuItem::new("Board")
                    .symbol("rectangle.3.group")
                    .on_select(move || {
                        handle_workbench_action(ui, state, &m_board, "board", bot_settings_open)
                    }),
            );
            items.push(
                MenuItem::new("Diff")
                    .symbol("arrow.left.arrow.right")
                    .on_select(move || {
                        handle_workbench_action(ui, state, &m_diff, "diff", bot_settings_open)
                    }),
            );
            items.push(MenuItem::new("Files").symbol("folder").on_select(move || {
                handle_workbench_action(ui, state, &m_files, "files", bot_settings_open)
            }));
            #[cfg(not(target_arch = "wasm32"))]
            {
                let m_shell = m.clone();
                items.push(
                    MenuItem::new("Shell")
                        .symbol("terminal")
                        .on_select(move || {
                            handle_workbench_action(ui, state, &m_shell, "shell", bot_settings_open)
                        }),
                );
            }
            let mut header_items = vec![
                HeaderItem::symbol("ellipsis.circle")
                    .key("chat-workbench-menu")
                    .label("Actions")
                    .menu(items),
            ];
            if let Some(item) = ios_header_reconnect_item(ui, state, None) {
                header_items.push(item);
            }
            header_items
        });
    } else {
        // Gallery / desktop phone preview / mobile WebUI header with Back button + title/subtitle + `⋯` or `[⚙]` button.
        page = page.header(
            view()
                .w_full()
                .h(px(52.))
                .px_3()
                .border_b_1()
                .border_color(BORDER)
                .bg(BACKGROUND)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    press_target()
                        .min_h(px(44.))
                        .min_w(px(44.))
                        .px_2()
                        .rounded(px(8.))
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .active(|s| s.opacity(0.72))
                        .child(icon_tinted(Icon::Back, ACCENT).w(px(16.)).h(px(16.)))
                        .child(
                            text("Chats")
                                .text_size(px(14.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT),
                        )
                        .on_press(move |_: &()| state.pop()),
                )
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .items_center()
                        .child(dynamic(move || {
                            let m = model.get();
                            let (line1, line2, ext_icon) = if let Some(ref ext) = m.external_channel
                            {
                                let (l1, l2) = external_channel_header_lines(ext, &m.title);
                                (
                                    l1,
                                    Some(l2),
                                    Some(super::bots::channel_platform_icon_str(&ext.platform)),
                                )
                            } else {
                                (m.title, m.subtitle, None)
                            };
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .items_center()
                                .child(
                                    text(line1)
                                        .text_size(px(15.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .truncate()
                                        .min_w(px(0.)),
                                )
                                .children(line2.map(|sub| {
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_center()
                                        .gap_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .children(ext_icon.map(|ic| {
                                            icon_tinted(ic, MUTED)
                                                .w(px(12.))
                                                .h(px(12.))
                                                .flex_shrink_0()
                                        }))
                                        .child(
                                            text(sub)
                                                .text_size(px(11.5))
                                                .text_color(MUTED)
                                                .truncate()
                                                .min_w(px(0.)),
                                        )
                                }))
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(mobile_header_reconnect_indicator(ui, state, None))
                        .child(dynamic(move || {
                            let m = model.get();
                            if let Some(ext) = m.external_channel {
                                let bound_bot_id = ext.bound_bot_id;
                                return press_target()
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded_full()
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.72))
                                    .accessibility_label(Some(SharedString::from("Bot Settings")))
                                    .child(
                                        icon_tinted(Icon::Settings, ACCENT).w(px(19.)).h(px(19.)),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        state.open_sheet(MobileSheet::BotSettings(
                                            bound_bot_id.clone(),
                                        ));
                                    })
                                    .into_element();
                            }
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
                                .rounded_full()
                                .items_center()
                                .justify_center()
                                .active(|s| s.bg(INSET).opacity(0.72))
                                .accessibility_label(Some(SharedString::from("Chat actions")))
                                .child(icon_tinted(Icon::More, ACCENT).w(px(20.)).h(px(20.)))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    actions_sheet_open.set(true);
                                })
                                .into_element()
                        })),
                ),
        );
    }

    page
}

fn resolve_mobile_action(ui: Ui, action_id: String, opt_id: String) {
    if action_id.is_empty() {
        return;
    }
    let already_busy = ui
        .chats
        .resolving_actions
        .with_untracked(|s| s.contains(&action_id));
    if already_busy {
        return;
    }
    trigger_haptic(Haptic::Selection);
    if !ui.is_backend_connected() {
        chat_state::set_action_card_status(ui, &action_id, "resolved");
        let aid = action_id.clone();
        ui.snapshot.update(|s| {
            if let Some(a) = s.pending_actions.iter_mut().find(|a| a.id == aid) {
                a.status = PendingActionStatus::Resolved;
            }
        });
        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
        return;
    }

    ui.chats.resolving_actions.update(|s| {
        s.insert(action_id.clone());
    });
    chat_state::set_action_card_status(ui, &action_id, "resolved");
    let op_id = ui.begin_in_flight(action_id.clone(), InFlightMutationKind::ActionResolve);

    let req_key = format!("mob-act:{action_id}:{opt_id}");
    let approved = matches!(
        opt_id.as_str(),
        "approve" | "allow" | "allow_once" | "allow_always" | "dispatch"
    );
    let aid_cb = action_id.clone();
    let params = json!({
        "action_id": action_id,
        "resolution_request_key": req_key,
        "option_id": opt_id,
        "decision": opt_id,
        "choice": opt_id,
        "approved": approved,
    });
    ui.spawn(async move {
        let res = ui.call_routed_async("action.resolve", params, None).await;
        if let Some(mut s) = ui.chats.resolving_actions.try_get() {
            s.remove(&aid_cb);
            let _ = ui.chats.resolving_actions.try_set(s);
        }
        match res {
            Ok(val) => {
                ui.record_committed_write("action.resolve", &val, "");
                ui.finish_in_flight(op_id, true, None);
                if let Some(e) = ui.chats.epoch.try_get() {
                    let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
                }
            }
            Err(err) => {
                chat_state::set_action_card_status(ui, &aid_cb, "open");
                ui.finish_in_flight(
                    op_id,
                    false,
                    Some(format!("Failed to resolve action: {err:#}")),
                );
            }
        }
    });
}

fn render_sticky_needs_you_row(ui: Ui, act: &PendingAction) -> View {
    let host_offline = act.host_offline;
    let options = pending_action_options(act);
    let mut btn_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1p5();
    for opt in options {
        let aid = act.id.clone();
        let aid_busy = act.id.clone();
        let opt_id = opt.id.clone();
        let variant = match opt.style.as_deref() {
            Some("primary") => Variant::Primary,
            Some("danger") => Variant::Danger,
            _ => Variant::Quiet,
        };
        btn_row = btn_row.child(
            mobile_inline_button(opt.label, variant, move |_| {
                resolve_mobile_action(ui, aid.clone(), opt_id.clone());
            })
            .min_h(px(44.))
            .active(|s| s.opacity(0.72))
            .disabled(move || {
                host_offline || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))
            }),
        );
    }

    let is_channel_pairing = act.kind == "channel_pairing";
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .px_4()
        .py_2()
        .gap_1p5()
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
                        .children(is_channel_pairing.then(|| {
                            view()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .flex_shrink_0()
                                .child(
                                    text("TG")
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .font_family(MONO_FONT)
                                        .text_color(ACCENT),
                                )
                        }))
                        .child(
                            text(act.title.clone())
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        ),
                )
                .children(host_offline.then(|| status_pill("Host offline", Tone::Attention))),
        )
        .child(btn_row)
}

#[derive(Clone, PartialEq)]
struct MobileCardEmbedInfo {
    number: Option<u64>,
    title: String,
    project_name: String,
    stage: String,
    exec_status: Option<(String, Tone, bool)>,
    pr_view: Option<crate::components::pr_status::CardPrView>,
}

fn humanize_stage_id(stage: &str) -> String {
    let trimmed = stage.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "backlog" => "Backlog".to_owned(),
        "todo" => "Todo".to_owned(),
        "develop" | "in_progress" => "Develop".to_owned(),
        "review" | "in_review" => "Review".to_owned(),
        "done" | "completed" => "Done".to_owned(),
        _ if trimmed.is_empty() => String::new(),
        _ => {
            let mut chars = trimmed.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        }
    }
}

fn render_mobile_card_embed(ui: Ui, state: MobileState, embed: &RichEmbed) -> View {
    let card_id = embed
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
        .unwrap_or_default();
    let fallback_number = embed.payload["number"].as_u64().filter(|n| *n > 0);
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
        .map(humanize_stage_id)
        .unwrap_or_default();
    let fallback_project = embed.payload["project_name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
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
            if is_global_project(p) {
                "General".to_owned()
            } else {
                p.to_owned()
            }
        })
        .unwrap_or_default();

    let live_info = computed({
        let cid = card_id.clone();
        let fallback_title = fallback_title.clone();
        let fallback_stage = fallback_stage.clone();
        let fallback_project = fallback_project.clone();
        move || {
            if cid.is_empty() {
                return MobileCardEmbedInfo {
                    number: fallback_number,
                    title: fallback_title.clone(),
                    project_name: fallback_project.clone(),
                    stage: fallback_stage.clone(),
                    exec_status: None,
                    pr_view: None,
                };
            }
            ui.snapshot.with(|s| {
                let card = s
                    .cards
                    .iter()
                    .find(|c| c.id == cid || strip_host_prefix(&c.id) == strip_host_prefix(&cid));
                let Some(card) = card else {
                    return MobileCardEmbedInfo {
                        number: fallback_number,
                        title: fallback_title.clone(),
                        project_name: fallback_project.clone(),
                        stage: fallback_stage.clone(),
                        exec_status: None,
                        pr_view: None,
                    };
                };

                let number = (card.number > 0).then_some(card.number).or(fallback_number);
                let title = if card.title.trim().is_empty() {
                    fallback_title.clone()
                } else {
                    card.title.clone()
                };
                let project_name = if is_global_project(&card.project_id) {
                    "General".to_owned()
                } else {
                    s.projects
                        .iter()
                        .find(|p| p.id == card.project_id)
                        .map(|p| p.name.clone())
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| {
                            if fallback_project.is_empty() {
                                "General".to_owned()
                            } else {
                                fallback_project.clone()
                            }
                        })
                };
                let stage = s
                    .projects
                    .iter()
                    .find(|p| p.id == card.project_id)
                    .and_then(|p| p.workflow.stages.iter().find(|st| st.id == card.stage))
                    .map(|st| st.name.clone())
                    .unwrap_or_else(|| humanize_stage_id(&card.stage));

                let expected_tid = canban_types::resource_thread_id("card", &card.id);
                let tid = s
                    .chat_threads
                    .iter()
                    .find(|t| {
                        t.id == expected_tid
                            || (t.owner.owner_kind() == "card" && t.owner.owner_id() == card.id)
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

                let active_run = s
                    .workflow_runs
                    .iter()
                    .find(|r| r.active() && r.card_id.as_deref() == Some(card.id.as_str()));
                let active_agent = s
                    .terminals
                    .iter()
                    .filter(|t| t.origin_card_id.as_deref() == Some(card.id.as_str()))
                    .find_map(|t| {
                        let a = t.agent.as_ref()?;
                        let finished = a.observed.as_ref().is_some_and(|v| {
                            matches!(v["state"].as_str(), Some("finished" | "missing"))
                        });
                        (!finished
                            || matches!(a.state.as_str(), "failed" | "blocked" | "needs_report"))
                        .then_some(a)
                    });

                let exec_status = if card.merged() {
                    Some(("Merged".to_owned(), Tone::Success, false))
                } else if card.resolved() {
                    Some(("Resolved".to_owned(), Tone::Success, false))
                } else if let Some(st) = acp_state {
                    match st {
                        AcpSessionState::WaitingPermission => {
                            Some(("Needs you".to_owned(), Tone::Attention, true))
                        }
                        AcpSessionState::Starting => {
                            Some(("Starting".to_owned(), Tone::Info, true))
                        }
                        _ => Some(("Running".to_owned(), Tone::Info, true)),
                    }
                } else if card.human_gate.is_some()
                    || card
                        .attention
                        .as_deref()
                        .is_some_and(|a| !a.trim().is_empty())
                {
                    Some(("Needs you".to_owned(), Tone::Attention, false))
                } else if let Some(run) = active_run {
                    if matches!(run.state.as_str(), "waiting_approval" | "stale") {
                        Some(("Needs you".to_owned(), Tone::Attention, false))
                    } else if run.state == "failed" || run.error.is_some() {
                        Some(("Failed".to_owned(), Tone::Danger, false))
                    } else if let Some(agent) = active_agent {
                        Some((format!("Running @{}", agent.profile.id), Tone::Info, true))
                    } else {
                        Some(("Running".to_owned(), Tone::Info, true))
                    }
                } else if let Some(agent) = active_agent {
                    match agent.state.as_str() {
                        "blocked" | "needs_report" => {
                            Some(("Needs you".to_owned(), Tone::Attention, true))
                        }
                        "failed" => Some(("Failed".to_owned(), Tone::Danger, false)),
                        _ => Some((format!("Running @{}", agent.profile.id), Tone::Info, true)),
                    }
                } else {
                    None
                };

                let pr_view = ui
                    .index
                    .with(|idx| crate::components::pr_status::from_card(s, idx, card));

                MobileCardEmbedInfo {
                    number,
                    title,
                    project_name,
                    stage,
                    exec_status,
                    pr_view,
                }
            })
        }
    });

    let cid_open = card_id;
    let tappable = !cid_open.is_empty();
    let mut card_btn = press_target()
        .w_full()
        .min_w(px(0.))
        .min_h(px(44.))
        .overflow_hidden()
        .pl_2p5()
        .pr_2p5()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(ACCENT)
        .gap_1p5()
        .active(|s| s.opacity(0.72))
        .child(dynamic(move || {
            let info = live_info.get();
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
            if let Some(num) = info.number {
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
                text(info.title)
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(TEXT)
                    .flex_1()
                    .min_w(px(0.)),
            );
            title_row = title_row.child(left);
            if tappable {
                title_row = title_row.child(disclosure_chevron());
            }

            let mut meta_row = view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1p5();
            if !info.project_name.is_empty() {
                meta_row = meta_row.child(mobile_footnote(info.project_name));
            }
            if !info.stage.is_empty() {
                meta_row = meta_row.child(status_pill(info.stage, Tone::Neutral));
            }
            if let Some((lbl, tone, is_live)) = info.exec_status {
                if is_live {
                    meta_row = meta_row.child(live_status(lbl, tone));
                } else {
                    meta_row = meta_row.child(status_pill(lbl, tone));
                }
            }
            if let Some(pr) = &info.pr_view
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
        }));

    if tappable {
        card_btn = card_btn.cursor_pointer().on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            state.push_card(cid_open.clone(), CardSegment::Conversation);
        });
    }

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(card_btn)
}

#[derive(Clone, Copy)]
struct MobileMessageCtx {
    ui: Ui,
    state: MobileState,
    now_ms: u64,
    expanded_tools: Signal<BTreeSet<String>>,
}

#[derive(Clone, PartialEq)]
struct MessageRenderEnv {
    bot_id: Option<String>,
    card_id: Option<String>,
    bot_names: BTreeMap<String, (String, bool)>,
    action_map: BTreeMap<String, PendingAction>,
}

fn render_mobile_message(
    ctx: MobileMessageCtx,
    msg: &ChatMessage,
    is_first: bool,
    env: &MessageRenderEnv,
) -> View {
    let MobileMessageCtx {
        ui,
        state,
        now_ms,
        expanded_tools,
    } = ctx;
    let bot_names = &env.bot_names;
    let action_map = &env.action_map;
    let is_user = msg.sender_kind == ChatSenderKind::User;
    let (sender_name, sender_color) = match msg.sender_kind {
        ChatSenderKind::User => ("You".to_owned(), ACCENT),
        ChatSenderKind::Bot | ChatSenderKind::Agent => {
            if let Some((name, is_main)) = bot_names.get(&msg.sender_id) {
                (format_bot_title(name, *is_main), TEXT)
            } else if is_main_bot_id(&msg.sender_id) {
                let main_name = bot_names
                    .values()
                    .find(|(_, is_main)| *is_main)
                    .map(|(name, _)| name.as_str())
                    .unwrap_or("Bot");
                (format_bot_title(main_name, true), TEXT)
            } else if let Some(prof) = msg.profile_id.as_deref().filter(|p| !p.is_empty()) {
                (format!("@{prof}"), TEXT)
            } else if !msg.sender_id.trim().is_empty() {
                (format!("@{}", msg.sender_id), TEXT)
            } else {
                ("Bot".to_owned(), TEXT)
            }
        }
        ChatSenderKind::System => ("System".to_owned(), MUTED),
        ChatSenderKind::External => {
            let label = msg
                .external_sender
                .as_ref()
                .map(|meta| meta.display_name.clone())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| msg.sender_id.clone());
            (label, TEXT)
        }
    };

    let status_pill_opt: Option<(&'static str, Tone)> = match msg.status {
        ChatMessageStatus::Streaming => None,
        ChatMessageStatus::Interrupted => Some(("Interrupted", Tone::Attention)),
        ChatMessageStatus::Failed => Some(("Failed", Tone::Danger)),
        ChatMessageStatus::Completed => None,
    };

    let copy_text: String = msg
        .parts
        .iter()
        .filter_map(|p| match p {
            ChatContentPart::Text { text } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut row = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .app_class("canban-chat-msg")
        .gap_2();
    if !is_first {
        row = row.pt_3();
    }

    let msg_timestamp = compact_age(now_ms, msg.created_at);

    if is_mobile_workflow_task_start_message(msg) {
        return row.child(render_mobile_workflow_task_start(
            msg,
            &msg_timestamp,
            expanded_tools,
        ));
    }

    if msg.sender_kind == ChatSenderKind::System
        && msg.parts.len() == 1
        && let ChatContentPart::Text { text: notice } = &msg.parts[0]
        && !notice.trim().is_empty()
    {
        return row.child(
            view()
                .w_full()
                .py_1()
                .flex_row()
                .items_center()
                .gap_2p5()
                .child(view().flex_1().h(px(1.)).bg(BORDER))
                .child(
                    text(notice.trim().to_owned())
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(view().flex_1().h(px(1.)).bg(BORDER)),
        );
    }

    let is_external = msg.sender_kind == ChatSenderKind::External || msg.external_sender.is_some();
    if is_external {
        let ext_name = msg
            .external_sender
            .as_ref()
            .map(|meta| meta.display_name.trim())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                msg.external_sender
                    .as_ref()
                    .and_then(|meta| meta.handle.as_deref())
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .map(|h| format!("@{}", h.trim_start_matches('@')))
            })
            .unwrap_or_else(|| sender_name.clone());
        row = row.child(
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
                        .child(
                            text(ext_name)
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT)
                                .truncate()
                                .min_w(px(0.)),
                        )
                        .child(
                            view()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .min_w(px(0.))
                                .flex_shrink_0()
                                .child(
                                    text("external")
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(MUTED),
                                ),
                        )
                        .children(status_pill_opt.map(|(s, t)| status_pill(s, t))),
                )
                .child(mobile_footnote(compact_age(now_ms, msg.created_at)).flex_shrink_0()),
        );
    } else if !is_user {
        let source_tag: Option<String> = match msg.sender_kind {
            ChatSenderKind::System => Some("System".to_owned()),
            ChatSenderKind::Bot => {
                let msg_bare = strip_host_prefix(&msg.sender_id);
                let thread_bare = env.bot_id.as_deref().map(strip_host_prefix);
                if thread_bare.is_some_and(|tb| tb != msg_bare) {
                    Some(format!("From {sender_name}"))
                } else if thread_bare.is_none() {
                    Some(sender_name)
                } else {
                    None
                }
            }
            ChatSenderKind::Agent if env.bot_id.is_none() => Some(sender_name),
            _ => None,
        };
        if source_tag.is_some() || status_pill_opt.is_some() {
            row = row.child(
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
                            .children(source_tag.map(|tag| {
                                text(tag)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(MUTED)
                                    .truncate()
                                    .min_w(px(0.))
                            }))
                            .children(status_pill_opt.map(|(s, t)| status_pill(s, t))),
                    )
                    .child(mobile_footnote(compact_age(now_ms, msg.created_at)).flex_shrink_0()),
            );
        }
    }

    let _ = sender_color;

    let mut idx = 0usize;
    while idx < msg.parts.len() {
        let part = &msg.parts[idx];
        if is_mobile_activity_part(part) {
            let start = idx;
            while idx < msg.parts.len() && is_mobile_activity_part(&msg.parts[idx]) {
                idx += 1;
            }
            let slice = &msg.parts[start..idx];
            if slice
                .iter()
                .any(|p| matches!(p, ChatContentPart::ToolCall { .. }))
            {
                row = row.child(render_mobile_tool_group(
                    &msg.id,
                    start,
                    slice,
                    expanded_tools,
                ));
                continue;
            }
            for sub in slice {
                if let ChatContentPart::Thinking { text } = sub
                    && !text.trim().is_empty()
                {
                    row = row.child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .pl_2p5()
                            .border_l(px(1.))
                            .border_color(BORDER)
                            .child(mobile_footnote(text.clone())),
                    );
                }
            }
            continue;
        }
        if matches!(part, ChatContentPart::Subagent { .. }) {
            let start = idx;
            while idx < msg.parts.len()
                && matches!(msg.parts[idx], ChatContentPart::Subagent { .. })
            {
                idx += 1;
            }
            row = row.child(render_mobile_subagent_group(
                ui,
                state,
                &msg.id,
                start,
                &msg.parts[start..idx],
                expanded_tools,
            ));
            continue;
        }
        match part {
            ChatContentPart::Text { text } => {
                if !text.trim().is_empty() {
                    row = row.child(render_mobile_markdown(ui, text));
                }
            }
            ChatContentPart::Image {
                name,
                mime_type,
                data_base64,
                ..
            } => {
                row = row.child(render_image_preview(name, mime_type, data_base64));
            }
            // Handled above by `is_mobile_activity_part` grouping, except outcome reports.
            ChatContentPart::Thinking { .. } => {}
            ChatContentPart::ToolCall {
                name,
                arguments,
                status,
                output,
                error,
                ..
            } => {
                if is_mobile_outcome_report_tool(name) {
                    let data = mobile_outcome_data_from_tool_call(
                        arguments,
                        status,
                        output.as_ref(),
                        error.as_deref(),
                        env.card_id.as_deref(),
                    );
                    row = row.child(render_mobile_outcome_report(
                        ui,
                        state,
                        data,
                        &msg_timestamp,
                    ));
                }
            }
            ChatContentPart::Plan { steps } => {
                if !steps.is_empty() {
                    let mut list = view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .pl_2()
                        .border_l(px(2.))
                        .border_color(BORDER)
                        .gap_1();
                    for step in steps {
                        let glyph = match step.status.as_str() {
                            "completed" | "done" => "✓",
                            "in_progress" | "running" => "●",
                            _ => "○",
                        };
                        list = list.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(mobile_footnote(glyph).flex_shrink_0())
                                .child(
                                    mobile_footnote(step.label.clone())
                                        .text_color(TEXT)
                                        .flex_1()
                                        .min_w(px(0.)),
                                ),
                        );
                    }
                    row = row.child(list);
                }
            }
            ChatContentPart::DiffSummary {
                summary,
                files_changed,
                insertions,
                deletions,
                files,
            } => {
                let diff_key = format!("{}:diff:{idx}", msg.id);
                row = row.child(render_mobile_diff_summary(
                    &diff_key,
                    summary,
                    *files_changed,
                    *insertions,
                    *deletions,
                    files,
                    expanded_tools,
                ));
            }
            ChatContentPart::RichEmbed(embed) => {
                if embed.kind.eq_ignore_ascii_case("task_outcome") {
                    let data = mobile_outcome_data_from_embed(embed, env.card_id.as_deref());
                    row = row.child(render_mobile_outcome_report(
                        ui,
                        state,
                        data,
                        &msg_timestamp,
                    ));
                } else if embed.kind.eq_ignore_ascii_case("task_step_start") {
                    let raw_prompt = embed.payload["prompt"]
                        .as_str()
                        .or_else(|| embed.payload["body"].as_str())
                        .or(embed.subtitle.as_deref())
                        .unwrap_or(embed.title.as_str())
                        .trim()
                        .to_owned();
                    let step = embed.payload["step"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let header_meta = match step {
                        Some(s) if !msg_timestamp.is_empty() => {
                            format!("Step · {s} · {msg_timestamp}")
                        }
                        Some(s) => format!("Step · {s}"),
                        None if !msg_timestamp.is_empty() => {
                            format!("Workflow Step · {msg_timestamp}")
                        }
                        None => "Workflow Step".to_owned(),
                    };
                    let summary_line = extract_mobile_workflow_brief_summary(&raw_prompt);
                    row = row.child(render_mobile_task_brief_block(
                        format!("wf-prompt:{}:{idx}", msg.id),
                        header_meta,
                        summary_line,
                        raw_prompt,
                        expanded_tools,
                    ));
                } else if embed.kind == "card"
                    || embed.kind == "card_status"
                    || embed
                        .resource_ref
                        .as_ref()
                        .is_some_and(|r| r.kind == "card")
                {
                    row = row.child(render_mobile_card_embed(ui, state, embed));
                } else if embed.kind == "image" {
                    let mime = embed
                        .payload
                        .get("mime_type")
                        .and_then(Value::as_str)
                        .or(embed.subtitle.as_deref())
                        .unwrap_or("image/png");
                    let data_b64 = embed
                        .payload
                        .get("data_base64")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    row = row.child(render_image_preview(&embed.title, mime, data_b64));
                } else if embed.kind == "worktree" {
                    let branch = embed.payload["branch"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(embed.title.as_str())
                        .to_owned();
                    let project = embed.payload["project_name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or(embed.subtitle.as_deref())
                        .unwrap_or("")
                        .to_owned();
                    let files_changed = embed.payload["files_changed"].as_u64().unwrap_or(0);
                    let insertions = embed.payload["insertions"].as_u64().unwrap_or(0);
                    let deletions = embed.payload["deletions"].as_u64().unwrap_or(0);
                    let files_label = format!(
                        "{files_changed} file{}",
                        if files_changed == 1 { "" } else { "s" }
                    );
                    let mut stats_row = view()
                        .w_full()
                        .min_w(px(0.))
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5();
                    if !project.is_empty() {
                        stats_row = stats_row
                            .child(mobile_footnote(project))
                            .child(mobile_footnote("·"));
                    }
                    stats_row = stats_row
                        .child(
                            text(format!("+{insertions}"))
                                .text_size(px(12.5))
                                .text_color(SUCCESS)
                                .tabular_nums(),
                        )
                        .child(
                            text(format!("-{deletions}"))
                                .text_size(px(12.5))
                                .text_color(DANGER)
                                .tabular_nums(),
                        )
                        .child(mobile_footnote("·"))
                        .child(mobile_footnote(files_label));
                    row = row.child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .pl_2p5()
                            .pr_2p5()
                            .py_1p5()
                            .bg(INSET)
                            .border_l(px(2.))
                            .border_color(ACCENT)
                            .gap_1()
                            .child(
                                text(format!("⎇ {branch}"))
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(TEXT)
                                    .w_full()
                                    .min_w(px(0.)),
                            )
                            .child(stats_row),
                    );
                } else if embed.kind == "pr" {
                    let number = embed.payload["number"].as_u64().unwrap_or(0);
                    let title = embed.payload["title"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(embed.title.as_str())
                        .to_owned();
                    let pr_status = embed.payload["status"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or(embed.status.as_deref())
                        .unwrap_or("open")
                        .to_owned();
                    let url = embed.payload["url"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let heading = if number > 0 {
                        format!("PR #{number} · {title}")
                    } else {
                        title
                    };
                    let tone = match pr_status.as_str() {
                        "merged" => Tone::Success,
                        "closed" => Tone::Danger,
                        _ => Tone::Info,
                    };
                    let mut block = view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .pl_2p5()
                        .pr_2p5()
                        .py_1p5()
                        .bg(INSET)
                        .border_l(px(2.))
                        .border_color(ACCENT)
                        .gap_1()
                        .child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    text(heading)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .truncate()
                                        .flex_1()
                                        .min_w(px(0.)),
                                )
                                .child(status_pill(pr_status, tone)),
                        );
                    if let Some(pr_url) = url {
                        block = block.child(
                            press_target()
                                .self_start()
                                .min_h(px(44.))
                                .px_2()
                                .rounded(px(8.))
                                .items_center()
                                .justify_center()
                                .active(|s| s.opacity(0.72))
                                .on_press(move || crate::github::open_url(ui, pr_url.clone()))
                                .child(
                                    text("Open PR")
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(ACCENT),
                                ),
                        );
                    }
                    row = row.child(block);
                } else {
                    let mut block = view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .pl_2p5()
                        .pr_2p5()
                        .py_1()
                        .border_l(px(2.))
                        .border_color(BORDER)
                        .gap_1()
                        .child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    text(embed.title.clone())
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .flex_1()
                                        .min_w(px(0.)),
                                )
                                .children(
                                    embed
                                        .status
                                        .as_deref()
                                        .filter(|s| !s.is_empty())
                                        .map(|s| status_pill(s.to_owned(), Tone::Neutral)),
                                ),
                        );
                    if let Some(sub) = embed.subtitle.as_deref().filter(|s| !s.is_empty()) {
                        block = block.child(mobile_footnote(sub.to_owned()).w_full().min_w(px(0.)));
                    }
                    row = row.child(block);
                }
            }
            ChatContentPart::ActionCard(card) => {
                let live = action_map.get(&card.action_id);
                row = row.child(render_mobile_action_card(ui, card, live));
            }
            ChatContentPart::Subagent { .. } => {
                row = row.child(render_mobile_single_subagent(
                    ui,
                    state,
                    &format!("{}:subagent:{idx}", msg.id),
                    part,
                    expanded_tools,
                ));
            }
            ChatContentPart::SwarmAnchor {
                title,
                status,
                roster,
                ..
            } => {
                let label = if title.trim().is_empty() {
                    format!("Swarm · {} workers ({status})", roster.len())
                } else {
                    format!(
                        "Swarm: {} · {} workers ({status})",
                        title.trim(),
                        roster.len()
                    )
                };
                row = row.child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .pl_2p5()
                        .py_1()
                        .border_l(px(2.))
                        .border_color(BORDER)
                        .child(text(label).text_size(px(12.)).text_color(MUTED)),
                );
            }
        }
        idx += 1;
    }

    if !is_user && msg.status == ChatMessageStatus::Streaming {
        let phase = streaming_phase_label(None, std::slice::from_ref(msg));
        row = row.child(
            view()
                .self_start()
                .max_w(Percentage(1.0))
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_1p5()
                .py_0p5()
                .child(
                    view()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded(px(3.))
                        .bg(ACCENT)
                        .flex_shrink_0(),
                )
                .child(
                    text(phase)
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED)
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                ),
        );
    }

    if !is_user && !copy_text.is_empty() && msg.status == ChatMessageStatus::Completed {
        let copy_val = copy_text.clone();
        row = row.child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_end()
                .child(
                    press_target()
                        .w(px(44.))
                        .h(px(44.))
                        .rounded(px(8.))
                        .items_center()
                        .justify_center()
                        .active(|s| s.bg(INSET).opacity(0.72))
                        .accessibility_label(Some(SharedString::from("Copy message")))
                        .child(icon_tinted(Icon::Copy, MUTED).w(px(15.)).h(px(15.)))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            drop(set_clipboard_text(&copy_val));
                            ui.notify("Copied");
                        }),
                ),
        );
    }

    if is_user {
        let bubble = view()
            .max_w(Percentage(0.82))
            .min_w(px(0.))
            .bg(SELECTED)
            .rounded(px(12.))
            .px_3p5()
            .py_2p5()
            .gap_2()
            .child(row);
        return view()
            .w_full()
            .min_w(px(0.))
            .flex_row()
            .justify_end()
            .child(bubble);
    }

    row
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MobileSubagentState {
    Running,
    Done,
    Failed,
    Delegated,
    Cancelled,
}

fn classify_mobile_subagent(status: &str) -> MobileSubagentState {
    match status.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "ok" => MobileSubagentState::Done,
        "failed" | "error" => MobileSubagentState::Failed,
        "delegated" => MobileSubagentState::Delegated,
        "cancelled" | "canceled" | "interrupted" => MobileSubagentState::Cancelled,
        _ => MobileSubagentState::Running,
    }
}

fn mobile_subagent_accent(state: MobileSubagentState) -> ThemeColor {
    match state {
        MobileSubagentState::Running => ACCENT,
        MobileSubagentState::Done => SUCCESS,
        MobileSubagentState::Failed => ATTENTION,
        MobileSubagentState::Delegated | MobileSubagentState::Cancelled => MUTED,
    }
}

fn mobile_subagent_indicator(state: MobileSubagentState) -> AnyElement {
    match state {
        MobileSubagentState::Running => super::chrome::mobile_live_dot(ACCENT).into_element(),
        MobileSubagentState::Done => text("✓")
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(SUCCESS)
            .flex_shrink_0()
            .into_element(),
        MobileSubagentState::Failed => text("!")
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(ATTENTION)
            .flex_shrink_0()
            .into_element(),
        MobileSubagentState::Delegated => text("→")
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(MUTED)
            .flex_shrink_0()
            .into_element(),
        MobileSubagentState::Cancelled => text("–")
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(MUTED)
            .flex_shrink_0()
            .into_element(),
    }
}

fn mobile_truncate_inline(raw: &str, max_chars: usize) -> String {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        compact
    } else {
        let prefix: String = compact.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

fn toggle_mobile_key(keys: Signal<BTreeSet<String>>, key: String) {
    keys.update(|set| {
        if !set.remove(&key) {
            set.insert(key);
        }
    });
}

fn render_mobile_diff_summary(
    diff_key: &str,
    summary: &str,
    files_changed: u32,
    insertions: u32,
    deletions: u32,
    files: &[canban_types::DiffFileStat],
    expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
    use crate::chats::diff_summary::{
        INITIAL_VISIBLE_FILES, StatSegment, file_status, files_toggle_label, show_more_label,
        split_path, stat_bar_segments, title,
    };

    let files_len = files.len();
    let has_files = !files.is_empty();
    let expand_key = format!("{diff_key}:open");
    let show_all_key = format!("{diff_key}:all");
    let expand_check = expand_key.clone();
    let show_all_check = show_all_key.clone();
    let expanded = computed(move || expanded_tools.with(|set| set.contains(&expand_check)));
    let show_all = computed(move || expanded_tools.with(|set| set.contains(&show_all_check)));

    let mut stat_bar = view()
        .flex_row()
        .items_center()
        .gap(px(1.5))
        .flex_shrink_0();
    for seg in stat_bar_segments(insertions, deletions) {
        let color = match seg {
            StatSegment::Added => SUCCESS,
            StatSegment::Deleted => DANGER,
            StatSegment::Neutral => BORDER,
        };
        stat_bar = stat_bar.child(view().w(px(4.)).h(px(5.)).rounded(px(1.)).bg(color));
    }

    let mut header_right = view()
        .flex_row()
        .items_center()
        .gap_1p5()
        .flex_shrink_0()
        .child(
            text(format!("+{insertions}"))
                .font_family(MONO_FONT)
                .text_size(px(12.))
                .text_color(SUCCESS)
                .tabular_nums(),
        )
        .child(
            text(format!("-{deletions}"))
                .font_family(MONO_FONT)
                .text_size(px(12.))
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
            text(title(summary, files_changed, files_len))
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(TEXT)
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .truncate(),
        );

    let header_el: AnyElement = if has_files {
        let toggle_key = expand_key.clone();
        press_target()
            .w_full()
            .min_w(px(0.))
            .min_h(px(40.))
            .overflow_hidden()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .active(|s| s.bg(INSET).opacity(0.8))
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                toggle_mobile_key(expanded_tools, toggle_key.clone());
            })
            .child(header_left)
            .child(header_right)
            .into_element()
    } else {
        view()
            .w_full()
            .min_w(px(0.))
            .min_h(px(40.))
            .overflow_hidden()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .child(header_left)
            .child(header_right)
            .into_element()
    };

    let files_owned = files.to_vec();
    let mut container = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .bg(SURFACE)
        .rounded(px(8.))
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
            for file in files_owned.iter().take(visible_count) {
                let (badge, badge_color) = file_status(file.insertions, file.deletions);
                let (dir, name) = split_path(&file.path);

                let mut path_row = view()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center();
                if dir.is_empty() {
                    path_row = path_row.child(
                        text(name.to_owned())
                            .text_size(px(12.))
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
                                .text_size(px(12.))
                                .text_color(MUTED)
                                .min_w(px(0.))
                                .overflow_hidden()
                                .truncate(),
                        )
                        .child(
                            text(name.to_owned())
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .flex_shrink_0(),
                        );
                }

                list = list.child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(36.))
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1p5()
                        .child(
                            text(badge)
                                .font_family(MONO_FONT)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(11.5))
                                .text_color(badge_color)
                                .w(px(12.))
                                .flex_shrink_0(),
                        )
                        .child(path_row)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(
                                    text(format!("+{}", file.insertions))
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.5))
                                        .text_color(SUCCESS)
                                        .tabular_nums(),
                                )
                                .child(
                                    text(format!("-{}", file.deletions))
                                        .font_family(MONO_FONT)
                                        .text_size(px(11.5))
                                        .text_color(DANGER)
                                        .tabular_nums(),
                                ),
                        ),
                );
            }

            if !showing_all {
                let remaining = files_owned.len().saturating_sub(INITIAL_VISIBLE_FILES);
                let more_key = show_all_key.clone();
                list = list.child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(36.))
                        .flex_row()
                        .items_center()
                        .px_3()
                        .py_1p5()
                        .active(|s| s.bg(INSET).opacity(0.8))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            toggle_mobile_key(expanded_tools, more_key.clone());
                        })
                        .child(
                            text(show_more_label(remaining))
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED),
                        ),
                );
            }

            ledger = ledger.child(list);
            ledger.into_element()
        }));
    }

    container.into_element()
}

fn render_mobile_subagent_group(
    ui: Ui,
    state: MobileState,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
    if parts.len() == 1 {
        let key = format!("{msg_id}:subagent:{start_idx}");
        return render_mobile_single_subagent(ui, state, &key, &parts[0], expanded_tools);
    }

    let mut running = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut delegated = 0usize;
    let mut cancelled = 0usize;
    for part in parts {
        if let ChatContentPart::Subagent { status, .. } = part {
            match classify_mobile_subagent(status) {
                MobileSubagentState::Running => running += 1,
                MobileSubagentState::Done => done += 1,
                MobileSubagentState::Failed => failed += 1,
                MobileSubagentState::Delegated => delegated += 1,
                MobileSubagentState::Cancelled => cancelled += 1,
            }
        }
    }
    let mut segments = Vec::new();
    if running > 0 {
        segments.push(format!("{running} running"));
    }
    if done > 0 {
        segments.push(format!("{done} done"));
    }
    if failed > 0 {
        segments.push(format!("{failed} failed"));
    }
    if delegated > 0 {
        segments.push(format!("{delegated} delegated"));
    }
    if cancelled > 0 {
        segments.push(format!("{cancelled} cancelled"));
    }
    let header_label = if segments.is_empty() {
        format!("Subagents · {}", parts.len())
    } else {
        format!("Subagents · {}", segments.join(", "))
    };
    let group_state = if running > 0 {
        MobileSubagentState::Running
    } else if failed > 0 {
        MobileSubagentState::Failed
    } else if done > 0 {
        MobileSubagentState::Done
    } else if delegated > 0 {
        MobileSubagentState::Delegated
    } else {
        MobileSubagentState::Cancelled
    };

    let collapse_key = format!("{msg_id}:subagent-group-collapsed:{start_idx}");
    let toggle_key = collapse_key.clone();
    let collapsed = computed(move || expanded_tools.with(|set| set.contains(&collapse_key)));
    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();
    let msg_id_owned = msg_id.to_owned();

    view()
        .w_full()
        .min_w(px(0.))
        .gap_1p5()
        .child(
            press_target()
                .self_start()
                .min_h(px(44.))
                .py_1()
                .flex_row()
                .items_center()
                .gap_1p5()
                .active(|s| s.opacity(0.72))
                .child(mobile_subagent_indicator(group_state))
                .child(
                    text(header_label)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if group_state == MobileSubagentState::Running {
                            TEXT
                        } else {
                            MUTED
                        }),
                )
                .child(
                    text(move || if collapsed.get() { "▸" } else { "▾" })
                        .text_size(px(11.5))
                        .text_color(MUTED),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    toggle_mobile_key(expanded_tools, toggle_key.clone());
                }),
        )
        .child(when(
            move || !collapsed.get(),
            move || {
                let mut list = view().w_full().min_w(px(0.)).gap_2().pl_1();
                for (part_idx, part) in &owned_parts {
                    let key = format!("{msg_id_owned}:subagent:{part_idx}");
                    list = list.child(render_mobile_single_subagent(
                        ui,
                        state,
                        &key,
                        part,
                        expanded_tools,
                    ));
                }
                list
            },
        ))
        .into_element()
}

fn render_mobile_single_subagent(
    ui: Ui,
    state: MobileState,
    part_key: &str,
    part: &ChatContentPart,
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
    let toggle_row_key = row_key.clone();
    let row_key_check = row_key.clone();
    let expanded = computed(move || expanded_tools.with(|set| set.contains(&row_key_check)));

    let steps_key = format!("{row_key}:steps");
    let toggle_steps_key = steps_key.clone();
    let steps_key_check = steps_key.clone();
    let steps_expanded =
        computed(move || expanded_tools.with(|set| set.contains(&steps_key_check)));

    let visual = classify_mobile_subagent(status);
    let accent = mobile_subagent_accent(visual);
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

    let elapsed_el: Option<AnyElement> = match (*started_at, *finished_at) {
        (Some(start), Some(end)) if start > 0 => Some(
            mobile_footnote(crate::chats::state::format_elapsed_streaming(start, end))
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        (Some(start), None) if start > 0 && visual == MobileSubagentState::Running => {
            let elapsed_sig = signal(crate::chats::state::format_elapsed_streaming(
                start,
                ui.now_ms(),
            ));
            let timer = set_interval(Duration::from_millis(500), move || {
                let _ = elapsed_sig.try_set(crate::chats::state::format_elapsed_streaming(
                    start,
                    ui.now_ms(),
                ));
            });
            cleanup(move || drop(timer));
            Some(
                text(move || elapsed_sig.get())
                    .text_size(px(11.5))
                    .text_color(MUTED)
                    .tabular_nums()
                    .flex_shrink_0()
                    .into_element(),
            )
        }
        (Some(start), None) if start > 0 => Some(
            mobile_footnote(crate::chats::state::format_elapsed_streaming(
                start,
                ui.now_ms(),
            ))
            .tabular_nums()
            .flex_shrink_0()
            .into_element(),
        ),
        _ => None,
    };

    let (preview_text, preview_is_error) = if visual == MobileSubagentState::Failed {
        if let Some(err) = error.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(mobile_truncate_inline(err, 80)), true)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(mobile_truncate_inline(act, 80)), false)
        } else {
            (None, false)
        }
    } else if visual == MobileSubagentState::Done {
        if let Some(sum) = summary.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(mobile_truncate_inline(sum, 80)), false)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(mobile_truncate_inline(act, 80)), false)
        } else if !task.trim().is_empty() {
            (Some(mobile_truncate_inline(task, 80)), false)
        } else {
            (None, false)
        }
    } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
        (Some(mobile_truncate_inline(act, 80)), false)
    } else if !task.trim().is_empty() {
        (Some(mobile_truncate_inline(task, 80)), false)
    } else {
        (None, false)
    };

    let mut top_line = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(mobile_subagent_indicator(visual))
        .child(
            text(role_text)
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_shrink_0(),
        );
    if let Some(m) = model_text {
        top_line = top_line.child(
            view()
                .px_1p5()
                .py(px(1.))
                .rounded(px(4.))
                .bg(INSET)
                .flex_shrink_0()
                .child(text(m).text_size(px(10.5)).text_color(MUTED)),
        );
    }
    if let Some(elapsed) = elapsed_el {
        top_line = top_line.child(elapsed);
    }
    top_line = top_line.child(view().flex_1().min_w(px(0.))).child(
        text(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.5))
            .text_color(MUTED)
            .flex_shrink_0(),
    );

    let mut header_press = press_target()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(44.))
        .py_1()
        .justify_center()
        .gap_0p5()
        .active(|s| s.opacity(0.72))
        .on_press(move |_: &()| {
            trigger_haptic(Haptic::Selection);
            toggle_mobile_key(expanded_tools, toggle_row_key.clone());
        })
        .child(top_line);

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
        let open_tid = tid.to_owned();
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

    let task_owned = task.trim().to_owned();
    let steps_owned = steps.clone();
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

    view()
        .w_full()
        .min_w(px(0.))
        .pl_2p5()
        .py_0p5()
        .border_l(px(2.))
        .border_color(accent)
        .gap_1()
        .child(header_row)
        .child(when(
            move || expanded.get(),
            move || {
                let mut detail = view().w_full().min_w(px(0.)).pt_0p5().gap_1p5();
                if !task_owned.is_empty() {
                    detail = detail.child(mobile_footnote(task_owned.clone()));
                }
                if !steps_owned.is_empty() {
                    let count = steps_owned.len();
                    let steps_label = if count == 1 {
                        "Ran 1 tool".to_owned()
                    } else {
                        format!("Ran {count} tools")
                    };
                    let toggle_steps = toggle_steps_key.clone();
                    let steps_data = steps_owned.clone();
                    detail = detail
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
                                    text(steps_label)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(MUTED),
                                )
                                .child(
                                    text(move || if steps_expanded.get() { "▾" } else { "▸" })
                                        .text_size(px(11.))
                                        .text_color(MUTED),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    toggle_mobile_key(expanded_tools, toggle_steps.clone());
                                }),
                        )
                        .child(when(
                            move || steps_expanded.get(),
                            move || {
                                let mut col = view().w_full().min_w(px(0.)).pl_2().gap_1();
                                for step in &steps_data {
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
                                                .text_size(px(11.5))
                                                .text_color(color)
                                                .flex_shrink_0(),
                                        )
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
                                            text(mobile_truncate_inline(step_detail, 72))
                                                .text_size(px(11.5))
                                                .text_color(MUTED)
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
                    detail = detail.child(render_mobile_markdown(ui, sum));
                }
                if let Some(err) = error_owned.as_deref() {
                    detail = detail.child(
                        text(err.to_owned())
                            .text_size(px(12.5))
                            .text_color(ATTENTION),
                    );
                }
                detail
            },
        ))
        .into_element()
}

pub(crate) fn pending_action_options(act: &PendingAction) -> Vec<ActionCardOption> {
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
    if act.kind == "channel_pairing" {
        return vec![
            ActionCardOption {
                id: "approve".to_owned(),
                label: "Approve".to_owned(),
                style: Some("primary".to_owned()),
            },
            ActionCardOption {
                id: "reject".to_owned(),
                label: "Reject".to_owned(),
                style: Some("danger".to_owned()),
            },
        ];
    }
    vec![
        ActionCardOption {
            id: "approve".to_owned(),
            label: "Approve".to_owned(),
            style: Some("primary".to_owned()),
        },
        ActionCardOption {
            id: "deny".to_owned(),
            label: "Deny".to_owned(),
            style: Some("danger".to_owned()),
        },
    ]
}

pub(crate) fn render_mobile_action_card(
    ui: Ui,
    card: &ActionCard,
    live_action: Option<&PendingAction>,
) -> View {
    let effective_status = live_action
        .map(|a| a.status)
        .unwrap_or_else(|| PendingActionStatus::from_str_lossy(&card.status));
    let host_offline = live_action.is_some_and(|a| a.host_offline);
    let is_open = effective_status.is_open();

    if !is_open {
        return view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .py_1()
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
                        icon_tinted(Icon::Check, SUCCESS)
                            .w(px(13.))
                            .h(px(13.))
                            .flex_shrink_0(),
                    )
                    .child(
                        mobile_footnote(card.title.clone())
                            .truncate()
                            .flex_1()
                            .min_w(px(0.)),
                    ),
            )
            .child(status_pill(effective_status.as_str(), Tone::Neutral));
    }

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_3()
        .pr_3()
        .py_2p5()
        .rounded(px(8.))
        .bg(SURFACE)
        .border_l(px(2.))
        .border_color(ACCENT)
        .gap_2()
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .items_start()
                .justify_between()
                .gap_2()
                .child(
                    text(card.title.clone())
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(if host_offline {
                    status_pill("Host offline", Tone::Attention)
                } else {
                    status_pill("Needs You", Tone::Info)
                }),
        );

    if !card.body.trim().is_empty() {
        block = block.child(mobile_footnote(card.body.clone()).w_full().min_w(px(0.)));
    }

    let options = if card.options.is_empty() {
        vec![
            ActionCardOption {
                id: "approve".to_owned(),
                label: "Approve".to_owned(),
                style: Some("primary".to_owned()),
            },
            ActionCardOption {
                id: "deny".to_owned(),
                label: "Deny".to_owned(),
                style: Some("danger".to_owned()),
            },
        ]
    } else {
        card.options.clone()
    };

    let mut btn_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2();
    for opt in options {
        let aid = card.action_id.clone();
        let aid_busy = card.action_id.clone();
        let opt_id = opt.id.clone();
        let variant = match opt.style.as_deref() {
            Some("primary") => Variant::Primary,
            Some("danger") => Variant::Danger,
            _ => Variant::Quiet,
        };
        btn_row = btn_row.child(
            mobile_inline_button(opt.label.clone(), variant, move |_| {
                resolve_mobile_action(ui, aid.clone(), opt_id.clone());
            })
            .min_h(px(44.))
            .active(|s| s.opacity(0.72))
            .disabled(move || {
                host_offline || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))
            }),
        );
    }
    block = block.child(btn_row);

    block
}

fn is_mobile_outcome_report_tool(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("canban_report_outcome")
        || trimmed.to_ascii_lowercase().ends_with("report_outcome")
}

fn is_mobile_workflow_task_start_message(msg: &ChatMessage) -> bool {
    if msg.sender_kind == ChatSenderKind::System {
        let is_wf_sender = msg.sender_id.trim().starts_with("workflow:");
        let is_wf_key = msg
            .client_request_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| k.starts_with("wf:"));
        if is_wf_sender || is_wf_key {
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

fn extract_mobile_workflow_step_label(client_request_key: Option<&str>) -> Option<String> {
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

fn strip_mobile_markdown_prefix(line: &str) -> &str {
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

fn is_mobile_horizontal_rule_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3
        && (trimmed.bytes().all(|b| b == b'-')
            || trimmed.bytes().all(|b| b == b'*')
            || trimmed.bytes().all(|b| b == b'_')
            || trimmed.bytes().all(|b| b == b'='))
}

fn extract_mobile_workflow_brief_summary(raw: &str) -> String {
    let mut in_fence = false;
    let mut after_task_heading = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() || is_mobile_horizontal_rule_line(trimmed) {
            continue;
        }
        let stripped = strip_mobile_markdown_prefix(trimmed);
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
            || is_mobile_horizontal_rule_line(trimmed)
        {
            continue;
        }
        let stripped = strip_mobile_markdown_prefix(trimmed);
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
        if trimmed.is_empty()
            || trimmed.starts_with("```")
            || is_mobile_horizontal_rule_line(trimmed)
        {
            continue;
        }
        let stripped = strip_mobile_markdown_prefix(trimmed);
        if !stripped.is_empty() {
            return normalize_inline_text(stripped);
        }
    }

    "Workflow prompt".to_owned()
}

fn render_mobile_workflow_task_start(
    msg: &ChatMessage,
    timestamp: &str,
    expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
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

    let step_name =
        extract_mobile_workflow_step_label(msg.client_request_key.as_deref()).or_else(|| {
            embed_start.and_then(|e| {
                e.payload["step"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
        });
    let agent_handle = msg
        .profile_id
        .as_deref()
        .or_else(|| {
            embed_start.and_then(|e| {
                e.payload["profile_id"]
                    .as_str()
                    .or_else(|| e.payload["agent"].as_str())
            })
        })
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
        .map(|s| format!("@{s}"));

    let mut meta_parts: Vec<String> = Vec::new();
    match step_name {
        Some(step) => meta_parts.push(format!("Step · {step}")),
        None => meta_parts.push("Workflow Step".to_owned()),
    }
    if let Some(agent) = agent_handle {
        meta_parts.push(agent);
    }
    if !timestamp.is_empty() {
        meta_parts.push(timestamp.to_owned());
    }
    let header_meta = meta_parts.join(" · ");
    let summary_line = extract_mobile_workflow_brief_summary(&raw_prompt);

    render_mobile_task_brief_block(
        format!("wf-prompt:{}", msg.id),
        header_meta,
        summary_line,
        raw_prompt,
        expanded_tools,
    )
}

fn render_mobile_task_brief_block(
    expand_key: String,
    header_meta: String,
    summary_line: String,
    raw_prompt: String,
    expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
    let k_check = expand_key.clone();
    let is_open = computed(move || expanded_tools.with(|set| set.contains(&k_check)));
    let has_body = !raw_prompt.trim().is_empty();

    dynamic(move || {
        let open = is_open.get();
        let toggle_key = expand_key.clone();
        let mut header_row = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                text(header_meta.clone())
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(MUTED)
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .truncate(),
            );

        if has_body {
            header_row = header_row.child(
                press_target()
                    .px_2()
                    .py_1()
                    .rounded(px(6.))
                    .active(|s| s.bg(INSET).opacity(0.72))
                    .flex_shrink_0()
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        expanded_tools.update(|set| {
                            if !set.remove(&toggle_key) {
                                set.insert(toggle_key.clone());
                            }
                        });
                    })
                    .child(
                        text(if open { "Prompt ▾" } else { "Prompt ▸" })
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(MUTED),
                    ),
            );
        }

        let mut block = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .pl_2p5()
            .py_1p5()
            .border_l(px(2.))
            .border_color(ACCENT)
            .gap_1()
            .child(header_row)
            .child(
                text(summary_line.clone())
                    .text_size(px(13.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(TEXT)
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .truncate(),
            );

        if has_body && open {
            block = block.child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .mt_1()
                    .pt_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .child(text(raw_prompt.clone()).text_size(px(13.)).text_color(TEXT)),
            );
        }

        block.into_element()
    })
    .into_element()
}

struct MobileOutcomeReportData {
    outcome: String,
    summary: String,
    stage_or_step: Option<String>,
    commit_or_diff: Option<String>,
    card_id: Option<String>,
}

fn mobile_parse_json_value_or_string(val: &Value) -> Option<Value> {
    match val {
        Value::Object(_) => Some(val.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s.trim()).ok(),
        _ => None,
    }
}

fn mobile_json_str_field<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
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

fn mobile_outcome_data_from_tool_call(
    arguments: &Value,
    status: &str,
    output: Option<&Value>,
    error: Option<&str>,
    fallback_card_id: Option<&str>,
) -> MobileOutcomeReportData {
    let args_obj = mobile_parse_json_value_or_string(arguments).unwrap_or(Value::Null);
    let out_obj = output
        .and_then(mobile_parse_json_value_or_string)
        .unwrap_or(Value::Null);

    let outcome = mobile_json_str_field(&args_obj, &["outcome", "state", "status"])
        .or_else(|| mobile_json_str_field(&out_obj, &["outcome", "state", "status"]))
        .or_else(|| {
            let trimmed = status.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
        .unwrap_or("completed")
        .to_owned();

    let summary = mobile_json_str_field(&args_obj, &["summary", "message", "body", "reason"])
        .or_else(|| mobile_json_str_field(&out_obj, &["summary", "message", "body", "reason"]))
        .or_else(|| {
            output
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with('{'))
        })
        .or_else(|| error.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_owned();

    let stage_or_step = mobile_json_str_field(&args_obj, &["stage", "step"])
        .or_else(|| mobile_json_str_field(&out_obj, &["stage", "step"]))
        .map(str::to_owned);

    let commit_or_diff = mobile_json_str_field(&args_obj, &["commit", "diff_summary", "branch"])
        .or_else(|| mobile_json_str_field(&out_obj, &["commit", "diff_summary", "branch"]))
        .map(str::to_owned);

    let card_id = mobile_json_str_field(&args_obj, &["card_id"])
        .or_else(|| mobile_json_str_field(&out_obj, &["card_id"]))
        .or(fallback_card_id)
        .map(str::to_owned);

    MobileOutcomeReportData {
        outcome,
        summary,
        stage_or_step,
        commit_or_diff,
        card_id,
    }
}

fn mobile_outcome_data_from_embed(
    embed: &RichEmbed,
    fallback_card_id: Option<&str>,
) -> MobileOutcomeReportData {
    let outcome = mobile_json_str_field(&embed.payload, &["outcome", "state", "status"])
        .or_else(|| {
            embed
                .status
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("completed")
        .to_owned();

    let summary = mobile_json_str_field(&embed.payload, &["summary", "message", "body", "reason"])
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

    let stage_or_step =
        mobile_json_str_field(&embed.payload, &["stage", "step"]).map(str::to_owned);
    let commit_or_diff =
        mobile_json_str_field(&embed.payload, &["commit", "diff_summary", "branch"])
            .map(str::to_owned);
    let card_id = mobile_json_str_field(&embed.payload, &["card_id"])
        .or_else(|| {
            embed
                .resource_ref
                .as_ref()
                .filter(|r| r.kind == "card")
                .map(|r| r.id.as_str())
        })
        .or(fallback_card_id)
        .map(str::to_owned);

    MobileOutcomeReportData {
        outcome,
        summary,
        stage_or_step,
        commit_or_diff,
        card_id,
    }
}

fn mobile_outcome_visual_style(outcome: &str) -> (&'static str, String, ThemeColor) {
    match outcome.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "succeeded" | "ok" => ("✓", "Completed".to_owned(), SUCCESS),
        "blocked" | "needs_input" | "waiting" | "paused" => {
            ("!", "Blocked · Needs input".to_owned(), ATTENTION)
        }
        "failed" | "error" | "aborted" | "cancelled" | "canceled" => {
            ("×", "Failed".to_owned(), DANGER)
        }
        "backlog" | "returned" | "requeued" => ("↩", "Returned to Backlog".to_owned(), MUTED),
        other if !other.is_empty() => {
            let mut chars = other.chars();
            let title = match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Outcome".to_owned(),
            };
            ("•", title, ACCENT)
        }
        _ => ("•", "Outcome".to_owned(), ACCENT),
    }
}

fn render_mobile_outcome_report(
    ui: Ui,
    state: MobileState,
    data: MobileOutcomeReportData,
    timestamp: &str,
) -> View {
    let (icon_glyph, status_title, tone_color) = mobile_outcome_visual_style(&data.outcome);

    let mut header_left = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(
            text(icon_glyph)
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tone_color)
                .flex_shrink_0(),
        )
        .child(
            text(status_title)
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_shrink_0(),
        );
    if let Some(stage) = data.stage_or_step {
        header_left = header_left.child(
            text(format!("· {stage}"))
                .text_size(px(12.))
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
        header_row = header_row.child(mobile_footnote(timestamp.to_owned()).flex_shrink_0());
    }

    let mut block = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .pl_2p5()
        .py_2()
        .border_l(px(2.))
        .border_color(tone_color)
        .gap_1p5()
        .child(header_row);

    if !data.summary.trim().is_empty() {
        block = block.child(render_mobile_markdown(ui, &data.summary));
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
            let cid_diff = cid.clone();
            let cid_open = cid;
            footer = footer.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .child(mobile_inline_button("Diff", Variant::Quiet, move |_| {
                        trigger_haptic(Haptic::Selection);
                        state.push_card(cid_diff.clone(), CardSegment::Diff);
                    }))
                    .child(mobile_inline_button(
                        "Task ↗",
                        Variant::Quiet,
                        move |_| {
                            trigger_haptic(Haptic::Selection);
                            state.push_card(cid_open.clone(), CardSegment::Conversation);
                        },
                    )),
            );
        }

        block = block.child(footer);
    }

    block
}

fn is_mobile_activity_part(part: &ChatContentPart) -> bool {
    match part {
        ChatContentPart::ToolCall { name, .. } => !is_mobile_outcome_report_tool(name),
        ChatContentPart::Thinking { .. } => true,
        ChatContentPart::Text { text } => text.trim().is_empty(),
        _ => false,
    }
}

fn is_mobile_tool_done(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "done" | "ok" | "succeeded" | "failed" | "error" | "canceled" | "cancelled"
    )
}

fn is_mobile_tool_failed(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "failed" | "error" | "canceled" | "cancelled"
    )
}

fn render_mobile_tool_group(
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    expanded_tools: Signal<std::collections::BTreeSet<String>>,
) -> AnyElement {
    let first_tool_id = parts.iter().find_map(|p| match p {
        ChatContentPart::ToolCall { id, .. } if !id.trim().is_empty() => Some(id.trim()),
        _ => None,
    });
    let group_key = match first_tool_id {
        Some(tid) => format!("{msg_id}:m-tool-group:{tid}"),
        None => format!("{msg_id}:m-tool-group:{start_idx}"),
    };
    let k_check = group_key.clone();
    let is_open = computed(move || expanded_tools.with(|set| set.contains(&k_check)));

    let mut tool_count = 0usize;
    let mut failed_count = 0usize;
    let mut running_tool: Option<String> = None;
    let mut single_name = String::new();
    for part in parts {
        if let ChatContentPart::ToolCall { name, status, .. } = part {
            tool_count += 1;
            let normalized = normalize_inline_text(name);
            if tool_count == 1 {
                single_name = normalized.clone();
            }
            if !is_mobile_tool_done(status) {
                running_tool = Some(if normalized.is_empty() {
                    "tool".to_owned()
                } else {
                    normalized
                });
            }
            if is_mobile_tool_failed(status) {
                failed_count += 1;
            }
        }
    }
    let is_running = running_tool.is_some();
    let any_failed = failed_count > 0;
    let (summary_main, summary_count) = if let Some(active) = &running_tool {
        let count_suffix = (tool_count > 1).then(|| format!("· {tool_count} tools"));
        (format!("Running {active}"), count_suffix)
    } else if tool_count == 1 {
        let main = if single_name.is_empty() {
            "Ran 1 tool".to_owned()
        } else {
            single_name
        };
        (main, None)
    } else if failed_count > 0 {
        (
            format!("Ran {tool_count} tools ({failed_count} failed)"),
            None,
        )
    } else {
        (format!("Ran {tool_count} tools"), None)
    };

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
    let msg_id_owned = msg_id.to_owned();

    dynamic(move || {
        let open = is_open.get();
        let toggle_key = group_key.clone();
        let mut header = press_target()
            .w_full()
            .max_w(Percentage(1.0))
            .min_w(px(0.))
            .overflow_hidden()
            .min_h(px(44.))
            .py_1()
            .flex_row()
            .items_center()
            .gap_1p5()
            .active(|s| s.opacity(0.72))
            .on_press(move |_: &()| {
                expanded_tools.update(|set| {
                    if !set.remove(&toggle_key) {
                        set.insert(toggle_key.clone());
                    }
                });
            });
        header = if is_running {
            header.child(
                view()
                    .w(px(6.))
                    .h(px(6.))
                    .rounded(px(3.))
                    .bg(ACCENT)
                    .flex_shrink_0(),
            )
        } else if any_failed {
            header.child(
                text("×")
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(DANGER)
                    .flex_shrink_0(),
            )
        } else {
            header.child(
                text("✓")
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(SUCCESS)
                    .flex_shrink_0(),
            )
        };
        header = header.child(
            text(summary_main.clone())
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_running { TEXT } else { MUTED })
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        );
        if let Some(ref count_text) = summary_count {
            header = header.child(
                text(count_text.clone())
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(MUTED)
                    .flex_shrink_0(),
            );
        }
        header = header.child(
            text(if open { "▾" } else { "▸" })
                .text_size(px(11.))
                .text_color(MUTED)
                .flex_shrink_0(),
        );

        let mut container = view()
            .w_full()
            .max_w(Percentage(1.0))
            .min_w(px(0.))
            .overflow_hidden()
            .gap_1()
            .child(header);
        if open {
            if owned_parts.len() == 1
                && let ChatContentPart::ToolCall { output, error, .. } = &owned_parts[0].1
            {
                let mut detail = view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .pl_2p5()
                    .border_l(px(1.))
                    .border_color(BORDER)
                    .gap_1();
                if let Some(err) = error.as_deref().filter(|s| !s.is_empty()) {
                    detail =
                        detail.child(text(err.to_owned()).text_size(px(12.)).text_color(DANGER));
                } else if let Some(out) = output.as_ref().filter(|v| !v.is_null()) {
                    let s = out
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| serde_json::to_string_pretty(out).unwrap_or_default());
                    detail = detail.child(mobile_footnote(s));
                }
                container = container.child(detail);
                return container;
            }
            let mut list = view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .pl_2p5()
                .border_l(px(1.))
                .border_color(if is_running {
                    ACCENT
                } else if any_failed {
                    DANGER
                } else {
                    BORDER
                })
                .gap_1p5();
            for (part_idx, part) in &owned_parts {
                match part {
                    ChatContentPart::Thinking { text: thought } => {
                        let non_empty: Vec<&str> = thought
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .collect();
                        let first_line = non_empty.first().copied().unwrap_or("");
                        let preview = if non_empty.len() > 1 {
                            format!("{first_line}…")
                        } else {
                            first_line.to_owned()
                        };
                        let t_key = format!("{msg_id_owned}:m-thought:{part_idx}");
                        let t_check = t_key.clone();
                        let t_open =
                            computed(move || expanded_tools.with(|set| set.contains(&t_check)));
                        let full = thought.trim().to_owned();
                        list = list.child(
                            view()
                                .w_full()
                                .gap_1()
                                .child(
                                    press_target()
                                        .w_full()
                                        .min_h(px(44.))
                                        .py_1()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .active(|s| s.opacity(0.72))
                                        .child(
                                            text(move || if t_open.get() { "▾" } else { "▸" })
                                                .text_size(px(11.))
                                                .text_color(MUTED),
                                        )
                                        .child(
                                            text("Thought")
                                                .text_size(px(11.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(MUTED)
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            text(preview)
                                                .text_size(px(11.5))
                                                .text_color(MUTED)
                                                .truncate()
                                                .min_w(px(0.))
                                                .flex_1(),
                                        )
                                        .on_press(move |_: &()| {
                                            expanded_tools.update(|set| {
                                                if !set.remove(&t_key) {
                                                    set.insert(t_key.clone());
                                                }
                                            });
                                        }),
                                )
                                .child(when(
                                    move || t_open.get(),
                                    move || view().pl_3().child(mobile_footnote(full.clone())),
                                )),
                        );
                    }
                    ChatContentPart::ToolCall {
                        id,
                        name,
                        status,
                        output,
                        error,
                        ..
                    } => {
                        let item_key = if id.is_empty() {
                            format!("{msg_id_owned}:t:{part_idx}")
                        } else {
                            format!("{msg_id_owned}:{id}")
                        };
                        let i_check = item_key.clone();
                        let item_open =
                            computed(move || expanded_tools.with(|set| set.contains(&i_check)));
                        let toggle_item = item_key.clone();
                        let glyph = if !is_mobile_tool_done(status) {
                            "●"
                        } else if is_mobile_tool_failed(status) {
                            "×"
                        } else {
                            "✓"
                        };
                        let glyph_color = if !is_mobile_tool_done(status) {
                            ACCENT
                        } else if is_mobile_tool_failed(status) {
                            DANGER
                        } else {
                            SUCCESS
                        };
                        let err_owned = error.clone();
                        let out_owned = output.clone();
                        let item_name = normalize_inline_text(name);
                        list = list.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .gap_1()
                                .child(
                                    press_target()
                                        .w_full()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .min_h(px(44.))
                                        .py_1()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .active(|s| s.opacity(0.72))
                                        .child(
                                            text(glyph)
                                                .text_size(px(11.5))
                                                .text_color(glyph_color)
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            text(item_name)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(TEXT)
                                                .truncate()
                                                .min_w(px(0.))
                                                .flex_1(),
                                        )
                                        .child(
                                            text(move || if item_open.get() { "▾" } else { "▸" })
                                                .text_size(px(11.))
                                                .text_color(MUTED)
                                                .flex_shrink_0(),
                                        )
                                        .on_press(move |_: &()| {
                                            expanded_tools.update(|set| {
                                                if !set.remove(&toggle_item) {
                                                    set.insert(toggle_item.clone());
                                                }
                                            });
                                        }),
                                )
                                .child(when(
                                    move || item_open.get(),
                                    move || {
                                        if let Some(err) =
                                            err_owned.as_deref().filter(|s| !s.is_empty())
                                        {
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .pl_3()
                                                .child(
                                                    text(err.to_owned())
                                                        .text_size(px(12.))
                                                        .text_color(DANGER),
                                                )
                                                .into_element()
                                        } else if let Some(out) =
                                            out_owned.as_ref().filter(|v| !v.is_null())
                                        {
                                            let s = out.as_str().map(str::to_owned).unwrap_or_else(
                                                || {
                                                    serde_json::to_string_pretty(out)
                                                        .unwrap_or_default()
                                                },
                                            );
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .pl_3()
                                                .child(mobile_footnote(s))
                                                .into_element()
                                        } else {
                                            view().into_element()
                                        }
                                    },
                                )),
                        );
                    }
                    _ => {}
                }
            }
            container = container.child(list);
        }
        container
    })
    .into_element()
}
