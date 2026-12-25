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
        MOBILE_BODY, MOBILE_SECTION, composer_bottom_pad, debounced_search_signal,
        disclosure_chevron, effective_keyboard_height, empty_state, hairline_divider,
        hairline_divider_inset, hairline_list, hairline_list_inset, ios_header_reconnect_item,
        is_ios, is_web_offline, mobile_button, mobile_code_block, mobile_connection_alert_strip,
        mobile_field, mobile_footnote, mobile_inline_button, mobile_live_dot, mobile_pushed_header,
        mobile_sheet, mobile_title, section_header, swipe_row, tab_scroll_bottom_pad,
        trigger_haptic,
    },
};
use crate::chats::{
    commands as chat_commands,
    state::{
        self as chat_state, AcpRuntimesState, ThreadMessagesState, has_available_acp_runtime,
        is_main_bot, is_main_bot_id, is_main_thread_id, strip_host_prefix,
    },
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, AppEvent, BotCommandInfo, ChatContentPart,
    ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThread, ChatThreadSummary,
    ExternalChannelMeta, GLOBAL_PROJECT_ID, MAIN_BOT_ID, OrchestratorConfig, PendingAction,
    PendingActionStatus, ResourceRef, RichEmbed, ThreadOwner, next_chat_follow_state,
};
use canban_ui_kit::{pull_refresh_scroll, tokens::*, *};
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

pub use super::bots::{
    BotChannelBadge, BotListRow, MobileBotsList, NestedExternalThreadRow, build_bots_list,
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

const MAX_MOBILE_ATTACHED_IMAGES: usize = 8;

#[cfg(not(target_arch = "wasm32"))]
fn pick_mobile_images(ui: Ui, attached_images: Signal<Vec<MobileImageAttachment>>) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
    ui.spawn(async move {
        let result = file_dialog()
            .title("Attach images")
            .button_label("Attach")
            .open_files()
            .await;
        match result {
            Ok(paths) if !paths.is_empty() => {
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
                    let remaining = MAX_MOBILE_ATTACHED_IMAGES.saturating_sub(list.len());
                    if added.len() > remaining {
                        ui.notify("Up to 8 images per message");
                    }
                    list.extend(added.into_iter().take(remaining));
                    let _ = attached_images.try_set(list);
                }
            }
            Ok(_) => {}
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn pick_mobile_images(ui: Ui, attached_images: Signal<Vec<MobileImageAttachment>>) {
    ui.spawn(async move {
        let picked = crate::backend_web::pick_web_images().await;
        if picked.is_empty() {
            return;
        }
        let added: Vec<MobileImageAttachment> = picked
            .into_iter()
            .filter(|img| !img.data_base64.trim().is_empty())
            .map(|img| MobileImageAttachment {
                name: if img.name.trim().is_empty() {
                    "image.png".to_owned()
                } else {
                    img.name
                },
                mime_type: if img.media_type.trim().is_empty() {
                    "image/png".to_owned()
                } else {
                    img.media_type
                },
                data_base64: img.data_base64,
            })
            .collect();
        if !added.is_empty()
            && let Some(mut list) = attached_images.try_get()
        {
            let remaining = MAX_MOBILE_ATTACHED_IMAGES.saturating_sub(list.len());
            if added.len() > remaining {
                ui.notify("Up to 8 images per message");
            }
            list.extend(added.into_iter().take(remaining));
            let _ = attached_images.try_set(list);
        }
    });
}

fn to_chat_images(
    ui: Ui,
    imgs: Vec<MobileImageAttachment>,
) -> Vec<chat_state::ChatImageAttachment> {
    let now_ms = ui.now_ms();
    imgs.into_iter()
        .map(|img| chat_state::ChatImageAttachment {
            id: ui.chats.next_request_key("mob-img", now_ms),
            name: img.name,
            mime_type: img.mime_type,
            data_base64: img.data_base64,
        })
        .collect()
}

fn from_chat_images(imgs: Vec<chat_state::ChatImageAttachment>) -> Vec<MobileImageAttachment> {
    imgs.into_iter()
        .map(|img| MobileImageAttachment {
            name: img.name,
            mime_type: img.mime_type,
            data_base64: img.data_base64,
        })
        .collect()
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

fn render_mobile_markdown(
    ui: Ui,
    state: MobileState,
    thread_id: Option<String>,
    source: &str,
) -> View {
    let mut container = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .app_class("canban-chat-prose")
        .gap_2();
    for segment in split_markdown_fences(source) {
        match segment {
            MarkdownSegment::Prose(prose) => {
                let doc = ui.parse_markdown_cached(&prose);
                let tid = thread_id.clone();
                container = container.child(
                    canban_ui_kit::markdown::reader_doc(doc)
                        .text_size(px(MOBILE_BODY))
                        .line_height(px(24.))
                        .on_link_press(move |e: &nsh_base::TextViewLinkPressEvent| {
                            super::file_preview::open_mobile_file_link(
                                ui,
                                state,
                                tid.as_deref(),
                                None,
                                &e.url,
                            );
                        }),
                );
            }
            MarkdownSegment::CodeBlock { lang, code } => {
                container = container.child(mobile_code_block(ui, &lang, code));
            }
        }
    }
    container
}

/// Clean inline image preview for Mobile WebUI / iOS chat messages with explicit
/// aspect-ratio-fitted dimensions (preventing 0x0 collapse) and tap-to-enlarge sheet preview
/// on both the image thumbnail and its filename caption.
pub(crate) fn render_image_preview(
    state: MobileState,
    name: &str,
    mime_type: &str,
    data_base64: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> View {
    let preview = crate::image_preview::ImagePreview {
        name: name.to_owned(),
        mime_type: mime_type.to_owned(),
        data_base64: data_base64.to_owned(),
        width,
        height,
    };
    let display_name = preview.display_name();
    let uri = crate::image_preview::data_uri(&preview.mime_type, &preview.data_base64);
    let dims = preview.resolved_dimensions();
    let (box_w, box_h) = crate::image_preview::fit_image_box(dims, 280.0, 220.0, 220.0, 150.0);
    let meta = match dims {
        Some((w, h)) => format!("{w}×{h} · {}", preview.approx_size_label()),
        None => format!("{} · {}", preview.mime_type, preview.approx_size_label()),
    };
    let preview_for_sheet = preview;
    view().self_start().max_w_full().py_1().child(
        press_target()
            .self_start()
            .max_w_full()
            .gap_1()
            .accessibility_label(Some(SharedString::from(format!("Preview {display_name}"))))
            .active(|s| s.opacity(0.8))
            .on_press(move |_: &()| {
                trigger_haptic(Haptic::Selection);
                state.open_sheet(MobileSheet::ImagePreview(preview_for_sheet.clone()));
            })
            .child(
                view()
                    .self_start()
                    .rounded(px(8.))
                    .overflow_hidden()
                    .bg(INSET)
                    .child(
                        image(uri)
                            .w(px(box_w))
                            .h(px(box_h))
                            .object_fit(nsh_core::ResizeMode::Contain),
                    ),
            )
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        text(display_name)
                            .text_size(px(11.5))
                            .text_color(MUTED)
                            .truncate(),
                    )
                    .child(mobile_footnote(meta)),
            ),
    )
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
        return crate::chats::state::streaming_phase_for_message(msg);
    }
    "Thinking…".to_owned()
}

fn format_mobile_elapsed_short(started_at_ms: u64, now_ms: u64) -> String {
    if started_at_ms == 0 {
        return String::new();
    }
    let secs = now_ms.saturating_sub(started_at_ms) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn pulsing_dots() -> View {
    let reduced = motion::reduced();
    let dot = |cls: &'static str, static_opacity: f32| {
        let base = view().w(px(5.)).h(px(5.)).rounded_full().bg(ACCENT);
        if reduced {
            base.opacity(static_opacity)
        } else {
            base.app_class(cls)
        }
    };
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .child(dot("canban-dot-1", 1.0))
        .child(dot("canban-dot-2", 0.65))
        .child(dot("canban-dot-3", 0.35))
}

fn chat_thread_loading_skeleton() -> View {
    let bar = |width_pct: f32, height: f32| {
        view()
            .w(Percentage(width_pct))
            .h(px(height))
            .rounded(px(6.))
            .bg(SURFACE)
            .app_class("canban-shimmer")
    };
    let assistant_block_one = view()
        .w_full()
        .gap_2()
        .child(
            view()
                .w(px(68.))
                .h(px(12.))
                .rounded_full()
                .bg(SURFACE)
                .app_class("canban-shimmer"),
        )
        .child(bar(0.88, 14.))
        .child(bar(0.64, 14.));
    let user_block = view().w_full().flex_row().justify_end().child(
        view()
            .w(Percentage(0.62))
            .h(px(44.))
            .rounded(px(18.))
            .rounded_br(px(5.))
            .bg(SURFACE)
            .app_class("canban-shimmer"),
    );
    let assistant_block_two = view()
        .w_full()
        .gap_2()
        .child(
            view()
                .w(px(76.))
                .h(px(12.))
                .rounded_full()
                .bg(SURFACE)
                .app_class("canban-shimmer"),
        )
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
    ui.snapshot.with(|s| {
        let needs_you = chat_state::needs_you_count_all_hosts(s);
        let unread = chat_state::visible_chats_unread_count_all_hosts(s);
        needs_you.max(unread)
    })
}

#[derive(Clone, PartialEq)]
struct ConversationRow {
    thread_id: String,
    title: String,
    group_label: String,
    preview: Option<String>,
    draft_preview: Option<String>,
    last_message_at: u64,
    created_at: u64,
    unread: u64,
    needs_you: usize,
    active_state: Option<AcpSessionState>,
    active_orchestration: Option<canban_types::ThreadOrchestrationBadge>,
}

#[derive(Clone, PartialEq)]
struct ConversationGroup {
    project_id: String,
    label: String,
    heading: String,
    is_general: bool,
    conversations: Vec<ConversationRow>,
}

type MachineChatSection = chat_state::MachineChatGroup<ConversationGroup, ConversationGroup>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatsRootFilter {
    All,
    NeedsYou,
    Unread,
}

#[derive(Clone, PartialEq)]
struct ChatsListModel {
    has_acp_runtime: bool,
    installed_acp_count: usize,
    show_onboarding: bool,
    search_active: bool,
    filter_active: bool,
    needs_you_total: usize,
    unread_total: u64,
    bots: super::bots::MobileBotsList,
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

fn build_chats_list_model(
    ui: Ui,
    search_query: Signal<String>,
    filter_sig: Signal<ChatsRootFilter>,
) -> ChatsListModel {
    let profiles = ui.runtimes.get();
    let runtimes = ui.chats.acp_runtimes.get();
    let runtimes_by_host = ui.chats.acp_runtimes_by_host.get();
    let has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    let installed_acp_count = runtimes.runtimes.iter().filter(|r| r.installed).count();
    let query = search_query.get().trim().to_owned();
    let search_active = !query.is_empty();
    let filter = filter_sig.get();
    let filter_active = filter != ChatsRootFilter::All;
    let hosts = ui.hosts.get();
    let drafts = ui.chats.drafts_by_thread.get();
    let draft_for = |tid: &str| -> Option<String> {
        drafts
            .get(tid)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    let web_offline = is_web_offline();
    ui.snapshot.with(|s| {
        let mut bots = super::bots::build_bots_list_with_host_runtimes(
            s,
            &hosts,
            &runtimes,
            &runtimes_by_host,
            "",
            &query,
        );
        for b in bots
            .primary
            .iter_mut()
            .chain(bots.other_host_bots.iter_mut())
        {
            b.draft_preview = draft_for(&b.thread_id);
            for n in &mut b.nested_threads {
                n.draft_preview = draft_for(&n.thread_id);
            }
        }
        let bot_needs_you = |b: &super::bots::BotListRow| -> usize {
            b.needs_you.max(
                b.active_orchestration
                    .as_ref()
                    .map(|o| o.waiting_permission_count as usize)
                    .unwrap_or(0),
            ) + b
                .nested_threads
                .iter()
                .map(|n| {
                    n.needs_you.max(
                        n.active_orchestration
                            .as_ref()
                            .map(|o| o.waiting_permission_count as usize)
                            .unwrap_or(0),
                    )
                })
                .sum::<usize>()
        };
        let bot_unread = |b: &super::bots::BotListRow| -> u64 {
            b.unread + b.nested_threads.iter().map(|n| n.unread).sum::<u64>()
        };
        let mut needs_you_total: usize = bots
            .primary
            .iter()
            .chain(bots.other_host_bots.iter())
            .map(bot_needs_you)
            .sum();
        let mut unread_total: u64 = bots
            .primary
            .iter()
            .chain(bots.other_host_bots.iter())
            .map(bot_unread)
            .sum();

        if filter_active {
            let keep_bot = |b: &mut super::bots::BotListRow| -> bool {
                match filter {
                    ChatsRootFilter::All => true,
                    ChatsRootFilter::NeedsYou => {
                        b.nested_threads.retain(|n| {
                            n.needs_you > 0
                                || n.active_orchestration
                                    .as_ref()
                                    .is_some_and(|o| o.waiting_permission_count > 0)
                        });
                        b.needs_you > 0
                            || b.active_orchestration
                                .as_ref()
                                .is_some_and(|o| o.waiting_permission_count > 0)
                            || !b.nested_threads.is_empty()
                    }
                    ChatsRootFilter::Unread => {
                        b.nested_threads.retain(|n| n.unread > 0);
                        b.unread > 0 || !b.nested_threads.is_empty()
                    }
                }
            };
            bots.primary.retain_mut(keep_bot);
            bots.other_host_bots.retain_mut(keep_bot);
        }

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
                draft_preview: draft_for(&thread.id),
                last_message_at: thread.last_message_at,
                created_at: thread.created_at,
                unread: thread.unread_count,
                needs_you,
                active_state,
                active_orchestration: thread.active_orchestration.clone(),
            };
            if thread.archived {
                archived_conversations.push(row);
            } else {
                needs_you_total += row.needs_you.max(
                    row.active_orchestration
                        .as_ref()
                        .map(|o| o.waiting_permission_count as usize)
                        .unwrap_or(0),
                );
                unread_total += row.unread;
                let keep_conv = match filter {
                    ChatsRootFilter::All => true,
                    ChatsRootFilter::NeedsYou => {
                        row.needs_you > 0
                            || row
                                .active_orchestration
                                .as_ref()
                                .is_some_and(|o| o.waiting_permission_count > 0)
                    }
                    ChatsRootFilter::Unread => row.unread > 0,
                };
                if keep_conv {
                    if let Some(proj) = matched_project {
                        by_project.entry(proj.id.clone()).or_default().push(row);
                    } else {
                        general_by_host
                            .entry(thread_host.to_owned())
                            .or_default()
                            .push(row);
                    }
                }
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

        let extra_host_ids: Vec<String> = general_by_host.keys().cloned().collect();

        let machines = chat_state::group_chat_machines(
            s,
            &hosts,
            extra_host_ids,
            |host_id, machine_name| {
                let scope_id = chat_state::general_scope_for_host(host_id);
                let mut convs = general_by_host.remove(host_id).unwrap_or_default();
                if search_active {
                    convs.retain(|row| conversation_matches_query(row, Some(machine_name), &query));
                }
                if (search_active || filter_active) && convs.is_empty() {
                    return None;
                }
                Some(ConversationGroup {
                    project_id: scope_id,
                    label: "General".to_owned(),
                    heading: "General".to_owned(),
                    is_general: true,
                    conversations: convs,
                })
            },
            |project, machine_name| {
                let mut convs = by_project.remove(&project.id).unwrap_or_default();
                if search_active {
                    convs.retain(|row| conversation_matches_query(row, Some(machine_name), &query));
                }
                if (search_active || filter_active) && convs.is_empty() {
                    return None;
                }
                Some(ConversationGroup {
                    project_id: project.id.clone(),
                    label: project.name.clone(),
                    heading: project.name.clone(),
                    is_general: false,
                    conversations: convs,
                })
            },
        );

        let show_onboarding = !has_acp_runtime && runtimes.loaded && !web_offline;

        ChatsListModel {
            has_acp_runtime,
            installed_acp_count,
            show_onboarding,
            search_active,
            filter_active,
            needs_you_total,
            unread_total,
            bots,
            machines,
            archived_conversations,
        }
    })
}

fn onboarding_checklist(
    has_acp_runtime: bool,
    installed_acp_count: usize,
    state: MobileState,
) -> View {
    let acp_status = if has_acp_runtime {
        format!("{} installed", installed_acp_count.max(1))
    } else {
        "None detected".to_owned()
    };

    let row = view()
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
                        .child(
                            view()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .bg(if has_acp_runtime { SUCCESS } else { ATTENTION }),
                        )
                        .child(mobile_title("Agent Runtime").truncate()),
                )
                .child(mobile_footnote(acp_status).truncate()),
        )
        .child(mobile_inline_button(
            "Agent Runtimes",
            if has_acp_runtime {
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
                initialized: true,
                ..Default::default()
            });
    });
}

fn create_and_open_conversation(ui: Ui, state: MobileState, project_id: String) {
    let scope_key = chat_state::resolve_conversation_scope(ui, &project_id);
    let target_host = chat_state::conversation_scope_host(ui, &scope_key);
    let is_general = is_global_project(&scope_key);
    let rpc_project_id = if is_general {
        GLOBAL_PROJECT_ID.to_owned()
    } else {
        scope_key.clone()
    };
    trigger_haptic(Haptic::Selection);

    let now_ms = ui.now_ms();
    let conv_id = format!("conv-{}", ui.next_id());
    let bare_thread_id = format!("thread:{conv_id}");
    let is_remote = !target_host.is_empty() && target_host != "local";
    let thread_id = if is_remote {
        canban_types::qualify_host_id(&target_host, &bare_thread_id)
    } else {
        bare_thread_id.clone()
    };
    let summary = ChatThreadSummary {
        id: thread_id.clone(),
        owner: ThreadOwner::conversation(conv_id, rpc_project_id.clone()),
        scope_id: Some(rpc_project_id.clone()),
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
        if !s.chat_threads.iter().any(|t| t.id == thread_id) {
            s.chat_threads.push(summary);
        }
    });
    seed_empty_thread_cache(ui, &thread_id);
    state.open_tab_route(
        MobileTab::Chats,
        MobileRoute::Chat {
            thread_id: thread_id.clone(),
        },
    );

    if !ui.has_rpc_dispatcher() {
        return;
    }

    let mut params = json!({
        "project_id": rpc_project_id,
        "thread_id": bare_thread_id,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }

    let optimistic_tid = thread_id;
    dispatch_complete_concurrent(ui, "chat.thread.create", params, move |res| match res {
        Ok(val) => {
            let offline_queued = crate::presenter::is_true_offline_queued(&val);
            let created_thread = serde_json::from_value::<ChatThread>(val["thread"].clone()).ok();
            let raw_tid_opt = created_thread
                .as_ref()
                .map(|t| t.id.as_str())
                .or_else(|| val["thread"]["id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(raw_tid) = raw_tid_opt {
                let server_tid = raw_tid.to_owned();
                if let Some(th) = created_thread
                    && let Some(mut snap) = ui.snapshot.try_get()
                {
                    if !target_host.is_empty() {
                        snap.entity_hosts
                            .insert(server_tid.clone(), target_host.clone());
                    }
                    let summary = ChatThreadSummary {
                        id: server_tid.clone(),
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
                    };
                    if let Some(existing) = snap
                        .chat_threads
                        .iter_mut()
                        .find(|t| t.id == optimistic_tid || t.id == server_tid)
                    {
                        *existing = summary;
                    } else {
                        snap.chat_threads.push(summary);
                    }
                    if server_tid != optimistic_tid {
                        snap.chat_threads.retain(|t| t.id != optimistic_tid);
                        snap.entity_hosts.remove(&optimistic_tid);
                    }
                    let _ = ui.snapshot.try_set(snap);
                }
                if server_tid != optimistic_tid {
                    seed_empty_thread_cache(ui, &server_tid);
                    let currently_on_optimistic = state.stack.with_untracked(|routes| {
                        matches!(
                            routes.last(),
                            Some(MobileRoute::Chat { thread_id }) if thread_id == &optimistic_tid
                        )
                    });
                    if currently_on_optimistic {
                        state.open_tab_route(
                            MobileTab::Chats,
                            MobileRoute::Chat {
                                thread_id: server_tid,
                            },
                        );
                    }
                }
            } else if offline_queued && ui.toast.with_untracked(String::is_empty) {
                ui.notify("Queued for reconnect");
            }
        }
        Err(err) => {
            let is_empty = ui.chats.threads.with_untracked(|map| {
                map.get(&optimistic_tid)
                    .is_none_or(|st| st.messages.is_empty())
            });
            if is_empty {
                ui.snapshot.update(|s| {
                    s.chat_threads.retain(|t| t.id != optimistic_tid);
                    s.entity_hosts.remove(&optimistic_tid);
                });
                ui.chats.threads.update(|map| {
                    map.remove(&optimistic_tid);
                });
                let currently_on_optimistic = state.stack.with_untracked(|routes| {
                    matches!(
                        routes.last(),
                        Some(MobileRoute::Chat { thread_id }) if thread_id == &optimistic_tid
                    )
                });
                if currently_on_optimistic {
                    state.pop();
                }
            }
            let _ = ui.operation_error.try_set(err);
        }
    });
}

fn draft_badge_pill() -> View {
    let (bg, fg) = tone_colors(Tone::Attention);
    view()
        .px_1p5()
        .py_0p5()
        .rounded(px(4.))
        .bg(bg)
        .flex_shrink_0()
        .child(
            text("Draft")
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg),
        )
}

fn archive_conversation_from_list(ui: Ui, thread_id: String) {
    if !ui.has_rpc_dispatcher() {
        let tid = thread_id.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
                t.archived = true;
            }
        });
        ui.notify("Conversation archived");
        return;
    }
    if ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let op_id = ui.begin_in_flight(
        thread_id.clone(),
        InFlightMutationKind::ThreadArchive { archived: true },
    );
    let mut params = json!({ "thread_id": thread_id, "archived": true });
    if let Some(host) = remote_host_for_entity(ui, &thread_id) {
        params["host_id"] = json!(host);
    }
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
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

fn mark_conversation_read_from_list(ui: Ui, thread_id: String) {
    let tid = thread_id.clone();
    ui.snapshot.update(|s| {
        if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid) {
            t.unread_count = 0;
            t.has_unread_error = false;
        }
    });
    if ui.has_rpc_dispatcher() {
        let host_opt = remote_host_for_entity(ui, &thread_id);
        let mut params = json!({ "thread_id": thread_id });
        if let Some(ref h) = host_opt {
            params["host_id"] = json!(h);
        }
        ui.spawn(async move {
            if let Ok(val) = ui
                .call_routed_async("chat.mark_read", params, host_opt.as_deref())
                .await
            {
                ui.record_committed_write("chat.mark_read", &val, "");
            }
        });
    }
    ui.notify("Marked read");
}

