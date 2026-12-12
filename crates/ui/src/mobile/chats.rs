//! Mobile Chats root tab & pushed Chat thread view:
//! - Root list: operating host Primary Bot, decoupled ACP runtime cold-start check,
//!   and per-host custom Bots (`+ New Bot`).
//! - Pushed thread (`MobileRoute::Chat { thread_id }`): ultra-minimal flat canvas with unified
//!   ACP runtime/model/mode pill, collapsible sticky `Needs You (N)` bar (global for `Main`,
//!   per-Bot filtered for Project/Custom Bots), rich Markdown rendering (Copy action),
//!   inline `ActionCard` buttons wired to `action.resolve`, collapsible Tool Calls, Diff summaries,
//!   animated streaming indicator, in-flight `Queue` + `Stop` (with queue bar `Steer`),
//!   and Bot Settings (`Strict`/`Auto`, `Schedules`, `Memory`, Enable/Delete).
use super::{
    CardSegment, MobileSheet, MobileState, MobileTab,
    chrome::{
        MOBILE_BODY, disclosure_chevron, empty_state, hairline_divider, hairline_list_inset,
        is_android, is_ios, is_mobile_os, mobile_button, mobile_field, mobile_footnote,
        mobile_inline_button, mobile_sheet, mobile_title, offline_sync_banner, section_header,
        tab_scroll_bottom_pad, trigger_haptic,
    },
};
use crate::chats::{
    commands as chat_commands,
    state::{
        self as chat_state, AcpRuntimesState, bot_acp_pill_label, bot_effective_acp_agent,
        has_available_acp_runtime, is_main_bot, is_main_bot_id, is_main_thread_id,
        strip_host_prefix,
    },
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, AppEvent, Bot, BotCommandInfo, BotSchedule,
    BotScope, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThreadSummary,
    MAIN_BOT_ID, PendingAction, PendingActionStatus, PermissionPolicy, PermissionPreset, RichEmbed,
    ThreadOwner, bot_thread_id,
};
use canban_ui_kit::{tokens::*, *};
use nsh_base::{MenuButtonItem, menu_button, nav_page};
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
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("chief") {
            "Mentat".to_owned()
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

fn bot_matches_query(row: &BotChannelRow, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let mut fields = vec![
        format_bot_title(&row.name, row.is_main),
        row.name.clone(),
        row.slug.clone(),
        row.host_name.clone(),
    ];
    if row.is_main {
        fields.push("main".to_owned());
        fields.push("mentat".to_owned());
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
                        .text_size(px(MOBILE_BODY)),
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
                let name = role.trim();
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
                let name = role.trim();
                return if name.is_empty() {
                    "Running subagent…".to_owned()
                } else {
                    format!("Running {name}…")
                };
            }
            Some(ChatContentPart::ToolCall { name, .. }) if !name.trim().is_empty() => {
                return format!("Running {}…", name.trim());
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

fn mobile_chip(
    title: impl Into<String>,
    mark: Option<Icon>,
    selected: impl Fn() -> bool + 'static,
    press: impl Fn(&()) + 'static,
) -> nsh_base::ButtonElement {
    compact_segment(title, mark, selected, press)
        .min_h(px(44.))
        .px_3()
        .rounded(px(8.))
        .active(|s| s.opacity(0.72))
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
    ui.snapshot.with(|s| {
        let needs_you = crate::chats::needs_you_count(s);
        let unread: usize = s.chat_threads.iter().map(|t| t.unread_count as usize).sum();
        needs_you.max(unread)
    })
}

#[derive(Clone, PartialEq)]
struct BotChannelRow {
    bot_id: String,
    thread_id: String,
    slug: String,
    name: String,
    host_name: String,
    acp_agent: String,
    acp_label: String,
    is_main: bool,
    enabled: bool,
    needs_you: usize,
    unread: u64,
    preview: Option<String>,
    active_state: Option<AcpSessionState>,
}

#[derive(Clone, PartialEq)]
struct MobileHostBotGroup {
    host_id: String,
    host_name: String,
    bots: Vec<BotChannelRow>,
}

#[derive(Clone, PartialEq)]
struct ChatsListModel {
    has_acp_runtime: bool,
    installed_acp_count: usize,
    show_onboarding: bool,
    search_active: bool,
    main: Option<BotChannelRow>,
    multi_host: bool,
    host_groups: Vec<MobileHostBotGroup>,
}

fn build_chats_list_model(ui: Ui) -> ChatsListModel {
    let profiles = ui.profiles.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    let installed_acp_count = runtimes.runtimes.iter().filter(|r| r.installed).count();
    let query = ui.chats.bot_search.get().trim().to_owned();
    let search_active = !query.is_empty();
    let hosts = ui.hosts.get();
    ui.snapshot.with(|s| {
        let total_open_actions = s
            .pending_actions
            .iter()
            .filter(|a| a.status.is_open())
            .count();
        let operating_host = chat_state::operating_host_id(&hosts, s);

        let mut ordered_hosts: Vec<(String, String)> = if !hosts.is_empty() {
            hosts
                .iter()
                .map(|h| (h.id.clone(), h.name.clone()))
                .collect()
        } else if !s.host_summaries.is_empty() {
            s.host_summaries
                .values()
                .map(|h| (h.id.clone(), h.name.clone()))
                .collect()
        } else {
            vec![(
                operating_host.clone(),
                s.host_display_name(&operating_host).to_owned(),
            )]
        };

        ordered_hosts.sort_by(|a, b| {
            let a_op = a.0 == operating_host;
            let b_op = b.0 == operating_host;
            b_op.cmp(&a_op)
                .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
        });

        let make_row = |bot: &Bot| -> BotChannelRow {
            let main_bot = is_main_bot(bot);
            let expected_tid = bot_thread_id(&bot.id);
            let thread = s.chat_threads.iter().find(|t| {
                t.id == expected_tid
                    || t.bot_id.as_deref() == Some(bot.id.as_str())
                    || (main_bot && s.host_of(&t.id) == operating_host && is_main_thread_id(&t.id))
                    || (t.owner.owner_kind() == "bot" && t.owner.owner_id() == bot.id)
            });
            let thread_id = thread
                .map(|t| t.id.clone())
                .unwrap_or_else(|| expected_tid.clone());
            let active_state = s
                .acp_sessions
                .iter()
                .find(|a| a.thread_id == thread_id && a.state.is_active())
                .map(|a| a.state)
                .or_else(|| thread.and_then(|t| t.active_acp_state));
            let needs_you = if main_bot {
                total_open_actions
            } else {
                s.pending_actions
                    .iter()
                    .filter(|a| a.status.is_open() && a.thread_id == thread_id)
                    .count()
            };
            let host_id = s.host_of(&bot.id).to_owned();
            BotChannelRow {
                bot_id: bot.id.clone(),
                thread_id,
                slug: bot.slug.clone(),
                name: bot.name.clone(),
                host_name: s.host_display_name(&host_id).to_owned(),
                acp_agent: bot_effective_acp_agent(bot, &runtimes),
                acp_label: bot_acp_pill_label(bot, &runtimes),
                is_main: main_bot,
                enabled: bot.enabled,
                needs_you,
                unread: thread.map(|t| t.unread_count).unwrap_or(0),
                preview: thread.and_then(|t| t.last_preview.clone()),
                active_state,
            }
        };

        let mut main: Option<BotChannelRow> = None;
        let mut bots_by_host: BTreeMap<String, Vec<BotChannelRow>> = BTreeMap::new();

        for bot in s.bots.iter() {
            let main_bot = is_main_bot(bot);
            let host_id = s.host_of(&bot.id).to_owned();
            if main_bot && host_id != operating_host {
                continue;
            }
            let row = make_row(bot);
            if main_bot {
                if main.is_none() {
                    main = Some(row);
                }
            } else {
                bots_by_host.entry(host_id).or_default().push(row);
            }
        }

        // Always surface pinned Main even before snapshot bots populate.
        if main.is_none() {
            let thread = s.chat_threads.iter().find(|t| {
                s.host_of(&t.id) == operating_host
                    && (is_main_thread_id(&t.id) || t.bot_id.as_deref().is_some_and(is_main_bot_id))
            });
            let main_name = thread
                .map(|t| t.title.clone())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "Mentat".to_owned());
            let default_agent = if runtimes.default_acp_agent.is_empty() {
                "agy".to_owned()
            } else {
                runtimes.default_acp_agent.clone()
            };
            main = Some(BotChannelRow {
                bot_id: MAIN_BOT_ID.to_owned(),
                thread_id: thread
                    .map(|t| t.id.clone())
                    .unwrap_or_else(|| chat_state::find_main_thread_id(s)),
                slug: "main".to_owned(),
                name: main_name,
                host_name: s.host_display_name(&operating_host).to_owned(),
                acp_agent: default_agent.clone(),
                acp_label: default_agent,
                is_main: true,
                enabled: true,
                needs_you: total_open_actions,
                unread: thread.map(|t| t.unread_count).unwrap_or(0),
                preview: thread.and_then(|t| t.last_preview.clone()),
                active_state: thread.and_then(|t| t.active_acp_state),
            });
        }

        if search_active {
            if let Some(m) = &main
                && !bot_matches_query(m, &query)
            {
                main = None;
            }
            for list in bots_by_host.values_mut() {
                list.retain(|row| bot_matches_query(row, &query));
            }
        }

        for list in bots_by_host.values_mut() {
            list.sort_by(|a, b| b.enabled.cmp(&a.enabled).then_with(|| a.slug.cmp(&b.slug)));
        }

        for hid in bots_by_host.keys() {
            if !ordered_hosts.iter().any(|(id, _)| id == hid) {
                ordered_hosts.push((hid.clone(), s.host_display_name(hid).to_owned()));
            }
        }

        let multi_host = ordered_hosts.len() >= 2;
        let host_groups = if multi_host {
            ordered_hosts
                .into_iter()
                .filter_map(|(hid, hname)| {
                    let bots = bots_by_host.remove(&hid).unwrap_or_default();
                    if search_active && bots.is_empty() {
                        return None;
                    }
                    Some(MobileHostBotGroup {
                        host_id: hid,
                        host_name: hname,
                        bots,
                    })
                })
                .collect()
        } else {
            let mut all_bots: Vec<BotChannelRow> = bots_by_host.into_values().flatten().collect();
            all_bots.sort_by(|a, b| b.enabled.cmp(&a.enabled).then_with(|| a.slug.cmp(&b.slug)));
            if search_active && all_bots.is_empty() {
                Vec::new()
            } else {
                vec![MobileHostBotGroup {
                    host_id: operating_host,
                    host_name: "BOTS".to_owned(),
                    bots: all_bots,
                }]
            }
        };

        let show_onboarding = !has_acp_runtime;

        ChatsListModel {
            has_acp_runtime,
            installed_acp_count,
            show_onboarding,
            search_active,
            main,
            multi_host,
            host_groups,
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

fn channel_row(row: BotChannelRow, state: MobileState) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_active = row.active_state.is_some_and(|st| st.is_active());
    let title = format_bot_title(&row.name, row.is_main);
    let preview_text = row
        .preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 72))
        .filter(|s| !s.is_empty());
    let fallback_sub = if row.is_main {
        row.acp_label.clone()
    } else {
        format!("@{}", row.slug)
    };
    let provider_icon = crate::profiles::agent_icon(&row.acp_agent);

    let secondary_row: Option<AnyElement> = if let Some(preview) = preview_text {
        Some(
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
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .opacity(0.78)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .into_element(),
        )
    } else if !fallback_sub.trim().is_empty() {
        Some(mobile_footnote(fallback_sub).truncate().into_element())
    } else {
        None
    };

    press_target()
        .w_full()
        .min_h(px(58.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .active(|s| s.bg(INSET).opacity(0.72))
        .child(
            view()
                .flex_1()
                .min_w(px(0.))
                .gap_0p5()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .children((row.enabled && is_active).then(|| live_dot(ACCENT)))
                        .child(
                            icon_tinted(
                                provider_icon,
                                if !row.enabled {
                                    MUTED
                                } else if row.is_main {
                                    ACCENT
                                } else {
                                    MUTED
                                },
                            )
                            .w(px(15.))
                            .h(px(15.))
                            .flex_shrink_0(),
                        )
                        .child(
                            mobile_title(title)
                                .text_color(if !row.enabled {
                                    MUTED
                                } else if row.is_main {
                                    ACCENT
                                } else {
                                    TEXT
                                })
                                .truncate(),
                        )
                        .children((!row.enabled).then(|| status_pill("Disabled", Tone::Neutral))),
                )
                .children(secondary_row),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .flex_shrink_0()
                .children((row.enabled && row.needs_you > 0).then(|| {
                    view().px_2().py_0p5().rounded_full().bg(ACCENT_FILL).child(
                        text(format!("Needs You {}", row.needs_you))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(ON_ACCENT)
                            .tabular_nums(),
                    )
                }))
                .children(
                    (row.enabled && row.needs_you == 0 && row.unread > 0).then(|| {
                        view().px_1p5().py_0p5().rounded_full().bg(INSET).child(
                            text(row.unread.to_string())
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(TEXT)
                                .tabular_nums(),
                        )
                    }),
                )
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
                let icon_kind = crate::profiles::agent_icon(&rt.id);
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

fn acp_capability_selectors(
    ui: Ui,
    agent_sig: Signal<String>,
    model_sig: Signal<String>,
    mode_sig: Signal<String>,
) -> impl IntoElement {
    dynamic(move || {
        let cur_agent = agent_sig.get();
        let raw_rt = ui.chats.acp_runtimes.get();
        let rt_state = if raw_rt.loaded {
            raw_rt
        } else {
            AcpRuntimesState::fallback_preview()
        };
        let caps = rt_state
            .runtime(&cur_agent)
            .and_then(|r| r.capabilities.as_ref());
        let Some(c) = caps else {
            return view().into_element();
        };
        let mut sec = view().w_full().gap_3();
        if !c.models.is_empty() {
            let mut chips = view().flex_row().flex_wrap().gap_1p5();
            chips = chips.child(mobile_chip(
                "Default",
                None,
                move || model_sig.with(String::is_empty),
                move |_| model_sig.set(String::new()),
            ));
            for opt in &c.models {
                let id = opt.id.clone();
                let id_cmp = opt.id.clone();
                let lbl = if opt.name.trim().is_empty() {
                    opt.id.clone()
                } else {
                    opt.name.clone()
                };
                chips = chips.child(mobile_chip(
                    lbl,
                    None,
                    move || model_sig.with(|v| v == &id_cmp),
                    move |_| model_sig.set(id.clone()),
                ));
            }
            sec = sec.child(
                view()
                    .w_full()
                    .gap_1p5()
                    .child(section_header("MODEL", None))
                    .child(chips),
            );
        }
        if !c.modes.is_empty() {
            let mut chips = view().flex_row().flex_wrap().gap_1p5();
            chips = chips.child(mobile_chip(
                "Default",
                None,
                move || mode_sig.with(String::is_empty),
                move |_| mode_sig.set(String::new()),
            ));
            for opt in &c.modes {
                let id = opt.id.clone();
                let id_cmp = opt.id.clone();
                let lbl = if opt.name.trim().is_empty() {
                    opt.id.clone()
                } else {
                    opt.name.clone()
                };
                chips = chips.child(mobile_chip(
                    lbl,
                    None,
                    move || mode_sig.with(|v| v == &id_cmp),
                    move |_| mode_sig.set(id.clone()),
                ));
            }
            sec = sec.child(
                view()
                    .w_full()
                    .gap_1p5()
                    .child(section_header("MODE", None))
                    .child(chips),
            );
        }
        sec.into_element()
    })
}

pub(crate) fn new_bot_sheet_body(
    ui: Ui,
    state: MobileState,
    target_host_id: Option<String>,
) -> impl IntoElement {
    let default_agent = ui.chats.acp_runtimes.with_untracked(|r| {
        if !r.default_acp_agent.trim().is_empty() {
            r.default_acp_agent.clone()
        } else {
            "agy".to_owned()
        }
    });
    let initial_host = target_host_id
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| {
            let hosts = ui.hosts.get_untracked();
            ui.snapshot
                .with_untracked(|s| chat_state::operating_host_id(&hosts, s))
        });
    let name_sig = signal(String::new());
    let host_sig = signal(initial_host);
    let agent_sig = signal(default_agent);
    let model_sig = signal(String::new());
    let mode_sig = signal(String::new());
    let role_sig = signal(String::new());
    let preset_sig = signal(PermissionPreset::Strict);
    let saving = signal(false);
    let err_sig = signal(String::new());

    let submit = move || {
        let name = name_sig.get_untracked().trim().to_owned();
        if name.is_empty() || saving.get_untracked() {
            return;
        }
        let selected_host = host_sig.get_untracked().trim().to_owned();
        let acp_agent = agent_sig.get_untracked().trim().to_owned();
        let selected_model = model_sig.get_untracked().trim().to_owned();
        let selected_mode = mode_sig.get_untracked().trim().to_owned();
        let role = role_sig.get_untracked().trim().to_owned();
        let preset = preset_sig.get_untracked();
        trigger_haptic(Haptic::Selection);
        err_sig.set(String::new());

        if !crate::backend::is_connected() {
            let now_ms = ui.now_ms();
            let safe_slug = name
                .to_ascii_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect::<String>()
                .trim_matches('-')
                .to_owned();
            let slug_final = if safe_slug.is_empty() {
                "bot".to_owned()
            } else {
                safe_slug
            };
            let bot_id = format!("bot-local-{now_ms}");
            let thread_id = bot_thread_id(&bot_id);
            let bot = Bot {
                id: bot_id.clone(),
                slug: slug_final,
                name: name.clone(),
                scope: BotScope::Specialist,
                scope_id: None,
                profile_id: acp_agent.clone(),
                acp_agent,
                model: (!selected_model.is_empty()).then_some(selected_model),
                mode: (!selected_mode.is_empty()).then_some(selected_mode),
                role_instruction: role,
                enabled_toolsets: vec!["core".into(), "kanban".into()],
                permission_policy: PermissionPolicy::from_preset(preset),
                external_bindings: BTreeMap::new(),
                enabled: true,
                created_at: now_ms,
                updated_at: now_ms,
            };
            let summary = ChatThreadSummary {
                id: thread_id,
                owner: ThreadOwner::Bot { bot_id },
                scope_id: None,
                bot_id: Some(bot.id.clone()),
                title: name,
                pinned: false,
                last_message_at: now_ms,
                last_sequence: 0,
                last_read_sequence: 0,
                unread_count: 0,
                last_preview: None,
                active_acp_state: None,
                acp_agent: None,
                acp_model: None,
                archived: false,
                created_at: now_ms,
            };
            ui.snapshot.update(|s| {
                s.bots.push(bot);
                s.chat_threads.push(summary);
            });
            state.close_sheet();
            return;
        }

        saving.set(true);
        let mut params = json!({
            "name": name,
            "scope": "specialist",
            "role_instruction": role,
            "permission_mode": preset.as_str(),
        });
        if !selected_host.is_empty() {
            params["host_id"] = json!(selected_host);
        }
        if !acp_agent.is_empty() {
            params["acp_agent"] = json!(acp_agent);
        }
        if !selected_model.is_empty() {
            params["model"] = json!(selected_model);
        }
        if !selected_mode.is_empty() {
            params["mode"] = json!(selected_mode);
        }
        dispatch_complete(ui, "bot.create", params, move |res| {
            let _ = saving.try_set(false);
            match res {
                Ok(_) => {
                    state.close_sheet();
                }
                Err(err) => {
                    let _ = err_sig.try_set(err);
                }
            }
        });
    };

    view()
        .w_full()
        .gap_4()
        .child(when(
            move || !err_sig.with(String::is_empty),
            move || notice(move || err_sig.get(), Tone::Danger),
        ))
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("Name", None))
                .child(mobile_field(name_sig, "Bot")),
        )
        .child(dynamic(move || {
            let hosts = ui.hosts.get();
            if hosts.len() < 2 {
                return view().into_element();
            }
            let mut chips = view().flex_row().flex_wrap().gap_1p5();
            for host in hosts {
                let hid = host.id.clone();
                let hid_cmp = host.id.clone();
                let online = !host.is_offline();
                let lbl = if online {
                    host.name.clone()
                } else {
                    format!("{} (offline)", host.name)
                };
                chips = chips.child(
                    mobile_chip(
                        lbl,
                        None,
                        move || host_sig.with(|v| v == &hid_cmp),
                        move |_| {
                            if online {
                                host_sig.set(hid.clone());
                            }
                        },
                    )
                    .disabled(move || !online),
                );
            }
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("HOST", None))
                .child(chips)
                .into_element()
        }))
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("ACP AGENT", None))
                .child(acp_runtime_picker_list(
                    ui,
                    state,
                    agent_sig,
                    Some(Rc::new(move |_agent: String| {
                        model_sig.set(String::new());
                        mode_sig.set(String::new());
                    })),
                    Some(Rc::new(move || state.close_sheet())),
                )),
        )
        .child(acp_capability_selectors(ui, agent_sig, model_sig, mode_sig))
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("ROLE INSTRUCTION", None))
                .child(
                    mobile_field(role_sig, "Role prompt")
                        .multiline(true)
                        .min_h(px(84.)),
                ),
        )
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .child(section_header("PERMISSION MODE", None))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(mobile_chip(
                            "Strict",
                            None,
                            move || preset_sig.get() == PermissionPreset::Strict,
                            move |_| preset_sig.set(PermissionPreset::Strict),
                        ))
                        .child(mobile_chip(
                            "Auto",
                            None,
                            move || preset_sig.get() == PermissionPreset::Auto,
                            move |_| preset_sig.set(PermissionPreset::Auto),
                        )),
                ),
        )
        .child(
            mobile_button("Create Bot", Variant::Primary, move |_| submit())
                .disabled(move || saving.get() || name_sig.with(|s| s.trim().is_empty())),
        )
}