fn conversation_row(ui: Ui, row: ConversationRow, now_ms: u64, state: MobileState) -> AnyElement {
    let tid = row.thread_id.clone();
    let tid_archive = row.thread_id.clone();
    let tid_read = row.thread_id.clone();
    let orch_waiting_perm = row
        .active_orchestration
        .as_ref()
        .is_some_and(|b| b.waiting_permission_count > 0);
    let orch_counter = crate::chats::orchestration::format_thread_orchestration_counter(
        row.active_orchestration.as_ref(),
    );
    let is_active = row.active_state.is_some_and(|st| st.is_active()) || orch_counter.is_some();
    let effective_needs = row.needs_you.max(
        row.active_orchestration
            .as_ref()
            .map(|b| b.waiting_permission_count as usize)
            .unwrap_or(0),
    );
    let draft_text = row
        .draft_preview
        .as_deref()
        .map(|raw| format_plain_preview(raw, 64))
        .filter(|s| !s.is_empty());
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

    let secondary_row: Option<AnyElement> = if let Some(draft) = draft_text {
        Some(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .child(draft_badge_pill())
                .child(
                    text(draft)
                        .text_size(px(12.))
                        .text_color(TEXT)
                        .opacity(0.84)
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .into_element(),
        )
    } else {
        preview_text.map(|preview| {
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
                        .truncate()
                        .flex_1()
                        .min_w(px(0.)),
                )
                .into_element()
        })
    };

    let row_btn = press_target()
        .app_class(motion::COLOR_TRANSITION)
        .w_full()
        .min_h(px(48.))
        .py_2()
        .pl_8()
        .pr_4()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .active(|s| s.bg(CARD_HOVER))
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
                        .children(if orch_waiting_perm {
                            Some(status_dot(ATTENTION))
                        } else if is_active {
                            Some(super::chrome::mobile_live_dot(ACCENT))
                        } else {
                            None
                        })
                        .children(orch_counter.map(|c| {
                            text(c)
                                .font_family(MONO_FONT)
                                .text_size(px(11.))
                                .text_color(MUTED)
                                .tabular_nums()
                                .flex_shrink_0()
                        }))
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
                .children((effective_needs > 0).then(|| {
                    view()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(if orch_waiting_perm {
                            ATTENTION_FILL
                        } else {
                            ACCENT_FILL
                        })
                        .child(
                            text(format!("Needs You {effective_needs}"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ON_ACCENT)
                                .tabular_nums(),
                        )
                }))
                .children((effective_needs == 0 && row.unread > 0).then(|| {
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
        });

    let on_swipe_left: Option<Rc<dyn Fn()>> = Some(Rc::new(move || {
        archive_conversation_from_list(ui, tid_archive.clone());
    }));
    let on_swipe_right: Option<Rc<dyn Fn()>> = (row.unread > 0).then(|| {
        Rc::new(move || {
            mark_conversation_read_from_list(ui, tid_read.clone());
        }) as Rc<dyn Fn()>
    });

    swipe_row(
        row_btn,
        "Read",
        Icon::Check,
        Tone::Info,
        on_swipe_right,
        "Archive",
        Icon::Archive,
        Tone::Attention,
        on_swipe_left,
    )
    .into_element()
}

fn acp_runtime_picker_list(
    ui: Ui,
    state: MobileState,
    target_host: Signal<String>,
    selected_agent: Signal<String>,
    on_select: Option<Rc<dyn Fn(String)>>,
    on_open_settings: Option<Rc<dyn Fn()>>,
) -> View {
    let runtimes = computed(move || {
        let cur_host = target_host.get();
        let st = chat_state::acp_runtimes_for_host(ui, &cur_host);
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
                text("Agent Runtimes…")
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
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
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
    let debounced_search = debounced_search_signal(search, 120);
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
            let query = debounced_search.get();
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
    let debounced_search = debounced_search_signal(ui.chats.bot_search, 120);
    let root_filter = signal(ChatsRootFilter::All);
    let model = computed(move || build_chats_list_model(ui, debounced_search, root_filter));
    let onboarding_memo = computed(move || {
        model.with(|m| {
            (
                m.show_onboarding && !m.search_active && !m.filter_active,
                m.has_acp_runtime,
                m.installed_acp_count,
            )
        })
    });
    let triage_counts_memo = computed(move || model.with(|m| (m.needs_you_total, m.unread_total)));
    let search_empty_memo = computed(move || {
        model.with(|m| {
            let has_machine_convs = m.machines.iter().any(|mach| {
                mach.general
                    .as_ref()
                    .is_some_and(|g| !g.conversations.is_empty())
                    || mach.projects.iter().any(|p| !p.conversations.is_empty())
            });
            let bots_empty = m.bots.primary.is_empty() && m.bots.other_host_bots.is_empty();
            (m.search_active || m.filter_active) && bots_empty && !has_machine_convs
        })
    });
    let bots_memo =
        computed(move || model.with(|m| (m.bots.clone(), m.search_active || m.filter_active)));
    let machines_memo = computed(move || model.with(|m| m.machines.clone()));
    let archived_count_memo = computed(move || model.with(|m| m.archived_conversations.len()));
    let other_hosts_expanded = signal(false);
    let archived_open = signal(false);
    let archived_search = signal(String::new());
    let scroll_ref = element_ref();
    let refreshing = signal(false);

    let list_view = pull_refresh_scroll(
        scroll()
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
                                        .on_change(move |v: &str| {
                                            ui.chats.bot_search.set(v.to_owned())
                                        })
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
                                                icon_tinted(Icon::Close, MUTED)
                                                    .w(px(16.))
                                                    .h(px(16.)),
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
                        let (needs_cnt, unread_cnt) = triage_counts_memo.get();
                        let cur = root_filter.get();
                        let pill = |target: ChatsRootFilter, label_text: String| {
                            let active = cur == target;
                            press_target()
                                .min_h(px(44.))
                                .min_w(px(44.))
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .active(|s| s.opacity(0.75))
                                .child(
                                    view()
                                        .h(px(32.))
                                        .px_3()
                                        .rounded_full()
                                        .bg(if active { ELEVATED } else { SURFACE })
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            text(label_text)
                                                .text_size(px(12.5))
                                                .font_weight(if active {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .tabular_nums()
                                                .text_color(if active { TEXT } else { MUTED }),
                                        ),
                                )
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    root_filter.set(target);
                                })
                        };
                        let needs_lbl = if needs_cnt > 0 {
                            format!("Needs You {needs_cnt}")
                        } else {
                            "Needs You".to_owned()
                        };
                        let unread_lbl = if unread_cnt > 0 {
                            format!("Unread {unread_cnt}")
                        } else {
                            "Unread".to_owned()
                        };
                        let mut pills_row = view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .px_4()
                            .child(pill(ChatsRootFilter::All, "All".to_owned()))
                            .child(pill(ChatsRootFilter::NeedsYou, needs_lbl))
                            .child(pill(ChatsRootFilter::Unread, unread_lbl));
                        if unread_cnt > 0 {
                            pills_row = pills_row.child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .min_h(px(44.))
                                    .min_w(px(44.))
                                    .px_2p5()
                                    .rounded_full()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from("Mark All Read")))
                                    .child(
                                        text("Mark All Read")
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(ACCENT),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        let targets: Vec<(String, Option<String>)> =
                                            ui.snapshot.with_untracked(|s| {
                                                s.chat_threads
                                                    .iter()
                                                    .filter(|t| {
                                                        !t.archived
                                                            && (t.unread_count > 0
                                                                || t.has_unread_error)
                                                    })
                                                    .map(|t| {
                                                        (
                                                            t.id.clone(),
                                                            remote_host_for_entity(ui, &t.id),
                                                        )
                                                    })
                                                    .collect()
                                            });
                                        if targets.is_empty() {
                                            return;
                                        }
                                        ui.snapshot.update(|s| {
                                            for t in &mut s.chat_threads {
                                                if !t.archived {
                                                    t.unread_count = 0;
                                                    t.has_unread_error = false;
                                                }
                                            }
                                        });
                                        ui.spawn(async move {
                                            for (tid, host_opt) in targets {
                                                let mut params = json!({ "thread_id": tid });
                                                if let Some(ref h) = host_opt {
                                                    params["host_id"] = json!(h);
                                                }
                                                let _ = ui
                                                    .call_routed_async(
                                                        "chat.mark_read",
                                                        params,
                                                        host_opt.as_deref(),
                                                    )
                                                    .await;
                                            }
                                        });
                                        ui.notify("Marked all read");
                                    }),
                            );
                        }
                        scroll()
                            .horizontal()
                            .scrollbar(false)
                            .w_full()
                            .min_w(px(0.))
                            .child(pills_row)
                            .into_element()
                    }))
                    .child(dynamic(move || {
                        let (show, has_acp, installed_count) = onboarding_memo.get();
                        if show {
                            onboarding_checklist(has_acp, installed_count, state).into_element()
                        } else {
                            view().hidden().into_element()
                        }
                    }))
                    .child(when(
                        move || search_empty_memo.get(),
                        || {
                            empty_state(
                                Icon::Search,
                                Tone::Neutral,
                                "No matching chats",
                                "",
                                None,
                            )
                        },
                    ))
                    .child(dynamic(move || {
                        if search_empty_memo.get() {
                            return view().hidden().into_element();
                        }
                        let (bots, search_active) = bots_memo.get();
                        let bots_empty = bots.primary.is_empty() && bots.other_host_bots.is_empty();
                        if bots_empty && search_active {
                            return view().hidden().into_element();
                        }
                        super::bots::render_bots_section(
                            ui,
                            state,
                            bots,
                            search_active,
                            other_hosts_expanded,
                            ui.now_ms(),
                        )
                        .into_element()
                    }))
                    .child(
                        view()
                            .w_full()
                            .gap_5()
                            .style_when(move || search_empty_memo.get(), |s| s.hidden())
                            .child(each(
                                move || machines_memo.get(),
                                |mach: &MachineChatSection| mach.host_id.clone(),
                                move |mach_sig, _| {
                                    let header_meta = computed(move || {
                                        mach_sig.with(|m| {
                                            (
                                                m.host_id.clone(),
                                                m.machine_name.clone(),
                                                m.offline,
                                                m.offline_connection.clone(),
                                                m.next_retry_at,
                                            )
                                        })
                                    });
                                    let groups_memo = computed(move || {
                                        mach_sig.with(|m| {
                                            m.general
                                                .iter()
                                                .chain(m.projects.iter())
                                                .cloned()
                                                .collect::<Vec<_>>()
                                        })
                                    });
                                    view()
                                        .w_full()
                                        .min_w(px(0.))
                                        .gap_2()
                                        .child(dynamic(move || {
                                            let (
                                                offline_host_id,
                                                machine_name,
                                                offline,
                                                offline_conn,
                                                offline_retry_at,
                                            ) = header_meta.get();
                                            let is_reconnecting = matches!(
                                                offline_conn,
                                                Some(
                                                    canban_types::HostConnectionState::Connecting
                                                        | canban_types::HostConnectionState::Reconnecting { .. }
                                                )
                                            );
                                            let can_retry = offline
                                                && !is_reconnecting
                                                && !matches!(
                                                    offline_conn,
                                                    Some(canban_types::HostConnectionState::KeyMismatch { .. })
                                                )
                                                && !offline_conn
                                                    .as_ref()
                                                    .is_some_and(chat_state::is_disabled_host_connection);
                                            view()
                                                .w_full()
                                                .min_w(px(0.))
                                                .overflow_hidden()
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
                                                        .overflow_hidden()
                                                        .child(
                                                            view()
                                                                .w(px(7.))
                                                                .h(px(7.))
                                                                .rounded_full()
                                                                .bg(if !offline {
                                                                    SUCCESS
                                                                } else if is_reconnecting {
                                                                    ACCENT
                                                                } else {
                                                                    MUTED
                                                                })
                                                                .flex_shrink_0(),
                                                        )
                                                        .child(
                                                            text(machine_name.to_uppercase())
                                                                .text_size(px(MOBILE_SECTION))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .letter_spacing(px(0.6))
                                                                .text_color(MUTED)
                                                                .truncate()
                                                                .flex_1()
                                                                .min_w(px(0.))
                                                                .overflow_hidden(),
                                                        ),
                                                )
                                                .children(offline.then(move || {
                                                    let conn = offline_conn.unwrap_or_else(|| {
                                                        canban_types::HostConnectionState::Offline {
                                                            error: String::new(),
                                                            cached_at: None,
                                                        }
                                                    });
                                                    let live_text =
                                                        crate::hosts::live_offline_status_text(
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
                                                                .accessibility_label(Some(
                                                                    SharedString::from("Retry now"),
                                                                ))
                                                                .child(
                                                                    text("Retry")
                                                                        .text_size(px(12.))
                                                                        .font_weight(
                                                                            FontWeight::MEDIUM,
                                                                        )
                                                                        .text_color(ACCENT),
                                                                )
                                                                .on_press(move |_: &()| {
                                                                    trigger_haptic(
                                                                        Haptic::Selection,
                                                                    );
                                                                    crate::hosts::reconnect_host(
                                                                        ui,
                                                                        Some(hid.clone()),
                                                                    );
                                                                })
                                                        }))
                                                }))
                                        }))
                                        .child(
                                            view().w_full().min_w(px(0.)).gap_3().child(each(
                                                move || groups_memo.get(),
                                                |group: &ConversationGroup| {
                                                    group.project_id.clone()
                                                },
                                                move |group_sig, _| {
                                                    let group_header_meta = computed(move || {
                                                        let mach_name = header_meta
                                                            .with(|(_, n, _, _, _)| n.clone());
                                                        group_sig.with(|g| {
                                                            (
                                                                g.project_id.clone(),
                                                                g.label.clone(),
                                                                g.heading.clone(),
                                                                g.is_general,
                                                                mach_name,
                                                            )
                                                        })
                                                    });
                                                    let convs_memo = computed(move || {
                                                        group_sig.with(|g| g.conversations.clone())
                                                    });
                                                    view()
                                                        .w_full()
                                                        .min_w(px(0.))
                                                        .child(dynamic(move || {
                                                            let (
                                                                pid,
                                                                label,
                                                                heading,
                                                                is_general,
                                                                machine_name,
                                                            ) = group_header_meta.get();
                                                            let a11y_label = if is_general {
                                                                chat_state::general_create_button_label(
                                                                    &machine_name,
                                                                )
                                                            } else {
                                                                format!("New {label} conversation")
                                                            };
                                                            let group_icon = if is_general {
                                                                Icon::MessageSquare
                                                            } else {
                                                                Icon::Folder
                                                            };
                                                            view()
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
                                                                            icon_tinted(
                                                                                group_icon, MUTED,
                                                                            )
                                                                            .w(px(15.))
                                                                            .h(px(15.))
                                                                            .flex_shrink_0(),
                                                                        )
                                                                        .child(
                                                                            text(heading)
                                                                                .text_size(px(15.))
                                                                                .font_weight(
                                                                                    FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(TEXT)
                                                                                .truncate()
                                                                                .min_w(px(0.))
                                                                                .flex_1(),
                                                                        ),
                                                                )
                                                                .child(
                                                                    press_target()
                                                                        .w(px(44.))
                                                                        .h(px(44.))
                                                                        .rounded(px(8.))
                                                                        .items_center()
                                                                        .justify_center()
                                                                        .flex_shrink_0()
                                                                        .active(|s| {
                                                                            s.bg(INSET)
                                                                                .opacity(0.72)
                                                                        })
                                                                        .accessibility_label(Some(
                                                                            SharedString::from(
                                                                                a11y_label,
                                                                            ),
                                                                        ))
                                                                        .child(
                                                                            icon_tinted(
                                                                                Icon::Plus, ACCENT,
                                                                            )
                                                                            .w(px(18.))
                                                                            .h(px(18.)),
                                                                        )
                                                                        .on_press(move |_: &()| {
                                                                            create_and_open_conversation(
                                                                                ui,
                                                                                state,
                                                                                pid.clone(),
                                                                            );
                                                                        }),
                                                                )
                                                        }))
                                                        .child(each(
                                                            move || convs_memo.get(),
                                                            |row: &ConversationRow| {
                                                                row.thread_id.clone()
                                                            },
                                                            move |row_sig, idx_sig| {
                                                                view()
                                                                    .w_full()
                                                                    .min_w(px(0.))
                                                                    .child(when(
                                                                        move || idx_sig.get() > 0,
                                                                        || {
                                                                            hairline_divider_inset(
                                                                                32.0,
                                                                            )
                                                                        },
                                                                    ))
                                                                    .child(dynamic(move || {
                                                                        conversation_row(
                                                                            ui,
                                                                            row_sig.get(),
                                                                            ui.now_ms(),
                                                                            state,
                                                                        )
                                                                    }))
                                                            },
                                                        ))
                                                },
                                            )),
                                        )
                                        .child(hairline_divider())
                                },
                            )),
                    )
                    .child(dynamic(move || {
                        let archived_count = archived_count_memo.get();
                        if archived_count > 0 {
                            archived_conversations_entry_row(
                                archived_count,
                                archived_open,
                                archived_search,
                            )
                            .into_element()
                        } else {
                            view().hidden().into_element()
                        }
                    })),
            ),
        scroll_ref,
        move || refreshing.get(),
        move || refresh_from_pull(ui, refreshing),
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
    host_id: String,
    host_name: String,
    host_offline: bool,
    is_multi_host: bool,
    bot_id: Option<String>,
    session: canban_types::ResolvedSessionConfig,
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

fn resolve_model_display_name(agent: &str, model_id: &str, runtimes: &AcpRuntimesState) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let collapsed = super::bots::collapsed_models_for_agent(runtimes, agent);
    if let Some((_, label)) = collapsed
        .iter()
        .find(|(id, _)| super::bots::matches_collapsed_model(trimmed, id, &collapsed))
    {
        return label.clone();
    }
    if let Some(caps) = runtimes
        .runtime(agent)
        .and_then(|r| r.capabilities.as_ref())
        && let Some(opt) = caps
            .models
            .iter()
            .find(|opt| opt.id.trim().eq_ignore_ascii_case(trimmed))
    {
        let name = opt.name.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    trimmed.to_owned()
}

pub fn format_thread_acp_label(
    agent: &str,
    model: Option<&str>,
    effort: Option<&str>,
    orchestrator: Option<&OrchestratorConfig>,
    runtimes: &AcpRuntimesState,
) -> String {
    let resolved = chat_state::resolve_ui_session_config_from_layers(
        canban_types::SessionConfigLayer {
            agent: Some(agent),
            model,
            effort,
            orchestrator,
        },
        None,
        runtimes,
    );
    format_resolved_mobile_session_label(&resolved, runtimes)
}

fn format_resolved_mobile_session_label(
    resolved: &canban_types::ResolvedSessionConfig,
    runtimes: &AcpRuntimesState,
) -> String {
    let agent = resolved.agent.as_str();
    let rt = runtimes.runtime(agent);
    let eff_model = resolved.display_model.as_deref();
    let eff_is_orch = eff_model.is_some_and(chat_state::is_any_orchestrator_model_id)
        && (!runtimes.loaded || super::bots::runtime_supports_orchestrator(runtimes, agent));
    if eff_is_orch {
        return format!(
            "{agent} · {}",
            chat_state::acp_orchestrator_pill_summary(resolved.effective_orchestrator.as_ref(), rt)
        );
    }
    let (norm_model, norm_effort) = super::bots::normalize_legacy_model_and_effort(
        eff_model,
        resolved.configured_effort.as_deref(),
        runtimes,
        agent,
    );
    let resolved_effort =
        chat_state::resolve_effective_display_effort(rt, eff_model, norm_effort.as_deref());
    let mut parts = vec![agent.to_owned()];
    if !norm_model.is_empty() {
        let display = resolve_model_display_name(agent, &norm_model, runtimes);
        if !display.is_empty() {
            parts.push(display);
        }
    }
    if let Some(eff_lbl) = chat_state::reasoning_effort_short_label(resolved_effort.as_deref()) {
        parts.push(eff_lbl.to_owned());
    }
    parts.join(" · ")
}