/// Root `Chats` tab screen.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let model = computed(move || build_chats_list_model(ui));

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
                .child(offline_sync_banner(ui, state, None))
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
                                    .placeholder("Search bots…")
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
                    let mut col = view().w_full().gap_5();

                    if m.show_onboarding && !m.search_active {
                        col = col.child(onboarding_checklist(&m, state));
                    }

                    if m.search_active
                        && m.main.is_none()
                        && m.host_groups.iter().all(|g| g.bots.is_empty())
                    {
                        return col
                            .child(empty_state(
                                Icon::Search,
                                Tone::Neutral,
                                "No matching bots",
                                "",
                                None,
                            ))
                            .into_element();
                    }

                    if let Some(main) = m.main {
                        col = col.child(
                            view()
                                .w_full()
                                .child(hairline_divider())
                                .child(channel_row(main, state))
                                .child(hairline_divider()),
                        );
                    }

                    for group in m.host_groups {
                        let heading = if m.multi_host {
                            group.host_name.to_uppercase()
                        } else {
                            "BOTS".to_owned()
                        };
                        let target_hid = if m.multi_host {
                            Some(group.host_id.clone())
                        } else {
                            None
                        };
                        let new_bot_btn = press_target()
                            .min_h(px(44.))
                            .px_3()
                            .py_2()
                            .rounded(px(8.))
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .active(|s| s.opacity(0.72))
                            .child(icon_tinted(Icon::Plus, ACCENT).w(px(14.)).h(px(14.)))
                            .child(
                                text("New Bot")
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ACCENT),
                            )
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                if !ui.chats.acp_runtimes.with_untracked(|r| r.loaded) {
                                    chat_state::refresh_acp_runtimes(ui);
                                }
                                state.open_sheet(MobileSheet::NewBot {
                                    host_id: target_hid.clone(),
                                });
                            })
                            .into_element();

                        if !group.bots.is_empty() {
                            let rows: Vec<AnyElement> = group
                                .bots
                                .into_iter()
                                .map(|row| channel_row(row, state))
                                .collect();
                            col = col.child(
                                view()
                                    .w_full()
                                    .gap_1()
                                    .child(
                                        view()
                                            .px_3()
                                            .child(section_header(heading, Some(new_bot_btn))),
                                    )
                                    .child(hairline_divider())
                                    .child(hairline_list_inset(rows, 16.0))
                                    .child(hairline_divider()),
                            );
                        } else if !m.show_onboarding {
                            col = col.child(
                                view()
                                    .w_full()
                                    .gap_1()
                                    .child(
                                        view()
                                            .px_3()
                                            .child(section_header(heading, Some(new_bot_btn))),
                                    )
                                    .child(hairline_divider()),
                            );
                        }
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
}