fn resolve_thread_host_id(s: &canban_types::Snapshot, thread_id: &str) -> String {
    if let Some((host, _)) = canban_types::split_qualified_host_id(thread_id)
        && !host.is_empty()
    {
        return host.to_owned();
    }
    let direct = s.host_of(thread_id);
    if !direct.is_empty() && direct != "local" {
        return direct.to_owned();
    }
    if let Some(bot) = chat_state::bot_for_thread(s, thread_id) {
        let bh = s.host_of(&bot.id);
        if !bh.is_empty() && bh != "local" {
            return bh.to_owned();
        }
    }
    if let Some(card) = chat_state::card_for_thread(s, thread_id) {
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

fn qualify_bot_id_for_host(s: &canban_types::Snapshot, host_id: &str, raw_bot_id: &str) -> String {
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

fn build_thread_view_model(ui: Ui, thread_id: &str) -> ChatThreadViewModel {
    let profiles = ui.runtimes.get();
    let hosts = ui.hosts.get();
    let thread_host = ui.snapshot.with(|s| resolve_thread_host_id(s, thread_id));
    let runtimes = chat_state::acp_runtimes_for_host(ui, &thread_host);
    let raw_has_acp_runtime = has_available_acp_runtime(&runtimes, &profiles);
    let web_offline = is_web_offline();
    ui.snapshot.with(|s| {
        let is_multi_host = chat_state::is_multi_host_workspace(s, &hosts);
        let host_name = chat_state::resolve_host_display_name(s, &hosts, &thread_host);
        let host_offline = chat_state::is_host_offline(s, &hosts, &thread_host);
        let has_acp_runtime =
            raw_has_acp_runtime || host_offline || web_offline || !runtimes.loaded;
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
                    .find(|b| b.id == bid && s.host_of(&b.id) == thread_host)
                    .or_else(|| {
                        s.bots.iter().find(|b| {
                            s.host_of(&b.id) == thread_host
                                && strip_host_prefix(&b.id) == strip_host_prefix(bid)
                        })
                    })
            })
            .or_else(|| {
                if is_main_thread_id(thread_id) || is_conversation {
                    s.bots
                        .iter()
                        .find(|b| is_main_bot(b) && s.host_of(&b.id) == thread_host)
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
            let label = match scope_id.as_deref() {
                None => chat_state::general_display_name(s, &thread_host),
                Some(pid) if is_global_project(pid) => {
                    chat_state::general_display_name(s, &thread_host)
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
                    .unwrap_or_else(|| chat_state::general_display_name(s, &thread_host)),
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
            bot.map(|b| format_bot_title(&b.name, false))
                .or_else(|| {
                    thread
                        .map(|t| t.title.clone())
                        .filter(|n| !n.trim().is_empty())
                })
                .unwrap_or_else(|| "Chat".to_owned())
        };
        let session = chat_state::resolve_ui_session_config(thread, bot, &runtimes);
        let acp_label = format_resolved_mobile_session_label(&session, &runtimes);
        let supports_image = match runtimes
            .runtime(&session.agent)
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

        let external_channel = thread.and_then(|t| t.external_channel.clone());
        let resolved_bot_id = bot
            .map(|b| b.id.clone())
            .or_else(|| thread_bot_id.map(|bid| qualify_bot_id_for_host(s, &thread_host, bid)));
        let bare_bot_id = resolved_bot_id
            .as_deref()
            .map(strip_host_prefix)
            .unwrap_or(MAIN_BOT_ID);

        let open_actions: Vec<PendingAction> = s
            .pending_actions
            .iter()
            .filter(|a| {
                if !a.status.is_open() || chat_state::pending_action_host(s, a) != thread_host {
                    return false;
                }
                if external_channel.is_some() {
                    a.thread_id == thread_id
                } else if !is_conversation && !is_task_thread {
                    chat_state::pending_action_matches_bot(
                        s,
                        a,
                        &thread_host,
                        bare_bot_id,
                        thread_id,
                        is_main,
                    )
                } else {
                    a.thread_id == thread_id
                        || card_id.as_deref().is_some_and(|cid| {
                            a.resource_ref
                                .as_ref()
                                .is_some_and(|r| r.kind == "card" && r.id == cid)
                        })
                }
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

        ChatThreadViewModel {
            thread_id: thread_id.to_owned(),
            host_id: thread_host,
            host_name,
            host_offline,
            is_multi_host,
            bot_id: resolved_bot_id,
            session,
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

fn open_quick_model_picker(ui: Ui, host_id: &str, quick_model_picker_open: Signal<bool>) {
    chat_state::ensure_acp_runtimes_for_host(ui, host_id);
    quick_model_picker_open.set(true);
}

struct QueuedMobileThreadUpdate {
    params: Value,
    guard: InFlightGuard,
    error_prefix: &'static str,
}

#[derive(Default)]
struct MobileThreadUpdateSlot {
    in_flight: bool,
    pending: std::collections::VecDeque<QueuedMobileThreadUpdate>,
}

#[derive(Default)]
struct MobileThreadUpdateQueue(Rc<std::cell::RefCell<BTreeMap<String, MobileThreadUpdateSlot>>>);

fn dispatch_mobile_thread_update_item(
    ui: Ui,
    thread_id: String,
    queue: Option<Rc<std::cell::RefCell<BTreeMap<String, MobileThreadUpdateSlot>>>>,
    item: QueuedMobileThreadUpdate,
) {
    dispatch_complete_concurrent(
        ui,
        "chat.thread.update",
        item.params,
        move |res| match res {
            Ok(_) => {
                item.guard.finish(true, None);
                let next = queue.as_ref().and_then(|q| {
                    let mut map = q.borrow_mut();
                    let slot = map.get_mut(&thread_id)?;
                    if let Some(next_item) = slot.pending.pop_front() {
                        Some(next_item)
                    } else {
                        map.remove(&thread_id);
                        None
                    }
                });
                if let Some(next_item) = next {
                    dispatch_mobile_thread_update_item(ui, thread_id, queue, next_item);
                } else {
                    crate::presenter::refresh(ui);
                }
            }
            Err(err) => {
                let cancelled: Vec<QueuedMobileThreadUpdate> = queue
                    .as_ref()
                    .and_then(|q| q.borrow_mut().remove(&thread_id))
                    .map(|slot| slot.pending.into_iter().collect())
                    .unwrap_or_default();
                item.guard
                    .finish(false, Some(format!("{}: {err}", item.error_prefix)));
                for pending in cancelled {
                    pending.guard.finish(false, None);
                }
                crate::presenter::refresh(ui);
            }
        },
    );
}

fn enqueue_mobile_thread_update(
    ui: Ui,
    thread_id: String,
    host_id: &str,
    kind: InFlightMutationKind,
    mut params: Value,
    error_prefix: &'static str,
) {
    if !ui.has_rpc_dispatcher() {
        let mut local = InFlightMutations::default();
        local.begin(thread_id, kind);
        ui.snapshot.update(|s| local.overlay(s));
        return;
    }
    let host_trimmed = host_id.trim();
    if !host_trimmed.is_empty() && host_trimmed != "local" {
        params["host_id"] = json!(host_trimmed);
    }
    let guard = ui.begin_in_flight_guard(thread_id.clone(), kind);
    let item = QueuedMobileThreadUpdate {
        params,
        guard,
        error_prefix,
    };
    let Some(queue_sig) = try_global::<MobileThreadUpdateQueue>() else {
        dispatch_mobile_thread_update_item(ui, thread_id, None, item);
        return;
    };
    let queue_rc = queue_sig.with_untracked(|q| Rc::clone(&q.0));
    let dispatch_now = {
        let mut map = queue_rc.borrow_mut();
        let slot = map.entry(thread_id.clone()).or_default();
        if slot.in_flight {
            slot.pending.push_back(item);
            None
        } else {
            slot.in_flight = true;
            Some(item)
        }
    };
    if let Some(first) = dispatch_now {
        dispatch_mobile_thread_update_item(ui, thread_id, Some(queue_rc), first);
    }
}

#[allow(clippy::too_many_arguments)]
fn quick_picker_effort_row(
    ui: Ui,
    host_memo: Memo<String>,
    agent_memo: Memo<String>,
    effective_model_memo: Memo<Option<String>>,
    selected_effort_memo: Memo<Option<String>>,
    inherited_effort_memo: Memo<Option<String>>,
    label: &'static str,
    on_select: Rc<dyn Fn(Option<String>)>,
) -> View {
    let efforts_memo = computed(move || {
        let cur_host = host_memo.get();
        let cur_agent = agent_memo.get();
        let eff_model = effective_model_memo.get();
        let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        super::bots::supported_effort_options_for_model(&rt_state, &cur_agent, eff_model.as_deref())
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(dynamic(move || {
            let options = efforts_memo.get();
            if options.is_empty() {
                return view().into_element();
            }
            let cur_norm = selected_effort_memo
                .get()
                .as_deref()
                .and_then(super::bots::normalize_effort_value)
                .filter(|c| options.iter().any(|(opt, _)| opt == c))
                .map(str::to_owned);
            let inh_label = inherited_effort_memo
                .get()
                .as_deref()
                .and_then(super::bots::normalize_effort_value)
                .and_then(|c| {
                    options
                        .iter()
                        .find(|(opt, _)| opt == c)
                        .map(|(_, lbl)| lbl.clone())
                })
                .or_else(|| {
                    let cur_host = host_memo.get();
                    let cur_agent = agent_memo.get();
                    let eff_model = effective_model_memo.get();
                    let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
                    let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
                    let rt = rt_state.runtime(&cur_agent)?;
                    let resolved = if label == "PLANNER EFFORT" || label == "WORKER EFFORT" {
                        let is_planner = label == "PLANNER EFFORT";
                        let active_model = eff_model
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let rt_orch = rt.effective_default_orchestrator();
                        let rt_role_model = rt_orch.as_ref().and_then(|o| {
                            if is_planner {
                                o.planner_model.as_deref()
                            } else {
                                o.worker_model.as_deref()
                            }
                        });
                        let rt_role_eff = rt_orch.as_ref().and_then(|o| {
                            if is_planner {
                                o.planner_effort.as_deref()
                            } else {
                                o.worker_effort.as_deref()
                            }
                        });
                        let matches_rt_role = rt_role_model
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .is_none_or(|rm| rm.eq_ignore_ascii_case(active_model));
                        rt_role_eff
                            .filter(|_| matches_rt_role)
                            .map(str::to_owned)
                            .or_else(|| chat_state::default_effort_for_acp_model(rt, active_model))
                    } else {
                        let collapsed = rt
                            .capabilities
                            .as_ref()
                            .map(|c| chat_state::collapse_acp_model_options(&c.models))
                            .unwrap_or_default();
                        let norm_model = eff_model.as_deref().map(|m| {
                            chat_state::normalize_selected_model_id(m, &collapsed).to_owned()
                        });
                        chat_state::resolve_effective_display_effort(
                            Some(rt),
                            norm_model.as_deref(),
                            None,
                        )
                    }?;
                    let canon = super::bots::normalize_effort_value(&resolved)?;
                    options
                        .iter()
                        .find(|(opt, _)| opt == canon)
                        .map(|(_, lbl)| lbl.clone())
                        .or_else(|| {
                            chat_state::reasoning_effort_short_label(Some(&resolved))
                                .map(str::to_owned)
                        })
                });
            let default_label = match inh_label.as_deref() {
                Some(lbl) => format!("Default ({lbl})"),
                None => "Default".to_owned(),
            };

            let mut seg = view()
                .w_full()
                .min_w(px(0.))
                .min_h(px(44.))
                .p_0p5()
                .rounded(px(10.))
                .bg(INSET)
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_0p5();

            let default_active = cur_norm.is_none();
            let on_select_def = on_select.clone();
            seg = seg.child(
                press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .flex_1()
                    .min_w(px(40.))
                    .min_h(px(40.))
                    .h_full()
                    .px_1()
                    .rounded(px(8.))
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(if default_active { SURFACE } else { CLEAR })
                    .active(|s| s.opacity(0.72).scale(0.97))
                    .accessibility_label(Some(SharedString::from("Effort Default")))
                    .child(
                        text(default_label)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if default_active { TEXT } else { MUTED })
                            .truncate(),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        if selected_effort_memo.get_untracked().is_some() {
                            on_select_def(None);
                        }
                    }),
            );

            for (canon_val, disp_label) in options {
                let active = cur_norm.as_deref() == Some(canon_val.as_str());
                let val_click = canon_val.clone();
                let on_select_opt = on_select.clone();
                let a11y = format!("Effort {disp_label}");
                seg = seg.child(
                    press_target()
                        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                        .flex_1()
                        .min_w(px(40.))
                        .min_h(px(40.))
                        .h_full()
                        .px_1()
                        .rounded(px(8.))
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .bg(if active { SURFACE } else { CLEAR })
                        .active(|s| s.opacity(0.72).scale(0.97))
                        .accessibility_label(Some(SharedString::from(a11y)))
                        .child(
                            text(disp_label)
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if active { TEXT } else { MUTED })
                                .truncate(),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            let cur_now = selected_effort_memo
                                .get_untracked()
                                .as_deref()
                                .and_then(super::bots::normalize_effort_value)
                                .map(str::to_owned);
                            if cur_now.as_deref() != Some(val_click.as_str()) {
                                on_select_opt(Some(val_click.clone()));
                            }
                        }),
                );
            }

            view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .gap_1p5()
                .child(section_header(label, None))
                .child(seg)
                .into_element()
        }))
}

#[allow(clippy::too_many_arguments)]
fn quick_picker_sub_model_dropdown(
    ui: Ui,
    host_memo: Memo<String>,
    agent_memo: Memo<String>,
    selected_model_memo: Memo<String>,
    inherited_model_memo: Memo<Option<String>>,
    is_planner: bool,
    on_select: Rc<dyn Fn(String)>,
) -> View {
    let dropdown_open = signal(false);
    let models_memo = computed(move || {
        let cur_host = host_memo.get();
        let cur_agent = agent_memo.get();
        let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        super::bots::orchestrator_role_models_for_agent(&rt_state, &cur_agent, is_planner)
    });
    let default_label_memo = computed(move || {
        let cur_host = host_memo.get();
        let cur_agent = agent_memo.get();
        let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        if let Some(inh_id) = inherited_model_memo
            .get()
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let disp = chat_state::acp_model_display_name(rt_state.runtime(&cur_agent), inh_id);
            format!("Default (Bot: {disp})")
        } else {
            let rt = rt_state.runtime(&cur_agent);
            let rt_orch = rt.and_then(|r| r.effective_default_orchestrator());
            let def_id = rt_orch
                .as_ref()
                .and_then(|o| {
                    if is_planner {
                        o.planner_model.as_deref()
                    } else {
                        o.worker_model.as_deref()
                    }
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| chat_state::default_orchestrator_role_model(is_planner));
            let disp = chat_state::acp_model_display_name(rt, def_id);
            format!("Default ({disp})")
        }
    });

    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1p5()
        .child(
            press_target()
                .w_full()
                .min_w(px(0.))
                .min_h(px(44.))
                .px_3()
                .py_2()
                .rounded(px(10.))
                .bg(INSET)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .cursor_pointer()
                .active(|s| s.opacity(0.72))
                .accessibility_label(Some(SharedString::from("Select model")))
                .child(dynamic(move || {
                    let cur = selected_model_memo.get();
                    let cur_trimmed = cur.trim();
                    if cur_trimmed.is_empty() {
                        text(default_label_memo.get())
                            .text_size(px(MOBILE_BODY))
                            .text_color(MUTED)
                            .truncate()
                            .flex_1()
                            .min_w(px(0.))
                            .into_element()
                    } else {
                        let models = models_memo.get();
                        let display = models
                            .iter()
                            .find(|(id, _)| {
                                super::bots::matches_collapsed_model(cur_trimmed, id, &models)
                            })
                            .map(|(_, lbl)| lbl.clone())
                            .unwrap_or_else(|| cur_trimmed.to_owned());
                        text(display)
                            .text_size(px(MOBILE_BODY))
                            .text_color(TEXT)
                            .truncate()
                            .flex_1()
                            .min_w(px(0.))
                            .into_element()
                    }
                }))
                .child(
                    icon_tinted(Icon::ChevronsUpDown, MUTED)
                        .w(px(15.))
                        .h(px(15.))
                        .flex_shrink_0(),
                )
                .on_press(move |_: &()| {
                    trigger_haptic(Haptic::Selection);
                    dropdown_open.update(|v| *v = !*v);
                }),
        )
        .child(when(
            move || dropdown_open.get(),
            move || {
                let on_select = on_select.clone();
                scroll()
                    .w_full()
                    .min_w(px(0.))
                    .max_h(px(180.))
                    .rounded(px(10.))
                    .bg(INSET)
                    .child(dynamic(move || {
                        let models = models_memo.get();
                        let cur = selected_model_memo.get();
                        let mut rows: Vec<AnyElement> = Vec::new();
                        let def_active = cur.trim().is_empty();
                        let def_label = default_label_memo.get();
                        let on_select_def = on_select.clone();
                        rows.push(
                            press_target()
                                .w_full()
                                .min_w(px(0.))
                                .min_h(px(44.))
                                .px_3()
                                .py_1p5()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .cursor_pointer()
                                .active(|s| s.opacity(0.65))
                                .child(
                                    text(def_label)
                                        .text_size(px(14.))
                                        .font_weight(if def_active {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(if def_active { ACCENT } else { TEXT })
                                        .truncate()
                                        .flex_1()
                                        .min_w(px(0.)),
                                )
                                .children(def_active.then(|| {
                                    icon_tinted(Icon::Check, ACCENT)
                                        .w(px(15.))
                                        .h(px(15.))
                                        .flex_shrink_0()
                                }))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    dropdown_open.set(false);
                                    on_select_def(String::new());
                                })
                                .into_element(),
                        );
                        for (mid, label) in &models {
                            let active = super::bots::matches_collapsed_model(&cur, mid, &models);
                            let mid_click = mid.clone();
                            let on_select_m = on_select.clone();
                            rows.push(
                                press_target()
                                    .w_full()
                                    .min_w(px(0.))
                                    .min_h(px(44.))
                                    .px_3()
                                    .py_1p5()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.65))
                                    .child(
                                        text(label.clone())
                                            .text_size(px(14.))
                                            .font_weight(if active {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if active { ACCENT } else { TEXT })
                                            .truncate()
                                            .flex_1()
                                            .min_w(px(0.)),
                                    )
                                    .children(active.then(|| {
                                        icon_tinted(Icon::Check, ACCENT)
                                            .w(px(15.))
                                            .h(px(15.))
                                            .flex_shrink_0()
                                    }))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        dropdown_open.set(false);
                                        on_select_m(mid_click.clone());
                                    })
                                    .into_element(),
                            );
                        }
                        let mut list = view().w_full().min_w(px(0.));
                        for (idx, row) in rows.into_iter().enumerate() {
                            if idx > 0 {
                                list = list.child(hairline_divider());
                            }
                            list = list.child(row);
                        }
                        list
                    }))
            },
        ))
}

fn quick_model_picker_sheet_body(
    ui: Ui,
    model: Memo<ChatThreadViewModel>,
    open: Signal<bool>,
) -> impl IntoElement {
    let init_host = model.with_untracked(|m| m.host_id.clone());
    chat_state::ensure_acp_runtimes_for_host(ui, &init_host);
    let filter_query = signal(String::new());

    let host_memo = computed(move || model.with(|m| m.host_id.clone()));
    let agent_memo = computed(move || model.with(|m| m.session.agent.clone()));

    let explicit_model_memo = computed(move || {
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (norm_explicit, _) = super::bots::normalize_legacy_model_and_effort(
                m.session.thread_model.as_deref(),
                m.session.thread_effort.as_deref(),
                &rt_state,
                &m.session.agent,
            );
            norm_explicit
        })
    });

    let effective_model_memo = computed(move || model.with(|m| m.session.display_model.clone()));

    let is_orch_memo = computed(move || model.with(|m| m.session.is_orchestrator));

    let explicit_effort_memo = computed(move || {
        if is_orch_memo.get() {
            return None;
        }
        let eff_model = effective_model_memo.get();
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (_, inferred_effort) = super::bots::normalize_legacy_model_and_effort(
                m.session.thread_model.as_deref(),
                m.session.thread_effort.as_deref(),
                &rt_state,
                &m.session.agent,
            );
            super::bots::validated_effort_for_model(
                &rt_state,
                &m.session.agent,
                eff_model.as_deref(),
                inferred_effort.as_deref(),
            )
        })
    });
    let inherited_effort_memo = computed(move || {
        if is_orch_memo.get() {
            return None;
        }
        let eff_model = effective_model_memo.get();
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            super::bots::validated_effort_for_model(
                &rt_state,
                &m.session.agent,
                eff_model.as_deref(),
                m.session.inherited_bot_effort.as_deref(),
            )
        })
    });

    let orch_parts_memo = computed(move || {
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (pm, pe_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_model.as_deref()),
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let inh_pm = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let pe_target = (!pm.is_empty()).then_some(pm.as_str()).or(inh_pm);
            let pe = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                true,
                pe_target,
                pe_raw.as_deref(),
            );
            let (wm, we_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_model.as_deref()),
                m.session
                    .thread_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let inh_wm = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let we_target = (!wm.is_empty()).then_some(wm.as_str()).or(inh_wm);
            let we = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                false,
                we_target,
                we_raw.as_deref(),
            );
            (pm, pe, wm, we)
        })
    });
    let inherited_orch_parts_memo = computed(move || {
        model.with(|m| {
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &m.host_id);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let (inh_pm, inh_pe_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_model.as_deref()),
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.planner_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let (inh_wm, inh_we_raw) = super::bots::normalize_legacy_model_and_effort(
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_model.as_deref()),
                m.session
                    .inherited_bot_orchestrator
                    .as_ref()
                    .and_then(|o| o.worker_effort.as_deref()),
                &rt_state,
                &m.session.agent,
            );
            let pm_opt = (!inh_pm.is_empty()).then_some(inh_pm);
            let wm_opt = (!inh_wm.is_empty()).then_some(inh_wm);
            let pe = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                true,
                pm_opt.as_deref(),
                inh_pe_raw.as_deref(),
            );
            let we = super::bots::validated_effort_for_orchestrator_role(
                &rt_state,
                &m.session.agent,
                false,
                wm_opt.as_deref(),
                inh_we_raw.as_deref(),
            );
            (pm_opt, pe, wm_opt, we)
        })
    });
    let planner_model_memo = computed(move || orch_parts_memo.with(|(pm, _, _, _)| pm.clone()));
    let planner_effort_memo = computed(move || orch_parts_memo.with(|(_, pe, _, _)| pe.clone()));
    let worker_model_memo = computed(move || orch_parts_memo.with(|(_, _, wm, _)| wm.clone()));
    let worker_effort_memo = computed(move || orch_parts_memo.with(|(_, _, _, we)| we.clone()));
    let inh_planner_model_memo =
        computed(move || inherited_orch_parts_memo.with(|(pm, _, _, _)| pm.clone()));
    let inh_worker_model_memo =
        computed(move || inherited_orch_parts_memo.with(|(_, _, wm, _)| wm.clone()));
    let inh_planner_effort_memo = computed(move || {
        let exp_m = planner_model_memo.get();
        let inh_m = inh_planner_model_memo.get();
        let changed = !exp_m.trim().is_empty()
            && inh_m
                .as_deref()
                .is_some_and(|im| !im.eq_ignore_ascii_case(exp_m.trim()));
        if changed {
            None
        } else {
            inherited_orch_parts_memo.with(|(_, pe, _, _)| pe.clone())
        }
    });
    let inh_worker_effort_memo = computed(move || {
        let exp_m = worker_model_memo.get();
        let inh_m = inh_worker_model_memo.get();
        let changed = !exp_m.trim().is_empty()
            && inh_m
                .as_deref()
                .is_some_and(|im| !im.eq_ignore_ascii_case(exp_m.trim()));
        if changed {
            None
        } else {
            inherited_orch_parts_memo.with(|(_, _, _, we)| we.clone())
        }
    });
    let planner_eff_model_memo = computed(move || {
        let exp = planner_model_memo.get();
        let t = exp.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
        if let Some(inh) = inh_planner_model_memo.get() {
            return Some(inh);
        }
        if let Some(rt_pm) = model.with(|m| {
            m.session
                .runtime_default_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.clone())
        }) {
            return Some(rt_pm);
        }
        Some(chat_state::default_orchestrator_role_model(true).to_owned())
    });
    let worker_eff_model_memo = computed(move || {
        let exp = worker_model_memo.get();
        let t = exp.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
        if let Some(inh) = inh_worker_model_memo.get() {
            return Some(inh);
        }
        if let Some(rt_wm) = model.with(|m| {
            m.session
                .runtime_default_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.clone())
        }) {
            return Some(rt_wm);
        }
        Some(chat_state::default_orchestrator_role_model(false).to_owned())
    });

    let select_engine: Rc<dyn Fn(String)> = Rc::new(move |rid: String| {
        let m = model.get_untracked();
        if m.session.agent.eq_ignore_ascii_case(&rid) {
            return;
        }
        let kind = InFlightMutationKind::ThreadSettingsUpdate {
            title: None,
            acp_agent: Some(rid.clone()),
            acp_model: Some(None),
            reasoning_effort: Some(None),
            orchestrator: Some(None),
        };
        let params = json!({
            "thread_id": m.thread_id,
            "acp_agent": rid,
            "acp_model": Value::Null,
            "reasoning_effort": Value::Null,
            "orchestrator": Value::Null,
        });
        enqueue_mobile_thread_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update engine",
        );
    });

    let select_model: Rc<dyn Fn(Option<String>)> = Rc::new(move |raw_model: Option<String>| {
        let m = model.get_untracked();
        let next_explicit = raw_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &m.host_id);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let next_session = chat_state::resolve_ui_session_config_from_layers(
            canban_types::SessionConfigLayer {
                agent: Some(&m.session.agent),
                model: next_explicit.as_deref(),
                ..Default::default()
            },
            m.session
                .bot_agent
                .as_deref()
                .map(|ba| canban_types::SessionConfigLayer {
                    agent: Some(ba),
                    model: m.session.bot_model.as_deref(),
                    ..Default::default()
                }),
            &rt_state,
        );
        let eff_model = next_session.display_model.clone();
        let is_orch = next_session.is_orchestrator;
        // Only reset an explicit `thread.reasoning_effort` override when it becomes unsupported
        // (or when entering Orchestrator mode); never persist inherited `bot.reasoning_effort`.
        let reset_effort = match m.session.thread_effort.as_deref() {
            Some(explicit_eff) => {
                is_orch
                    || super::bots::validated_effort_for_model(
                        &rt_state,
                        &m.session.agent,
                        eff_model.as_deref(),
                        Some(explicit_eff),
                    )
                    .is_none()
            }
            None => false,
        };
        // Match backend `chat_thread_update_rpc`: clearing `acp_model` to Default or picking
        // any non-orchestrator model clears the thread's own `orchestrator` override.
        let explicit_is_orch = next_explicit
            .as_deref()
            .is_some_and(chat_state::is_any_orchestrator_model_id);
        let clear_orchestrator = !explicit_is_orch;
        let has_efforts = !super::bots::supported_effort_options_for_model(
            &rt_state,
            &m.session.agent,
            eff_model.as_deref(),
        )
        .is_empty();
        if !is_orch && !has_efforts {
            let _ = open.try_set(false);
        }
        let kind = InFlightMutationKind::ThreadSettingsUpdate {
            title: None,
            acp_agent: None,
            acp_model: Some(next_explicit.clone()),
            reasoning_effort: reset_effort.then_some(None),
            orchestrator: clear_orchestrator.then_some(None),
        };
        let mut params = json!({
            "thread_id": m.thread_id,
            "acp_model": match next_explicit.as_deref() {
                Some(v) => json!(v),
                None => Value::Null,
            },
        });
        if reset_effort {
            params["reasoning_effort"] = Value::Null;
        }
        if clear_orchestrator {
            params["orchestrator"] = Value::Null;
        }
        enqueue_mobile_thread_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update model",
        );
    });

    let select_effort: Rc<dyn Fn(Option<String>)> = Rc::new(move |raw_effort: Option<String>| {
        let m = model.get_untracked();
        let next_effort = raw_effort
            .as_deref()
            .and_then(super::bots::normalize_effort_value)
            .map(str::to_owned);
        match next_effort.as_deref() {
            None => {
                if m.session.thread_effort.is_none() {
                    return;
                }
            }
            Some(val) => {
                if m.session
                    .thread_effort
                    .as_deref()
                    .and_then(super::bots::normalize_effort_value)
                    == Some(val)
                {
                    return;
                }
            }
        }
        let kind = InFlightMutationKind::ThreadEffort {
            reasoning_effort: next_effort.clone(),
        };
        let params = json!({
            "thread_id": m.thread_id,
            "reasoning_effort": match next_effort.as_deref() {
                Some(v) => json!(v),
                None => Value::Null,
            },
        });
        enqueue_mobile_thread_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update effort",
        );
    });

    let apply_orch_patch = move |pm: String, pe: Option<String>, wm: String, we: Option<String>| {
        let m = model.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &m.host_id);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let p_model = {
            let t = pm.trim();
            (!t.is_empty() && !chat_state::is_any_orchestrator_model_id(t)).then(|| t.to_owned())
        };
        let w_model = {
            let t = wm.trim();
            (!t.is_empty() && !chat_state::is_any_orchestrator_model_id(t)).then(|| t.to_owned())
        };
        let inh_pm = m
            .session
            .inherited_bot_orchestrator
            .as_ref()
            .and_then(|o| o.planner_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let inh_wm = m
            .session
            .inherited_bot_orchestrator
            .as_ref()
            .and_then(|o| o.worker_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let p_effort = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &m.session.agent,
            true,
            p_model.as_deref().or(inh_pm),
            pe.as_deref(),
        );
        let w_effort = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &m.session.agent,
            false,
            w_model.as_deref().or(inh_wm),
            we.as_deref(),
        );
        let next_orch = OrchestratorConfig {
            planner_model: p_model,
            planner_effort: p_effort,
            worker_model: w_model,
            worker_effort: w_effort,
        }
        .into_non_empty();
        let kind = InFlightMutationKind::ThreadOrchestrator {
            orchestrator: next_orch.clone(),
        };
        let params = json!({
            "thread_id": m.thread_id,
            "orchestrator": match next_orch.as_ref() {
                Some(cfg) => serde_json::to_value(cfg).unwrap_or(Value::Null),
                None => Value::Null,
            },
        });
        enqueue_mobile_thread_update(
            ui,
            m.thread_id,
            &m.host_id,
            kind,
            params,
            "Failed to update orchestrator",
        );
    };

    let select_planner_model: Rc<dyn Fn(String)> = Rc::new(move |next_pm: String| {
        let (host_now, agent_now, inh_pm) = model.with_untracked(|m| {
            let inh = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.clone());
            (m.host_id.clone(), m.session.agent.clone(), inh)
        });
        let (_, cur_pe, cur_wm, cur_we) = orch_parts_memo.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &host_now);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let eff_pm = (!next_pm.trim().is_empty())
            .then_some(next_pm.trim())
            .or(inh_pm.as_deref());
        let next_pe = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &agent_now,
            true,
            eff_pm,
            cur_pe.as_deref(),
        );
        apply_orch_patch(next_pm, next_pe, cur_wm, cur_we);
    });
    let select_planner_effort: Rc<dyn Fn(Option<String>)> =
        Rc::new(move |next_pe: Option<String>| {
            let (cur_pm, _, cur_wm, cur_we) = orch_parts_memo.get_untracked();
            apply_orch_patch(cur_pm, next_pe, cur_wm, cur_we);
        });
    let select_worker_model: Rc<dyn Fn(String)> = Rc::new(move |next_wm: String| {
        let (host_now, agent_now, inh_wm) = model.with_untracked(|m| {
            let inh = m
                .session
                .inherited_bot_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.clone());
            (m.host_id.clone(), m.session.agent.clone(), inh)
        });
        let (cur_pm, cur_pe, _, cur_we) = orch_parts_memo.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &host_now);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let eff_wm = (!next_wm.trim().is_empty())
            .then_some(next_wm.trim())
            .or(inh_wm.as_deref());
        let next_we = super::bots::validated_effort_for_orchestrator_role(
            &rt_state,
            &agent_now,
            false,
            eff_wm,
            cur_we.as_deref(),
        );
        apply_orch_patch(cur_pm, cur_pe, next_wm, next_we);
    });
    let select_worker_effort: Rc<dyn Fn(Option<String>)> =
        Rc::new(move |next_we: Option<String>| {
            let (cur_pm, cur_pe, cur_wm, _) = orch_parts_memo.get_untracked();
            apply_orch_patch(cur_pm, cur_pe, cur_wm, next_we);
        });

    let engines_section = {
        let select_engine = select_engine.clone();
        dynamic(move || {
            let cur_host = host_memo.get();
            let cur_agent = agent_memo.get();
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
            let entries = if rt_state.runtimes.is_empty() {
                AcpRuntimesState::fallback_preview().runtimes
            } else {
                rt_state.runtimes
            };
            let many = entries.len() > 4;
            let mut seg = view()
                .min_h(px(44.))
                .p_0p5()
                .rounded(px(10.))
                .bg(INSET)
                .flex_row()
                .items_center()
                .gap_0p5();
            if !many {
                seg = seg.w_full().min_w(px(0.)).overflow_hidden();
            }

            for rt in entries {
                let rid = rt.id.clone();
                let active = rid.eq_ignore_ascii_case(&cur_agent);
                let selectable = rt.installed || active;
                let ic = crate::runtimes::agent_icon(&rid);
                let rid_click = rid.clone();
                let select_click = select_engine.clone();
                let mut item = press_target()
                    .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
                    .min_h(px(40.))
                    .h_full()
                    .px_2p5()
                    .rounded(px(8.))
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .bg(if active { SURFACE } else { CLEAR })
                    .disabled(move || !selectable)
                    .disabled_style(|s| s.opacity(0.4))
                    .accessibility_label(Some(SharedString::from(format!("Engine {rid}"))))
                    .child(
                        icon_tinted(ic, if active { TEXT } else { MUTED })
                            .w(px(14.))
                            .h(px(14.))
                            .flex_shrink_0(),
                    )
                    .child(
                        text(rid)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active { TEXT } else { MUTED })
                            .truncate(),
                    );
                if many {
                    item = item.min_w(px(76.)).flex_shrink_0();
                } else {
                    item = item.flex_1().min_w(px(0.));
                }
                if selectable {
                    item = item
                        .cursor_pointer()
                        .active(|s| s.opacity(0.72).scale(0.97));
                }
                seg = seg.child(item.on_press(move |_: &()| {
                    if !selectable {
                        return;
                    }
                    trigger_haptic(Haptic::Selection);
                    select_click(rid_click.clone());
                }));
            }

            if many {
                scroll()
                    .horizontal()
                    .scrollbar(false)
                    .w_full()
                    .child(seg)
                    .into_element()
            } else {
                seg.into_element()
            }
        })
    };

    let effort_or_orch_section = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .child(when(
            move || is_orch_memo.get(),
            move || {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .gap_3()
                    .child(hairline_divider())
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .gap_1p5()
                            .child(section_header("PLANNER", None))
                            .child(quick_picker_sub_model_dropdown(
                                ui,
                                host_memo,
                                agent_memo,
                                planner_model_memo,
                                inh_planner_model_memo,
                                true,
                                select_planner_model.clone(),
                            ))
                            .child(quick_picker_effort_row(
                                ui,
                                host_memo,
                                agent_memo,
                                planner_eff_model_memo,
                                planner_effort_memo,
                                inh_planner_effort_memo,
                                "PLANNER EFFORT",
                                select_planner_effort.clone(),
                            )),
                    )
                    .child(hairline_divider())
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .gap_1p5()
                            .child(section_header("WORKER", None))
                            .child(quick_picker_sub_model_dropdown(
                                ui,
                                host_memo,
                                agent_memo,
                                worker_model_memo,
                                inh_worker_model_memo,
                                false,
                                select_worker_model.clone(),
                            ))
                            .child(quick_picker_effort_row(
                                ui,
                                host_memo,
                                agent_memo,
                                worker_eff_model_memo,
                                worker_effort_memo,
                                inh_worker_effort_memo,
                                "WORKER EFFORT",
                                select_worker_effort.clone(),
                            )),
                    )
            },
        ))
        .child(when(
            move || !is_orch_memo.get(),
            move || {
                quick_picker_effort_row(
                    ui,
                    host_memo,
                    agent_memo,
                    effective_model_memo,
                    explicit_effort_memo,
                    inherited_effort_memo,
                    "EFFORT",
                    select_effort.clone(),
                )
            },
        ));

    let refresh_loading = computed(move || {
        let h = host_memo.get();
        chat_state::acp_runtimes_for_host(ui, &h).loading
    });
    let refresh_btn = press_target()
        .app_class(canban_ui_kit::motion::CONTROL_TRANSITION)
        .min_w(px(40.))
        .min_h(px(36.))
        .px_1p5()
        .rounded_full()
        .items_end()
        .justify_center()
        .cursor_pointer()
        .active(|s| s.opacity(0.65).scale(0.94))
        .accessibility_label(Some(SharedString::from("Refresh Models")))
        .child(dynamic(move || {
            if refresh_loading.get() {
                loading_spinner(15., ACCENT).into_element()
            } else {
                icon_tinted(Icon::Refresh, ACCENT)
                    .w(px(15.))
                    .h(px(15.))
                    .into_element()
            }
        }))
        .on_press(move |_: &()| {
            if refresh_loading.get_untracked() {
                return;
            }
            trigger_haptic(Haptic::Selection);
            let h = host_memo.get_untracked();
            super::settings::force_refresh_acp_runtimes_for_host(ui, &h);
        })
        .into_element();

    let model_list_section = {
        let select_model = select_model.clone();
        dynamic(move || {
            let cur_host = host_memo.get();
            let cur_agent = agent_memo.get();
            let cur_explicit = explicit_model_memo.get();
            let bot_def_model = model.with(|m| m.session.bot_model.clone());
            let raw_rt = chat_state::acp_runtimes_for_host(ui, &cur_host);
            let is_loading = raw_rt.loading;
            let rt_state = super::bots::effective_acp_runtimes(&raw_rt);

            let models = super::bots::collapsed_models_for_agent(&rt_state, &cur_agent);

            let q_raw = filter_query.get();
            let q_trimmed = q_raw.trim();
            let q_lower = q_trimmed.to_ascii_lowercase();

            let default_label = bot_def_model
                .as_deref()
                .map(|bm| resolve_model_display_name(&cur_agent, bm, &rt_state))
                .filter(|s| !s.is_empty())
                .map(|display| format!("Default (Bot: {display})"))
                .or_else(|| {
                    rt_state
                        .runtime(&cur_agent)
                        .and_then(|r| r.effective_default_model())
                        .map(|cm| resolve_model_display_name(&cur_agent, cm, &rt_state))
                        .filter(|s| !s.is_empty())
                        .map(|display| format!("Default ({display})"))
                })
                .unwrap_or_else(|| "Default".to_owned());

            let show_default =
                q_lower.is_empty() || default_label.to_ascii_lowercase().contains(&q_lower);
            let filtered: Vec<(String, String)> = models
                .iter()
                .filter(|(id, label)| {
                    q_lower.is_empty()
                        || id.to_ascii_lowercase().contains(&q_lower)
                        || label.to_ascii_lowercase().contains(&q_lower)
                })
                .cloned()
                .collect();
            let exact_match = !q_trimmed.is_empty()
                && filtered
                    .iter()
                    .any(|(id, _)| id.eq_ignore_ascii_case(q_trimmed));

            let mut rows: Vec<AnyElement> = Vec::new();
            if show_default {
                let active = cur_explicit.trim().is_empty();
                let select_def = select_model.clone();
                rows.push(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(46.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.65))
                        .child(
                            text(default_label)
                                .text_size(px(MOBILE_BODY))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if active { ACCENT } else { TEXT })
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .children(active.then(|| {
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(16.))
                                .h(px(16.))
                                .flex_shrink_0()
                        }))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_def(None);
                        })
                        .into_element(),
                );
            }

            for (mid, label) in &filtered {
                let active = !cur_explicit.trim().is_empty()
                    && super::bots::matches_collapsed_model(&cur_explicit, mid, &models);
                let mid_click = mid.clone();
                let select_m = select_model.clone();
                rows.push(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(46.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.65))
                        .child(
                            text(label.clone())
                                .text_size(px(MOBILE_BODY))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if active { ACCENT } else { TEXT })
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .children(active.then(|| {
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(16.))
                                .h(px(16.))
                                .flex_shrink_0()
                        }))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_m(Some(mid_click.clone()));
                        })
                        .into_element(),
                );
            }

            if !q_trimmed.is_empty() && !exact_match {
                let custom_id = q_trimmed.to_owned();
                let custom_label = format!("Use \"{custom_id}\"");
                let select_c = select_model.clone();
                rows.push(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(46.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .active(|s| s.opacity(0.65))
                        .child(
                            text(custom_label)
                                .text_size(px(MOBILE_BODY))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(ACCENT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            select_c(Some(custom_id.clone()));
                        })
                        .into_element(),
                );
            }

            if filtered.is_empty() && q_trimmed.is_empty() && is_loading {
                rows.push(
                    view()
                        .w_full()
                        .min_h(px(44.))
                        .px_1()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(loading_spinner(14., MUTED))
                        .child(text("Loading models…").text_size(px(14.)).text_color(MUTED))
                        .into_element(),
                );
            }

            let mut list = view().w_full().min_w(px(0.));
            for (idx, row) in rows.into_iter().enumerate() {
                if idx > 0 {
                    list = list.child(hairline_divider());
                }
                list = list.child(row);
            }
            list
        })
    };

    view()
        .w_full()
        .min_w(px(0.))
        .gap_4()
        .child(engines_section)
        .child(effort_or_orch_section)
        .child(
            view()
                .w_full()
                .min_w(px(0.))
                .gap_2()
                .child(section_header("MODEL", Some(refresh_btn)))
                .child(
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(42.))
                        .px_3()
                        .rounded(px(10.))
                        .bg(INSET)
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            icon_tinted(Icon::Search, MUTED)
                                .w(px(15.))
                                .h(px(15.))
                                .flex_shrink_0(),
                        )
                        .child(
                            nsh_base::input()
                                .value(move || filter_query.get())
                                .on_change(move |v: &str| filter_query.set(v.to_owned()))
                                .placeholder("Filter models…")
                                .w_full()
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(42.))
                                .py_0()
                                .bg(CLEAR)
                                .text_size(px(MOBILE_BODY))
                                .text_color(TEXT),
                        )
                        .child(when(
                            move || !filter_query.with(String::is_empty),
                            move || {
                                press_target()
                                    .w(px(28.))
                                    .h(px(28.))
                                    .rounded_full()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.65))
                                    .accessibility_label(Some(SharedString::from("Clear filter")))
                                    .child(icon_tinted(Icon::Close, MUTED).w(px(13.)).h(px(13.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        filter_query.set(String::new());
                                    })
                            },
                        )),
                )
                .child(model_list_section),
        )
}