#[derive(Clone, PartialEq)]
struct ChatThreadViewModel {
    thread_id: String,
    bot_id: Option<String>,
    bot_slug: String,
    bot_name: String,
    bot_acp_agent: String,
    bot_model: Option<String>,
    bot_mode: Option<String>,
    bot_role_instruction: String,
    bot_permission_preset: PermissionPreset,
    bot_enabled: bool,
    title: String,
    acp_label: String,
    has_acp_runtime: bool,
    supports_image: bool,
    is_main: bool,
    scope_id: Option<String>,
    card_id: Option<String>,
    last_sequence: u64,
    active_acp_state: Option<AcpSessionState>,
    open_actions: Vec<PendingAction>,
    shell_terminal_id: Option<String>,
    bot_names: BTreeMap<String, (String, bool)>,
}

fn build_thread_view_model(ui: Ui, thread_id: &str) -> ChatThreadViewModel {
    let profiles = ui.profiles.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    ui.snapshot.with(|s| {
        let thread = s.chat_threads.iter().find(|t| t.id == thread_id);
        let bot = thread
            .and_then(|t| t.bot_id.as_deref())
            .and_then(|bid| s.bots.iter().find(|b| b.id == bid))
            .or_else(|| {
                if is_main_thread_id(thread_id) {
                    s.bots.iter().find(|b| is_main_bot(b))
                } else {
                    None
                }
            });
        let is_main = is_main_thread_id(thread_id) || bot.is_some_and(is_main_bot);
        let bot_name = bot
            .map(|b| b.name.clone())
            .or_else(|| thread.map(|t| t.title.clone()))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| {
                if is_main {
                    "Mentat".to_owned()
                } else {
                    "Chat".to_owned()
                }
            });
        let title = if bot.is_some() || is_main {
            format_bot_title(&bot_name, is_main)
        } else {
            bot_name.clone()
        };
        let bot_slug = bot.map(|b| b.slug.clone()).unwrap_or_else(|| {
            if is_main {
                "main".to_owned()
            } else {
                String::new()
            }
        });
        let bot_acp_agent = bot
            .map(|b| bot_effective_acp_agent(b, &runtimes))
            .unwrap_or_else(|| {
                if runtimes.default_acp_agent.is_empty() {
                    "agy".to_owned()
                } else {
                    runtimes.default_acp_agent.clone()
                }
            });
        let bot_model = bot.and_then(|b| b.model.clone());
        let bot_mode = bot.and_then(|b| b.mode.clone());
        let acp_label = bot
            .map(|b| bot_acp_pill_label(b, &runtimes))
            .unwrap_or_else(|| bot_acp_agent.clone());
        let supports_image = chat_state::bot_supports_image(&runtimes, bot);
        let bot_role_instruction = bot.map(|b| b.role_instruction.clone()).unwrap_or_default();
        let bot_permission_preset = bot
            .map(|b| b.permission_policy.preset())
            .unwrap_or(PermissionPreset::Strict);
        let bot_enabled = bot.map(|b| b.enabled).unwrap_or(true);
        let scope_id = thread
            .and_then(|t| t.scope_id.clone())
            .or_else(|| bot.and_then(|b| b.scope_id.clone()));
        let card_id = thread
            .and_then(|t| (t.owner.owner_kind() == "card").then(|| t.owner.owner_id().to_owned()));
        let active_acp_state = s
            .acp_sessions
            .iter()
            .find(|a| a.thread_id == thread_id && a.state.is_active())
            .map(|a| a.state)
            .or_else(|| thread.and_then(|t| t.active_acp_state));

        let open_actions: Vec<PendingAction> = s
            .pending_actions
            .iter()
            .filter(|a| a.status.is_open() && (is_main || a.thread_id == thread_id))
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

        ChatThreadViewModel {
            thread_id: thread_id.to_owned(),
            bot_id: bot.map(|b| b.id.clone()),
            bot_slug,
            bot_name,
            bot_acp_agent,
            bot_model,
            bot_mode,
            bot_role_instruction,
            bot_permission_preset,
            bot_enabled,
            title,
            acp_label,
            has_acp_runtime,
            supports_image,
            is_main,
            scope_id,
            card_id,
            last_sequence: thread.map(|t| t.last_sequence).unwrap_or(0),
            active_acp_state,
            open_actions,
            shell_terminal_id,
            bot_names,
        }
    })
}