fn open_thread_settings(
    ui: Ui,
    state: MobileState,
    m: &ChatThreadViewModel,
    bot_settings_open: Signal<bool>,
) {
    chat_state::refresh_acp_runtimes_for_host(ui, &m.host_id);
    if m.is_conversation || m.is_task_thread {
        bot_settings_open.set(true);
    } else {
        let bid = m
            .bot_id
            .clone()
            .or_else(|| {
                m.external_channel.as_ref().map(|ext| {
                    ui.snapshot.with_untracked(|s| {
                        qualify_bot_id_for_host(s, &m.host_id, &ext.bound_bot_id)
                    })
                })
            })
            .unwrap_or_else(|| {
                ui.snapshot
                    .with_untracked(|s| qualify_bot_id_for_host(s, &m.host_id, MAIN_BOT_ID))
            });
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
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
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
    let thread_host = m.host_id.clone();
    chat_state::ensure_acp_runtimes_for_host(ui, &thread_host);
    let target_host = signal(thread_host.clone());
    let (
        initial_model,
        initial_effort,
        init_planner_model,
        init_planner_effort,
        init_worker_model,
        init_worker_effort,
    ) = {
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &thread_host);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let (norm_model, norm_effort) = super::bots::normalize_legacy_model_and_effort(
            m.session.explicit_or_bot_model.as_deref(),
            m.session.configured_effort.as_deref(),
            &rt_state,
            &m.session.agent,
        );
        let valid_effort = super::bots::validated_effort_for_model(
            &rt_state,
            &m.session.agent,
            (!norm_model.is_empty()).then_some(norm_model.as_str()),
            norm_effort.as_deref(),
        );
        let (pm, pe_raw) = super::bots::normalize_legacy_model_and_effort(
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.planner_model.as_deref()),
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.planner_effort.as_deref()),
            &rt_state,
            &m.session.agent,
        );
        let pe = super::bots::validated_effort_for_model(
            &rt_state,
            &m.session.agent,
            (!pm.is_empty()).then_some(pm.as_str()),
            pe_raw.as_deref(),
        );
        let (wm, we_raw) = super::bots::normalize_legacy_model_and_effort(
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.worker_model.as_deref()),
            m.session
                .effective_orchestrator
                .as_ref()
                .and_then(|o| o.worker_effort.as_deref()),
            &rt_state,
            &m.session.agent,
        );
        let we = super::bots::validated_effort_for_model(
            &rt_state,
            &m.session.agent,
            (!wm.is_empty()).then_some(wm.as_str()),
            we_raw.as_deref(),
        );
        (norm_model, valid_effort, pm, pe, wm, we)
    };
    let title_sig = signal(m.title.clone());
    let agent_sig = signal(m.session.agent.clone());
    let model_sig = signal(initial_model);
    let effort_sig: Signal<Option<String>> = signal(initial_effort);
    let planner_model_sig = signal(init_planner_model);
    let planner_effort_sig: Signal<Option<String>> = signal(init_planner_effort);
    let worker_model_sig = signal(init_worker_model);
    let worker_effort_sig: Signal<Option<String>> = signal(init_worker_effort);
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
        if !is_task_thread && new_title.is_empty() {
            return;
        }
        let new_agent = agent_sig.get_untracked().trim().to_owned();
        let new_model = model_sig.get_untracked().trim().to_owned();
        let host_now = target_host.get_untracked();
        let raw_rt = chat_state::acp_runtimes_for_host_untracked(ui, &host_now);
        let rt_state = super::bots::effective_acp_runtimes(&raw_rt);
        let new_model_opt = (!new_model.is_empty()).then_some(new_model.as_str());
        let is_orch = chat_state::resolve_ui_session_config_from_layers(
            canban_types::SessionConfigLayer {
                agent: Some(&new_agent),
                model: new_model_opt,
                ..Default::default()
            },
            None,
            &rt_state,
        )
        .is_orchestrator;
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

        let prev_fields = ui.snapshot.with_untracked(|s| {
            s.chat_threads.iter().find(|t| t.id == tid_save).map(|t| {
                (
                    t.title.clone(),
                    t.acp_agent.clone(),
                    t.acp_model.clone(),
                    t.reasoning_effort.clone(),
                    t.orchestrator.clone(),
                )
            })
        });
        let next_agent_opt = (!new_agent.is_empty()).then_some(new_agent.clone());
        let next_model_opt = (!new_model.is_empty()).then_some(new_model.clone());
        let tid_opt = tid_save.clone();
        ui.snapshot.update(|s| {
            if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_opt) {
                if !is_task_thread {
                    t.title = new_title.clone();
                }
                if next_agent_opt.is_some() {
                    t.acp_agent = next_agent_opt.clone();
                }
                t.acp_model = next_model_opt.clone();
                t.reasoning_effort = new_effort.clone();
                t.orchestrator = new_orch.clone();
            }
        });
        close_save();

        if !ui.has_rpc_dispatcher() {
            return;
        }

        if ui.is_entity_pending_untracked(&tid_save) {
            return;
        }
        let op_id = (!is_task_thread).then(|| {
            ui.begin_in_flight(
                tid_save.clone(),
                InFlightMutationKind::ThreadRename {
                    title: new_title.clone(),
                },
            )
        });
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
        let tid_rollback = tid_save.clone();
        dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
            Ok(_) => {
                if let Some(id) = op_id {
                    ui.finish_in_flight(id, true, None);
                }
                crate::presenter::refresh(ui);
            }
            Err(err) => {
                if let Some((pt, pa, pm, pe, po)) = prev_fields {
                    ui.snapshot.update(|s| {
                        if let Some(t) = s.chat_threads.iter_mut().find(|t| t.id == tid_rollback) {
                            t.title = pt;
                            t.acp_agent = pa;
                            t.acp_model = pm;
                            t.reasoning_effort = pe;
                            t.orchestrator = po;
                        }
                    });
                }
                if let Some(id) = op_id {
                    ui.finish_in_flight(
                        id,
                        false,
                        Some(format!("Failed to update conversation: {err}")),
                    );
                } else {
                    ui.notify_error(format!("Failed to update conversation: {err}"));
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
                    target_host,
                    agent_sig,
                    Some(Rc::new(move |next_agent: String| {
                        let host_now = target_host.get_untracked();
                        model_sig.set(String::new());
                        super::bots::reconcile_effort_signal_for_host(
                            ui,
                            &host_now,
                            &next_agent,
                            "",
                            effort_sig,
                        );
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
                    ui,
                    target_host,
                    agent_sig,
                    model_sig,
                    effort_sig,
                    false,
                )),
        )
        .child(super::bots::model_effort_or_orchestrator_section(
            ui,
            target_host,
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
            mobile_button("Save", Variant::Primary, move |_| save_conv())
                .disabled(move || !is_task_thread && title_sig.with(|s| s.trim().is_empty())),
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
                        .disabled(move || ui.is_entity_pending(&tid_arch_dis))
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
                                            if !ui.has_rpc_dispatcher() {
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
                                            dispatch_complete_concurrent(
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
                                    .disabled(move || ui.is_entity_pending(&tid_d_dis)),
                                )
                                .into_element()
                        } else {
                            let tid_del_btn_dis = tid_del.clone();
                            mobile_inline_button("Delete", Variant::Danger, move |_| {
                                confirm_delete.set(true);
                            })
                            .disabled(move || ui.is_entity_pending(&tid_del_btn_dis))
                            .into_element()
                        }
                    }))
            },
        ))
        .into_element()
}

fn card_has_workspace(card: &canban_types::Card) -> bool {
    card.worktree.is_some()
        || card.branch.is_some()
        || card.is_github_pr()
        || card.pull_request.is_some()
}

fn thread_diff_card_id(ui: Ui, m: &ChatThreadViewModel) -> Option<String> {
    if let Some(cid) = m.card_id.as_deref() {
        return ui.snapshot.with_untracked(|s| {
            s.cards
                .iter()
                .find(|c| c.id == cid && card_has_workspace(c))
                .map(|c| c.id.clone())
        });
    }
    let pid = m.scope_id.as_deref().filter(|p| !is_global_project(p))?;
    ui.snapshot.with_untracked(|s| {
        s.cards
            .iter()
            .find(|c| c.project_id == pid && c.active() && card_has_workspace(c))
            .map(|c| c.id.clone())
    })
}