fn bot_settings_sheet_body(
    ui: Ui,
    state: MobileState,
    m: ChatThreadViewModel,
    open: Signal<bool>,
) -> impl IntoElement {
    let tab_sig = signal(0u8); // 0 = Settings, 1 = Memory
    let name_sig = signal(m.bot_name.clone());
    let agent_sig = signal(m.bot_acp_agent.clone());
    let model_sig = signal(m.bot_model.clone().unwrap_or_default());
    let mode_sig = signal(m.bot_mode.clone().unwrap_or_default());
    let role_sig = signal(m.bot_role_instruction.clone());
    let preset_sig = signal(m.bot_permission_preset);
    let enabled_sig = signal(m.bot_enabled);
    let saving = signal(false);
    let err_sig = signal(String::new());
    let confirm_delete = signal(false);
    let new_sched_open = signal(false);
    let sched_name_sig = signal(String::new());
    let sched_cron_sig = signal("0 9 * * *".to_owned());
    let sched_prompt_sig = signal(String::new());
    let sched_busy = signal(false);
    let sched_err = signal(String::new());
    let mem_content_sig = signal(String::new());
    let mem_rev_sig = signal(0u64);
    let mem_loading = signal(false);
    let mem_loaded = signal(false);
    let mem_saving = signal(false);
    let mem_err = signal(String::new());

    let bot_id = m.bot_id.clone().unwrap_or_else(|| MAIN_BOT_ID.to_owned());
    let is_main = m.is_main;

    let close_all = Rc::new(move || {
        let _ = open.try_set(false);
        let _ = ui.chats.drawer_open.try_set(false);
    });

    let save = {
        let bid = bot_id.clone();
        let close_cb = close_all.clone();
        move || {
            let new_name = name_sig.get_untracked().trim().to_owned();
            if new_name.is_empty() || saving.get_untracked() {
                return;
            }
            let new_agent = agent_sig.get_untracked().trim().to_owned();
            let new_model = model_sig.get_untracked().trim().to_owned();
            let new_mode = mode_sig.get_untracked().trim().to_owned();
            let new_role = role_sig.get_untracked();
            let new_preset = preset_sig.get_untracked();
            trigger_haptic(Haptic::Selection);
            err_sig.set(String::new());

            if !crate::backend::is_connected() {
                let bid_local = bid.clone();
                ui.snapshot.update(|s| {
                    if let Some(b) = s.bots.iter_mut().find(|b| b.id == bid_local) {
                        b.name = new_name.clone();
                        if !is_main {
                            let derived = canban_types::sanitize_bot_slug(&new_name);
                            if !derived.is_empty() && !canban_types::is_reserved_bot_slug(&derived)
                            {
                                b.slug = derived;
                            }
                        }
                        if !new_agent.is_empty() {
                            b.acp_agent = new_agent.clone();
                            b.profile_id = new_agent.clone();
                        }
                        b.model = (!new_model.is_empty()).then_some(new_model.clone());
                        b.mode = (!new_mode.is_empty()).then_some(new_mode.clone());
                        b.role_instruction = new_role.clone();
                        b.permission_policy = PermissionPolicy::from_preset(new_preset);
                    }
                    if let Some(t) = s
                        .chat_threads
                        .iter_mut()
                        .find(|t| t.bot_id.as_deref() == Some(bid_local.as_str()))
                    {
                        t.title = new_name.clone();
                    }
                });
                close_cb();
                return;
            }

            saving.set(true);
            let mut params = json!({
                "bot_id": bid,
                "name": new_name,
                "role_instruction": new_role,
                "permission_mode": new_preset.as_str(),
                "model": if new_model.is_empty() { Value::Null } else { json!(new_model) },
                "mode": if new_mode.is_empty() { Value::Null } else { json!(new_mode) },
            });
            if !new_agent.is_empty() {
                params["acp_agent"] = json!(new_agent);
            }
            let close_done = close_cb.clone();
            dispatch_complete(ui, "bot.update", params, move |res| {
                let _ = saving.try_set(false);
                match res {
                    Ok(_) => close_done(),
                    Err(err) => {
                        let _ = err_sig.try_set(err);
                    }
                }
            });
        }
    };

    let load_memory = {
        let bid = bot_id.clone();
        move || {
            if mem_loading.get_untracked() || mem_loaded.get_untracked() {
                return;
            }
            if !crate::backend::is_connected() {
                mem_loaded.set(true);
                mem_rev_sig.set(1);
                return;
            }
            mem_loading.set(true);
            mem_err.set(String::new());
            let bid_req = bid.clone();
            ui.spawn(async move {
                let res = ui
                    .call_pane_rpc("bot.memory.get", json!({ "bot_id": bid_req }))
                    .await;
                let _ = mem_loading.try_set(false);
                match res {
                    Ok(val) => {
                        let content = val["memory"]["content"].as_str().unwrap_or("").to_owned();
                        let rev = val["memory"]["revision"].as_u64().unwrap_or(1);
                        let _ = mem_content_sig.try_set(content);
                        let _ = mem_rev_sig.try_set(rev);
                        let _ = mem_loaded.try_set(true);
                    }
                    Err(err) => {
                        let _ = mem_err.try_set(err.to_string());
                    }
                }
            });
        }
    };

    let bot_id_for_scheds = bot_id.clone();
    let schedules = computed(move || {
        let bare = strip_host_prefix(&bot_id_for_scheds);
        ui.snapshot.with(|snap| {
            snap.bot_schedules
                .iter()
                .filter(|sc| {
                    sc.bot_id == bot_id_for_scheds || strip_host_prefix(&sc.bot_id) == bare
                })
                .cloned()
                .collect::<Vec<BotSchedule>>()
        })
    });

    let bot_id_sched_create = bot_id.clone();
    let bot_id_toggle = bot_id.clone();
    let bot_id_del = bot_id.clone();
    let bot_id_mem_save = bot_id.clone();
    let close_after_del = close_all.clone();

    view()
        .w_full()
        .gap_4()
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(mobile_chip(
                    "Settings",
                    None,
                    move || tab_sig.get() == 0,
                    move |_| tab_sig.set(0),
                ))
                .child(mobile_chip(
                    "Memory",
                    None,
                    move || tab_sig.get() == 1,
                    move |_| {
                        tab_sig.set(1);
                        load_memory();
                    },
                )),
        )
        .child(dynamic(move || {
            if tab_sig.get() == 1 {
                let bid_save = bot_id_mem_save.clone();
                return view()
                    .w_full()
                    .gap_3()
                    .child(section_header(
                        "MEMORY",
                        Some(
                            dynamic(move || {
                                let rev = mem_rev_sig.get();
                                if rev > 0 {
                                    mobile_footnote(format!("Rev {rev}")).into_element()
                                } else {
                                    view().into_element()
                                }
                            })
                            .into_element(),
                        ),
                    ))
                    .child(when(
                        move || !mem_err.with(String::is_empty),
                        move || notice(move || mem_err.get(), Tone::Danger),
                    ))
                    .child(when(
                        move || mem_loading.get(),
                        move || mobile_footnote("Loading…"),
                    ))
                    .child(
                        mobile_field(mem_content_sig, "Persistent memory")
                            .multiline(true)
                            .min_h(px(140.)),
                    )
                    .child(
                        mobile_button("Save Memory", Variant::Primary, move |_| {
                            if mem_saving.get_untracked() {
                                return;
                            }
                            if !crate::backend::is_connected() {
                                ui.notify("Bot memory saved");
                                return;
                            }
                            mem_saving.set(true);
                            mem_err.set(String::new());
                            let mut params = json!({
                                "bot_id": bid_save,
                                "content": mem_content_sig.get_untracked(),
                            });
                            let rev = mem_rev_sig.get_untracked();
                            if rev > 0 {
                                params["expected_revision"] = json!(rev);
                            }
                            dispatch_complete(ui, "bot.memory.update", params, move |res| {
                                let _ = mem_saving.try_set(false);
                                match res {
                                    Ok(val) => {
                                        let next_rev =
                                            val["memory"]["revision"].as_u64().unwrap_or(rev + 1);
                                        let _ = mem_rev_sig.try_set(next_rev);
                                        ui.notify("Bot memory saved");
                                    }
                                    Err(err) => {
                                        let _ = mem_err.try_set(err);
                                    }
                                }
                            });
                        })
                        .disabled(move || mem_loading.get() || mem_saving.get()),
                    )
                    .into_element();
            }

            let bid_sched = bot_id_sched_create.clone();
            let bid_toggle = bot_id_toggle.clone();
            let bid_del = bot_id_del.clone();
            let close_del = close_after_del.clone();
            let close_for_rt = close_all.clone();
            let save_fn = save.clone();

            view()
                .w_full()
                .gap_4()
                .child(when(
                    move || !err_sig.with(String::is_empty),
                    move || notice(move || err_sig.get(), Tone::Danger),
                ))
                .child(
                    view()
                        .w_full()
                        .gap_1p5()
                        .child(section_header("Name", None))
                        .child(mobile_field(name_sig, "Bot name")),
                )
                .child(
                    view()
                        .w_full()
                        .gap_1p5()
                        .child(section_header("ACP AGENT", None))
                        .child(acp_runtime_picker_list(
                            ui,
                            state,
                            agent_sig,
                            Some(Rc::new(move |_agent: String| {
                                model_sig.set(String::new());
                                mode_sig.set(String::new());
                            })),
                            Some(close_for_rt),
                        )),
                )
                .child(acp_capability_selectors(ui, agent_sig, model_sig, mode_sig))
                .child(
                    view()
                        .w_full()
                        .gap_1p5()
                        .child(section_header("ROLE INSTRUCTION", None))
                        .child(
                            mobile_field(role_sig, "Role prompt")
                                .multiline(true)
                                .min_h(px(84.)),
                        ),
                )
                .child(
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(section_header("PERMISSION MODE", None))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(mobile_chip(
                                    "Strict",
                                    None,
                                    move || preset_sig.get() == PermissionPreset::Strict,
                                    move |_| preset_sig.set(PermissionPreset::Strict),
                                ))
                                .child(mobile_chip(
                                    "Auto",
                                    None,
                                    move || preset_sig.get() == PermissionPreset::Auto,
                                    move |_| preset_sig.set(PermissionPreset::Auto),
                                )),
                        ),
                )
                .child(
                    view()
                        .w_full()
                        .gap_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(section_header("SCHEDULES", None))
                                .child(mobile_inline_button(
                                    move || {
                                        if new_sched_open.get() {
                                            "Cancel"
                                        } else {
                                            "+ Add"
                                        }
                                    },
                                    Variant::Quiet,
                                    move |_| {
                                        new_sched_open.update(|v| *v = !*v);
                                        sched_err.set(String::new());
                                    },
                                )),
                        )
                        .child(when(
                            move || !sched_err.with(String::is_empty),
                            move || notice(move || sched_err.get(), Tone::Danger),
                        ))
                        .child(when(
                            move || new_sched_open.get(),
                            move || {
                                let bid_c = bid_sched.clone();
                                view()
                                    .w_full()
                                    .gap_2()
                                    .pb_2()
                                    .border_b_1()
                                    .border_color(BORDER)
                                    .child(mobile_field(sched_name_sig, "Schedule name"))
                                    .child(mobile_field(sched_cron_sig, "0 9 * * *"))
                                    .child(
                                        mobile_field(sched_prompt_sig, "Prompt")
                                            .multiline(true)
                                            .min_h(px(84.)),
                                    )
                                    .child(
                                        mobile_button(
                                            "Create Schedule",
                                            Variant::Primary,
                                            move |_| {
                                                let nm = sched_name_sig
                                                    .get_untracked()
                                                    .trim()
                                                    .to_owned();
                                                let cr = sched_cron_sig
                                                    .get_untracked()
                                                    .trim()
                                                    .to_owned();
                                                let pr = sched_prompt_sig
                                                    .get_untracked()
                                                    .trim()
                                                    .to_owned();
                                                if nm.is_empty() || cr.is_empty() || pr.is_empty() {
                                                    sched_err.set(
                                                        "Name, cron, and prompt are required"
                                                            .into(),
                                                    );
                                                    return;
                                                }
                                                sched_busy.set(true);
                                                sched_err.set(String::new());
                                                dispatch_complete(
                                                    ui,
                                                    "bot.schedule.create",
                                                    json!({
                                                        "bot_id": bid_c,
                                                        "name": nm,
                                                        "cron": cr,
                                                        "prompt": pr,
                                                        "enabled": true,
                                                    }),
                                                    move |res| {
                                                        let _ = sched_busy.try_set(false);
                                                        match res {
                                                            Ok(_) => {
                                                                let _ =
                                                                    new_sched_open.try_set(false);
                                                                let _ = sched_name_sig
                                                                    .try_set(String::new());
                                                                let _ = sched_cron_sig.try_set(
                                                                    "0 9 * * *".to_owned(),
                                                                );
                                                                let _ = sched_prompt_sig
                                                                    .try_set(String::new());
                                                                ui.notify("Schedule created");
                                                            }
                                                            Err(err) => {
                                                                let _ = sched_err.try_set(err);
                                                            }
                                                        }
                                                    },
                                                );
                                            },
                                        )
                                        .disabled(move || sched_busy.get()),
                                    )
                            },
                        ))
                        .child(dynamic(move || {
                            let list = schedules.get();
                            if list.is_empty() {
                                return mobile_footnote("No schedules").into_element();
                            }
                            let rows: Vec<AnyElement> = list
                                .into_iter()
                                .map(|sc| {
                                    let sid_t = sc.id.clone();
                                    let sid_d = sc.id.clone();
                                    let next_on = !sc.enabled;
                                    view()
                                        .w_full()
                                        .py_2()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .gap_0p5()
                                                .child(mobile_title(sc.name).truncate())
                                                .child(
                                                    mobile_footnote(sc.cron)
                                                        .font_family(MONO_FONT)
                                                        .truncate(),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .child(mobile_chip(
                                                    if sc.enabled { "On" } else { "Off" },
                                                    None,
                                                    move || sc.enabled,
                                                    move |_| {
                                                        chat_state::toggle_bot_schedule(
                                                            ui,
                                                            sid_t.clone(),
                                                            next_on,
                                                        );
                                                    },
                                                ))
                                                .child(
                                                    compact_action(
                                                        "×",
                                                        Variant::Quiet,
                                                        move |_| {
                                                            chat_state::delete_bot_schedule(
                                                                ui,
                                                                sid_d.clone(),
                                                            );
                                                        },
                                                    )
                                                    .min_w(px(44.))
                                                    .min_h(px(44.))
                                                    .active(|s| s.opacity(0.72)),
                                                ),
                                        )
                                        .into_element()
                                })
                                .collect();
                            hairline_list_inset(rows, 0.0).into_element()
                        })),
                )
                .child(
                    mobile_button("Save", Variant::Primary, move |_| save_fn())
                        .disabled(move || saving.get() || name_sig.with(|s| s.trim().is_empty())),
                )
                .children((!is_main).then(|| {
                    view()
                        .w_full()
                        .pt_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(mobile_inline_button(
                            move || {
                                if enabled_sig.get() {
                                    "Disable"
                                } else {
                                    "Enable"
                                }
                            },
                            Variant::Secondary,
                            move |_| {
                                let next_en = !enabled_sig.get_untracked();
                                dispatch_complete(
                                    ui,
                                    "bot.update",
                                    json!({ "bot_id": bid_toggle, "enabled": next_en }),
                                    move |res| match res {
                                        Ok(_) => {
                                            let _ = enabled_sig.try_set(next_en);
                                            ui.notify(if next_en {
                                                "Bot enabled"
                                            } else {
                                                "Bot disabled"
                                            });
                                        }
                                        Err(err) => {
                                            let _ = err_sig.try_set(err);
                                        }
                                    },
                                );
                            },
                        ))
                        .child(dynamic(move || {
                            if confirm_delete.get() {
                                let bid_d = bid_del.clone();
                                let close_d = close_del.clone();
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(mobile_inline_button(
                                        "Cancel",
                                        Variant::Quiet,
                                        move |_| confirm_delete.set(false),
                                    ))
                                    .child(mobile_inline_button(
                                        "Confirm Delete",
                                        Variant::Danger,
                                        move |_| {
                                            let close_ok = close_d.clone();
                                            dispatch_complete(
                                                ui,
                                                "bot.delete",
                                                json!({ "bot_id": bid_d }),
                                                move |res| match res {
                                                    Ok(_) => {
                                                        close_ok();
                                                        ui.notify("Bot deleted");
                                                        state.pop();
                                                    }
                                                    Err(err) => {
                                                        let _ = err_sig.try_set(err);
                                                    }
                                                },
                                            );
                                        },
                                    ))
                                    .into_element()
                            } else {
                                mobile_inline_button("Delete Bot", Variant::Danger, move |_| {
                                    confirm_delete.set(true);
                                })
                                .into_element()
                            }
                        }))
                }))
                .into_element()
        }))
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
        "bot_settings" => {
            bot_settings_open.set(true);
        }
        "board" => {
            if let Some(pid) = m.scope_id.clone() {
                ui.project.set(pid);
            }
            state.select_tab(MobileTab::Board);
        }
        "diff" => {
            if let Some(cid) = m.card_id.clone() {
                state.push_card(cid, CardSegment::Diff);
            } else if let Some(pid) = m.scope_id.as_deref() {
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
            } else if let Some(pid) = m.scope_id.clone() {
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

/// Pushed mobile Chat thread page (`MobileRoute::Chat { thread_id }`).
pub fn pushed_page(ui: Ui, state: MobileState, thread_id: String) -> impl IntoElement {
    let model = computed({
        let tid = thread_id.clone();
        move || build_thread_view_model(ui, &tid)
    });

    let needs_you_expanded = signal(true);
    let initial_msgs = if !crate::backend::is_connected() {
        ui.chats.threads.with_untracked(|map| {
            map.get(&thread_id)
                .map(|st| st.messages.clone())
                .unwrap_or_default()
        })
    } else {
        Vec::new()
    };
    let messages: Signal<Vec<ChatMessage>> = signal(initial_msgs);
    let visible_limit = signal(10_usize);
    let hydrated = signal(false);
    let hydrate_timer = set_timeout(Duration::from_millis(16), move || {
        let _ = hydrated.try_set(true);
    });
    cleanup(move || drop(hydrate_timer));
    let loading = signal(false);
    let load_error = signal(String::new());
    let draft = signal(String::new());
    let sending = signal(false);
    let attached_images: Signal<Vec<MobileImageAttachment>> = signal(Vec::new());
    let queued: Signal<Vec<QueuedMobileMessage>> = signal(Vec::new());
    let expanded_tools: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let initial_drawer_open = if ui.chats.drawer_open.get_untracked() {
        ui.chats.drawer_open.set(false);
        true
    } else {
        false
    };
    let bot_settings_open = signal(initial_drawer_open);
    let fetch_epoch = stored(0u64);
    let bot_commands: Signal<Vec<BotCommandInfo>> = signal(Vec::new());
    let commands_epoch = stored(0u64);
    let commands_key = stored(Option::<(String, String)>::None);
    let commands_event_tick = signal(0u64);
    let last_commands_event_tick = stored(0u64);
    let send_seq = stored(0u64);
    let queue_seq = stored(0u64);
    let last_marked_read: Signal<Option<(String, u64)>> = signal(None);
    #[cfg(target_arch = "wasm32")]
    let delta_gap_tick = signal(0u64);
    #[cfg(target_arch = "wasm32")]
    let last_fetch_state =
        stored(Option::<(String, u64, u64, Option<AcpSessionState>, usize)>::None);

    #[cfg(target_arch = "wasm32")]
    {
        crate::backend_web::init_chat_outbox();
        let mut delta_rx = crate::backend_web::subscribe_chat_deltas();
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
                for patch in matching {
                    if !patch.apply_to(&mut list) {
                        needs_fallback = true;
                    }
                }
                if !messages.try_set(list) {
                    break;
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
        let acp_active = model
            .get()
            .active_acp_state
            .is_some_and(AcpSessionState::is_active);
        let msg_active = messages.with(|list| {
            list.iter()
                .any(|m| m.status == ChatMessageStatus::Streaming)
        });
        acp_active || msg_active
    });

    // Seed offline/Gallery preview queue when streaming and `ui.chats.draft` carries a queued sample.
    if !crate::backend::is_connected() && is_streaming.get_untracked() {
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
        #[cfg(target_arch = "wasm32")]
        {
            let gap_tick = delta_gap_tick.get();
            let fetch_key = (
                tid.clone(),
                gap_tick,
                seq,
                m.active_acp_state,
                m.open_actions.len(),
            );
            let prev = last_fetch_state.with(|s| s.clone());
            let local_max_seq = messages
                .with_untracked(|list| list.iter().map(|msg| msg.sequence).max().unwrap_or(0));
            let key_changed = prev.as_ref() != Some(&fetch_key);
            let seq_behind = seq > local_max_seq;
            if !key_changed && !seq_behind {
                return;
            }
            last_fetch_state.replace(Some(fetch_key));
        }
        let ticket = fetch_epoch.get().wrapping_add(1);
        fetch_epoch.replace(ticket);

        if !crate::backend::is_connected() {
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
        if messages.with_untracked(Vec::is_empty) {
            loading.set(true);
        }
        ui.spawn(async move {
            let tid_req = tid.clone();
            let res = crate::backend::call_routed_async(
                "chat.messages.list",
                json!({ "thread_id": tid_req, "limit": 200 }),
                None,
            )
            .await;
            if fetch_epoch.try_with(|v| *v) != Some(ticket) {
                return;
            }
            let _ = loading.try_set(false);
            match res {
                Ok(val) => {
                    let parsed: Vec<ChatMessage> = val
                        .get("messages")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    let last_seq = parsed.last().map(|msg| msg.sequence).unwrap_or(seq);
                    if !messages.try_set(parsed) {
                        return;
                    }
                    let _ = load_error.try_set(String::new());
                    let already_marked = last_marked_read.try_get().flatten().is_some_and(
                        |(marked_tid, marked_seq)| marked_tid == tid && marked_seq >= last_seq,
                    );
                    if last_seq > 0 && !already_marked {
                        let _ = last_marked_read.try_set(Some((tid.clone(), last_seq)));
                        let tid_read = tid.clone();
                        let _ = crate::backend::call_routed_async(
                            "chat.mark_read",
                            json!({ "thread_id": tid_read, "sequence": last_seq }),
                            None,
                        )
                        .await;
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    if !msg.contains("Chat thread not found") {
                        let _ = load_error.try_set(msg);
                    }
                }
            }
        });
    });

    // Listen for `bot_commands` events for the active Bot so mobile slash suggestions update live.
    if let Some(mut events_rx) = crate::backend::subscribe() {
        ui.spawn(async move {
            while let Some(first) = events_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = events_rx.try_recv() {
                    batch.push(more);
                }
                let Some(cur_tick) = commands_event_tick.try_get() else {
                    break;
                };
                let Some(active_bot_id) =
                    commands_key.try_with(|k| k.as_ref().map(|(id, _)| id.clone()))
                else {
                    break;
                };
                let matched = batch.iter().any(|ev| {
                    matches!(
                        ev.app_event(),
                        Some(AppEvent::Changed {
                            topic: "bot_commands" | "resync",
                            card_id,
                        }) if match (card_id, &active_bot_id) {
                            (None, _) => true,
                            (Some(target), Some(bid)) => {
                                target == bid
                                    || strip_host_prefix(target) == strip_host_prefix(bid)
                            }
                            (Some(_), None) => false,
                        }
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

    // Fetch `bot.commands.list` whenever the active Bot or its ACP runtime changes, or on event.
    effect(move || {
        let m = model.get();
        let next_key = m.bot_id.map(|bid| (bid, m.bot_acp_agent));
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

        let Some((bid, _agent)) = next_key else {
            bot_commands.set(Vec::new());
            return;
        };
        if key_changed {
            bot_commands.set(Vec::new());
        }
        if !crate::backend::is_connected() {
            return;
        }
        ui.spawn(async move {
            let bid_req = bid.clone();
            let res = crate::backend::call_routed_async(
                "bot.commands.list",
                json!({ "bot_id": bid_req }),
                None,
            )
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
            trigger_haptic(Haptic::Selection);
            let req_num = send_seq.get().wrapping_add(1);
            send_seq.replace(req_num);
            let client_request_key = format!("mob-chat:{tid_base}:{req_num}");

            if !crate::backend::is_connected() {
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
            let mut params = json!({
                "thread_id": tid_base,
                "text": text_val,
                "client_request_key": client_request_key,
            });
            if !images.is_empty() {
                params["images"] = Value::Array(images_json(&images));
            }
            dispatch_complete(ui, method, params, move |res| {
                let _ = sending.try_set(false);
                if res.is_ok() && clear_composer {
                    let _ = draft.try_set(String::new());
                    let _ = attached_images.try_set(Vec::new());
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
            if (text_val.is_empty() && imgs.is_empty()) || sending.get_untracked() {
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
            } else {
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

    let body = view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(
            view()
                .w_full()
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
                            let ic = crate::profiles::agent_icon(&m.bot_acp_agent);
                            let (pill_bg, pill_fg) = tone_colors(Tone::Neutral);
                            press_target()
                                .min_h(px(44.))
                                .min_w(px(0.))
                                .px_3()
                                .py_2()
                                .rounded_full()
                                .bg(pill_bg)
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .active(|s| s.opacity(0.72))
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
                                    chat_state::refresh_acp_runtimes(ui);
                                    bot_settings_open.set(true);
                                })
                                .into_element()
                        })),
                )
                .child(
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
                                    chat_state::refresh_acp_runtimes(ui);
                                    bot_settings_open.set(true);
                                }),
                        ),
                ),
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

            scroll().w_full().flex_1().min_h(px(0.)).child(
                view()
                    .w_full()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .child(when(
                        move || !load_error.with(String::is_empty),
                        move || notice(move || load_error.get(), Tone::Danger),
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
                            hydrated.get() && messages.with(|list| list.len() > visible_limit.get())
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
                            dynamic(move || {
                                let msg = msg_sig.get();
                                let is_first = idx_sig.get() == 0;
                                let env = msg_env.get();
                                let msg_ctx = MobileMessageCtx {
                                    ui,
                                    state,
                                    now_ms: ui.now_ms(),
                                    expanded_tools,
                                };
                                render_mobile_message(msg_ctx, &msg, is_first, &env)
                            })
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
                                let is_first = messages.with(Vec::is_empty) && idx_sig.get() == 0;
                                let mut row = view().w_full().min_w(px(0.)).gap_1p5().opacity(0.85);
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
                        || empty_state(Icon::MessageSquare, Tone::Neutral, "No messages", "", None),
                    ))
                    .child(when(
                        move || is_streaming.get(),
                        move || {
                            view()
                                .w_full()
                                .pt_2()
                                .border_t_1()
                                .border_color(BORDER)
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    view()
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
                                            .text_color(ACCENT),
                                        ),
                                )
                                .child(mobile_inline_button("Cancel", Variant::Quiet, move |_| {
                                    let tid_cancel = model.with_untracked(|m| m.thread_id.clone());
                                    ui.chats.cancelled_threads.update(|s| {
                                        s.insert(tid_cancel.clone());
                                    });
                                    dispatch(ui, "chat.cancel", json!({ "thread_id": tid_cancel }));
                                }))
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
                view()
                    .w_full()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(SURFACE)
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
                            .child(status_pill(format!("Queued ({count})"), Tone::Info))
                            .child(mobile_footnote(preview).text_color(TEXT).truncate()),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .flex_shrink_0()
                            .child(mobile_inline_button("Steer", Variant::Primary, move |_| {
                                steer_btn();
                            }))
                            .child(
                                press_target()
                                    .w(px(44.))
                                    .h(px(44.))
                                    .rounded(px(8.))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.bg(INSET).opacity(0.72))
                                    .accessibility_label(Some(SharedString::from(
                                        "Remove queued message",
                                    )))
                                    .child(icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        queued.update(|list| list.retain(|q| q.id != first_id));
                                    }),
                            ),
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
                                text("skill")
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
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .justify_center()
                            .rounded(px(12.))
                            .bg(INSET)
                            .border_1()
                            .border_color(BORDER)
                            .px_3p5()
                            .child(
                                nsh_base::input()
                                    .app_class("canban-composer-ta")
                                    .value(move || draft.get())
                                    .on_change(move |v: &str| draft.set(v.to_owned()))
                                    .multiline(true)
                                    .placeholder("Message…")
                                    .w_full()
                                    .min_w(px(0.))
                                    .min_h(px(44.))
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
                        if is_streaming.get() {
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
                                        press_target()
                                            .h(px(44.))
                                            .min_w(px(44.))
                                            .px_3p5()
                                            .rounded_full()
                                            .bg(SURFACE)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.72))
                                            .disabled(move || sending.get())
                                            .disabled_style(|s| s.opacity(0.4))
                                            .child(
                                                text("Queue")
                                                    .text_size(px(13.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(TEXT),
                                            )
                                            .on_press(move |_: &()| send_q())
                                    },
                                ))
                                .child(
                                    press_target()
                                        .w(px(44.))
                                        .h(px(44.))
                                        .rounded_full()
                                        .bg(DANGER)
                                        .items_center()
                                        .justify_center()
                                        .active(|s| s.opacity(0.72))
                                        .accessibility_label(Some(SharedString::from("Stop")))
                                        .child(
                                            icon_tinted(Icon::Stop, ON_ACCENT)
                                                .w(px(16.))
                                                .h(px(16.)),
                                        )
                                        .on_press(move |_: &()| {
                                            trigger_haptic(Haptic::Selection);
                                            ui.chats.cancelled_threads.update(|s| {
                                                s.insert(tid_stop.clone());
                                            });
                                            dispatch(
                                                ui,
                                                "chat.cancel",
                                                json!({ "thread_id": tid_stop }),
                                            );
                                        }),
                                )
                                .into_element()
                        } else {
                            let can_send = move || {
                                !sending.get()
                                    && (!draft.with(|d| d.trim().is_empty())
                                        || !attached_images.with(Vec::is_empty))
                            };
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .rounded_full()
                                .bg(move || {
                                    if can_send() {
                                        ACCENT_FILL.resolve()
                                    } else {
                                        BORDER.resolve()
                                    }
                                })
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .active(|s| s.opacity(0.72))
                                .disabled(move || !can_send())
                                .accessibility_label(Some(SharedString::from("Send")))
                                .child(
                                    icon_tinted(Icon::ArrowUp, ON_ACCENT)
                                        .w(px(18.))
                                        .h(px(18.))
                                        .opacity(
                                            move || {
                                                if can_send() { 1.0_f32 } else { 0.45_f32 }
                                            },
                                        ),
                                )
                                .on_press(move |_: &()| send_cb())
                                .into_element()
                        }
                    }))
                    .into_element()
            })
        })
        .child(dynamic(move || {
            if bot_settings_open.get() {
                let m = model.get_untracked();
                let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                    let _ = bot_settings_open.try_set(false);
                    let _ = ui.chats.drawer_open.try_set(false);
                });
                mobile_sheet(
                    "Bot Settings".into(),
                    false,
                    close_cb,
                    bot_settings_sheet_body(ui, state, m, bot_settings_open),
                )
                .into_element()
            } else {
                view().hidden().into_element()
            }
        }));

    let mut page = nav_page()
        .key(format!("chat:{thread_id}"))
        .header_visible(true)
        .header_large_title(false)
        .header_shadow_visible(false)
        .hides_bottom_bar_when_pushed(true)
        .header_style_with(|s| s.text_color(TEXT).tint_color(ACCENT))
        .title(move || model.get().title)
        .on_dismiss(move |_: &()| state.pop())
        .child(body);

    if is_ios() {
        page = page.header_right_items(move || {
            let m = model.get();
            let m_bot = m.clone();
            let m_board = m.clone();
            let m_diff = m.clone();
            let m_files = m.clone();
            #[cfg(not(target_arch = "wasm32"))]
            let m_shell = m.clone();
            vec![
                HeaderItem::symbol("ellipsis.circle")
                    .key("chat-workbench-menu")
                    .label("Workspace")
                    .menu(vec![
                        MenuItem::new("Bot Settings")
                            .symbol("slider.horizontal.3")
                            .on_select(move || {
                                handle_workbench_action(
                                    ui,
                                    state,
                                    &m_bot,
                                    "bot_settings",
                                    bot_settings_open,
                                )
                            }),
                        MenuItem::new("Board")
                            .symbol("rectangle.3.group")
                            .on_select(move || {
                                handle_workbench_action(
                                    ui,
                                    state,
                                    &m_board,
                                    "board",
                                    bot_settings_open,
                                )
                            }),
                        MenuItem::new("Diff")
                            .symbol("arrow.left.arrow.right")
                            .on_select(move || {
                                handle_workbench_action(
                                    ui,
                                    state,
                                    &m_diff,
                                    "diff",
                                    bot_settings_open,
                                )
                            }),
                        MenuItem::new("Files").symbol("folder").on_select(move || {
                            handle_workbench_action(ui, state, &m_files, "files", bot_settings_open)
                        }),
                        #[cfg(not(target_arch = "wasm32"))]
                        MenuItem::new("Shell")
                            .symbol("terminal")
                            .on_select(move || {
                                handle_workbench_action(
                                    ui,
                                    state,
                                    &m_shell,
                                    "shell",
                                    bot_settings_open,
                                )
                            }),
                    ]),
            ]
        });
    } else if is_android() {
        page = page.header_right(
            menu_button()
                .title("Workspace")
                .accessibility_label(Some(SharedString::from("Workspace menu")))
                .items(vec![
                    MenuButtonItem::new("bot_settings", "Bot Settings"),
                    MenuButtonItem::new("board", "Board"),
                    MenuButtonItem::new("diff", "Diff"),
                    MenuButtonItem::new("files", "Files"),
                    #[cfg(not(target_arch = "wasm32"))]
                    MenuButtonItem::new("shell", "Shell"),
                ])
                .on_select(move |id: &SharedString| {
                    let m = model.get_untracked();
                    handle_workbench_action(ui, state, &m, id.as_ref(), bot_settings_open);
                })
                .child(
                    view()
                        .w(px(44.))
                        .h(px(44.))
                        .items_center()
                        .justify_center()
                        .child(icon_tinted(Icon::More, ACCENT).w(px(21.)).h(px(21.))),
                ),
        );
    } else {
        // Gallery / desktop phone preview header with Back button + title + `⋯` menu.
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
                    view().flex_1().min_w(px(0.)).items_center().child(
                        text(move || model.get().title)
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(TEXT)
                            .truncate(),
                    ),
                )
                .child(
                    view().flex_shrink_0().child(
                        menu_button()
                            .title("Workspace")
                            .accessibility_label(Some(SharedString::from("Workspace menu")))
                            .items(vec![
                                MenuButtonItem::new("bot_settings", "Bot Settings"),
                                MenuButtonItem::new("board", "Board"),
                                MenuButtonItem::new("diff", "Diff"),
                                MenuButtonItem::new("files", "Files"),
                                #[cfg(not(target_arch = "wasm32"))]
                                MenuButtonItem::new("shell", "Shell"),
                            ])
                            .on_select(move |id: &SharedString| {
                                let m = model.get_untracked();
                                handle_workbench_action(
                                    ui,
                                    state,
                                    &m,
                                    id.as_ref(),
                                    bot_settings_open,
                                );
                            })
                            .child(
                                view()
                                    .w(px(44.))
                                    .h(px(44.))
                                    .items_center()
                                    .justify_center()
                                    .child(icon_tinted(Icon::More, ACCENT).w(px(20.)).h(px(20.))),
                            ),
                    ),
                ),
        );
    }

    page
}