fn encode_thread_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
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
        "bot_settings" | "channel_bindings" | "rename" | "delete" => {
            open_thread_settings(ui, state, m, bot_settings_open);
        }
        "archive" => {
            if m.is_conversation {
                archive_conversation(ui, state, m.thread_id.clone(), bot_settings_open);
            }
        }
        "copy_link" => {
            let link = format!("/?thread={}", encode_thread_query(&m.thread_id));
            drop(set_clipboard_text(&link));
            ui.notify("Link copied");
        }
        "board" => {
            if let Some(pid) = m.scope_id.clone().filter(|p| !is_global_project(p)) {
                ui.project.set(pid);
            }
            state.select_tab(MobileTab::Board);
        }
        "diff" => {
            if let Some(cid) = thread_diff_card_id(ui, m) {
                state.push_card(cid, CardSegment::Diff);
            } else {
                ui.notify("No active Card diff");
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

/// Compact ACP engine/model label for a thread (used by Task Card Conversation header).
pub(super) fn thread_acp_label(ui: Ui, thread_id: &str) -> String {
    build_thread_view_model(ui, thread_id).acp_label
}

/// Reusable mobile Conversation body (ACP engine bar, Needs You strip, streaming feed,
/// `/` slash command & skill picker, and unified Composer) shared by `pushed_page` and
/// `mobile/card.rs` (`CardSegment::Conversation`).
pub(super) fn embedded_thread_view_with_settings(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    top_slot: Option<AnyElement>,
    quick_model_picker_open: Signal<bool>,
) -> View {
    let init_host = ui
        .snapshot
        .with_untracked(|s| resolve_thread_host_id(s, &thread_id));
    chat_state::ensure_acp_runtimes_for_host(ui, &init_host);
    let model = computed({
        let tid = thread_id.clone();
        move || build_thread_view_model(ui, &tid)
    });
    let bot_settings_open = signal(false);
    thread_view_inner(
        ui,
        state,
        thread_id,
        model,
        bot_settings_open,
        quick_model_picker_open,
        top_slot,
    )
}

/// Pushed mobile Chat thread page (`MobileRoute::Chat { thread_id }`).
pub fn pushed_page(ui: Ui, state: MobileState, thread_id: String) -> impl IntoElement {
    let init_host = ui
        .snapshot
        .with_untracked(|s| resolve_thread_host_id(s, &thread_id));
    chat_state::ensure_acp_runtimes_for_host(ui, &init_host);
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
    let quick_model_picker_open = signal(false);
    let body = thread_view_inner(
        ui,
        state,
        thread_id.clone(),
        model,
        bot_settings_open,
        quick_model_picker_open,
        None,
    );
    pushed_page_shell(
        ui,
        state,
        thread_id,
        model,
        bot_settings_open,
        quick_model_picker_open,
        body,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ComposerTriggerKind {
    Slash,
    Task,
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposerTrigger {
    kind: ComposerTriggerKind,
    start_byte: usize,
    end_byte: usize,
    query: String,
}

fn detect_composer_trigger(text: &str) -> Option<ComposerTrigger> {
    let token_start_byte = text
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    let token = &text[token_start_byte..];
    let (kind, query) = if let Some(q) = token.strip_prefix('/') {
        (ComposerTriggerKind::Slash, q)
    } else if let Some(q) = token.strip_prefix('#') {
        (ComposerTriggerKind::Task, q)
    } else {
        let q = token.strip_prefix('@')?;
        (ComposerTriggerKind::Agent, q)
    };
    Some(ComposerTrigger {
        kind,
        start_byte: token_start_byte,
        end_byte: text.len(),
        query: query.to_owned(),
    })
}

fn apply_composer_completion(
    text: &str,
    trigger: &ComposerTrigger,
    prefix: char,
    value: &str,
) -> String {
    let start = trigger.start_byte.min(text.len());
    let end = trigger.end_byte.clamp(start, text.len());
    let after = &text[end..];
    let mut out = String::with_capacity(text.len() + value.len() + 2);
    out.push_str(&text[..start]);
    out.push(prefix);
    out.push_str(value);
    if !after.starts_with(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str(after);
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposerTaskCandidate {
    number: u64,
    title: String,
    stage: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ComposerAgentCandidate {
    handle: String,
    label: String,
    tag: &'static str,
}

fn collect_task_candidates(
    ui: Ui,
    scope_id: Option<&str>,
    host_id: &str,
    query: &str,
    limit: usize,
) -> Vec<ComposerTaskCandidate> {
    if limit == 0 {
        return Vec::new();
    }
    let needle = query.trim().trim_start_matches('#').to_ascii_lowercase();
    let preferred_project = scope_id
        .map(str::trim)
        .filter(|pid| !pid.is_empty() && !is_global_project(pid))
        .map(ToOwned::to_owned)
        .or_else(|| {
            let sel = ui.project.get_untracked();
            let trimmed = sel.trim();
            (!trimmed.is_empty() && !is_global_project(trimmed)).then(|| trimmed.to_owned())
        });
    ui.snapshot.with_untracked(|s| {
        let mut ranked: Vec<(u8, bool, u64, ComposerTaskCandidate)> = s
            .cards
            .iter()
            .filter(|c| c.archived_at.is_none())
            .filter(|c| {
                if let Some(ref pref) = preferred_project {
                    c.project_id == *pref
                        || (s.host_of(&c.project_id) == host_id
                            && strip_host_prefix(&c.project_id) == strip_host_prefix(pref))
                } else {
                    host_id.is_empty() || s.host_of(&c.project_id) == host_id
                }
            })
            .filter_map(|c| {
                let num_str = c.number.to_string();
                let title_lower = c.title.to_ascii_lowercase();
                let rank = if needle.is_empty() || num_str == needle {
                    0
                } else if num_str.starts_with(&needle) {
                    1
                } else if title_lower.starts_with(&needle) {
                    2
                } else if title_lower.contains(&needle) {
                    3
                } else {
                    return None;
                };
                let is_done = c.stage.eq_ignore_ascii_case("done");
                Some((
                    rank,
                    is_done,
                    c.number,
                    ComposerTaskCandidate {
                        number: c.number,
                        title: c.title.clone(),
                        stage: c.stage.clone(),
                    },
                ))
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        ranked.into_iter().take(limit).map(|x| x.3).collect()
    })
}

fn collect_agent_candidates(
    ui: Ui,
    host_id: &str,
    query: &str,
    limit: usize,
) -> Vec<ComposerAgentCandidate> {
    if limit == 0 {
        return Vec::new();
    }
    let needle = query.trim().trim_start_matches('@').to_ascii_lowercase();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut raw: Vec<ComposerAgentCandidate> = Vec::new();

    ui.snapshot.with_untracked(|s| {
        for bot in &s.bots {
            if !bot.enabled {
                continue;
            }
            if !host_id.is_empty() && s.host_of(&bot.id) != host_id {
                continue;
            }
            let display = format_bot_title(&bot.name, is_main_bot(bot));
            let handle = if !bot.slug.trim().is_empty() {
                bot.slug.trim().to_owned()
            } else {
                display
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
            };
            if handle.is_empty() {
                continue;
            }
            let key = handle.to_ascii_lowercase();
            if seen.insert(key) {
                raw.push(ComposerAgentCandidate {
                    handle,
                    label: display,
                    tag: "bot",
                });
            }
        }
    });

    let host_runtimes = ui
        .chats
        .acp_runtimes_by_host
        .with_untracked(|map| map.get(host_id).cloned())
        .unwrap_or_else(|| ui.chats.acp_runtimes.get_untracked());
    for rt in host_runtimes.runtimes {
        if !rt.installed {
            continue;
        }
        let handle = rt.id.trim().to_owned();
        if handle.is_empty() {
            continue;
        }
        let key = handle.to_ascii_lowercase();
        if seen.insert(key) {
            let label = if rt.name.trim().is_empty() {
                handle.clone()
            } else {
                rt.name.trim().to_owned()
            };
            raw.push(ComposerAgentCandidate {
                handle,
                label,
                tag: "runtime",
            });
        }
    }

    let mut ranked: Vec<(u8, String, ComposerAgentCandidate)> = raw
        .into_iter()
        .filter_map(|cand| {
            let h_lower = cand.handle.to_ascii_lowercase();
            let l_lower = cand.label.to_ascii_lowercase();
            let rank = if needle.is_empty() || h_lower == needle {
                0
            } else if h_lower.starts_with(&needle) {
                1
            } else if l_lower.starts_with(&needle) {
                2
            } else if h_lower.contains(&needle) || l_lower.contains(&needle) {
                3
            } else {
                return None;
            };
            Some((rank, h_lower, cand))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().take(limit).map(|x| x.2).collect()
}

fn thread_view_inner(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    model: Memo<ChatThreadViewModel>,
    bot_settings_open: Signal<bool>,
    quick_model_picker_open: Signal<bool>,
    top_slot: Option<AnyElement>,
) -> View {
    // Retry loading ACP runtimes whenever the active thread's host changes or reconnects.
    let runtime_host_state = computed(move || model.with(|m| (m.host_id.clone(), m.host_offline)));
    effect(move || {
        let (host_id, host_offline) = runtime_host_state.get();
        if !host_offline {
            chat_state::ensure_acp_runtimes_for_host(ui, &host_id);
        }
    });
    let needs_you_expanded = signal(true);
    chat_state::hydrate_thread_from_cache(ui, &thread_id);
    let (initial_msgs, initial_has_more_before) = ui.chats.threads.with_untracked(|map| {
        map.get(&thread_id)
            .map(|st| (st.messages.clone(), st.has_more_before))
            .unwrap_or_default()
    });
    let already_initialized_empty = ui.chats.threads.with_untracked(|map| {
        map.get(&thread_id)
            .is_some_and(|st| st.initialized && st.messages.is_empty())
    });
    let initially_hydrated = !initial_msgs.is_empty() || already_initialized_empty;
    let messages: Signal<Vec<ChatMessage>> = signal(initial_msgs);
    let has_more_before = signal(initial_has_more_before);
    let loading_older = signal(false);
    let visible_limit = signal(10_usize);
    let hydrated = signal(initially_hydrated);
    if !initially_hydrated {
        let hydrate_timer = set_timeout(Duration::from_millis(16), move || {
            let _ = hydrated.try_set(true);
        });
        cleanup(move || {
            drop(hydrate_timer);
        });
    }
    let scroll_ref = element_ref();
    let follow = signal(true);
    let unseen_below = signal(0_usize);
    let prev_msg_len = stored(messages.with_untracked(Vec::len));
    let retry_tick = signal(0u64);
    let force_reload_tick = signal(0u64);
    let loading = signal(false);
    let load_error = signal(String::new());
    let initial_draft = ui
        .chats
        .drafts_by_thread
        .with_untracked(|map| map.get(&thread_id).cloned().unwrap_or_default());
    let draft = signal(initial_draft);
    let attached_images: Signal<Vec<MobileImageAttachment>> = signal(Vec::new());
    {
        let tid_key = thread_id.clone();
        effect(move || {
            let text_now = draft.get();
            let imgs_now = attached_images.get();
            let refs: Vec<(&str, &str, &str)> = imgs_now
                .iter()
                .map(|i| {
                    (
                        i.name.as_str(),
                        i.mime_type.as_str(),
                        i.data_base64.as_str(),
                    )
                })
                .collect();
            let cur_fp = chat_state::send_payload_fingerprint(&text_now, &refs);
            if let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get()
                && key_map.get(&tid_key).is_some_and(|(_, fp)| fp != &cur_fp)
            {
                key_map.remove(&tid_key);
                let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
            }
        });
    }
    let expanded_tools: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let fetch_epoch = stored(0u64);
    let bot_commands: Signal<Vec<BotCommandInfo>> = signal(Vec::new());
    let commands_epoch = stored(0u64);
    let commands_key = stored(Option::<(String, String, String)>::None);
    let commands_event_tick = signal(0u64);
    let last_commands_event_tick = stored(0u64);
    let last_marked_read: Signal<Option<(String, u64)>> = signal(None);
    let last_scroll_metrics = stored((0.0_f32, 0.0_f32));
    let pending_prepend_anchor: Stored<Option<(f32, f32)>> = stored(None);
    let last_scroll_tid = stored(String::new());
    effect(move || {
        let tid = model.with(|m| m.thread_id.clone());
        let msg_len = messages.with(Vec::len);
        let is_hydrated = hydrated.get();
        let is_following = follow.get();
        if last_scroll_tid.replace(tid.clone()) != tid {
            pending_prepend_anchor.replace(None);
            follow.set(true);
            unseen_below.set(0);
            prev_msg_len.replace(msg_len);
        } else {
            let prev_len = prev_msg_len.replace(msg_len);
            if is_following {
                if unseen_below.get_untracked() > 0 {
                    unseen_below.set(0);
                }
            } else if msg_len > prev_len && pending_prepend_anchor.get().is_none() {
                unseen_below.update(|n| *n = n.saturating_add(msg_len - prev_len));
            }
        }
        if is_hydrated && msg_len > 0 && is_following {
            scroll_ref.scroll_to_end(false);
        }
    });
    let last_reconnect_epoch = stored(ui.reconnect_epoch.get_untracked());

    // Unified real-time `BackendEvent::ChatDelta` observer shared by Native Mobile and WebUI:
    // Coalesces bursty text/thinking appends with a deterministic 32ms leading+trailing gate
    // while flushing immediately on `FullMessage`, structural part/status changes, or >= 32ms elapsed.
    const DELTA_COALESCE_MS: u64 = 32;
    let last_seen_delta_seq = stored(ui.chats.delta_seq.get_untracked());
    let pending_delta_patches: std::rc::Rc<std::cell::RefCell<Vec<canban_types::ChatDeltaPatch>>> =
        std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let pending_delta_rolled_over = std::rc::Rc::new(std::cell::Cell::new(false));
    let last_delta_flush_ms = std::rc::Rc::new(std::cell::Cell::new(0_u64));
    let delta_flush_timer: std::rc::Rc<std::cell::RefCell<Option<Spawned<()>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let delta_disposed = std::rc::Rc::new(std::cell::Cell::new(false));
    {
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let delta_disposed = std::rc::Rc::clone(&delta_disposed);
        cleanup(move || {
            delta_disposed.set(true);
            pending_delta_patches.borrow_mut().clear();
            pending_delta_rolled_over.set(false);
            if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                handle.cancel();
            }
        });
    }
    let flush_pending_deltas = {
        let tid_flush = thread_id.clone();
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let last_delta_flush_ms = std::rc::Rc::clone(&last_delta_flush_ms);
        let delta_disposed = std::rc::Rc::clone(&delta_disposed);
        std::rc::Rc::new(move || {
            if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                handle.cancel();
            }
            if delta_disposed.get() {
                pending_delta_patches.borrow_mut().clear();
                pending_delta_rolled_over.set(false);
                return;
            }
            let patches = std::mem::take(&mut *pending_delta_patches.borrow_mut());
            let rolled_over = pending_delta_rolled_over.replace(false);
            if !rolled_over && patches.is_empty() {
                return;
            }
            let Some(mut list) = messages.try_get() else {
                return;
            };
            let list_before = rolled_over.then(|| list.clone());
            let mut needs_fallback = false;
            if rolled_over {
                // `delta_log` evicted entries between `prev_seq + 1` and `log.front()`; merge
                // monotonically from `ui.chats.threads[tid]` (updated inline by
                // `apply_chat_delta_event`) and request a fallback reload if the thread cache is
                // uninitialized or any message remains `Streaming`.
                let cached_entry = ui.chats.threads.with_untracked(|map| {
                    map.get(&tid_flush)
                        .map(|st| (st.initialized, st.messages.clone()))
                });
                if let Some((initialized, cached_msgs)) = cached_entry {
                    if !cached_msgs.is_empty() {
                        chat_state::merge_chat_messages_monotonic(&mut list, cached_msgs, false);
                    }
                    if !initialized {
                        needs_fallback = true;
                    }
                } else {
                    needs_fallback = true;
                }
            }
            for patch in patches {
                if matches!(
                    patch,
                    canban_types::ChatDeltaPatch::SessionTokenUsage { .. }
                ) {
                    continue;
                }
                if let canban_types::ChatDeltaPatch::FullMessage { message } = patch {
                    if let Some(key) = message.client_request_key.as_deref() {
                        list.retain(|m| {
                            !(chat_state::is_placeholder_message(m)
                                && m.client_request_key.as_deref() == Some(key))
                        });
                    }
                    if let Some(existing) = list.iter_mut().find(|m| m.id == message.id) {
                        *existing = canban_sync::merge_chat_message_monotonic(existing, &message);
                    } else {
                        list.push(message);
                    }
                    chat_state::sort_chat_messages_preserving_order(&mut list);
                } else {
                    let (ok, _) =
                        chat_state::apply_incremental_delta_to_messages(&mut list, &patch);
                    if !ok {
                        needs_fallback = true;
                    }
                }
            }
            if rolled_over
                && list
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming)
            {
                needs_fallback = true;
            }
            last_delta_flush_ms.set(ui.now_ms());
            let list_changed = list_before.as_ref().is_none_or(|before| before != &list);
            if list_changed {
                let _ = messages.try_set(list);
                let _ = hydrated.try_set(true);
            }
            if needs_fallback && let Some(n) = force_reload_tick.try_get() {
                let _ = force_reload_tick.try_set(n.wrapping_add(1));
            }
        })
    };
    {
        let tid_delta = thread_id.clone();
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let last_delta_flush_ms = std::rc::Rc::clone(&last_delta_flush_ms);
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let flush_pending_deltas = std::rc::Rc::clone(&flush_pending_deltas);
        effect(move || {
            let cur_seq = ui.chats.delta_seq.get();
            let prev_seq = last_seen_delta_seq.get();
            if cur_seq == prev_seq {
                return;
            }
            last_seen_delta_seq.replace(cur_seq);
            let (rolled_over, matching): (bool, Vec<canban_types::ChatDeltaPatch>) = ui
                .chats
                .delta_log
                .try_with(|log| {
                    let rolled = log
                        .front()
                        .is_some_and(|(first, _, _)| *first > prev_seq.saturating_add(1));
                    let patches = log
                        .iter()
                        .filter(|(seq, ev_tid, _)| {
                            *seq > prev_seq
                                && (ev_tid == &tid_delta
                                    || strip_host_prefix(ev_tid) == strip_host_prefix(&tid_delta))
                        })
                        .map(|(_, _, patch)| patch.clone())
                        .collect();
                    (rolled, patches)
                })
                .unwrap_or((false, Vec::new()));
            if !rolled_over && matching.is_empty() {
                return;
            }
            if rolled_over {
                pending_delta_rolled_over.set(true);
            }
            let has_immediate_patch = rolled_over
                || matching.iter().any(|patch| {
                    !matches!(
                        patch,
                        canban_types::ChatDeltaPatch::AppendText { .. }
                            | canban_types::ChatDeltaPatch::AppendThinking { .. }
                    )
                });
            pending_delta_patches.borrow_mut().extend(matching);
            let now_ms = ui.now_ms();
            let last_ms = last_delta_flush_ms.get();
            let elapsed = now_ms.saturating_sub(last_ms);
            if !cfg!(target_arch = "wasm32")
                || has_immediate_patch
                || last_ms == 0
                || elapsed >= DELTA_COALESCE_MS
            {
                flush_pending_deltas();
            } else if delta_flush_timer.borrow().is_none() {
                let wait_ms = DELTA_COALESCE_MS.saturating_sub(elapsed).max(1);
                let timer_cb = std::rc::Rc::clone(&delta_flush_timer);
                let flush_cb = std::rc::Rc::clone(&flush_pending_deltas);
                let handle = set_timeout(Duration::from_millis(wait_ms), move || {
                    let _ = timer_cb.borrow_mut().take();
                    flush_cb();
                });
                *delta_flush_timer.borrow_mut() = Some(handle);
            }
        });
    }

    let is_streaming = computed(move || {
        let m = model.get();
        let msg_active = messages.with(|list| {
            list.iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        });
        msg_active || chat_state::thread_is_streaming_reactive(ui, &m.thread_id)
    });

    // Keep Mobile's local `messages` signal synchronized whenever shared `ui.chats.threads`
    // changes via non-`ChatDelta` paths (`load_thread_messages`, `send_payload`,
    // `hydrate_thread_from_cache`, `stop_turn`, action-card status updates). `ChatDelta` writes
    // never bump `thread_messages_sync`, keeping streaming exclusively on the coalesced
    // `delta_seq` / `delta_log` path without duplicate appends or WASM coalescing bypasses.
    {
        let tid_sync = thread_id.clone();
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        let pending_delta_rolled_over = std::rc::Rc::clone(&pending_delta_rolled_over);
        let last_seen_sync = stored(
            ui.chats
                .thread_messages_sync
                .with_untracked(|(seq, _)| *seq),
        );
        effect(move || {
            let (sync_seq, changed_tid) = ui.chats.thread_messages_sync.get();
            if sync_seq == last_seen_sync.replace(sync_seq) {
                return;
            }
            if changed_tid != tid_sync
                && strip_host_prefix(&changed_tid) != strip_host_prefix(&tid_sync)
            {
                return;
            }
            // Cancel any buffered delta timer & clear pending patches before syncing from
            // `ui.chats.threads` (which already reflects all applied deltas up to `delta_seq`)
            // so buffered chunks can never double-apply on top of the synced snapshot.
            if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                handle.cancel();
            }
            pending_delta_patches.borrow_mut().clear();
            pending_delta_rolled_over.set(false);
            let Some((entry_initialized, cached_msgs)) = ui.chats.threads.with_untracked(|map| {
                map.get(&tid_sync)
                    .map(|st| (st.initialized, st.messages.clone()))
            }) else {
                return;
            };
            if entry_initialized {
                if messages.with_untracked(|cur| cur != &cached_msgs) {
                    let _ = messages.try_set(cached_msgs);
                    let _ = hydrated.try_set(true);
                }
            } else if !cached_msgs.is_empty()
                && let Some(mut list) = messages.try_get()
            {
                let before = list.clone();
                chat_state::merge_chat_messages_monotonic(&mut list, cached_msgs, false);
                if list != before {
                    let _ = messages.try_set(list);
                    let _ = hydrated.try_set(true);
                }
            }
        });
    }

    // Seed offline/Gallery preview queue when streaming and `ui.chats.draft` carries a queued sample.
    if !ui.is_backend_connected() && is_streaming.get_untracked() {
        let preview_q = ui.chats.draft.get_untracked();
        if !preview_q.trim().is_empty() {
            let qid = ui.chats.next_request_key("queue", ui.now_ms());
            let tid_seed = thread_id.clone();
            ui.chats.queued_messages.update(|q| {
                q.insert(
                    tid_seed,
                    vec![chat_state::QueuedChatMessage {
                        id: qid,
                        text: preview_q.trim().to_owned(),
                        images: Vec::new(),
                    }],
                );
            });
            ui.chats.draft.set(String::new());
        }
    }

    let fetch_inputs = computed(move || {
        let chat_epoch = ui.chats.epoch.get();
        model.with(|m| {
            (
                m.thread_id.clone(),
                m.last_sequence,
                m.open_actions.len(),
                m.active_acp_state,
                chat_epoch,
            )
        })
    });
    let last_force_tick = stored(0u64);
    let last_actions_by_thread: Stored<BTreeMap<String, Vec<(String, PendingActionStatus)>>> =
        stored(BTreeMap::new());
    effect(move || {
        let (tid, seq, _open_actions_len, active_acp_state, _chat_epoch) = fetch_inputs.get();
        let _r_tick = retry_tick.get();
        let r_epoch = ui.reconnect_epoch.get();
        let reconnect_bumped = last_reconnect_epoch.replace(r_epoch) != r_epoch;
        if reconnect_bumped {
            load_error.set(String::new());
        }
        let f_tick = force_reload_tick.get();
        let force_reload = last_force_tick.replace(f_tick) != f_tick;
        let thread_actions: Vec<(String, PendingActionStatus)> = ui.snapshot.with_untracked(|s| {
            s.pending_actions
                .iter()
                .filter(|a| a.thread_id == tid)
                .map(|a| (a.id.clone(), a.status))
                .collect()
        });
        let has_pending_action_change = last_actions_by_thread.with(|map| match map.get(&tid) {
            Some(prev) if prev == &thread_actions => false,
            Some(_) => {
                map.insert(tid.clone(), thread_actions);
                true
            }
            None => {
                map.insert(tid.clone(), thread_actions);
                false
            }
        });
        let must_reload = force_reload || has_pending_action_change || reconnect_bumped;

        chat_state::hydrate_thread_from_cache(ui, &tid);

        if !ui.has_rpc_dispatcher() {
            let seeded = ui.chats.threads.with(|map| {
                map.get(&tid)
                    .map(|st| st.messages.clone())
                    .unwrap_or_default()
            });
            if !seeded.is_empty() {
                messages.set(seeded);
            }
            loading.set(false);
            load_error.set(String::new());
            hydrated.set(true);
            return;
        }

        let local_has_streaming = messages.with_untracked(|list| {
            list.iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        });
        let local_highwater = messages.with_untracked(|list| {
            list.iter()
                .filter(|msg| !msg.id.starts_with("optimistic:") && msg.sequence != u64::MAX)
                .map(|msg| msg.sequence)
                .max()
                .unwrap_or(0)
        });
        let acp_active_in_model = active_acp_state.is_some_and(AcpSessionState::is_active);
        let caught_up_during_turn = !must_reload
            && !local_has_streaming
            && hydrated.get_untracked()
            && ui.chats.pending_turns.with_untracked(|map| {
                map.get(&tid).is_some_and(|pending| {
                    (!pending.is_native_steer || acp_active_in_model)
                        && local_highwater
                            .max(pending.baseline_sequence)
                            .saturating_add(1)
                            >= seq
                })
            });
        let skip_fetch = !local_has_streaming
            && (caught_up_during_turn
                || ui.chats.threads.with_untracked(|map| {
                    map.get(&tid).is_some_and(|entry| {
                        chat_state::should_skip_thread_fetch_in_ui(ui, &tid, entry, must_reload)
                    })
                }));
        if skip_fetch {
            if !caught_up_during_turn {
                let cached = ui.chats.threads.with_untracked(|map| {
                    map.get(&tid)
                        .map(|st| (st.messages.clone(), st.highwater_sequence))
                        .unwrap_or_default()
                });
                if (!cached.0.is_empty() || messages.with_untracked(Vec::is_empty))
                    && messages.with_untracked(|cur| cur != &cached.0)
                {
                    messages.set(cached.0);
                }
                loading.set(false);
                load_error.set(String::new());
                hydrated.set(true);
                let last_seq = cached.1;
                let already_marked =
                    last_marked_read
                        .try_get()
                        .flatten()
                        .is_some_and(|(marked_tid, marked_seq)| {
                            marked_tid == tid && marked_seq >= last_seq
                        });
                if last_seq > 0 && !already_marked {
                    let _ = last_marked_read.try_set(Some((tid.clone(), last_seq)));
                    let remote_host = remote_host_for_entity(ui, &tid);
                    let tid_read = tid.clone();
                    ui.spawn(async move {
                        let op_id = ui.begin_in_flight(
                            tid_read.clone(),
                            InFlightMutationKind::ThreadMarkRead,
                        );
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
                    });
                }
            }
            return;
        }

        let ticket = fetch_epoch.get().wrapping_add(1);
        fetch_epoch.replace(ticket);

        let local_min_streaming = messages.with_untracked(|list| {
            list.iter()
                .filter(|m| {
                    !chat_state::is_placeholder_message(m)
                        && m.status == ChatMessageStatus::Streaming
                })
                .map(|m| m.sequence)
                .min()
        });
        const MOBILE_MESSAGES_PAGE_LIMIT: u64 = crate::web_sync::WEB_CHAT_INITIAL_PAGE_LIMIT;
        let after_seq = ui.chats.threads.with_untracked(|map| {
            map.get(&tid)
                .filter(|st| st.initialized && st.highwater_sequence > 0)
                .and_then(|st| {
                    let cursor =
                        chat_state::incremental_fetch_cursor(&st.messages, st.highwater_sequence);
                    let cursor = local_min_streaming.map_or(cursor, |s| s.min(cursor));
                    let known_high = if seq != u64::MAX {
                        st.highwater_sequence.max(seq)
                    } else {
                        st.highwater_sequence
                    };
                    (cursor > 0
                        && known_high.saturating_sub(cursor.saturating_sub(1))
                            < MOBILE_MESSAGES_PAGE_LIMIT)
                        .then_some(cursor)
                })
        });
        if messages.with_untracked(Vec::is_empty) {
            loading.set(true);
        }
        let remote_host = remote_host_for_entity(ui, &tid);
        let delta_flush_timer = std::rc::Rc::clone(&delta_flush_timer);
        let pending_delta_patches = std::rc::Rc::clone(&pending_delta_patches);
        ui.spawn(async move {
            let mut req_limit = MOBILE_MESSAGES_PAGE_LIMIT;
            let mut req_max_bytes = crate::web_sync::WEB_CHAT_INITIAL_MAX_BYTES;
            let res: anyhow::Result<(Vec<ChatMessage>, Option<bool>)> = loop {
                let mut req_params = json!({
                    "thread_id": tid.clone(),
                    "limit": req_limit,
                    "max_bytes": req_max_bytes,
                });
                if let Some(after) = after_seq {
                    req_params["after_sequence"] = json!(after.saturating_sub(1));
                }
                if let Some(ref h) = remote_host {
                    req_params["host_id"] = json!(h);
                }
                match ui
                    .call_routed_async("chat.messages.list", req_params, None)
                    .await
                {
                    Ok(val) => {
                        let parsed = val
                            .get("messages")
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        let more = val.get("has_more_before").and_then(Value::as_bool);
                        break Ok((parsed, more));
                    }
                    Err(err) => {
                        if crate::web_sync::is_timeout_error_text(&err.to_string())
                            && let Some((next_limit, next_bytes)) =
                                crate::web_sync::next_shrunk_chat_page_budget(
                                    req_limit,
                                    req_max_bytes,
                                )
                        {
                            req_limit = next_limit;
                            req_max_bytes = next_bytes;
                            continue;
                        }
                        break Err(err);
                    }
                }
            };

            if fetch_epoch.try_with(|v| *v) != Some(ticket) {
                return;
            }
            let _ = loading.try_set(false);
            match res {
                Ok((parsed, incoming_has_more)) => {
                    let mut merged_list: Vec<ChatMessage> = Vec::new();
                    let mut last_seq = 0u64;
                    let mut confirmed_keys: Vec<String> = Vec::new();
                    let mut newly_settled: Option<ChatMessage> = None;
                    for msg in &parsed {
                        if let Some(key) = msg.client_request_key.as_deref() {
                            confirmed_keys.push(key.to_owned());
                        }
                    }
                    let local_prev_streaming_ids: Vec<String> = messages.with_untracked(|list| {
                        list.iter()
                            .filter(|m| {
                                !chat_state::is_placeholder_message(m)
                                    && m.sender_kind != ChatSenderKind::User
                                    && m.status == ChatMessageStatus::Streaming
                            })
                            .map(|m| m.id.clone())
                            .collect()
                    });
                    ui.chats.threads.update(|map| {
                        let entry = map.entry(tid.clone()).or_default();
                        let mut prev_streaming_ids = local_prev_streaming_ids;
                        for m in &entry.messages {
                            if !chat_state::is_placeholder_message(m)
                                && m.sender_kind != ChatSenderKind::User
                                && m.status == ChatMessageStatus::Streaming
                                && !prev_streaming_ids.iter().any(|id| id == &m.id)
                            {
                                prev_streaming_ids.push(m.id.clone());
                            }
                        }
                        chat_state::merge_chat_messages_monotonic(
                            &mut entry.messages,
                            parsed,
                            after_seq.is_none(),
                        );
                        if after_seq.is_none()
                            && let Some(more) = incoming_has_more
                        {
                            entry.has_more_before = more;
                        }
                        entry.loading = false;
                        entry.initialized = true;
                        entry.highwater_sequence = entry
                            .messages
                            .iter()
                            .filter(|msg| {
                                !msg.id.starts_with("optimistic:") && msg.sequence != u64::MAX
                            })
                            .map(|msg| msg.sequence)
                            .max()
                            .unwrap_or(if seq != u64::MAX {
                                seq.max(entry.highwater_sequence)
                            } else {
                                entry.highwater_sequence
                            });
                        entry.error.clear();
                        last_seq = entry.highwater_sequence;
                        let has_streaming_after = entry
                            .messages
                            .iter()
                            .any(|m| m.status == ChatMessageStatus::Streaming);
                        if !prev_streaming_ids.is_empty() && !has_streaming_after {
                            newly_settled = entry
                                .messages
                                .iter()
                                .filter(|m| {
                                    prev_streaming_ids.iter().any(|id| id == &m.id)
                                        && m.status != ChatMessageStatus::Streaming
                                })
                                .max_by_key(|m| m.sequence)
                                .cloned();
                        }
                        merged_list = entry.messages.clone();
                    });
                    if !confirmed_keys.is_empty() {
                        ui.chats.offline_queued_messages.update(|m| {
                            if let Some(set) = m.get_mut(&tid) {
                                for key in &confirmed_keys {
                                    set.remove(key);
                                    set.remove(&format!("optimistic:{key}"));
                                }
                                if set.is_empty() {
                                    m.remove(&tid);
                                }
                            }
                        });
                    }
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
                    let has_streaming_msg = merged_list
                        .iter()
                        .any(|msg| msg.status == ChatMessageStatus::Streaming);
                    let mut clear_pending_turn = false;
                    let mut clear_stop_intent = false;
                    if let Some(ref pending) = pending_turn {
                        let saw_matching_or_newer_assistant = merged_list.iter().any(|msg| {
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
                        let saw_terminal_assistant = merged_list.iter().any(|msg| {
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
                        let saw_turn_user_msg = merged_list.iter().any(|msg| {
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
                    let latest_terminal_assistant = if !has_streaming_msg {
                        merged_list
                            .iter()
                            .rev()
                            .find(|m| !m.id.starts_with("optimistic:") && m.sequence != u64::MAX)
                            .filter(|m| {
                                m.sender_kind != ChatSenderKind::User
                                    && m.status != ChatMessageStatus::Streaming
                            })
                            .map(|m| chat_state::SettledTurnMarker {
                                message_id: m.id.clone(),
                                sequence: m.sequence,
                            })
                    } else {
                        None
                    };
                    if let Some(handle) = delta_flush_timer.borrow_mut().take() {
                        handle.cancel();
                    }
                    pending_delta_patches.borrow_mut().clear();
                    let settled_msgs_for_marker =
                        newly_settled.as_ref().map(|_| merged_list.clone());
                    if !messages.try_set(merged_list) {
                        return;
                    }
                    if after_seq.is_none()
                        && let Some(more) = incoming_has_more
                    {
                        let _ = has_more_before.try_set(more);
                    }
                    if clear_pending_turn {
                        ui.chats.pending_turns.update(|map| {
                            map.remove(&tid);
                        });
                    }
                    if let (Some(settled_msg), Some(msgs)) =
                        (newly_settled, settled_msgs_for_marker)
                    {
                        let has_active_pending = ui
                            .chats
                            .pending_turns
                            .with_untracked(|map| map.contains_key(&tid));
                        if !has_active_pending {
                            let settled_seq = ui.snapshot.with_untracked(|snap| {
                                chat_state::compute_settled_turn_sequence(
                                    snap,
                                    &tid,
                                    &msgs,
                                    &settled_msg,
                                )
                            });
                            ui.chats.settled_turns.update(|m| {
                                let seq = m
                                    .get(&tid)
                                    .map_or(settled_seq, |prev| settled_seq.max(prev.sequence));
                                m.insert(
                                    tid.clone(),
                                    chat_state::SettledTurnMarker {
                                        message_id: settled_msg.id,
                                        sequence: seq,
                                    },
                                );
                            });
                            clear_stop_intent = true;
                        }
                    } else if let Some(marker) = latest_terminal_assistant {
                        let has_active_pending = ui
                            .chats
                            .pending_turns
                            .with_untracked(|map| map.contains_key(&tid));
                        if !has_active_pending {
                            let snap_behind_or_active = acp_active
                                || ui.snapshot.with_untracked(|s| {
                                    s.chat_threads
                                        .iter()
                                        .find(|t| t.id == tid)
                                        .is_none_or(|t| t.last_sequence < marker.sequence)
                                });
                            if snap_behind_or_active {
                                ui.chats.settled_turns.update(|map| {
                                    let replace = map
                                        .get(&tid)
                                        .is_none_or(|cur| marker.sequence >= cur.sequence);
                                    if replace {
                                        map.insert(tid.clone(), marker);
                                    }
                                });
                            }
                        }
                    }
                    if clear_stop_intent {
                        ui.chats.stopping_threads.update(|s| {
                            s.remove(&tid);
                        });
                        ui.chats.queued_stop_threads.update(|s| {
                            s.remove(&tid);
                        });
                    }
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
                    let _ = hydrated.try_set(true);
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
                let app_events: Vec<AppEvent> = batch
                    .iter()
                    .filter_map(|ev| ev.app_event().cloned())
                    .collect();
                let is_resync = app_events.iter().any(|ev| {
                    matches!(
                        ev,
                        AppEvent::Changed {
                            topic: "resync",
                            ..
                        }
                    )
                });
                if is_resync && let Some(cur_force) = force_reload_tick.try_get() {
                    let _ = force_reload_tick.try_set(cur_force.wrapping_add(1));
                } else if should_refresh_chat_on_events(&app_events)
                    && let Some(cur_retry) = retry_tick.try_get()
                {
                    let _ = retry_tick.try_set(cur_retry.wrapping_add(1));
                }
            }
        });
    }

    // Fetch `acp.commands.list` whenever the active host, effective ACP runtime,
    // or workspace scope (project / card worktree) changes, or on push event.
    effect(move || {
        let m = model.get();
        let (host, scope_key, project_id) = ui.snapshot.with(|s| {
            (
                s.host_of(&m.thread_id).to_owned(),
                chat_state::commands_scope_key_for_thread(s, &m.thread_id),
                chat_state::thread_scope_project_id(s, &m.thread_id),
            )
        });
        let next_key = (!m.session.agent.trim().is_empty())
            .then(|| (host, m.session.agent.clone(), scope_key));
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
              clear_composer: bool,
              restore_queue: Vec<chat_state::QueuedChatMessage>| {
            if text_val.trim().is_empty() && images.is_empty() {
                return;
            }
            follow.set(true);
            trigger_haptic(Haptic::Selection);
            let now_ms = ui.now_ms();
            let key_prefix = if method == "chat.steer" {
                "mob-steer"
            } else {
                "mob-chat"
            };
            let payload_fp = {
                let refs: Vec<(&str, &str, &str)> = images
                    .iter()
                    .map(|i| {
                        (
                            i.name.as_str(),
                            i.mime_type.as_str(),
                            i.data_base64.as_str(),
                        )
                    })
                    .collect();
                chat_state::send_payload_fingerprint(&text_val, &refs)
            };
            let client_request_key = if !clear_composer && !restore_queue.is_empty() {
                chat_state::queue_items_request_key(&restore_queue)
                    .unwrap_or_else(|| ui.chats.next_request_key(key_prefix, now_ms))
            } else if clear_composer && matches!(method, "chat.send" | "chat.steer") {
                ui.chats
                    .pending_send_keys_by_thread
                    .with_untracked(|m| m.get(&tid_base).cloned())
                    .filter(|(_, fp)| fp == &payload_fp)
                    .map(|(k, _)| k)
                    .unwrap_or_else(|| {
                        let k = ui.chats.next_request_key(key_prefix, now_ms);
                        ui.chats.pending_send_keys_by_thread.update(|m| {
                            m.insert(tid_base.clone(), (k.clone(), payload_fp.clone()));
                        });
                        k
                    })
            } else {
                ui.chats.next_request_key(key_prefix, now_ms)
            };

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
                let next_seq = messages.with_untracked(|list| {
                    list.iter()
                        .filter(|m| m.sequence != u64::MAX)
                        .map(|m| m.sequence)
                        .max()
                        .unwrap_or(0)
                        .saturating_add(1)
                });
                let local_msg = ChatMessage {
                    id: format!("local:{client_request_key}"),
                    thread_id: tid_base.clone(),
                    sequence: next_seq,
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
                    ui.chats.drafts_by_thread.update(|m| {
                        m.remove(&tid_base);
                    });
                    ui.chats.pending_send_keys_by_thread.update(|m| {
                        m.remove(&tid_base);
                    });
                }
                return;
            }

            if let Some(mut s) = ui.chats.cancelled_threads.try_get() {
                s.remove(&tid_base);
                let _ = ui.chats.cancelled_threads.try_set(s);
            }
            ui.chats.settled_turns.update(|m| {
                m.remove(&tid_base);
            });
            ui.chats.stopping_threads.update(|s| {
                s.remove(&tid_base);
            });
            ui.chats.queued_stop_threads.update(|s| {
                s.remove(&tid_base);
            });
            ui.chats.clear_suppress_next_drain(&tid_base);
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
                        is_native_steer: false,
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
            messages.update(|list| {
                if !list.iter().any(|m| m.id == opt_msg.id) {
                    list.push(opt_msg.clone());
                }
            });
            ui.chats.threads.update(|map| {
                let entry = map.entry(tid_base.clone()).or_default();
                if !entry.messages.iter().any(|m| m.id == opt_msg.id) {
                    entry.messages.push(opt_msg);
                }
            });
            let saved_text = text_val.clone();
            let saved_images = images.clone();
            let saved_pending_send_key =
                if clear_composer && matches!(method, "chat.send" | "chat.steer") {
                    Some((client_request_key.clone(), payload_fp))
                } else {
                    None
                };
            if clear_composer {
                let _ = draft.try_set(String::new());
                let _ = attached_images.try_set(Vec::new());
                ui.chats.drafts_by_thread.update(|m| {
                    m.remove(&tid_base);
                });
                ui.chats.pending_send_keys_by_thread.update(|m| {
                    m.remove(&tid_base);
                });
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
            dispatch_complete_concurrent(ui, method, params, move |res| match res {
                Ok(val) => {
                    let optimistic_online = val["optimistic_online"] == true;
                    let offline_queued = crate::presenter::is_true_offline_queued(&val);
                    if offline_queued {
                        ui.chats.mark_suppress_next_drain(&tid_cb);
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
                        if let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get()
                            && key_map.get(&tid_cb).map(|(k, _)| k.as_str())
                                == Some(req_key_cb.as_str())
                        {
                            key_map.remove(&tid_cb);
                            let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
                        }
                        return;
                    }
                    if optimistic_online {
                        // Online optimistic-first enqueue: keep `pending_turns` ("Thinking…")
                        // live across slow WAN RTT until real WS deltas/completion arrive, and
                        // never mark as offline-queued or suppress auto-drain.
                        if let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get()
                            && key_map.get(&tid_cb).map(|(k, _)| k.as_str())
                                == Some(req_key_cb.as_str())
                        {
                            key_map.remove(&tid_cb);
                            let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
                        }
                        return;
                    }
                    let mut hydrated_user_seq: Option<u64> = None;
                    let mut already_has_post_steer_assistant = false;
                    if let Ok(msg) = serde_json::from_value::<ChatMessage>(val["message"].clone()) {
                        if msg.sequence != u64::MAX {
                            hydrated_user_seq = Some(msg.sequence);
                        }
                        if let Some(mut list) = messages.try_get() {
                            list.retain(|m| {
                                m.id != opt_id_cb
                                    && m.client_request_key.as_deref() != Some(req_key_cb.as_str())
                            });
                            if let Some(existing) = list.iter_mut().find(|m| m.id == msg.id) {
                                *existing =
                                    canban_sync::merge_chat_message_monotonic(existing, &msg);
                            } else {
                                list.push(msg.clone());
                            }
                            chat_state::sort_chat_messages_preserving_order(&mut list);
                            if let Some(seq) = hydrated_user_seq {
                                already_has_post_steer_assistant = list.iter().any(|m| {
                                    m.sender_kind != ChatSenderKind::User
                                        && !chat_state::is_placeholder_message(m)
                                        && m.sequence > seq
                                });
                            }
                            let _ = messages.try_set(list);
                        }
                        ui.chats.threads.update(|map| {
                            if let Some(entry) = map.get_mut(&tid_cb) {
                                entry.messages.retain(|m| {
                                    m.id != opt_id_cb
                                        && m.client_request_key.as_deref()
                                            != Some(req_key_cb.as_str())
                                });
                                if let Some(existing) =
                                    entry.messages.iter_mut().find(|m| m.id == msg.id)
                                {
                                    *existing =
                                        canban_sync::merge_chat_message_monotonic(existing, &msg);
                                } else {
                                    entry.messages.push(msg);
                                }
                                chat_state::sort_chat_messages_preserving_order(
                                    &mut entry.messages,
                                );
                                entry.highwater_sequence = entry
                                    .messages
                                    .iter()
                                    .filter(|m| !chat_state::is_placeholder_message(m))
                                    .map(|m| m.sequence)
                                    .max()
                                    .unwrap_or(entry.highwater_sequence);
                                if let Some(seq) = hydrated_user_seq
                                    && !already_has_post_steer_assistant
                                {
                                    already_has_post_steer_assistant =
                                        entry.messages.iter().any(|m| {
                                            m.sender_kind != ChatSenderKind::User
                                                && !chat_state::is_placeholder_message(m)
                                                && m.sequence > seq
                                        });
                                }
                            }
                        });
                    }
                    if let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get()
                        && key_map.get(&tid_cb).map(|(k, _)| k.as_str())
                            == Some(req_key_cb.as_str())
                    {
                        key_map.remove(&tid_cb);
                        let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
                    }
                    let assistant_id = val["assistant_message_id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let is_native_steer = val["native_steer"].as_bool() == Some(true);
                    if let Some(aid) = assistant_id {
                        ui.chats.pending_turns.update(|m| {
                            if let Some(pending) = m.get_mut(&tid_cb)
                                && pending.request_key == req_key_cb
                            {
                                pending.assistant_message_id = Some(aid);
                            }
                        });
                    } else if is_native_steer && !already_has_post_steer_assistant {
                        ui.chats.pending_turns.update(|m| {
                            if let Some(pending) = m.get_mut(&tid_cb)
                                && pending.request_key == req_key_cb
                            {
                                if let Some(seq) = hydrated_user_seq {
                                    pending.baseline_sequence = pending.baseline_sequence.max(seq);
                                }
                                pending.assistant_message_id = None;
                                pending.is_native_steer = true;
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
                    ui.chats.mark_suppress_next_drain(&tid_cb);
                    ui.chats.pending_turns.update(|m| {
                        if m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb) {
                            m.remove(&tid_cb);
                        }
                    });
                    if let Some(mut list) = messages.try_get() {
                        list.retain(|m| m.id != opt_id_cb);
                        let _ = messages.try_set(list);
                    }
                    ui.chats.threads.update(|map| {
                        if let Some(entry) = map.get_mut(&tid_cb) {
                            entry.messages.retain(|m| m.id != opt_id_cb);
                        }
                    });
                    if !restore_queue.is_empty()
                        && let Some(mut q) = ui.chats.queued_messages.try_get()
                    {
                        let entry = q.entry(tid_cb.clone()).or_default();
                        let mut restored = restore_queue;
                        restored.append(entry);
                        *entry = restored;
                        let _ = ui.chats.queued_messages.try_set(q);
                    }
                    if clear_composer {
                        let mut restored_draft = false;
                        if draft.try_get().is_some_and(|d| d.trim().is_empty()) {
                            let _ = draft.try_set(saved_text.clone());
                            restored_draft = true;
                        }
                        if let Some(mut m) = ui.chats.drafts_by_thread.try_get() {
                            if m.get(&tid_cb).is_none_or(|d| d.trim().is_empty()) {
                                m.insert(tid_cb.clone(), saved_text);
                                restored_draft = true;
                            }
                            let _ = ui.chats.drafts_by_thread.try_set(m);
                        }
                        if !saved_images.is_empty()
                            && attached_images.try_get().is_some_and(|v| v.is_empty())
                        {
                            let _ = attached_images.try_set(saved_images);
                            restored_draft = true;
                        }
                        if restored_draft
                            && let Some(key) = saved_pending_send_key
                            && let Some(mut key_map) =
                                ui.chats.pending_send_keys_by_thread.try_get()
                        {
                            key_map.entry(tid_cb.clone()).or_insert(key);
                            let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
                        }
                    }
                    ui.notify_error(format!("Failed to send message: {err}"));
                }
            });
        }
    };

    // Auto-drain first queued message when streaming finishes naturally (unless cancelled/stopping/suppressed).
    let was_streaming = stored(is_streaming.get_untracked());
    {
        let dispatch_drain = dispatch_chat.clone();
        let tid_drain = thread_id.clone();
        effect(move || {
            let stopping = ui.chats.stopping_threads.with(|s| s.contains(&tid_drain))
                || ui
                    .chats
                    .queued_stop_threads
                    .with(|s| s.contains(&tid_drain));
            let now_streaming = is_streaming.get();
            if stopping {
                return;
            }
            let prev = was_streaming.replace(now_streaming);
            if prev && !now_streaming {
                if ui
                    .chats
                    .pending_turns
                    .with_untracked(|m| m.contains_key(&tid_drain))
                {
                    return;
                }
                if ui.chats.take_suppress_next_drain(&tid_drain) {
                    return;
                }
                let was_cancelled = ui
                    .chats
                    .cancelled_threads
                    .with_untracked(|s| s.contains(&tid_drain));
                if was_cancelled {
                    return;
                }
                let mut next_item: Option<chat_state::QueuedChatMessage> = None;
                ui.chats.queued_messages.update(|q| {
                    if let Some(items) = q.get_mut(&tid_drain) {
                        if !items.is_empty() {
                            next_item = Some(items.remove(0));
                        }
                        if items.is_empty() {
                            q.remove(&tid_drain);
                        }
                    }
                });
                if let Some(item) = next_item {
                    let restore = vec![item.clone()];
                    let imgs = from_chat_images(item.images);
                    dispatch_drain("chat.send", item.text, imgs, false, restore);
                }
            }
        });
    }

    let send_or_queue = {
        let dispatch_send = dispatch_chat.clone();
        let tid_queue = thread_id.clone();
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
                let qid = ui.chats.next_request_key("queue", ui.now_ms());
                let chat_imgs = to_chat_images(ui, imgs);
                ui.chats.queued_messages.update(|q| {
                    q.entry(tid_queue.clone())
                        .or_default()
                        .push(chat_state::QueuedChatMessage {
                            id: qid,
                            text: text_val,
                            images: chat_imgs,
                        });
                });
                draft.set(String::new());
                attached_images.set(Vec::new());
                ui.chats.drafts_by_thread.update(|m| {
                    m.remove(&tid_queue);
                });
                ui.chats.pending_send_keys_by_thread.update(|m| {
                    m.remove(&tid_queue);
                });
            } else {
                dispatch_send("chat.send", text_val, imgs, true, Vec::new());
            }
        }
    };

    let steer_now = {
        let dispatch_steer = dispatch_chat.clone();
        let tid_steer = thread_id.clone();
        move || {
            let text_val = draft.get_untracked().trim().to_owned();
            let imgs = attached_images.get_untracked();
            if !text_val.is_empty() || !imgs.is_empty() {
                dispatch_steer("chat.steer", text_val, imgs, true, Vec::new());
                return;
            }
            let items = ui
                .chats
                .queued_messages
                .with_untracked(|q| q.get(&tid_steer).cloned().unwrap_or_default());
            if items.is_empty() {
                return;
            }
            ui.chats.queued_messages.update(|q| {
                q.remove(&tid_steer);
            });
            let restore_items = items.clone();
            let combined_text = items
                .iter()
                .map(|item| item.text.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let combined_images: Vec<MobileImageAttachment> =
                from_chat_images(items.into_iter().flat_map(|item| item.images).collect());
            dispatch_steer(
                "chat.steer",
                combined_text,
                combined_images,
                false,
                restore_items,
            );
        }
    };

    let open_actions_memo = computed(move || model.with(|m| m.open_actions.clone()));
    let composer_focused = signal(false);
    let composer_input_ref = element_ref();
    effect(move || {
        if composer_focused.get() {
            needs_you_expanded.set(false);
        }
    });
    let streaming_started_ms = signal(if is_streaming.get_untracked() {
        ui.now_ms()
    } else {
        0_u64
    });
    effect(move || {
        if is_streaming.get() {
            if streaming_started_ms.get_untracked() == 0 {
                streaming_started_ms.set(ui.now_ms());
            }
        } else if streaming_started_ms.get_untracked() != 0 {
            streaming_started_ms.set(0);
        }
    });
    let elapsed_tick = signal(0_u64);
    let elapsed_timer = set_interval(Duration::from_secs(1), move || {
        if is_streaming.try_get() == Some(true)
            && let Some(n) = elapsed_tick.try_get()
        {
            let _ = elapsed_tick.try_set(n.wrapping_add(1));
        }
    });
    cleanup(move || drop(elapsed_timer));
    effect(move || {
        let Some(target_aid) = state.pending_focus_action.get() else {
            return;
        };
        let target = target_aid.trim();
        if target.is_empty() {
            state.pending_focus_action.set(None);
            return;
        }
        let matches_open = open_actions_memo.with(|actions| {
            actions
                .iter()
                .any(|a| a.id == target || strip_host_prefix(&a.id) == strip_host_prefix(target))
        });
        if matches_open {
            needs_you_expanded.set(true);
            state.pending_focus_action.set(None);
        }
    });
    let streaming_phase_memo = computed(move || {
        let active_state = model.with(|m| m.active_acp_state);
        messages.with(|msgs| streaming_phase_label(active_state, msgs))
    });
    let composer_placeholder = computed(move || {
        let streaming = is_streaming.get();
        let web_offline = is_web_offline();
        model.with(|m| {
            if !m.bot_enabled {
                "Bot disabled".to_owned()
            } else if let Some(ref ext) = m.external_channel {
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
            } else if m.host_offline || web_offline {
                "Message (queues offline)…".to_owned()
            } else if streaming {
                "Queue follow-up…".to_owned()
            } else {
                "Message, #Task, @agent, /command…".to_owned()
            }
        })
    });

    let has_top_slot = top_slot.is_some();
    let show_jump_pill = computed(move || hydrated.get() && !follow.get());
    let jump_presence = motion::Presence::new(show_jump_pill);
    let has_streaming_msg = computed(move || {
        messages.with(|list| {
            list.iter()
                .any(|m| m.status == ChatMessageStatus::Streaming)
        })
    });
    let retry_sender: Rc<dyn Fn(String)> = {
        let dispatch_retry = dispatch_chat.clone();
        Rc::new(move |prompt: String| {
            if !prompt.trim().is_empty() {
                dispatch_retry("chat.send", prompt, Vec::new(), false, Vec::new());
            }
        })
    };

    view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(dynamic(move || {
            let open_actions = open_actions_memo.get();
            if open_actions.is_empty() {
                return view().into_element();
            }
            let count = open_actions.len();
            let rows: Vec<AnyElement> = open_actions
                .iter()
                .map(|act| render_sticky_needs_you_row(ui, state, act).into_element())
                .collect();
            let drawer_body = view()
                .w_full()
                .child(hairline_divider())
                .child(hairline_list_inset(rows, 16.0));
            view()
                .w_full()
                .border_b_1()
                .border_color(BORDER)
                .bg(SURFACE)
                .child(
                    nsh_base::collapsible()
                        .open(needs_you_expanded)
                        .reveal(move || !motion::reduced())
                        .child(
                            press_target()
                                .app_class(motion::COLOR_TRANSITION)
                                .w_full()
                                .min_h(px(44.))
                                .px_4()
                                .py_2()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .active(|s| s.bg(CARD_HOVER))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            view().w(px(7.)).h(px(7.)).rounded_full().bg(ATTENTION),
                                        )
                                        .child(
                                            text(format!("Needs You ({count})"))
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(TEXT)
                                                .tabular_nums(),
                                        ),
                                )
                                .child(dynamic(move || {
                                    icon_tinted(
                                        if needs_you_expanded.get() {
                                            Icon::ChevronDown
                                        } else {
                                            Icon::Forward
                                        },
                                        MUTED,
                                    )
                                    .w(px(13.))
                                    .h(px(13.))
                                    .into_element()
                                }))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    needs_you_expanded.update(|v| *v = !*v);
                                }),
                        )
                        .content(drawer_body),
                )
                .into_element()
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
                    active_acp_state: m.active_acp_state,
                    bot_enabled: m.bot_enabled,
                })
            });
            let retry_for_list = retry_sender.clone();
            let starter_sender = retry_sender.clone();

            view()
                .relative()
                .w_full()
                .flex_1()
                .min_h(px(0.))
                .child(
                    scroll()
                        .element_ref(&scroll_ref)
                        .size_full()
                        .on_scroll(move |e: &ScrollEvent| {
                            last_scroll_metrics.replace((e.offset.y.0, e.content_size.height.0));
                            let dist = e.content_size.height.0 - e.offset.y.0 - e.size.height.0;
                            let next = next_chat_follow_state(follow.get_untracked(), dist, 48.);
                            follow.set(next);
                            if next && unseen_below.get_untracked() > 0 {
                                unseen_below.set(0);
                            }
                        })
                        .child(
                            view()
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_0()
                                .on_layout(move |bounds: &Bounds<Points>| {
                                    let new_h = bounds.size.height.0;
                                    let cur_y = last_scroll_metrics.get().0;
                                    last_scroll_metrics.replace((cur_y, new_h));
                                    if let Some((prev_y, prev_h)) =
                                        pending_prepend_anchor.replace(None)
                                    {
                                        if new_h > prev_h + 0.5 {
                                            let target_y = (prev_y + (new_h - prev_h)).max(0.0);
                                            scroll_ref.scroll_to_offset(px(target_y), false);
                                            last_scroll_metrics.replace((target_y, new_h));
                                        } else if (new_h - prev_h).abs() <= 0.5 {
                                            pending_prepend_anchor.replace(Some((prev_y, prev_h)));
                                        }
                                    } else if hydrated.get_untracked() && follow.get_untracked() {
                                        scroll_ref.scroll_to_end(false);
                                    }
                                })
                                .children(top_slot)
                                .child(when(
                                    move || {
                                        !load_error.with(String::is_empty)
                                            && messages.with(Vec::is_empty)
                                    },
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
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(fg),
                                                            )
                                                            .on_press(move |_: &()| {
                                                                trigger_haptic(Haptic::Selection);
                                                                load_error.set(String::new());
                                                                force_reload_tick.update(|n| {
                                                                    *n = n.wrapping_add(1)
                                                                });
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
                                                                        .font_weight(
                                                                            FontWeight::SEMIBOLD,
                                                                        )
                                                                        .text_color(fg),
                                                                )
                                                                .on_press(move |_: &()| {
                                                                    let tid =
                                                                        model.with_untracked(|m| {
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
                                        !hydrated.get()
                                            || (loading.get() && messages.with(Vec::is_empty))
                                    },
                                    chat_thread_loading_skeleton,
                                ))
                                .child(when(
                                    move || {
                                        hydrated.get()
                                            && (messages
                                                .with(|list| list.len() > visible_limit.get())
                                                || has_more_before.get())
                                    },
                                    move || {
                                        press_target()
                                            .accessibility_label(Some(SharedString::from(
                                                "Load earlier",
                                            )))
                                            .w_full()
                                            .min_h(px(44.))
                                            .rounded(px(10.))
                                            .bg(INSET)
                                            .items_center()
                                            .justify_center()
                                            .active(|s| s.opacity(0.72))
                                            .child(
                                                text(move || {
                                                    if loading_older.get() {
                                                        "Loading earlier…"
                                                    } else {
                                                        "Load earlier"
                                                    }
                                                })
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(ACCENT),
                                            )
                                            .on_press(move |_: &()| {
                                                trigger_haptic(Haptic::Selection);
                                                follow.set(false);
                                                let (prev_y, prev_h) = last_scroll_metrics.get();
                                                pending_prepend_anchor
                                                    .replace(Some((prev_y, prev_h)));
                                                let current_len =
                                                    messages.with_untracked(Vec::len);
                                                let cur_vis = visible_limit.get_untracked();
                                                if current_len > cur_vis {
                                                    visible_limit
                                                        .update(|n| *n = n.saturating_add(20));
                                                    return;
                                                }
                                                if !has_more_before.get_untracked()
                                                    || loading_older.get_untracked()
                                                {
                                                    return;
                                                }
                                                let oldest_seq = messages.with_untracked(|list| {
                                                    list.iter()
                                                        .filter(|m| {
                                                            !chat_state::is_placeholder_message(m)
                                                        })
                                                        .map(|m| m.sequence)
                                                        .min()
                                                });
                                                let Some(before_seq) = oldest_seq else {
                                                    return;
                                                };
                                                let tid = model
                                                    .with_untracked(|m| m.thread_id.clone());
                                                let remote_host =
                                                    remote_host_for_entity(ui, &tid);
                                                loading_older.set(true);
                                                ui.spawn(async move {
                                                    let mut req_limit =
                                                        crate::web_sync::WEB_CHAT_OLDER_PAGE_LIMIT;
                                                    let mut req_max_bytes =
                                                        crate::web_sync::WEB_CHAT_INITIAL_MAX_BYTES;
                                                    let res: anyhow::Result<(
                                                        Vec<ChatMessage>,
                                                        bool,
                                                    )> = loop {
                                                        let mut req_params = json!({
                                                            "thread_id": tid.clone(),
                                                            "before_sequence": before_seq,
                                                            "limit": req_limit,
                                                            "max_bytes": req_max_bytes,
                                                        });
                                                        if let Some(ref h) = remote_host {
                                                            req_params["host_id"] = json!(h);
                                                        }
                                                        match ui
                                                            .call_routed_async(
                                                                "chat.messages.list",
                                                                req_params,
                                                                None,
                                                            )
                                                            .await
                                                        {
                                                            Ok(val) => {
                                                                let older: Vec<ChatMessage> = val
                                                                    .get("messages")
                                                                    .cloned()
                                                                    .and_then(|v| {
                                                                        serde_json::from_value(v)
                                                                            .ok()
                                                                    })
                                                                    .unwrap_or_default();
                                                                let more = val
                                                                    .get("has_more_before")
                                                                    .and_then(Value::as_bool)
                                                                    .unwrap_or(false);
                                                                break Ok((older, more));
                                                            }
                                                            Err(err) => {
                                                                if crate::web_sync::is_timeout_error_text(
                                                                    &err.to_string(),
                                                                ) && let Some((
                                                                    next_limit,
                                                                    next_bytes,
                                                                )) = crate::web_sync::next_shrunk_chat_page_budget(
                                                                    req_limit,
                                                                    req_max_bytes,
                                                                ) {
                                                                    req_limit = next_limit;
                                                                    req_max_bytes = next_bytes;
                                                                    continue;
                                                                }
                                                                break Err(err);
                                                            }
                                                        }
                                                    };
                                                    let _ = loading_older.try_set(false);
                                                    if let Ok((older, more)) = res {
                                                        let added = older.len();
                                                        let mut merged_list = Vec::new();
                                                        ui.chats.threads.update(|map| {
                                                            let entry = map
                                                                .entry(tid.clone())
                                                                .or_default();
                                                            chat_state::merge_chat_messages_monotonic(
                                                                &mut entry.messages,
                                                                older,
                                                                false,
                                                            );
                                                            entry.has_more_before = more;
                                                            merged_list = entry.messages.clone();
                                                        });
                                                        let _ = messages.try_set(merged_list);
                                                        let _ = has_more_before.try_set(more);
                                                        if let Some(cur) = visible_limit.try_get() {
                                                            let _ = visible_limit.try_set(
                                                                cur.saturating_add(added.max(20)),
                                                            );
                                                        }
                                                    }
                                                });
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
                                            let start = list.len().saturating_sub(limit);
                                            let slice = &list[start..];
                                            let mut last_user_prompt: Option<String> = list
                                                [..start]
                                                .iter()
                                                .rev()
                                                .find(|m| m.sender_kind == ChatSenderKind::User)
                                                .and_then(|m| {
                                                    let joined = m
                                                        .parts
                                                        .iter()
                                                        .filter_map(|p| match p {
                                                            ChatContentPart::Text { text }
                                                                if !text.trim().is_empty() =>
                                                            {
                                                                Some(text.trim())
                                                            }
                                                            _ => None,
                                                        })
                                                        .collect::<Vec<_>>()
                                                        .join("\n\n");
                                                    (!joined.is_empty()).then_some(joined)
                                                });
                                            let mut filtered: Vec<(
                                                ChatMessage,
                                                bool,
                                                Option<String>,
                                            )> = Vec::with_capacity(slice.len());
                                            for (i, msg) in slice.iter().enumerate() {
                                                let has_subsequent_user_turn =
                                                    slice[i + 1..].iter().any(|later| {
                                                        matches!(
                                                            later.sender_kind,
                                                            ChatSenderKind::User
                                                                | ChatSenderKind::External
                                                        )
                                                    });
                                                if matches!(
                                                    msg.sender_kind,
                                                    ChatSenderKind::User | ChatSenderKind::External
                                                ) {
                                                    let joined = msg
                                                        .parts
                                                        .iter()
                                                        .filter_map(|p| match p {
                                                            ChatContentPart::Text { text }
                                                                if !text.trim().is_empty() =>
                                                            {
                                                                Some(text.trim())
                                                            }
                                                            _ => None,
                                                        })
                                                        .collect::<Vec<_>>()
                                                        .join("\n\n");
                                                    if !joined.is_empty() {
                                                        last_user_prompt = Some(joined);
                                                    }
                                                }
                                                // 4-Tier Rule Case 1: omit superseded Interrupted
                                                // ghost assistant rows with zero visible content.
                                                if msg.sender_kind != ChatSenderKind::User
                                                    && msg.status == ChatMessageStatus::Interrupted
                                                    && has_subsequent_user_turn
                                                    && !mobile_message_has_visible_content(msg)
                                                {
                                                    continue;
                                                }
                                                let retry_prompt = if msg.sender_kind
                                                    != ChatSenderKind::User
                                                    && matches!(
                                                        msg.status,
                                                        ChatMessageStatus::Failed
                                                            | ChatMessageStatus::Interrupted
                                                    ) {
                                                    last_user_prompt.clone()
                                                } else {
                                                    None
                                                };
                                                filtered.push((
                                                    msg.clone(),
                                                    has_subsequent_user_turn,
                                                    retry_prompt,
                                                ));
                                            }
                                            let len = filtered.len();
                                            let mut out = Vec::with_capacity(len);
                                            for i in 0..len {
                                                let cur_speaker = (
                                                    filtered[i].0.sender_kind,
                                                    filtered[i].0.sender_id.as_str(),
                                                );
                                                let is_first_in_group = i == 0
                                                    || (
                                                        filtered[i - 1].0.sender_kind,
                                                        filtered[i - 1].0.sender_id.as_str(),
                                                    ) != cur_speaker;
                                                let is_last_in_group = i + 1 == len
                                                    || (
                                                        filtered[i + 1].0.sender_kind,
                                                        filtered[i + 1].0.sender_id.as_str(),
                                                    ) != cur_speaker;
                                                let (msg, has_sub_user, retry_prompt) =
                                                    filtered[i].clone();
                                                out.push(MobileVisibleMsgItem {
                                                    msg,
                                                    is_first_in_group,
                                                    is_last_in_group,
                                                    has_subsequent_user_turn: has_sub_user,
                                                    retry_prompt,
                                                });
                                            }
                                            out
                                        })
                                    },
                                    |item: &MobileVisibleMsgItem| item.msg.id.clone(),
                                    move |item_sig, idx_sig| {
                                        let retry_cb = retry_for_list.clone();
                                        view()
                                            .w_full()
                                            .min_w(px(0.))
                                            .style_with(move |s| {
                                                if idx_sig.get() == 0 {
                                                    s
                                                } else {
                                                    let (first_in_group, is_user) =
                                                        item_sig.with(|it| {
                                                            (
                                                                it.is_first_in_group,
                                                                it.msg.sender_kind
                                                                    == ChatSenderKind::User,
                                                            )
                                                        });
                                                    if first_in_group {
                                                        s.pt_5()
                                                    } else if is_user {
                                                        s.pt_1()
                                                    } else {
                                                        s.pt_2()
                                                    }
                                                }
                                            })
                                            .child(dynamic(move || {
                                                let item = item_sig.get();
                                                let env = msg_env.get();
                                                if item.msg.status == ChatMessageStatus::Streaming {
                                                    let _ = elapsed_tick.get();
                                                }
                                                let msg_ctx = MobileMessageCtx {
                                                    ui,
                                                    state,
                                                    now_ms: ui.now_ms(),
                                                    expanded_tools,
                                                    is_first_in_group: item.is_first_in_group,
                                                    is_last_in_group: item.is_last_in_group,
                                                    has_subsequent_user_turn: item
                                                        .has_subsequent_user_turn,
                                                    retry_prompt: item.retry_prompt,
                                                    on_retry: Some(retry_cb.clone()),
                                                };
                                                render_mobile_message(
                                                    msg_ctx,
                                                    &item.msg,
                                                    item.is_first_in_group,
                                                    &env,
                                                )
                                            }))
                                    },
                                ))
                                .child(when(
                                    move || {
                                        hydrated.get()
                                            && !loading.get()
                                            && messages.with(Vec::is_empty)
                                            && msg_env.with(|env| env.action_map.is_empty())
                                    },
                                    move || {
                                        if has_top_slot {
                                            return view()
                                                .w_full()
                                                .py_3()
                                                .items_center()
                                                .child(mobile_footnote("No messages"))
                                                .into_element();
                                        }
                                        let is_main_enabled =
                                            model.with(|m| m.is_main && m.bot_enabled);
                                        if is_main_enabled {
                                            let starters =
                                                ["Summarize board", "What needs me?", "Open PRs"];
                                            let mut chips = view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .justify_center()
                                                .gap_2()
                                                .pt_2();
                                            for prompt in starters {
                                                let send_chip = starter_sender.clone();
                                                chips = chips.child(
                                                    press_target()
                                                        .app_class(motion::CONTROL_TRANSITION)
                                                        .min_h(px(40.))
                                                        .px_3p5()
                                                        .rounded_full()
                                                        .bg(SURFACE)
                                                        .border_1()
                                                        .border_color(BORDER)
                                                        .items_center()
                                                        .justify_center()
                                                        .active(|s| s.opacity(0.82).scale(0.96))
                                                        .child(
                                                            text(prompt)
                                                                .text_size(px(13.))
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .text_color(TEXT),
                                                        )
                                                        .on_press(move |_: &()| {
                                                            trigger_haptic(Haptic::Selection);
                                                            send_chip(prompt.to_owned());
                                                        }),
                                                );
                                            }
                                            return empty_state(
                                                Icon::MessageSquare,
                                                Tone::Neutral,
                                                "No messages",
                                                "",
                                                Some(chips.into_element()),
                                            )
                                            .into_element();
                                        }
                                        empty_state(
                                            Icon::MessageSquare,
                                            Tone::Neutral,
                                            "No messages",
                                            "",
                                            None,
                                        )
                                        .into_element()
                                    },
                                ))
                                .child(when(
                                    move || is_streaming.get() && !has_streaming_msg.get(),
                                    move || {
                                        view()
                                            .w_full()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .pt_4()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(pulsing_dots())
                                            .child(
                                                text(move || streaming_phase_memo.get())
                                                    .app_class("canban-text-shimmer")
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(MUTED)
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .truncate(),
                                            )
                                            .child(
                                                text(move || {
                                                    let _ = elapsed_tick.get();
                                                    format_mobile_elapsed_short(
                                                        streaming_started_ms.get(),
                                                        ui.now_ms(),
                                                    )
                                                })
                                                .text_size(px(12.))
                                                .text_color(MUTED)
                                                .tabular_nums()
                                                .flex_shrink_0(),
                                            )
                                    },
                                )),
                        ),
                )
                .child(when(
                    move || jump_presence.mounted.get(),
                    move || {
                        view()
                            .element_ref(&jump_presence.region)
                            .bind_opacity(&jump_presence.opacity)
                            .absolute()
                            .right_4()
                            .bottom_3()
                            .child(dynamic(move || {
                                let count = unseen_below.get();
                                let mut pill = press_target()
                                    .app_class(format!(
                                        "{} canban-fab-elevated",
                                        motion::CONTROL_TRANSITION
                                    ))
                                    .min_h(px(44.))
                                    .min_w(px(44.))
                                    .rounded_full()
                                    .bg(ELEVATED)
                                    .border_1()
                                    .border_color(BORDER)
                                    .flex_row()
                                    .items_center()
                                    .justify_center()
                                    .gap_1()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from(if count > 0 {
                                        format!("Jump to bottom, {count} new")
                                    } else {
                                        "Jump to bottom".to_owned()
                                    })))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        unseen_below.set(0);
                                        follow.set(true);
                                        scroll_ref.scroll_to_end(!motion::reduced());
                                    });
                                if count > 0 {
                                    pill = pill
                                        .px_3()
                                        .child(
                                            icon_tinted(Icon::ArrowDown, ACCENT)
                                                .w(px(15.))
                                                .h(px(15.)),
                                        )
                                        .child(
                                            text(format!("{count}"))
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(ACCENT)
                                                .tabular_nums(),
                                        );
                                } else {
                                    pill = pill.child(
                                        icon_tinted(Icon::ArrowDown, TEXT).w(px(18.)).h(px(18.)),
                                    );
                                }
                                pill.into_element()
                            }))
                    },
                ))
        })
        .child(dynamic({
            let steer_bar = steer_now.clone();
            let tid_q = thread_id.clone();
            move || {
                let items = ui
                    .chats
                    .queued_messages
                    .with(|q| q.get(&tid_q).cloned().unwrap_or_default());
                if items.is_empty() {
                    return view().into_element();
                }
                let count = items.len();
                let first_item = items.first().cloned();
                let preview = first_item
                    .as_ref()
                    .map(|q| {
                        if !q.text.trim().is_empty() {
                            normalize_inline_text(&q.text)
                        } else {
                            format!("{} image(s)", q.images.len())
                        }
                    })
                    .unwrap_or_default();
                let first_id = first_item
                    .as_ref()
                    .map(|q| q.id.clone())
                    .unwrap_or_default();
                let tid_rm = tid_q.clone();
                let tid_edit = tid_q.clone();
                let tid_steer_dis = tid_q.clone();
                let first_id_edit = first_id.clone();
                let steer_btn = steer_bar.clone();
                let steer_disabled = move || {
                    ui.is_entity_pending(&tid_steer_dis)
                        || ui
                            .chats
                            .stopping_threads
                            .with(|s| s.contains(&tid_steer_dis))
                        || ui
                            .chats
                            .queued_stop_threads
                            .with(|s| s.contains(&tid_steer_dis))
                        || model.with(|m| !m.bot_enabled || m.host_offline)
                        || is_web_offline()
                };
                let mut prefix_row = view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .child(status_pill("Queued", Tone::Info));
                if count > 1 {
                    prefix_row = prefix_row.child(
                        text(format!("+{}", count - 1))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(MUTED)
                            .tabular_nums()
                            .flex_shrink_0(),
                    );
                }
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .px_3()
                    .py_1p5()
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(INSET)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1p5()
                    .child(
                        view()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(prefix_row)
                            .child(
                                text(preview)
                                    .text_size(px(13.))
                                    .line_height(px(18.))
                                    .text_color(TEXT)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate(),
                            ),
                    )
                    .child(
                        view()
                            .flex_shrink_0()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(8.))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from(
                                        "Edit queued message",
                                    )))
                                    .child(icon_tinted(Icon::Edit, MUTED).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        let mut popped: Option<chat_state::QueuedChatMessage> =
                                            None;
                                        ui.chats.queued_messages.update(|q| {
                                            if let Some(list) = q.get_mut(&tid_edit) {
                                                if let Some(pos) = list
                                                    .iter()
                                                    .position(|it| it.id == first_id_edit)
                                                {
                                                    popped = Some(list.remove(pos));
                                                }
                                                if list.is_empty() {
                                                    q.remove(&tid_edit);
                                                }
                                            }
                                        });
                                        if let Some(item) = popped {
                                            let cur = draft.get_untracked();
                                            let next_text = if cur.trim().is_empty() {
                                                item.text
                                            } else if item.text.trim().is_empty() {
                                                cur
                                            } else {
                                                format!("{}\n{}", item.text, cur)
                                            };
                                            draft.set(next_text.clone());
                                            ui.chats.drafts_by_thread.update(|m| {
                                                if next_text.is_empty() {
                                                    m.remove(&tid_edit);
                                                } else {
                                                    m.insert(tid_edit.clone(), next_text);
                                                }
                                            });
                                            if !item.images.is_empty() {
                                                let restored = from_chat_images(item.images);
                                                attached_images.update(|imgs| {
                                                    imgs.extend(restored);
                                                });
                                            }
                                            composer_input_ref.focus();
                                        }
                                    }),
                            )
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(8.))
                                    .bg(SELECTED)
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .disabled(steer_disabled)
                                    .disabled_style(|s| s.opacity(0.4))
                                    .accessibility_label(Some(SharedString::from("Steer now")))
                                    .child(icon_tinted(Icon::Zap, ACCENT).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        steer_btn();
                                    }),
                            )
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .w(px(44.))
                                    .h(px(44.))
                                    .min_w(px(44.))
                                    .min_h(px(44.))
                                    .rounded(px(8.))
                                    .bg(CLEAR)
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.82).scale(0.96))
                                    .accessibility_label(Some(SharedString::from(
                                        "Remove queued message",
                                    )))
                                    .child(icon_tinted(Icon::Close, MUTED).w(px(16.)).h(px(16.)))
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        ui.chats.queued_messages.update(|q| {
                                            if let Some(list) = q.get_mut(&tid_rm) {
                                                list.retain(|item| item.id != first_id);
                                                if list.is_empty() {
                                                    q.remove(&tid_rm);
                                                }
                                            }
                                        });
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
                    img.name.clone()
                };
                let preview = crate::image_preview::ImagePreview {
                    name: chip_name.clone(),
                    mime_type: img.mime_type,
                    data_base64: img.data_base64,
                    width: None,
                    height: None,
                };
                row = row.child(
                    view()
                        .max_w_full()
                        .min_h(px(44.))
                        .rounded_full()
                        .bg(SURFACE)
                        .flex_row()
                        .items_center()
                        .child(
                            press_target()
                                .min_w(px(0.))
                                .flex_shrink(1.)
                                .min_h(px(44.))
                                .pl_3()
                                .pr_1()
                                .rounded_full()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .active(|s| s.opacity(0.72))
                                .accessibility_label(Some(SharedString::from(format!(
                                    "Preview {chip_name}"
                                ))))
                                .on_press(move |_: &()| {
                                    trigger_haptic(Haptic::Selection);
                                    state.open_sheet(MobileSheet::ImagePreview(preview.clone()));
                                })
                                .child(icon_tinted(Icon::Paperclip, ACCENT).w(px(13.)).h(px(13.)))
                                .child(
                                    text(chip_name)
                                        .text_size(px(12.5))
                                        .text_color(TEXT)
                                        .truncate(),
                                ),
                        )
                        .child(
                            press_target()
                                .w(px(44.))
                                .h(px(44.))
                                .min_w(px(44.))
                                .min_h(px(44.))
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
        .child({
            let composer_trigger: Memo<Option<ComposerTrigger>> = computed(move || {
                let text_val = draft.get();
                detect_composer_trigger(&text_val)
            });
            let composer_picker_enabled = computed(move || {
                let m = model.get();
                m.bot_enabled && m.has_acp_runtime
            });
            let tid_picker = thread_id.clone();
            dynamic(move || {
                let Some(trigger) = composer_trigger.get() else {
                    return view().into_element();
                };
                if !composer_picker_enabled.get() {
                    return view().into_element();
                }
                let mut list = view().w_full().gap_0();
                let mut count = 0usize;
                match trigger.kind {
                    ComposerTriggerKind::Slash => {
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
                        for (idx, cmd) in matches.into_iter().enumerate() {
                            count += 1;
                            let cmd_name = cmd.name.clone();
                            let tid_cmd = tid_picker.clone();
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
                                        draft.set(updated.clone());
                                        ui.chats.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_cmd);
                                            } else {
                                                m.insert(tid_cmd.clone(), updated);
                                            }
                                        });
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
                    }
                    ComposerTriggerKind::Task => {
                        let (scope_id, host_id) =
                            model.with_untracked(|m| (m.scope_id.clone(), m.host_id.clone()));
                        let matches = collect_task_candidates(
                            ui,
                            scope_id.as_deref(),
                            &host_id,
                            &trigger.query,
                            chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                        );
                        for (idx, card) in matches.into_iter().enumerate() {
                            count += 1;
                            let num_str = card.number.to_string();
                            let tid_task = tid_picker.clone();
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
                                    if let Some(active_trigger) = detect_composer_trigger(&cur)
                                        && active_trigger.kind == ComposerTriggerKind::Task
                                    {
                                        let updated = apply_composer_completion(
                                            &cur,
                                            &active_trigger,
                                            '#',
                                            &num_str,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_task);
                                            } else {
                                                m.insert(tid_task.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row
                                .child(
                                    text(format!("#{}", card.number))
                                        .font_family(MONO_FONT)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ACCENT)
                                        .tabular_nums()
                                        .flex_shrink_0(),
                                )
                                .child(
                                    text(card.title)
                                        .text_size(px(13.))
                                        .text_color(TEXT)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            if !card.stage.trim().is_empty() {
                                row = row.child(mobile_footnote(card.stage).flex_shrink_0());
                            }
                            list = list.child(row);
                        }
                    }
                    ComposerTriggerKind::Agent => {
                        let host_id = model.with_untracked(|m| m.host_id.clone());
                        let matches = collect_agent_candidates(
                            ui,
                            &host_id,
                            &trigger.query,
                            chat_commands::MOBILE_MAX_VISIBLE_COMMANDS,
                        );
                        for (idx, agent) in matches.into_iter().enumerate() {
                            count += 1;
                            let handle_insert = agent.handle.clone();
                            let tid_agent = tid_picker.clone();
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
                                    if let Some(active_trigger) = detect_composer_trigger(&cur)
                                        && active_trigger.kind == ComposerTriggerKind::Agent
                                    {
                                        let updated = apply_composer_completion(
                                            &cur,
                                            &active_trigger,
                                            '@',
                                            &handle_insert,
                                        );
                                        draft.set(updated.clone());
                                        ui.chats.drafts_by_thread.update(|m| {
                                            if updated.is_empty() {
                                                m.remove(&tid_agent);
                                            } else {
                                                m.insert(tid_agent.clone(), updated);
                                            }
                                        });
                                    }
                                });
                            if idx > 0 {
                                row = row.border_t_1().border_color(BORDER);
                            }
                            row = row
                                .child(
                                    text(format!("@{}", agent.handle))
                                        .font_family(MONO_FONT)
                                        .text_size(px(13.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    view()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(4.))
                                        .bg(INSET)
                                        .flex_shrink_0()
                                        .child(
                                            text(agent.tag)
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(MUTED),
                                        ),
                                );
                            if !agent.label.eq_ignore_ascii_case(&agent.handle) {
                                row = row.child(
                                    text(agent.label)
                                        .text_size(px(12.5))
                                        .text_color(MUTED)
                                        .truncate()
                                        .min_w(px(0.))
                                        .flex_1(),
                                );
                            }
                            list = list.child(row);
                        }
                    }
                }
                if count == 0 {
                    return view().into_element();
                }
                view()
                    .w_full()
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(SURFACE)
                    .child(
                        scroll()
                            .w_full()
                            .max_h(move || {
                                px(
                                    if effective_keyboard_height() > 0.0 || composer_focused.get() {
                                        160.
                                    } else {
                                        220.
                                    },
                                )
                            })
                            .child(list),
                    )
                    .into_element()
            })
        })
        .child({
            let send_submit = send_or_queue.clone();
            let tid_for_stop = thread_id.clone();
            let composer_mode = computed(move || {
                let m = model.get();
                (m.bot_enabled, m.has_acp_runtime, m.supports_image, m.bot_id)
            });
            dynamic(move || {
                let (bot_enabled, has_acp, supports_image, bot_id) = composer_mode.get();
                let bottom_pad = move || px(composer_bottom_pad());

                if !bot_enabled {
                    let bid = bot_id.unwrap_or_else(|| MAIN_BOT_ID.to_owned());
                    let bid_dis = bid.clone();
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
                            .disabled(move || ui.is_entity_pending(&bid_dis)),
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
                        .child(mobile_footnote("No Agent Runtime detected"))
                        .child(mobile_inline_button(
                            "Agent Runtimes",
                            Variant::Primary,
                            move |_| {
                                trigger_haptic(Haptic::Selection);
                                state.select_tab(MobileTab::Settings);
                            },
                        ))
                        .into_element();
                }

                let send_btn = send_submit.clone();
                let send_mod_enter = send_submit.clone();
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
                let tid_draft = tid_for_stop.clone();
                let attach_btn = supports_image.then(|| {
                    press_target()
                        .app_class(motion::CONTROL_TRANSITION)
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .rounded_full()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .active(|s| s.opacity(0.82).scale(0.96))
                        .accessibility_label(Some(SharedString::from("Attach images")))
                        .child(icon_tinted(Icon::Paperclip, MUTED).w(px(18.)).h(px(18.)))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            pick_mobile_images(ui, attached_images);
                        })
                });
                let trailing_action = dynamic(move || {
                    let send_cb = send_btn.clone();
                    let tid_stop = tid_cancel.clone();
                    let stopping = ui.chats.stopping_threads.with(|s| s.contains(&tid_stop));
                    let queued_stop = ui.chats.queued_stop_threads.with(|s| s.contains(&tid_stop));
                    let compact_stop = |disabled: bool, on_stop: Rc<dyn Fn()>| {
                        press_target()
                            .app_class(motion::CONTROL_TRANSITION)
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .disabled(move || disabled)
                            .disabled_style(|s| s.opacity(0.4))
                            .accessibility_label(Some(SharedString::from(if disabled {
                                "Stopping"
                            } else {
                                "Stop"
                            })))
                            .child(
                                view()
                                    .w(px(36.))
                                    .h(px(36.))
                                    .rounded_full()
                                    .bg(DANGER_FILL)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(
                                        icon_tinted(Icon::Stop, ON_ACCENT).w(px(14.)).h(px(14.)),
                                    ),
                            )
                            .on_press(move |_: &()| on_stop())
                    };
                    let make_queue_btn = move |send_q: Rc<dyn Fn()>| {
                        press_target()
                            .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
                            .w(px(44.))
                            .h(px(44.))
                            .min_w(px(44.))
                            .min_h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .accessibility_label(Some(SharedString::from("Queue")))
                            .child(
                                view()
                                    .w(px(36.))
                                    .h(px(36.))
                                    .rounded_full()
                                    .bg(INSET)
                                    .items_center()
                                    .justify_center()
                                    .pointer_events(PointerEvents::None)
                                    .child(icon_tinted(Icon::ArrowUp, TEXT).w(px(16.)).h(px(16.))),
                            )
                            .on_press(move |_: &()| {
                                let keep_focus = composer_focused.get_untracked();
                                send_q();
                                if keep_focus {
                                    composer_input_ref.focus();
                                }
                            })
                    };
                    let has_draft = move || {
                        !draft.with(|d| d.trim().is_empty()) || !attached_images.with(Vec::is_empty)
                    };
                    if queued_stop || stopping {
                        if has_draft() {
                            return make_queue_btn(Rc::new(send_cb)).into_element();
                        }
                        return compact_stop(true, Rc::new(|| {})).into_element();
                    }
                    if is_streaming.get() {
                        return view()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .flex_shrink_0()
                            .child(when(has_draft, move || {
                                let send_q = send_cb.clone();
                                make_queue_btn(Rc::new(send_q))
                            }))
                            .child(compact_stop(
                                false,
                                Rc::new(move || {
                                    trigger_haptic(Haptic::Selection);
                                    chat_state::cancel_streaming(ui, tid_stop.clone());
                                }),
                            ))
                            .into_element();
                    }
                    let can_send = move || {
                        !draft.with(|d| d.trim().is_empty()) || !attached_images.with(Vec::is_empty)
                    };
                    press_target()
                        .app_class(format!("{} canban-keep-focus", motion::CONTROL_TRANSITION))
                        .w(px(44.))
                        .h(px(44.))
                        .min_w(px(44.))
                        .min_h(px(44.))
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .active(|s| s.opacity(0.82).scale(0.96))
                        .disabled(move || !can_send())
                        .accessibility_label(Some(SharedString::from("Send")))
                        .child(
                            view()
                                .app_class(motion::COLOR_TRANSITION)
                                .w(px(36.))
                                .h(px(36.))
                                .rounded_full()
                                .bg(move || {
                                    if can_send() {
                                        ACCENT_FILL.resolve()
                                    } else {
                                        INSET.resolve()
                                    }
                                })
                                .items_center()
                                .justify_center()
                                .pointer_events(PointerEvents::None)
                                .child(dynamic(move || {
                                    icon_tinted(
                                        Icon::ArrowUp,
                                        if can_send() { ON_ACCENT } else { MUTED },
                                    )
                                    .w(px(17.))
                                    .h(px(17.))
                                    .into_element()
                                })),
                        )
                        .on_press(move |_: &()| {
                            let keep_focus = composer_focused.get_untracked();
                            send_cb();
                            if keep_focus {
                                composer_input_ref.focus();
                            }
                        })
                        .into_element()
                });
                let input_wrap = view()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .justify_center()
                    .style_with(move |s| {
                        if supports_image {
                            s.pl_0p5()
                        } else {
                            s.pl_3p5()
                        }
                    })
                    .child(
                        nsh_base::input()
                            .element_ref(&composer_input_ref)
                            .app_class("canban-composer-ta")
                            .value(move || draft.get())
                            .on_change(move |v: &str| {
                                let owned = v.to_owned();
                                draft.set(owned.clone());
                                ui.chats.drafts_by_thread.update(|m| {
                                    if owned.is_empty() {
                                        m.remove(&tid_draft);
                                    } else {
                                        m.insert(tid_draft.clone(), owned);
                                    }
                                });
                            })
                            .on_focus(move |_: &()| composer_focused.set(true))
                            .on_blur(move |_: &()| composer_focused.set(false))
                            .multiline(true)
                            .auto_fill(nsh_core::AutoFill::Off)
                            .submit_behavior(SubmitBehavior::Newline)
                            .placeholder(move || composer_placeholder.get())
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(44.))
                            .max_h(px(110.))
                            .py_0()
                            .text_size(px(MOBILE_BODY))
                            .line_height(px(21.))
                            .text_color(TEXT),
                    );
                let composer_model_pill = {
                    let pill_state = computed(move || {
                        model.with(|m| {
                            (
                                m.external_channel.is_some(),
                                m.session.agent.clone(),
                                m.acp_label.clone(),
                            )
                        })
                    });
                    dynamic(move || {
                        let (is_external, agent, acp_label) = pill_state.get();
                        if is_external || acp_label.trim().is_empty() {
                            return view().hidden().into_element();
                        }
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .flex_row()
                            .items_center()
                            .justify_start()
                            .child(
                                press_target()
                                    .app_class(motion::CONTROL_TRANSITION)
                                    .min_h(px(44.))
                                    .max_w(Percentage(1.0))
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .justify_start()
                                    .cursor_pointer()
                                    .active(|s| s.opacity(0.72).scale(0.98))
                                    .accessibility_label(Some(SharedString::from(
                                        "Quick switch model",
                                    )))
                                    .child(
                                        view()
                                            .h(px(30.))
                                            .max_w(Percentage(1.0))
                                            .min_w(px(0.))
                                            .px_2p5()
                                            .rounded_full()
                                            .bg(SURFACE)
                                            .overflow_hidden()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .pointer_events(PointerEvents::None)
                                            .child(
                                                icon_tinted(
                                                    crate::runtimes::agent_icon(&agent),
                                                    MUTED,
                                                )
                                                .w(px(13.))
                                                .h(px(13.))
                                                .flex_shrink_0(),
                                            )
                                            .child(
                                                text(acp_label)
                                                    .text_size(px(12.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(TEXT)
                                                    .truncate()
                                                    .min_w(px(0.)),
                                            )
                                            .child(
                                                icon_tinted(Icon::ChevronDown, MUTED)
                                                    .w(px(12.))
                                                    .h(px(12.))
                                                    .flex_shrink_0(),
                                            ),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        let host_id = model.with_untracked(|m| m.host_id.clone());
                                        open_quick_model_picker(
                                            ui,
                                            &host_id,
                                            quick_model_picker_open,
                                        );
                                    }),
                            )
                            .into_element()
                    })
                };
                view()
                    .app_class("canban-mobile-bottom-safe")
                    .label("Chat composer")
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .pt_0p5()
                    .pb(bottom_pad)
                    .bg(BACKGROUND)
                    .gap_0p5()
                    .child(composer_model_pill)
                    .child(
                        view()
                            .w_full()
                            .min_w(px(0.))
                            .min_h(px(46.))
                            .rounded(px(24.))
                            .bg(SURFACE)
                            .border_1()
                            .app_class(motion::COLOR_TRANSITION)
                            .border_color(move || {
                                if composer_focused.get() {
                                    ACCENT.resolve()
                                } else {
                                    BORDER.resolve()
                                }
                            })
                            .overflow_hidden()
                            .pl_1()
                            .pr_1()
                            .flex_row()
                            .items_end()
                            .gap_0p5()
                            .children(attach_btn)
                            .child(input_wrap)
                            .child(trailing_action),
                    )
                    .into_element()
            })
        })
        .child(dynamic(move || {
            if quick_model_picker_open.get() {
                let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                    let _ = quick_model_picker_open.try_set(false);
                });
                mobile_sheet(
                    "Model".to_owned(),
                    true,
                    close_cb,
                    quick_model_picker_sheet_body(ui, model, quick_model_picker_open),
                )
                .into_element()
            } else {
                view().hidden().into_element()
            }
        }))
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
    if m.is_conversation {
        actions.push(("rename", "Rename", Icon::Edit, false));
        actions.push(("archive", "Archive", Icon::Archive, false));
        actions.push(("delete", "Delete", Icon::Close, true));
    }
    actions.push(("copy_link", "Copy Link", Icon::Copy, false));
    actions.push(("board", "Board", Icon::Board, false));
    if thread_diff_card_id(ui, &m).is_some() {
        actions.push(("diff", "Diff", Icon::Compare, false));
    }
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

    view().w_full().child(hairline_list(rows))
}

fn pushed_page_shell(
    ui: Ui,
    state: MobileState,
    thread_id: String,
    model: Memo<ChatThreadViewModel>,
    bot_settings_open: Signal<bool>,
    quick_model_picker_open: Signal<bool>,
    body: View,
) -> impl IntoElement {
    let actions_sheet_open = signal(false);
    let scope_host_id =
        Some(model.with_untracked(|m| m.host_id.clone())).filter(|s| !s.trim().is_empty());
    let page_body = view()
        .size_full()
        .relative()
        .flex_col()
        .min_h(px(0.))
        .child(mobile_connection_alert_strip(
            ui,
            state,
            scope_host_id.clone(),
        ))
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
            let base = if let Some(ref ext) = m.external_channel {
                external_channel_header_lines(ext, &m.title).0
            } else {
                m.title
            };
            if m.is_multi_host
                && !m.is_conversation
                && !m.is_task_thread
                && !m.host_name.trim().is_empty()
            {
                format!("{base} · {}", m.host_name)
            } else {
                base
            }
        })
        .on_dismiss(move |_: &()| state.pop())
        .child(page_body);

    if is_ios() {
        let scope_ios = scope_host_id.clone();
        page = page.header_right_items(move || {
            let m = model.get();
            let host_scope = if m.host_id.trim().is_empty() {
                scope_ios.as_deref()
            } else {
                Some(m.host_id.as_str())
            };
            if let Some(ext) = m.external_channel {
                let bound_bot_id = m.bot_id.clone().unwrap_or_else(|| {
                    ui.snapshot.with_untracked(|s| {
                        qualify_bot_id_for_host(s, &m.host_id, &ext.bound_bot_id)
                    })
                });
                let mut header_items = vec![
                    HeaderItem::symbol("gearshape")
                        .key("chat-bot-settings")
                        .label("Bot Settings")
                        .on_press(move || {
                            trigger_haptic(Haptic::Selection);
                            state.open_sheet(MobileSheet::BotSettings(bound_bot_id.clone()));
                        }),
                ];
                if let Some(item) = ios_header_reconnect_item(ui, state, host_scope) {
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
            let m_link = m.clone();
            items.push(
                MenuItem::new("Copy Link")
                    .symbol("link")
                    .on_select(move || {
                        handle_workbench_action(ui, state, &m_link, "copy_link", bot_settings_open)
                    }),
            );
            let m_board = m.clone();
            items.push(
                MenuItem::new("Board")
                    .symbol("rectangle.3.group")
                    .on_select(move || {
                        handle_workbench_action(ui, state, &m_board, "board", bot_settings_open)
                    }),
            );
            if thread_diff_card_id(ui, &m).is_some() {
                let m_diff = m.clone();
                items.push(
                    MenuItem::new("Diff")
                        .symbol("arrow.left.arrow.right")
                        .on_select(move || {
                            handle_workbench_action(ui, state, &m_diff, "diff", bot_settings_open)
                        }),
                );
            }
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
            if let Some(item) = ios_header_reconnect_item(ui, state, host_scope) {
                header_items.push(item);
            }
            header_items
        });
    } else {
        let center = dynamic(move || {
            let m = model.get();
            let show_bot_host = m.is_multi_host
                && !m.is_conversation
                && !m.is_task_thread
                && !m.host_name.trim().is_empty();
            let is_external = m.external_channel.is_some();
            let (line1, line2, ext_icon) = if let Some(ref ext) = m.external_channel {
                let (l1, l2) = external_channel_header_lines(ext, &m.title);
                (
                    l1,
                    Some(l2),
                    Some(super::bots::channel_platform_icon_str(&ext.platform)),
                )
            } else {
                let compact_sub = match m
                    .subtitle
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(sub) if !m.acp_label.trim().is_empty() => {
                        Some(format!("{sub} · {}", m.acp_label))
                    }
                    Some(sub) => Some(sub.to_owned()),
                    None if !m.acp_label.trim().is_empty() => Some(m.acp_label.clone()),
                    None => None,
                };
                (m.title, compact_sub, None)
            };
            let title_row = view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .justify_center()
                .gap_1()
                .child(
                    text(line1)
                        .text_size(px(16.))
                        .letter_spacing(px(-0.2))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .truncate()
                        .flex_shrink(1.0)
                        .min_w(px(0.))
                        .overflow_hidden(),
                )
                .children(show_bot_host.then(|| {
                    let mut host_el = view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink(0.5)
                        .min_w(px(0.))
                        .max_w(px(120.))
                        .overflow_hidden();
                    if m.host_offline {
                        host_el = host_el.child(
                            view()
                                .w(px(5.))
                                .h(px(5.))
                                .rounded_full()
                                .bg(MUTED)
                                .flex_shrink_0(),
                        );
                    }
                    host_el.child(
                        text(format!("· {}", m.host_name))
                            .text_size(px(12.5))
                            .text_color(MUTED)
                            .truncate()
                            .flex_shrink(1.0)
                            .min_w(px(0.))
                            .overflow_hidden(),
                    )
                }));
            let subtitle_row = line2.map(|sub| {
                view()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .children(
                        ext_icon
                            .map(|ic| icon_tinted(ic, MUTED).w(px(12.)).h(px(12.)).flex_shrink_0()),
                    )
                    .child(
                        text(sub)
                            .text_size(px(11.5))
                            .text_color(MUTED)
                            .truncate()
                            .min_w(px(0.)),
                    )
                    .children((!is_external).then(|| {
                        icon_tinted(Icon::ChevronDown, MUTED)
                            .w(px(11.))
                            .h(px(11.))
                            .flex_shrink_0()
                    }))
            });
            if is_external {
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .items_center()
                    .child(title_row)
                    .children(subtitle_row)
                    .into_element()
            } else {
                press_target()
                    .w_full()
                    .min_w(px(0.))
                    .min_h(px(44.))
                    .px_1p5()
                    .rounded(px(8.))
                    .overflow_hidden()
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.72))
                    .accessibility_label(Some(SharedString::from("Switch Engine or Model")))
                    .child(title_row)
                    .children(subtitle_row)
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        let host_id = model.with_untracked(|m| m.host_id.clone());
                        open_quick_model_picker(ui, &host_id, quick_model_picker_open);
                    })
                    .into_element()
            }
        });
        let trailing = dynamic(move || {
            let m = model.get();
            if let Some(ext) = m.external_channel {
                let bound_bot_id = m.bot_id.clone().unwrap_or_else(|| {
                    ui.snapshot.with_untracked(|s| {
                        qualify_bot_id_for_host(s, &m.host_id, &ext.bound_bot_id)
                    })
                });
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
                    .child(icon_tinted(Icon::Settings, ACCENT).w(px(19.)).h(px(19.)))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        state.open_sheet(MobileSheet::BotSettings(bound_bot_id.clone()));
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
        })
        .into_element();
        page = page.header(mobile_pushed_header(
            ui,
            state,
            scope_host_id,
            move || SharedString::from(state.back_label()),
            move || state.pop(),
            center,
            Some(trailing),
        ));
    }

    page
}

fn open_mobile_resource_ref(ui: Ui, state: MobileState, resource: &ResourceRef) {
    match resource.kind.as_str() {
        "card" => {
            if let Some(scope) = resource.scope_id.as_deref()
                && !scope.is_empty()
                && !is_global_project(scope)
            {
                ui.project.set(scope.to_owned());
            }
            state.push_card(resource.id.clone(), CardSegment::Conversation);
        }
        "thread" => {
            state.push_chat(resource.id.clone());
        }
        "project" if !is_global_project(&resource.id) => {
            ui.project.set(resource.id.clone());
            state.select_tab(MobileTab::Board);
        }
        _ => chat_state::open_resource_ref(ui, resource),
    }
}

fn mobile_action_option_variant(opt: &ActionCardOption) -> Variant {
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

fn title_case_status(raw: &str) -> String {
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

fn render_sticky_needs_you_row(ui: Ui, state: MobileState, act: &PendingAction) -> View {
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
        let opt_label = opt.label.clone();
        let variant = mobile_action_option_variant(&opt);
        btn_row = btn_row.child(
            mobile_inline_button(opt.label, variant, move |_| {
                trigger_haptic(Haptic::Selection);
                chat_state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .min_h(px(44.))
            .disabled(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))),
        );
    }
    if let Some(res) = act.resource_ref.clone() {
        btn_row = btn_row.child(
            mobile_inline_button("Open ↗", Variant::Quiet, move |_| {
                trigger_haptic(Haptic::Selection);
                open_mobile_resource_ref(ui, state, &res);
            })
            .min_h(px(44.)),
        );
    }

    let is_channel_pairing = act.kind == "channel_pairing";
    let clean_title = crate::tool_display::clean_action_card_title(&act.title);
    let display_title = match crate::chats::orchestration::pending_action_source_tag(act) {
        Some(src) => format!("{src} · {clean_title}"),
        None => clean_title,
    };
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
                            let plat = act
                                .payload
                                .get("platform")
                                .and_then(Value::as_str)
                                .map(canban_types::ChannelPlatform::from_str_lossy)
                                .unwrap_or(canban_types::ChannelPlatform::Telegram);
                            let plat_label = match plat {
                                canban_types::ChannelPlatform::Telegram => "Telegram",
                                canban_types::ChannelPlatform::Discord => "Discord",
                                canban_types::ChannelPlatform::Slack => "Slack",
                                canban_types::ChannelPlatform::Feishu => "Feishu",
                            };
                            view()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(INSET)
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(
                                    icon_tinted(super::bots::channel_platform_icon(plat), ACCENT)
                                        .w(px(11.))
                                        .h(px(11.)),
                                )
                                .child(
                                    text(plat_label)
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ACCENT),
                                )
                        }))
                        .child(
                            text(display_title)
                                .text_size(px(13.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(TEXT)
                                .truncate()
                                .flex_1()
                                .min_w(px(0.)),
                        ),
                )
                .children(host_offline.then(|| status_pill("Offline", Tone::Neutral))),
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
                            let actor =
                                crate::sessions::bot_or_runtime_label(&s.bots, &agent.profile.id);
                            Some((format!("Running {actor}"), Tone::Info, true))
                        }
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
        .rounded(px(12.))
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
                })),
        );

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