fn dispatch_action_resolve(ui: Ui, action_id: String, opt_id: String) {
    trigger_haptic(Haptic::Selection);
    if !crate::backend::is_connected() {
        let aid = action_id.clone();
        ui.snapshot.update(|s| {
            if let Some(a) = s.pending_actions.iter_mut().find(|a| a.id == aid) {
                a.status = PendingActionStatus::Resolved;
            }
        });
        return;
    }
    let req_key = format!("mob-act:{action_id}:{opt_id}");
    let approved = matches!(
        opt_id.as_str(),
        "approve" | "allow" | "allow_once" | "allow_always" | "dispatch"
    );
    dispatch(
        ui,
        "action.resolve",
        json!({
            "action_id": action_id,
            "resolution_request_key": req_key,
            "option_id": opt_id,
            "decision": opt_id,
            "choice": opt_id,
            "approved": approved,
        }),
    );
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
        let opt_id = opt.id.clone();
        let variant = match opt.style.as_deref() {
            Some("primary") => Variant::Primary,
            Some("danger") => Variant::Danger,
            _ => Variant::Quiet,
        };
        btn_row = btn_row.child(
            mobile_inline_button(opt.label, variant, move |_| {
                dispatch_action_resolve(ui, aid.clone(), opt_id.clone());
            })
            .min_h(px(44.))
            .active(|s| s.opacity(0.72))
            .disabled(move || host_offline || ui.is_method_pending("action.resolve")),
        );
    }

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
                    text(act.title.clone())
                        .text_size(px(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(TEXT)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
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
                    .unwrap_or("Mentat");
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

    if !is_user {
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
            // Handled above by `is_mobile_activity_part` grouping.
            ChatContentPart::Thinking { .. } | ChatContentPart::ToolCall { .. } => {}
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
                ..
            } => {
                row = row.child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .pl_2p5()
                        .py_1()
                        .border_l(px(2.))
                        .border_color(ACCENT)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            text(if summary.trim().is_empty() {
                                format!("{files_changed} files changed")
                            } else {
                                summary.clone()
                            })
                            .text_size(px(13.5))
                            .text_color(TEXT)
                            .flex_1()
                            .min_w(px(0.)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .flex_shrink_0()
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
                                ),
                        ),
                );
            }
            ChatContentPart::RichEmbed(embed) => {
                if embed.kind == "card"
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
        }
        idx += 1;
    }

    if !is_user && msg.status == ChatMessageStatus::Streaming {
        let phase = streaming_phase_label(None, std::slice::from_ref(msg));
        row = row.child(
            view()
                .self_start()
                .flex_row()
                .items_center()
                .gap_1p5()
                .py_0p5()
                .child(view().w(px(6.)).h(px(6.)).rounded(px(3.)).bg(ACCENT))
                .child(
                    text(phase)
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED),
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
        MobileSubagentState::Running => live_dot(ACCENT).into_element(),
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
        let opt_id = opt.id.clone();
        let variant = match opt.style.as_deref() {
            Some("primary") => Variant::Primary,
            Some("danger") => Variant::Danger,
            _ => Variant::Quiet,
        };
        btn_row = btn_row.child(
            mobile_inline_button(opt.label.clone(), variant, move |_| {
                dispatch_action_resolve(ui, aid.clone(), opt_id.clone());
            })
            .min_h(px(44.))
            .active(|s| s.opacity(0.72))
            .disabled(move || host_offline || ui.is_method_pending("action.resolve")),
        );
    }
    block = block.child(btn_row);

    block
}