#[derive(Clone, PartialEq)]
struct MobileVisibleMsgItem {
    msg: ChatMessage,
    is_first_in_group: bool,
    is_last_in_group: bool,
    has_subsequent_user_turn: bool,
    retry_prompt: Option<String>,
}

fn mobile_message_has_visible_content(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|p| match p {
        ChatContentPart::Text { text } | ChatContentPart::Thinking { text } => {
            !text.trim().is_empty()
        }
        ChatContentPart::Plan { steps } => !steps.is_empty(),
        _ => true,
    })
}

#[derive(Clone)]
struct MobileMessageCtx {
    ui: Ui,
    state: MobileState,
    now_ms: u64,
    expanded_tools: Signal<BTreeSet<String>>,
    is_first_in_group: bool,
    is_last_in_group: bool,
    has_subsequent_user_turn: bool,
    retry_prompt: Option<String>,
    on_retry: Option<Rc<dyn Fn(String)>>,
}

#[derive(Clone, PartialEq)]
struct MessageRenderEnv {
    bot_id: Option<String>,
    card_id: Option<String>,
    bot_names: BTreeMap<String, (String, bool)>,
    action_map: BTreeMap<String, PendingAction>,
    active_acp_state: Option<AcpSessionState>,
    bot_enabled: bool,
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
        is_first_in_group,
        is_last_in_group,
        has_subsequent_user_turn,
        retry_prompt,
        on_retry,
    } = ctx;
    let bot_names = &env.bot_names;
    let action_map = &env.action_map;
    let is_user = msg.sender_kind == ChatSenderKind::User;
    let (sender_name, sender_color) = match msg.sender_kind {
        ChatSenderKind::User => ("You".to_owned(), ACCENT),
        ChatSenderKind::Bot => {
            let bare = chat_state::strip_host_prefix(&msg.sender_id);
            if let Some((name, is_main)) = bot_names
                .get(&msg.sender_id)
                .or_else(|| bot_names.get(bare))
            {
                (format_bot_title(name, *is_main), TEXT)
            } else if is_main_bot_id(bare) {
                let main_name = bot_names
                    .values()
                    .find(|(_, is_main)| *is_main)
                    .map(|(name, _)| name.as_str())
                    .unwrap_or("Bot");
                (format_bot_title(main_name, true), TEXT)
            } else {
                ("Bot".to_owned(), TEXT)
            }
        }
        ChatSenderKind::Agent => ("Task Agent".to_owned(), TEXT),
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

    let is_optimistic = msg.id.starts_with("optimistic:");
    let is_offline_queued = is_optimistic
        && (chat_state::is_message_offline_queued(ui, &msg.thread_id, msg)
            || !ui.chats.pending_turns.with(|m| {
                m.get(&msg.thread_id).is_some_and(|p| {
                    msg.client_request_key
                        .as_deref()
                        .is_some_and(|k| k == p.request_key)
                })
            }));
    let status_pill_opt: Option<(&'static str, Tone)> = if is_offline_queued {
        Some(("Queued", Tone::Neutral))
    } else if is_optimistic && is_user {
        Some(("Sending…", Tone::Info))
    } else {
        match msg.status {
            ChatMessageStatus::Streaming => None,
            ChatMessageStatus::Interrupted => Some(("Stopped", Tone::Neutral)),
            ChatMessageStatus::Failed => Some(("Failed", Tone::Danger)),
            ChatMessageStatus::Completed => None,
        }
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
            ui,
            msg,
            &msg_timestamp,
            expanded_tools,
            bot_names,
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
                                    text("External")
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(MUTED),
                                ),
                        )
                        .children(status_pill_opt.map(|(s, t)| status_pill(s, t))),
                )
                .child(
                    mobile_footnote(compact_age(now_ms, msg.created_at))
                        .tabular_nums()
                        .flex_shrink_0(),
                ),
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
                    .child(
                        mobile_footnote(compact_age(now_ms, msg.created_at))
                            .tabular_nums()
                            .flex_shrink_0(),
                    ),
            );
        }
    }

    let _ = sender_color;

    let pending_actions_list: Vec<PendingAction> = action_map.values().cloned().collect();
    let msg_streaming = msg.status == ChatMessageStatus::Streaming;

    let mut idx = 0usize;
    while idx < msg.parts.len() {
        let part = &msg.parts[idx];
        if crate::chats::state::is_tool_activity_part(part) {
            let start = idx;
            while idx < msg.parts.len()
                && crate::chats::state::is_tool_activity_part(&msg.parts[idx])
            {
                idx += 1;
            }
            let slice = &msg.parts[start..idx];
            if slice
                .iter()
                .any(|p| matches!(p, ChatContentPart::ToolCall { .. }))
            {
                let trailing_in_streaming_msg = msg_streaming && idx == msg.parts.len();
                row = row.child(render_mobile_tool_group(
                    &msg.id,
                    start,
                    slice,
                    msg_streaming,
                    trailing_in_streaming_msg,
                    expanded_tools,
                ));
                continue;
            }
            for (offset, sub) in slice.iter().enumerate() {
                if let ChatContentPart::Thinking { text: thought } = sub
                    && !thought.trim().is_empty()
                {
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
                    let t_key = format!("{}:m-standalone-thought:{}", msg.id, start + offset);
                    let t_check = t_key.clone();
                    let t_open =
                        computed(move || expanded_tools.with(|set| set.contains(&t_check)));
                    let full = thought.trim().to_owned();
                    row = row.child(
                        nsh_base::collapsible()
                            .open(t_open)
                            .reveal(move || !motion::reduced())
                            .child(
                                press_target()
                                    .app_class(motion::COLOR_TRANSITION)
                                    .w_full()
                                    .min_w(px(0.))
                                    .min_h(px(36.))
                                    .py_1()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .active(|s| s.bg(CARD_HOVER))
                                    .child(dynamic(move || {
                                        icon_tinted(
                                            if t_open.get() {
                                                Icon::ChevronDown
                                            } else {
                                                Icon::Forward
                                            },
                                            MUTED,
                                        )
                                        .w(px(11.))
                                        .h(px(11.))
                                        .flex_shrink_0()
                                        .into_element()
                                    }))
                                    .child(
                                        text("Thinking")
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(MUTED)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text(preview)
                                            .text_size(px(12.))
                                            .text_color(MUTED)
                                            .truncate()
                                            .min_w(px(0.))
                                            .flex_1(),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        toggle_mobile_key(expanded_tools, t_key.clone());
                                    }),
                            )
                            .content(
                                view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .pl_2p5()
                                    .pt_1()
                                    .border_l(px(1.))
                                    .border_color(BORDER)
                                    .child(mobile_footnote(full)),
                            ),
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
            row = row.child(super::orchestration::render_mobile_subagent_group(
                ui,
                state,
                &msg.thread_id,
                &msg.id,
                start,
                &msg.parts[start..idx],
                msg_streaming,
                &pending_actions_list,
                expanded_tools,
            ));
            continue;
        }
        match part {
            ChatContentPart::Text { text } => {
                if !text.trim().is_empty() {
                    row = row.child(render_mobile_markdown(
                        ui,
                        state,
                        Some(msg.thread_id.clone()),
                        text,
                    ));
                }
            }
            ChatContentPart::Image {
                name,
                mime_type,
                data_base64,
                width,
                height,
            } => {
                row = row.child(render_image_preview(
                    state,
                    name,
                    mime_type,
                    data_base64,
                    *width,
                    *height,
                ));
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
                        &msg.thread_id,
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
                        let indicator: AnyElement = match step.status.as_str() {
                            "completed" | "done" => icon_tinted(Icon::Check, SUCCESS)
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0()
                                .into_element(),
                            "in_progress" | "running" => status_dot(ACCENT).into_element(),
                            "failed" => icon_tinted(Icon::Close, DANGER)
                                .w(px(12.))
                                .h(px(12.))
                                .flex_shrink_0()
                                .into_element(),
                            _ => status_dot(MUTED).into_element(),
                        };
                        list = list.child(
                            view()
                                .w_full()
                                .min_w(px(0.))
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(indicator)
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
                    ui,
                    state,
                    &msg.thread_id,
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
                        &msg.thread_id,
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
                    row = row.child(render_image_preview(
                        state,
                        &embed.title,
                        mime,
                        data_b64,
                        None,
                        None,
                    ));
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
                                view()
                                    .w_full()
                                    .min_w(px(0.))
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        icon_tinted(Icon::Branch, ACCENT)
                                            .w(px(13.))
                                            .h(px(13.))
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        text(branch)
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(TEXT)
                                            .truncate()
                                            .flex_1()
                                            .min_w(px(0.)),
                                    ),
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
                    let tone = match pr_status.to_ascii_lowercase().as_str() {
                        "merged" => Tone::Success,
                        "closed" => Tone::Danger,
                        _ => Tone::Info,
                    };
                    let pr_status_label = title_case_status(&pr_status);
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
                                .child(status_pill(pr_status_label, tone)),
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
                    let mut block =
                        view()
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
                                        embed.status.as_deref().filter(|s| !s.is_empty()).map(
                                            |s| status_pill(title_case_status(s), Tone::Neutral),
                                        ),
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
                row = row.child(render_mobile_action_card(ui, state, card, live));
            }
            ChatContentPart::Subagent { .. } => {
                row = row.child(super::orchestration::render_mobile_single_subagent(
                    ui,
                    state,
                    &msg.thread_id,
                    &msg.id,
                    &format!("{}:subagent:{idx}", msg.id),
                    part,
                    &pending_actions_list,
                    expanded_tools,
                ));
            }
            ChatContentPart::SwarmAnchor {
                swarm_id,
                title,
                status,
                started_at,
                finished_at,
                roster,
                board_message_count,
                latest_board_preview,
                attention_count,
                plan_progress,
            } => {
                row = row.child(super::orchestration::render_mobile_swarm_anchor(
                    ui,
                    state,
                    &msg.thread_id,
                    &format!("{}:{idx}", msg.id),
                    swarm_id,
                    title,
                    status,
                    *started_at,
                    *finished_at,
                    roster,
                    *board_message_count,
                    latest_board_preview.as_ref(),
                    *attention_count,
                    *plan_progress,
                    expanded_tools,
                ));
            }
        }
        idx += 1;
    }

    let suppress_streaming_footer = crate::chats::state::is_trailing_tool_group_active(msg)
        && !matches!(
            env.active_acp_state,
            Some(AcpSessionState::WaitingPermission)
        );
    if !is_user && msg.status == ChatMessageStatus::Streaming && !suppress_streaming_footer {
        let phase = streaming_phase_label(env.active_acp_state, std::slice::from_ref(msg));
        let elapsed_str = format_mobile_elapsed_short(msg.created_at, now_ms);
        row = row.child(
            view()
                .self_start()
                .max_w(Percentage(1.0))
                .min_w(px(0.))
                .overflow_hidden()
                .flex_row()
                .items_center()
                .gap_2()
                .py_0p5()
                .child(pulsing_dots())
                .child(
                    text(phase)
                        .app_class("canban-text-shimmer")
                        .text_size(px(12.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(MUTED)
                        .flex_1()
                        .min_w(px(0.))
                        .truncate(),
                )
                .children((!elapsed_str.is_empty()).then(|| {
                    text(elapsed_str)
                        .text_size(px(11.5))
                        .text_color(MUTED)
                        .tabular_nums()
                        .flex_shrink_0()
                })),
        );
    }

    let has_content = mobile_message_has_visible_content(msg);
    let is_tail_interrupted =
        !is_user && msg.status == ChatMessageStatus::Interrupted && !has_subsequent_user_turn;
    let is_tail_failed =
        !is_user && msg.status == ChatMessageStatus::Failed && !has_subsequent_user_turn;
    let can_continue = is_tail_interrupted && has_content && env.bot_enabled && on_retry.is_some();
    let can_retry = ((is_tail_interrupted && !has_content) || is_tail_failed)
        && env.bot_enabled
        && retry_prompt.is_some()
        && on_retry.is_some();
    let show_assistant_footer = !is_user
        && msg.status != ChatMessageStatus::Streaming
        && (!copy_text.is_empty() || can_continue || can_retry);
    if show_assistant_footer {
        let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
        if let (true, Some(retry_cb)) = (can_continue, on_retry.clone()) {
            actions = actions.child(
                press_target()
                    .app_class(motion::CONTROL_TRANSITION)
                    .min_h(px(44.))
                    .px_2p5()
                    .rounded(px(8.))
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .active(|s| s.opacity(0.82).scale(0.96))
                    .accessibility_label(Some(SharedString::from("Continue")))
                    .child(icon_tinted(Icon::Forward, ACCENT).w(px(13.)).h(px(13.)))
                    .child(
                        text("Continue")
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ACCENT),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        retry_cb("Continue.".to_owned());
                    }),
            );
        }
        if let (true, Some(prompt), Some(retry_cb)) = (can_retry, retry_prompt, on_retry) {
            actions = actions.child(
                press_target()
                    .app_class(motion::CONTROL_TRANSITION)
                    .min_h(px(44.))
                    .px_2p5()
                    .rounded(px(8.))
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .active(|s| s.opacity(0.82).scale(0.96))
                    .accessibility_label(Some(SharedString::from("Retry")))
                    .child(icon_tinted(Icon::Refresh, ACCENT).w(px(13.)).h(px(13.)))
                    .child(
                        text("Retry")
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(ACCENT),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        retry_cb(prompt.clone());
                    }),
            );
        }
        if !copy_text.is_empty() {
            let copy_val = copy_text.clone();
            actions = actions.child(
                press_target()
                    .app_class(motion::CONTROL_TRANSITION)
                    .w(px(44.))
                    .h(px(44.))
                    .rounded(px(8.))
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.82).scale(0.96))
                    .accessibility_label(Some(SharedString::from("Copy message")))
                    .child(icon_tinted(Icon::Copy, MUTED).w(px(15.)).h(px(15.)))
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        drop(set_clipboard_text(&copy_val));
                        ui.notify("Copied");
                    }),
            );
        }
        row = row.child(
            view()
                .w_full()
                .min_h(px(36.))
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(mobile_footnote(msg_timestamp.clone()).tabular_nums())
                .child(actions),
        );
    }

    if is_user {
        let mut bubble = view()
            .max_w(Percentage(0.82))
            .min_w(px(0.))
            .bg(SELECTED)
            .rounded(px(18.))
            .app_class("canban-msg-in")
            .px_3p5()
            .py_2()
            .gap_2()
            .child(row);
        if !is_first_in_group {
            bubble = bubble.rounded_tr(px(6.));
        }
        if is_last_in_group {
            bubble = bubble.rounded_br(px(5.));
        } else {
            bubble = bubble.rounded_br(px(6.));
        }
        let mut col = view()
            .w_full()
            .min_w(px(0.))
            .items_end()
            .gap_0p5()
            .child(bubble);
        let show_user_footer =
            (is_last_in_group && !copy_text.is_empty()) || status_pill_opt.is_some();
        if show_user_footer {
            let mut footer = view()
                .min_h(px(36.))
                .flex_row()
                .items_center()
                .justify_end()
                .gap_1p5();
            if let Some((lbl, tone)) = status_pill_opt {
                footer = footer.child(status_pill(lbl, tone));
            }
            if is_last_in_group {
                footer = footer.child(mobile_footnote(msg_timestamp).tabular_nums());
                if !copy_text.is_empty() {
                    let copy_val = copy_text.clone();
                    footer = footer.child(
                        press_target()
                            .app_class(motion::CONTROL_TRANSITION)
                            .w(px(44.))
                            .h(px(44.))
                            .rounded(px(8.))
                            .items_center()
                            .justify_center()
                            .active(|s| s.opacity(0.82).scale(0.96))
                            .accessibility_label(Some(SharedString::from("Copy message")))
                            .child(icon_tinted(Icon::Copy, MUTED).w(px(14.)).h(px(14.)))
                            .on_press(move |_: &()| {
                                trigger_haptic(Haptic::Selection);
                                drop(set_clipboard_text(&copy_val));
                                ui.notify("Copied");
                            }),
                    );
                }
            }
            col = col.child(footer);
        }
        return col;
    }

    row
}