fn is_mobile_activity_part(part: &ChatContentPart) -> bool {
    match part {
        ChatContentPart::ToolCall { .. } | ChatContentPart::Thinking { .. } => true,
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
            let trimmed = name.trim();
            if tool_count == 1 {
                single_name = trimmed.to_owned();
            }
            if !is_mobile_tool_done(status) {
                running_tool = Some(if trimmed.is_empty() {
                    "tool".to_owned()
                } else {
                    trimmed.to_owned()
                });
            }
            if is_mobile_tool_failed(status) {
                failed_count += 1;
            }
        }
    }
    let is_running = running_tool.is_some();
    let any_failed = failed_count > 0;
    let summary_text = if let Some(active) = &running_tool {
        if tool_count == 1 {
            format!("Running {active}")
        } else {
            format!("Running {active} · {tool_count} tools")
        }
    } else if tool_count == 1 {
        if single_name.is_empty() {
            "Ran 1 tool".to_owned()
        } else {
            single_name
        }
    } else if failed_count > 0 {
        format!("Ran {tool_count} tools ({failed_count} failed)")
    } else {
        format!("Ran {tool_count} tools")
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
            .min_w(px(0.))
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
        header = header
            .child(
                text(summary_text.clone())
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if is_running { TEXT } else { MUTED })
                    .truncate()
                    .min_w(px(0.)),
            )
            .child(
                text(if open { "▾" } else { "▸" })
                    .text_size(px(11.))
                    .text_color(MUTED)
                    .flex_shrink_0(),
            );

        let mut container = view()
            .w_full()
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
                                            text(glyph).text_size(px(11.5)).text_color(glyph_color),
                                        )
                                        .child(
                                            text(name.clone())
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
                                                .text_color(MUTED),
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
                                            view().pl_3().child(mobile_footnote(s)).into_element()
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