fn toggle_mobile_key(keys: Signal<BTreeSet<String>>, key: String) {
    keys.update(|set| {
        if !set.remove(&key) {
            set.insert(key);
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn render_mobile_diff_summary(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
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
            .min_h(px(44.))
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
    };

    let files_owned = files.to_vec();
    let tid_owned = thread_id.to_owned();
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

                let file_path = file.path.clone();
                let tid_click = tid_owned.clone();
                list = list.child(
                    press_target()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(36.))
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1p5()
                        .active(|s| s.bg(INSET).opacity(0.8))
                        .accessibility_label(Some(SharedString::from(format!(
                            "Preview {}",
                            file.path
                        ))))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            super::file_preview::open_mobile_workspace_path(
                                ui,
                                state,
                                Some(&tid_click),
                                None,
                                &file_path,
                            );
                        })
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
                        .min_h(px(44.))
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

fn mobile_action_tool_preview(payload: &Value) -> Option<String> {
    let tc = payload.get("tool_call")?;
    if let Some(cmd) = tc
        .get("command")
        .or_else(|| tc.get("cmd"))
        .or_else(|| tc.get("path"))
        .or_else(|| tc.get("file_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(cmd.to_owned());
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
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn mobile_action_terminal_display(
    card_status: &str,
    live_action: Option<&PendingAction>,
) -> (&'static str, &'static str, ThemeColor, Tone) {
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
        || raw_l == "cancelled"
        || raw_l == "canceled"
        || live_status == Some(PendingActionStatus::Cancelled)
        || res_str.contains("reject")
        || res_str.contains("deny")
        || res_str.contains("cancel");
    if is_rejected {
        return ("×", "Denied", DANGER, Tone::Danger);
    }
    if live_status == Some(PendingActionStatus::Superseded) || raw_l == "superseded" {
        return ("—", "Superseded", MUTED, Tone::Neutral);
    }
    if live_status == Some(PendingActionStatus::Expired) || raw_l == "expired" {
        return ("—", "Expired", MUTED, Tone::Neutral);
    }
    ("✓", "Approved", SUCCESS, Tone::Success)
}

pub(crate) fn render_mobile_approval_fields(fields: &[(String, String)]) -> View {
    let mut rows = view().w_full().min_w(px(0.)).gap_1();
    for (field_label, field_value) in fields {
        let mut val_el = text(field_value.clone())
            .text_size(px(12.5))
            .text_color(TEXT)
            .truncate()
            .flex_1()
            .min_w(px(0.));
        if crate::tool_display::field_uses_mono(field_label) {
            val_el = val_el.font_family(MONO_FONT).text_size(px(12.));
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

pub(crate) fn render_mobile_action_card(
    ui: Ui,
    state: MobileState,
    card: &ActionCard,
    live_action: Option<&PendingAction>,
) -> View {
    let effective_status = live_action.map(|a| a.status).unwrap_or_else(|| {
        match card.status.trim().to_ascii_lowercase().as_str() {
            "approved" | "rejected" | "denied" | "resolved" => PendingActionStatus::Resolved,
            "expired" => PendingActionStatus::Expired,
            "superseded" => PendingActionStatus::Superseded,
            "cancelled" | "canceled" => PendingActionStatus::Cancelled,
            _ => PendingActionStatus::from_str_lossy(&card.status),
        }
    });
    let host_offline = live_action.is_some_and(|a| a.host_offline);
    let is_open = effective_status.is_open();
    let display_title = crate::tool_display::clean_action_card_title(&card.title);
    let preview_payload = live_action.map(|a| &a.payload).unwrap_or(&card.payload);
    let resource_ref = card
        .resource_ref
        .clone()
        .or_else(|| live_action.and_then(|a| a.resource_ref.clone()));

    if !is_open {
        let (glyph, label_str, color, _tone) =
            mobile_action_terminal_display(&card.status, live_action);
        let target_hint = crate::tool_display::extract_approval_target_hint(preview_payload)
            .filter(|h| !display_title.contains(h.as_str()));
        let collapsed_label = match target_hint {
            Some(hint) => format!("{display_title} · {hint}"),
            None => display_title,
        };
        let mut closed_row = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .pl_2p5()
            .py_1()
            .border_l(px(2.))
            .border_color(color)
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
                    .child(mobile_footnote(label_str).flex_shrink_0()),
            );
        if let Some(res) = resource_ref {
            closed_row = closed_row.child(
                mobile_inline_button("Open ↗", Variant::Quiet, move |_| {
                    trigger_haptic(Haptic::Selection);
                    open_mobile_resource_ref(ui, state, &res);
                })
                .min_h(px(44.)),
            );
        }
        return closed_row;
    }

    let open_badge_label = if matches!(card.kind.as_str(), "permission" | "mcp_approval") {
        "Approval"
    } else {
        "Needs You"
    };

    let mut inner = view()
        .w_full()
        .min_w(px(0.))
        .pl_3()
        .pr_3()
        .py_2p5()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(if host_offline { MUTED } else { ATTENTION })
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
                    text(display_title)
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .flex_1()
                        .min_w(px(0.)),
                )
                .child(if host_offline {
                    status_pill("Offline", Tone::Neutral)
                } else {
                    status_pill(open_badge_label, Tone::Attention)
                }),
        );

    let approval_fields = crate::tool_display::extract_approval_fields(preview_payload);
    if !approval_fields.is_empty() {
        inner = inner.child(render_mobile_approval_fields(&approval_fields));
    } else if !card.body.trim().is_empty()
        && !crate::tool_display::is_internal_policy_reason(&card.body)
    {
        inner = inner.child(mobile_footnote(card.body.clone()).w_full().min_w(px(0.)));
    } else if let Some(tool_ctx) = live_action
        .and_then(|a| mobile_action_tool_preview(&a.payload))
        .or_else(|| mobile_action_tool_preview(&card.payload))
    {
        inner = inner.child(
            text(tool_ctx)
                .font_family(MONO_FONT)
                .text_size(px(12.))
                .line_height(px(17.5))
                .text_color(MUTED)
                .w_full()
                .min_w(px(0.)),
        );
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
        let opt_label = opt.label.clone();
        let variant = mobile_action_option_variant(&opt);
        btn_row = btn_row.child(
            mobile_inline_button(opt.label.clone(), variant, move |_| {
                trigger_haptic(Haptic::Selection);
                chat_state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .min_h(px(44.))
            .disabled(move || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))),
        );
    }
    if let Some(res) = resource_ref {
        btn_row = btn_row.child(
            mobile_inline_button("Open ↗", Variant::Quiet, move |_| {
                trigger_haptic(Haptic::Selection);
                open_mobile_resource_ref(ui, state, &res);
            })
            .min_h(px(44.)),
        );
    }
    inner.child(btn_row)
}

fn is_mobile_outcome_report_tool(name: &str) -> bool {
    crate::chats::state::is_outcome_report_tool(name)
}

fn is_mobile_workflow_task_start_message(msg: &ChatMessage) -> bool {
    if msg.sender_kind == ChatSenderKind::System {
        let sender = msg.sender_id.trim();
        let is_brief_sender = sender.starts_with("workflow:")
            || sender.starts_with("schedule:")
            || sender.starts_with("merge_batch:");
        let is_brief_key = msg
            .client_request_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| {
                k.starts_with("wf:") || k.starts_with("schedule:") || k.starts_with("merge_batch:")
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

fn resolve_mobile_brief_actor(
    ui: Ui,
    embed_start: Option<&canban_types::RichEmbed>,
    bot_names: &BTreeMap<String, (String, bool)>,
) -> Option<String> {
    let embed = embed_start?;
    if let Some(bot_ref) = embed.payload["bot_id"]
        .as_str()
        .or_else(|| embed.payload["bot"].as_str())
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
    {
        let bare = chat_state::strip_host_prefix(bot_ref);
        if let Some((name, is_main)) = bot_names.get(bot_ref).or_else(|| bot_names.get(bare)) {
            return Some(format_bot_title(name, *is_main));
        }
        if let Some(name) = ui.snapshot.with_untracked(|s| {
            s.bots
                .iter()
                .find(|b| {
                    b.id == bot_ref
                        || chat_state::strip_host_prefix(&b.id) == bare
                        || b.slug.trim() == bare
                })
                .map(|b| format_bot_title(&b.name, is_main_bot(b)))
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

fn render_mobile_workflow_task_start(
    ui: Ui,
    msg: &ChatMessage,
    timestamp: &str,
    expanded_tools: Signal<BTreeSet<String>>,
    bot_names: &BTreeMap<String, (String, bool)>,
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
    let agent_handle = resolve_mobile_brief_actor(ui, embed_start, bot_names);

    let mut meta_parts: Vec<String> = Vec::new();
    let sender_trimmed = chat_state::strip_host_prefix(msg.sender_id.trim());
    let req_key_trimmed = msg
        .client_request_key
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    if sender_trimmed.starts_with("schedule:")
        || req_key_trimmed.starts_with("schedule:")
        || req_key_trimmed.starts_with("sched:")
    {
        let sched_label = sender_trimmed
            .strip_prefix("schedule:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.rsplit(':').next().unwrap_or(s));
        match sched_label {
            Some(name) if !name.is_empty() => meta_parts.push(format!("Schedule · {name}")),
            _ => meta_parts.push("Schedule".to_owned()),
        }
    } else if sender_trimmed.starts_with("merge_batch:")
        || req_key_trimmed.starts_with("merge_batch:")
    {
        let batch_label = sender_trimmed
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

    let toggle_key = expand_key;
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
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(MUTED)
                .tabular_nums()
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
                .flex_row()
                .items_center()
                .gap_1()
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
        );
    }

    let head = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1()
        .child(header_row)
        .child(
            text(summary_line)
                .text_size(px(13.5))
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
    } else {
        block = block.child(head);
    }
    block.into_element()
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

fn mobile_outcome_visual_style(outcome: &str) -> (Icon, String, ThemeColor) {
    match outcome.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "succeeded" | "ok" => (Icon::Check, "Completed".to_owned(), SUCCESS),
        "blocked" | "needs_input" | "waiting" | "paused" => (
            Icon::TriangleAlert,
            "Blocked · Needs input".to_owned(),
            ATTENTION,
        ),
        "failed" | "error" | "aborted" | "cancelled" | "canceled" => {
            (Icon::Close, "Failed".to_owned(), DANGER)
        }
        "backlog" | "returned" | "requeued" => {
            (Icon::Undo, "Returned to Backlog".to_owned(), MUTED)
        }
        other if !other.is_empty() => {
            let mut chars = other.chars();
            let title = match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Outcome".to_owned(),
            };
            (Icon::Info, title, ACCENT)
        }
        _ => (Icon::Info, "Outcome".to_owned(), ACCENT),
    }
}

fn render_mobile_outcome_report(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
    data: MobileOutcomeReportData,
    timestamp: &str,
) -> View {
    let (icon_kind, status_title, tone_color) = mobile_outcome_visual_style(&data.outcome);

    let mut header_left = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(
            icon_tinted(icon_kind, tone_color)
                .w(px(14.))
                .h(px(14.))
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
        block = block.child(render_mobile_markdown(
            ui,
            state,
            Some(thread_id.to_owned()),
            &data.summary,
        ));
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

fn render_mobile_tool_group(
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    msg_is_streaming: bool,
    trailing_in_streaming_msg: bool,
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

    let summary = crate::chats::state::summarize_tool_call_group(
        parts,
        msg_is_streaming,
        trailing_in_streaming_msg,
    );
    let is_running = summary.is_active;
    let show_failed_style = summary.last_tool_failed;
    let summary_label = summary.label;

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

    let toggle_key = group_key;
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
        header.child(mobile_live_dot(ACCENT))
    } else if show_failed_style {
        header.child(
            icon_tinted(Icon::Close, DANGER)
                .w(px(12.))
                .h(px(12.))
                .flex_shrink_0(),
        )
    } else {
        header.child(
            icon_tinted(Icon::Check, SUCCESS)
                .w(px(12.))
                .h(px(12.))
                .flex_shrink_0(),
        )
    };
    header = header.child(
        text(summary_label)
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if is_running { TEXT } else { MUTED })
            .flex_1()
            .min_w(px(0.))
            .truncate(),
    );
    header = header.child(dynamic(move || {
        icon_tinted(
            if is_open.get() {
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
    }));

    let format_json_mono = |val: &Value| -> Option<String> {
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
    };

    let render_tool_status_indicator = |status: &str| -> AnyElement {
        let effective = crate::chats::state::effective_tool_call_status(status, msg_is_streaming);
        if !crate::chats::state::is_tool_call_done(effective) {
            mobile_live_dot(ACCENT).into_element()
        } else if crate::chats::state::is_tool_call_failed(effective) {
            icon_tinted(Icon::Close, DANGER)
                .w(px(12.))
                .h(px(12.))
                .flex_shrink_0()
                .into_element()
        } else if matches!(
            effective.trim().to_ascii_lowercase().as_str(),
            "interrupted" | "stopped"
        ) {
            text("—")
                .text_size(px(12.))
                .text_color(MUTED)
                .flex_shrink_0()
                .into_element()
        } else {
            icon_tinted(Icon::Check, SUCCESS)
                .w(px(12.))
                .h(px(12.))
                .flex_shrink_0()
                .into_element()
        }
    };

    let body: View = if owned_parts.len() == 1
        && let ChatContentPart::ToolCall {
            name,
            arguments,
            status,
            output,
            error,
            ..
        } = &owned_parts[0].1
    {
        let status_indicator = render_tool_status_indicator(status);
        let item_name = normalize_inline_text(name);
        let display_name = if item_name.is_empty() {
            "tool".to_owned()
        } else {
            crate::tool_display::format_tool_display_name(&item_name)
        };
        let mut detail = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .pt_1()
            .pl_2p5()
            .border_l(px(1.))
            .border_color(if is_running {
                ACCENT
            } else if show_failed_style {
                DANGER
            } else {
                BORDER
            })
            .gap_1p5()
            .child(
                view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(status_indicator)
                    .child(
                        text(display_name)
                            .font_family(MONO_FONT)
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(TEXT)
                            .truncate()
                            .min_w(px(0.))
                            .flex_1(),
                    ),
            );
        if let Some(args_str) = format_json_mono(arguments) {
            detail = detail.child(
                text(args_str)
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .line_height(px(17.5))
                    .text_color(MUTED),
            );
        }
        if let Some(out_str) = output.as_ref().and_then(format_json_mono) {
            detail = detail.child(
                text(out_str)
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .line_height(px(17.5))
                    .text_color(TEXT),
            );
        }
        if let Some(err) = error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            detail = detail.child(
                text(err.to_owned())
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .line_height(px(17.5))
                    .text_color(DANGER),
            );
        }
        detail
    } else {
        let mut list = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .pt_1()
            .pl_2p5()
            .border_l(px(1.))
            .border_color(if is_running {
                ACCENT
            } else if show_failed_style {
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
                        nsh_base::collapsible()
                            .open(t_open)
                            .reveal(move || !motion::reduced())
                            .child(
                                press_target()
                                    .w_full()
                                    .min_h(px(44.))
                                    .py_1()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .active(|s| s.opacity(0.72))
                                    .child(dynamic(move || {
                                        icon_tinted(
                                            if t_open.get() {
                                                Icon::ChevronDown
                                            } else {
                                                Icon::Forward
                                            },
                                            MUTED,
                                        )
                                        .w(px(11.))
                                        .h(px(11.))
                                        .flex_shrink_0()
                                        .into_element()
                                    }))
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
                            .content(view().pl_3().pt_1().child(mobile_footnote(full))),
                    );
                }
                ChatContentPart::ToolCall {
                    id,
                    name,
                    arguments,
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
                    let status_indicator = render_tool_status_indicator(status);
                    let raw_item_name = normalize_inline_text(name);
                    let item_name = if raw_item_name.is_empty() {
                        "tool".to_owned()
                    } else {
                        crate::tool_display::format_tool_display_name(&raw_item_name)
                    };
                    let mut item_detail = view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .pl_3()
                        .pt_1()
                        .gap_1();
                    let mut has_detail = false;
                    if let Some(args_str) = format_json_mono(arguments) {
                        has_detail = true;
                        item_detail = item_detail.child(
                            text(args_str)
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .line_height(px(17.5))
                                .text_color(MUTED),
                        );
                    }
                    if let Some(out_str) = output.as_ref().and_then(format_json_mono) {
                        has_detail = true;
                        item_detail = item_detail.child(
                            text(out_str)
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .line_height(px(17.5))
                                .text_color(TEXT),
                        );
                    }
                    if let Some(err) = error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        has_detail = true;
                        item_detail = item_detail.child(
                            text(err.to_owned())
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .line_height(px(17.5))
                                .text_color(DANGER),
                        );
                    }
                    let item_content = if has_detail { item_detail } else { view() };
                    list = list.child(
                        nsh_base::collapsible()
                            .open(item_open)
                            .reveal(move || !motion::reduced())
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
                                    .child(status_indicator)
                                    .child(
                                        text(item_name)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(TEXT)
                                            .truncate()
                                            .min_w(px(0.))
                                            .flex_1(),
                                    )
                                    .child(dynamic(move || {
                                        icon_tinted(
                                            if item_open.get() {
                                                Icon::ChevronDown
                                            } else {
                                                Icon::Forward
                                            },
                                            MUTED,
                                        )
                                        .w(px(11.))
                                        .h(px(11.))
                                        .flex_shrink_0()
                                        .into_element()
                                    }))
                                    .on_press(move |_: &()| {
                                        expanded_tools.update(|set| {
                                            if !set.remove(&toggle_item) {
                                                set.insert(toggle_item.clone());
                                            }
                                        });
                                    }),
                            )
                            .content(item_content),
                    );
                }
                _ => {}
            }
        }
        list
    };

    view()
        .w_full()
        .max_w(Percentage(1.0))
        .min_w(px(0.))
        .overflow_hidden()
        .child(
            nsh_base::collapsible()
                .open(is_open)
                .reveal(move || !motion::reduced())
                .child(header)
                .content(body),
        )
        .into_element()
}
