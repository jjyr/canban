//! Mobile Chats root tab & pushed Chat thread view:
//! - Root list: pinned Chief (respecting `bot.name` with `* ` prefix), cold-start setup checklist,
//!   `PROJECTS`, `BOTS` (`+ New Bot`), and Chief split-brain banner.
//! - Pushed thread (`MobileRoute::Chat { thread_id }`): ultra-minimal flat canvas with clickable
//!   AI Engine pill opening Bot Settings (`bot.update`), collapsible sticky `Needs You (N)` bar for
//!   `* Chief`, rich Markdown rendering (including fenced code blocks with monospace styling &
//!   Copy action), `→ Create Card` (`chat.promote_to_card`) message action, inline `ActionCard`
//!   buttons wired to `action.resolve`, collapsible Tool Calls, Diff summaries, image attachment
//!   preview helper, animated streaming indicator (`Thinking…` / `Writing…` + pulsing dots),
//!   in-flight `Queue` + `Steer` (`chat.steer`) with auto-drain, and `⋯` header menu
//!   (`Board` / `Diff` / `Files` / `Shell` / `Bot Settings`).
use super::{
    CardSegment, MobileSheet, MobileState, MobileTab,
    chrome::{
        MOBILE_BODY, empty_state, hairline_divider, hairline_list_inset, is_android, is_ios,
        is_mobile_os, mobile_button, mobile_field, mobile_footnote, mobile_inline_button,
        mobile_sheet, mobile_title, offline_sync_banner, section_header, surface_block,
        tab_scroll_bottom_pad, trigger_haptic,
    },
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, Bot, BotScope, CHIEF_BOT_ID, CHIEF_THREAD_ID,
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThreadSummary,
    PendingAction, PendingActionStatus, PermissionPolicy, Profile, ThreadOwner, bot_thread_id,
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedMobileMessage {
    id: u64,
    text: String,
    images: Vec<MobileImageAttachment>,
}

fn format_bot_title(name: &str, is_chief: bool) -> String {
    let trimmed = name.trim();
    if is_chief {
        if trimmed.is_empty() {
            "* Chief".to_owned()
        } else if trimmed.starts_with("* ") {
            trimmed.to_owned()
        } else {
            format!("* {trimmed}")
        }
    } else if trimmed.is_empty() {
        "Bot".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn format_profile_summary(p: &Profile) -> String {
    let backend = p.provider_name();
    let model = p.effective_model();
    if model == "default" {
        backend
    } else {
        format!("{backend} · {model}")
    }
}

fn format_profile_pill(profile_id: &str, profiles: &[Profile]) -> String {
    if let Some(p) = profiles.iter().find(|p| p.id == profile_id && p.enabled) {
        format_profile_summary(p)
    } else if !profile_id.trim().is_empty() {
        profile_id.trim().to_owned()
    } else {
        "Select Engine…".to_owned()
    }
}

fn status_pill(label_text: impl Into<SharedString>, tone: Tone) -> View {
    let (bg, fg) = tone_colors(tone);
    view().px_1p5().py_0p5().rounded_full().bg(bg).child(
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
    let mut container = view().w_full().min_w(px(0.)).gap_2();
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
                    .rounded(px(8.))
                    .bg(SURFACE)
                    .overflow_hidden()
                    .child(
                        view()
                            .w_full()
                            .px_3()
                            .py_1p5()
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
                                    .text_color(MUTED),
                            )
                            .child(
                                press_target()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .active(|s| s.bg(INSET))
                                    .child(icon_tinted(Icon::Copy, MUTED).w(px(12.)).h(px(12.)))
                                    .child(
                                        text("Copy")
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(MUTED),
                                    )
                                    .on_press(move |_: &()| {
                                        trigger_haptic(Haptic::Selection);
                                        drop(set_clipboard(&copy_code));
                                        ui.notify("Copied");
                                    }),
                            ),
                    )
                    .child(
                        view().w_full().px_3().py_2p5().child(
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

fn pulsing_dots(pulse_tick: Signal<u8>) -> View {
    let dot = |idx: u8| {
        view()
            .w(px(6.))
            .h(px(6.))
            .rounded_full()
            .bg(ACCENT)
            .opacity(move || {
                let active = pulse_tick.get();
                if active == idx {
                    1.0_f32
                } else if (active + 1) % 3 == idx {
                    0.5_f32
                } else {
                    0.22_f32
                }
            })
    };
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .child(dot(0))
        .child(dot(1))
        .child(dot(2))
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

/// Total actionable `Needs You` badge count for the mobile `Chats` tab.
pub(crate) fn badge_count(ui: Ui) -> usize {
    ui.snapshot.with(|s| {
        s.pending_actions
            .iter()
            .filter(|a| a.status.is_open())
            .count()
    })
}

#[derive(Clone, PartialEq)]
struct BotChannelRow {
    bot_id: String,
    thread_id: String,
    slug: String,
    name: String,
    profile_label: String,
    is_chief: bool,
    scope: BotScope,
    scope_id: Option<String>,
    needs_you: usize,
    unread: u64,
    preview: Option<String>,
    active_state: Option<AcpSessionState>,
}

#[derive(Clone, PartialEq)]
struct ChatsListModel {
    chief_conflict: bool,
    has_acp_profile: bool,
    project_count: usize,
    specialist_count: usize,
    show_onboarding: bool,
    chief: Option<BotChannelRow>,
    projects: Vec<BotChannelRow>,
    specialists: Vec<BotChannelRow>,
}

fn build_chats_list_model(ui: Ui) -> ChatsListModel {
    let profiles = ui.profiles.get();
    let has_acp_profile = profiles.iter().any(|p| p.enabled);
    ui.snapshot.with(|s| {
        let total_open_actions = s
            .pending_actions
            .iter()
            .filter(|a| a.status.is_open())
            .count();

        let make_row = |bot: &Bot| -> BotChannelRow {
            let expected_tid = bot_thread_id(&bot.id);
            let thread = s.chat_threads.iter().find(|t| {
                t.id == expected_tid
                    || t.bot_id.as_deref() == Some(bot.id.as_str())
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
            let needs_you = if bot.is_chief() {
                total_open_actions
            } else {
                s.pending_actions
                    .iter()
                    .filter(|a| {
                        a.status.is_open()
                            && (a.thread_id == thread_id
                                || a.bot_id.as_deref() == Some(bot.id.as_str())
                                || (bot.scope == BotScope::Project
                                    && bot.scope_id.is_some()
                                    && a.scope_id == bot.scope_id))
                    })
                    .count()
            };
            BotChannelRow {
                bot_id: bot.id.clone(),
                thread_id,
                slug: bot.slug.clone(),
                name: bot.name.clone(),
                profile_label: format_profile_pill(&bot.profile_id, &profiles),
                is_chief: bot.is_chief(),
                scope: bot.scope,
                scope_id: bot.scope_id.clone(),
                needs_you,
                unread: thread.map(|t| t.unread_count).unwrap_or(0),
                preview: thread.and_then(|t| t.last_preview.clone()),
                active_state,
            }
        };

        let mut chief: Option<BotChannelRow> = None;
        let mut projects = Vec::new();
        let mut specialists = Vec::new();

        for bot in s.bots.iter().filter(|b| b.enabled) {
            let row = make_row(bot);
            if bot.is_chief() || bot.scope == BotScope::Global {
                if chief.is_none() {
                    chief = Some(row);
                }
            } else if bot.scope == BotScope::Project {
                projects.push(row);
            } else {
                specialists.push(row);
            }
        }

        // Always surface pinned Chief even before snapshot bots populate.
        if chief.is_none() {
            let thread = s
                .chat_threads
                .iter()
                .find(|t| t.id == CHIEF_THREAD_ID || t.bot_id.as_deref() == Some(CHIEF_BOT_ID));
            let chief_name = thread
                .map(|t| t.title.clone())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "Chief".to_owned());
            chief = Some(BotChannelRow {
                bot_id: CHIEF_BOT_ID.to_owned(),
                thread_id: thread
                    .map(|t| t.id.clone())
                    .unwrap_or_else(|| CHIEF_THREAD_ID.to_owned()),
                slug: "chief".to_owned(),
                name: chief_name,
                profile_label: if has_acp_profile {
                    profiles
                        .iter()
                        .find(|p| p.enabled)
                        .map(format_profile_summary)
                        .unwrap_or_else(|| "Select Engine…".to_owned())
                } else {
                    "Select Engine…".to_owned()
                },
                is_chief: true,
                scope: BotScope::Global,
                scope_id: None,
                needs_you: total_open_actions,
                unread: thread.map(|t| t.unread_count).unwrap_or(0),
                preview: thread.and_then(|t| t.last_preview.clone()),
                active_state: thread.and_then(|t| t.active_acp_state),
            });
        }

        projects.sort_by(|a, b| a.slug.cmp(&b.slug));
        specialists.sort_by(|a, b| a.slug.cmp(&b.slug));

        let project_count = s.projects.len();
        let specialist_count = specialists.len();
        let show_onboarding = !has_acp_profile || project_count == 0;

        ChatsListModel {
            chief_conflict: s.chief_conflict,
            has_acp_profile,
            project_count,
            specialist_count,
            show_onboarding,
            chief,
            projects,
            specialists,
        }
    })
}

fn onboarding_checklist(
    m: &ChatsListModel,
    state: MobileState,
    show_new_bot: Signal<bool>,
) -> View {
    let row = |title: &'static str,
               status_text: String,
               dot_color: ThemeColor,
               btn_label: &'static str,
               variant: Variant,
               on_press: Rc<dyn Fn()>|
     -> AnyElement {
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
                            .child(view().w(px(7.)).h(px(7.)).rounded_full().bg(dot_color))
                            .child(mobile_title(title).truncate()),
                    )
                    .child(mobile_footnote(status_text).truncate()),
            )
            .child(mobile_inline_button(btn_label, variant, move |_| {
                trigger_haptic(Haptic::Selection);
                on_press();
            }))
            .into_element()
    };

    let acp_status = if m.has_acp_profile {
        "Ready".to_owned()
    } else {
        "Not configured".to_owned()
    };
    let proj_status = if m.project_count > 0 {
        format!("{} active", m.project_count)
    } else {
        "None".to_owned()
    };
    let spec_status = if m.specialist_count > 0 {
        format!("{} active", m.specialist_count)
    } else {
        "0".to_owned()
    };

    let rows = vec![
        row(
            "AI Engine",
            acp_status,
            if m.has_acp_profile {
                SUCCESS
            } else {
                ATTENTION
            },
            "Configure",
            if m.has_acp_profile {
                Variant::Quiet
            } else {
                Variant::Primary
            },
            Rc::new(move || state.select_tab(MobileTab::Settings)),
        ),
        row(
            "Projects",
            proj_status,
            if m.project_count > 0 {
                SUCCESS
            } else {
                ATTENTION
            },
            "Add Project",
            if m.project_count > 0 {
                Variant::Quiet
            } else {
                Variant::Primary
            },
            Rc::new(move || state.select_tab(MobileTab::Board)),
        ),
        row(
            "Specialist Bots",
            spec_status,
            if m.specialist_count > 0 {
                SUCCESS
            } else {
                MUTED
            },
            "New Bot",
            Variant::Quiet,
            Rc::new(move || show_new_bot.set(true)),
        ),
    ];

    view()
        .w_full()
        .gap_1()
        .child(view().px_3().child(section_header("SETUP", None)))
        .child(hairline_divider())
        .child(hairline_list_inset(rows, 16.0))
        .child(hairline_divider())
}

fn channel_row(row: BotChannelRow, state: MobileState) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_active = row.active_state.is_some_and(|st| st.is_active());
    let title = format_bot_title(&row.name, row.is_chief);
    let subtitle = row.preview.clone().unwrap_or_else(|| {
        if row.is_chief {
            row.profile_label.clone()
        } else {
            format!("@{}", row.slug)
        }
    });

    press_target()
        .w_full()
        .min_h(px(58.))
        .px_4()
        .py_2p5()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .active(|s| s.bg(INSET))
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
                        .children(is_active.then(|| live_dot(ACCENT)))
                        .child(
                            mobile_title(title)
                                .text_color(if row.is_chief { ACCENT } else { TEXT })
                                .truncate(),
                        )
                        .children((!row.profile_label.is_empty()).then(|| {
                            status_pill(
                                row.profile_label.clone(),
                                if row.profile_label == "Select Engine…" {
                                    Tone::Attention
                                } else {
                                    Tone::Neutral
                                },
                            )
                        })),
                )
                .children(
                    (!subtitle.trim().is_empty()).then(|| mobile_footnote(subtitle).truncate()),
                ),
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

fn profile_picker_list(
    ui: Ui,
    state: MobileState,
    selected_profile: Signal<String>,
    on_configure: Rc<dyn Fn()>,
    on_select: Option<Rc<dyn Fn(String)>>,
) -> View {
    let profiles = computed(move || {
        ui.profiles
            .get()
            .into_iter()
            .filter(|p| p.enabled)
            .collect::<Vec<_>>()
    });
    view().w_full().gap_1().child(dynamic(move || {
        let enabled = profiles.get();
        let current = selected_profile.get();
        if enabled.is_empty() {
            let on_cfg = on_configure.clone();
            return view()
                .w_full()
                .child(hairline_divider())
                .child(
                    view()
                        .w_full()
                        .py_3()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(mobile_footnote("No AI Engines"))
                        .child(mobile_inline_button(
                            "Configure",
                            Variant::Primary,
                            move |_| {
                                on_cfg();
                                state.select_tab(MobileTab::Settings);
                            },
                        )),
                )
                .child(hairline_divider())
                .into_element();
        }

        let rows: Vec<AnyElement> = enabled
            .into_iter()
            .map(|p| {
                let pid = p.id.clone();
                let is_sel = current == pid;
                let title = p.name.clone().unwrap_or_else(|| p.id.clone());
                let detail = format_profile_summary(&p);
                let on_select = on_select.clone();
                press_target()
                    .w_full()
                    .min_h(px(52.))
                    .py_2()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .active(|s| s.bg(INSET))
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
                    )
                    .children(
                        is_sel.then(|| icon_tinted(Icon::Check, ACCENT).w(px(16.)).h(px(16.))),
                    )
                    .on_press(move |_: &()| {
                        trigger_haptic(Haptic::Selection);
                        selected_profile.set(pid.clone());
                        if let Some(cb) = &on_select {
                            cb(pid.clone());
                        }
                    })
                    .into_element()
            })
            .collect();

        view()
            .w_full()
            .child(hairline_divider())
            .child(hairline_list_inset(rows, 0.0))
            .child(hairline_divider())
            .into_element()
    }))
}

fn new_bot_sheet_body(ui: Ui, state: MobileState, open: Signal<bool>) -> impl IntoElement {
    let default_profile = ui
        .profiles
        .with_untracked(|ps| ps.iter().find(|p| p.enabled).map(|p| p.id.clone()))
        .unwrap_or_default();
    let name_sig = signal(String::new());
    let slug_sig = signal(String::new());
    let profile_sig = signal(default_profile);
    let role_sig = signal(String::new());
    let saving = signal(false);
    let err_sig = signal(String::new());

    let submit = move || {
        let name = name_sig.get_untracked().trim().to_owned();
        if name.is_empty() || saving.get_untracked() {
            return;
        }
        let slug = slug_sig.get_untracked().trim().to_ascii_lowercase();
        let profile_id = profile_sig.get_untracked().trim().to_owned();
        let role = role_sig.get_untracked().trim().to_owned();
        trigger_haptic(Haptic::Selection);
        err_sig.set(String::new());

        if !crate::backend::is_connected() {
            let now_ms = ui.now_ms();
            let safe_slug = if slug.is_empty() {
                name.to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>()
                    .trim_matches('-')
                    .to_owned()
            } else {
                slug
            };
            let slug_final = if safe_slug.is_empty() {
                "specialist".to_owned()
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
                profile_id: profile_id.clone(),
                acp_agent: profile_id,
                model: None,
                mode: None,
                role_instruction: role,
                enabled_toolsets: vec!["core".into(), "kanban".into()],
                permission_policy: PermissionPolicy::default(),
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
                archived: false,
                created_at: now_ms,
            };
            ui.snapshot.update(|s| {
                s.bots.push(bot);
                s.chat_threads.push(summary);
            });
            open.set(false);
            return;
        }

        saving.set(true);
        let mut params = json!({
            "name": name,
            "scope": "specialist",
            "role_instruction": role,
        });
        if !slug.is_empty() {
            params["slug"] = json!(slug);
        }
        if !profile_id.is_empty() {
            params["profile_id"] = json!(profile_id);
        }
        dispatch_complete(ui, "bot.create", params, move |res| {
            saving.set(false);
            match res {
                Ok(_) => open.set(false),
                Err(err) => err_sig.set(err),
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
                .child(section_header("DISPLAY NAME", None))
                .child(mobile_field(name_sig, "QA Triage")),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("SLUG", None))
                .child(mobile_field(slug_sig, "qa")),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("AI ENGINE", None))
                .child(profile_picker_list(
                    ui,
                    state,
                    profile_sig,
                    Rc::new(move || open.set(false)),
                    None,
                )),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("ROLE INSTRUCTION", None))
                .child(mobile_field(role_sig, "Role prompt")),
        )
        .child(
            mobile_button("Create Bot", Variant::Primary, move |_| submit())
                .disabled(move || saving.get() || name_sig.with(|s| s.trim().is_empty())),
        )
}

/// Root `Chats` tab screen.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let model = computed(move || build_chats_list_model(ui));
    let show_new_bot = signal(false);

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
                .child(dynamic(move || {
                    let m = model.get();
                    let mut col = view().w_full().gap_5();

                    if m.chief_conflict {
                        col = col.child(
                            view().w_full().px_4().child(
                                surface_block().p_3().gap_2().child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    icon_tinted(Icon::TriangleAlert, ATTENTION)
                                                        .w(px(16.))
                                                        .h(px(16.)),
                                                )
                                                .child(
                                                    text("Multiple Primary Hosts active")
                                                        .text_size(px(14.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(ATTENTION),
                                                ),
                                        )
                                        .child(mobile_inline_button(
                                            "Resolve",
                                            Variant::Primary,
                                            move |_| {
                                                state.open_sheet(MobileSheet::PrimaryHostPicker);
                                            },
                                        )),
                                ),
                            ),
                        );
                    }

                    if m.show_onboarding {
                        col = col.child(onboarding_checklist(&m, state, show_new_bot));
                    }

                    if let Some(chief) = m.chief {
                        col = col.child(
                            view()
                                .w_full()
                                .child(hairline_divider())
                                .child(channel_row(chief, state))
                                .child(hairline_divider()),
                        );
                    }

                    if !m.projects.is_empty() {
                        let rows: Vec<AnyElement> = m
                            .projects
                            .into_iter()
                            .map(|row| channel_row(row, state))
                            .collect();
                        col = col.child(
                            view()
                                .w_full()
                                .gap_1()
                                .child(view().px_3().child(section_header("PROJECTS", None)))
                                .child(hairline_divider())
                                .child(hairline_list_inset(rows, 16.0))
                                .child(hairline_divider()),
                        );
                    }

                    let new_bot_btn = press_target()
                        .px_2()
                        .py_1()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .active(|s| s.opacity(0.65))
                        .child(icon_tinted(Icon::Plus, ACCENT).w(px(13.)).h(px(13.)))
                        .child(
                            text("New Bot")
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ACCENT),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            show_new_bot.set(true);
                        })
                        .into_element();

                    if !m.specialists.is_empty() {
                        let rows: Vec<AnyElement> = m
                            .specialists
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
                                        .child(section_header("BOTS", Some(new_bot_btn))),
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
                                        .child(section_header("BOTS", Some(new_bot_btn))),
                                )
                                .child(hairline_divider()),
                        );
                    }

                    col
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
            if show_new_bot.get() {
                let close_cb: Rc<dyn Fn()> = Rc::new(move || show_new_bot.set(false));
                mobile_sheet(
                    "New Bot".into(),
                    false,
                    close_cb,
                    new_bot_sheet_body(ui, state, show_new_bot),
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
    bot_name: String,
    bot_profile_id: String,
    bot_role_instruction: String,
    title: String,
    profile_label: String,
    has_acp_profile: bool,
    is_chief: bool,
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
    let has_acp_profile = profiles.iter().any(|p| p.enabled);
    ui.snapshot.with(|s| {
        let thread = s.chat_threads.iter().find(|t| t.id == thread_id);
        let bot = thread
            .and_then(|t| t.bot_id.as_deref())
            .and_then(|bid| s.bots.iter().find(|b| b.id == bid))
            .or_else(|| {
                if thread_id == CHIEF_THREAD_ID {
                    s.bots.iter().find(|b| b.is_chief())
                } else {
                    None
                }
            });
        let is_chief = thread_id == CHIEF_THREAD_ID || bot.is_some_and(Bot::is_chief);
        let bot_name = bot
            .map(|b| b.name.clone())
            .or_else(|| thread.map(|t| t.title.clone()))
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| {
                if is_chief {
                    "Chief".to_owned()
                } else {
                    "Chat".to_owned()
                }
            });
        let title = if bot.is_some() || is_chief {
            format_bot_title(&bot_name, is_chief)
        } else {
            bot_name.clone()
        };
        let bot_profile_id = bot.map(|b| b.profile_id.clone()).unwrap_or_default();
        let profile_label = format_profile_pill(&bot_profile_id, &profiles);
        let bot_role_instruction = bot.map(|b| b.role_instruction.clone()).unwrap_or_default();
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
            .filter(|a| {
                a.status.is_open()
                    && (is_chief
                        || a.thread_id == thread_id
                        || (bot.is_some() && a.bot_id.as_deref() == bot.map(|b| b.id.as_str())))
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
            .map(|b| (b.id.clone(), (b.name.clone(), b.is_chief())))
            .collect();

        ChatThreadViewModel {
            thread_id: thread_id.to_owned(),
            bot_id: bot.map(|b| b.id.clone()),
            bot_name,
            bot_profile_id,
            bot_role_instruction,
            title,
            profile_label,
            has_acp_profile,
            is_chief,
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
    let name_sig = signal(m.bot_name.clone());
    let profile_sig = signal(m.bot_profile_id.clone());
    let role_sig = signal(m.bot_role_instruction.clone());
    let saving = signal(false);
    let err_sig = signal(String::new());
    let bot_id = m.bot_id.clone().unwrap_or_else(|| CHIEF_BOT_ID.to_owned());

    let close_all = Rc::new(move || {
        open.set(false);
        ui.chats.drawer_open.set(false);
    });

    let save = {
        let bid = bot_id.clone();
        let close_cb = close_all.clone();
        move || {
            let new_name = name_sig.get_untracked().trim().to_owned();
            if new_name.is_empty() || saving.get_untracked() {
                return;
            }
            let new_profile = profile_sig.get_untracked().trim().to_owned();
            let new_role = role_sig.get_untracked();
            trigger_haptic(Haptic::Selection);
            err_sig.set(String::new());

            if !crate::backend::is_connected() {
                let bid_local = bid.clone();
                ui.snapshot.update(|s| {
                    if let Some(b) = s.bots.iter_mut().find(|b| b.id == bid_local) {
                        b.name = new_name.clone();
                        if !new_profile.is_empty() {
                            b.profile_id = new_profile.clone();
                        }
                        b.role_instruction = new_role.clone();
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
            });
            if !new_profile.is_empty() {
                params["profile_id"] = json!(new_profile);
            }
            let close_done = close_cb.clone();
            dispatch_complete(ui, "bot.update", params, move |res| {
                saving.set(false);
                match res {
                    Ok(_) => close_done(),
                    Err(err) => err_sig.set(err),
                }
            });
        }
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
                .child(section_header("DISPLAY NAME", None))
                .child(mobile_field(name_sig, "Bot name")),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("AI ENGINE", None))
                .child(profile_picker_list(
                    ui,
                    state,
                    profile_sig,
                    close_all.clone(),
                    Some(Rc::new({
                        let bid = bot_id.clone();
                        move |pid: String| {
                            let trimmed = pid.trim().to_owned();
                            if trimmed.is_empty() {
                                return;
                            }
                            err_sig.set(String::new());
                            if !crate::backend::is_connected() {
                                let bid_local = bid.clone();
                                ui.snapshot.update(|s| {
                                    if let Some(b) = s.bots.iter_mut().find(|b| b.id == bid_local) {
                                        b.profile_id = trimmed.clone();
                                    }
                                });
                                return;
                            }
                            dispatch_complete(
                                ui,
                                "bot.update",
                                json!({
                                    "bot_id": bid,
                                    "profile_id": trimmed,
                                }),
                                move |res| match res {
                                    Ok(_) => ui.notify("AI Engine updated"),
                                    Err(err) => err_sig.set(err),
                                },
                            );
                        }
                    })),
                )),
        )
        .child(
            view()
                .w_full()
                .gap_1p5()
                .child(section_header("ROLE INSTRUCTION", None))
                .child(mobile_field(role_sig, "Role prompt")),
        )
        .child(
            mobile_button("Save", Variant::Primary, move |_| save())
                .disabled(move || saving.get() || name_sig.with(|s| s.trim().is_empty())),
        )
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
        "shell" => {
            if let Some(tid) = m.shell_terminal_id.clone() {
                state.push_terminal(tid);
            } else if let Some(cid) = m.card_id.clone() {
                state.push_card(cid, CardSegment::Shell);
            } else {
                state.open_sheet(MobileSheet::CreateTerminal);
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
    let loading = signal(false);
    let load_error = signal(String::new());
    let draft = signal(String::new());
    let sending = signal(false);
    let attached_images: Signal<Vec<MobileImageAttachment>> = signal(Vec::new());
    let queued: Signal<Vec<QueuedMobileMessage>> = signal(Vec::new());
    let expanded_tools: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let bot_settings_open = signal(ui.chats.drawer_open.get_untracked());
    let pulse_tick = signal(0u8);
    let fetch_epoch = stored(0u64);
    let send_seq = stored(0u64);
    let queue_seq = stored(0u64);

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

    set_interval(Duration::from_millis(380), move || {
        if is_streaming.get_untracked() {
            pulse_tick.update(|t| *t = (*t + 1) % 3);
        }
    });

    effect(move || {
        let m = model.get();
        let tid = m.thread_id.clone();
        let seq = m.last_sequence;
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
            let res = blocking(move || {
                crate::backend::call_routed(
                    "chat.messages.list",
                    json!({ "thread_id": tid_req, "limit": 200 }),
                    None,
                )
            })
            .await;
            if fetch_epoch.get() != ticket {
                return;
            }
            loading.set(false);
            match res {
                Ok(Ok(val)) => {
                    let parsed: Vec<ChatMessage> = val
                        .get("messages")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    let last_seq = parsed.last().map(|msg| msg.sequence).unwrap_or(seq);
                    messages.set(parsed);
                    load_error.set(String::new());
                    if last_seq > 0 {
                        let tid_read = tid.clone();
                        let _ = blocking(move || {
                            crate::backend::call_routed(
                                "chat.mark_read",
                                json!({ "thread_id": tid_read, "sequence": last_seq }),
                                None,
                            )
                        })
                        .await;
                    }
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    if !msg.contains("Chat thread not found") {
                        load_error.set(msg);
                    }
                }
                Err(err) => {
                    load_error.set(err.to_string());
                }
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

            sending.set(true);
            let mut params = json!({
                "thread_id": tid_base,
                "text": text_val,
                "client_request_key": client_request_key,
            });
            if !images.is_empty() {
                params["images"] = Value::Array(images_json(&images));
            }
            dispatch_complete(ui, method, params, move |res| {
                sending.set(false);
                if res.is_ok() && clear_composer {
                    draft.set(String::new());
                    attached_images.set(Vec::new());
                }
            });
        }
    };

    // Auto-drain first queued message when streaming finishes naturally.
    let was_streaming = stored(is_streaming.get_untracked());
    {
        let dispatch_drain = dispatch_chat.clone();
        effect(move || {
            let now_streaming = is_streaming.get();
            let prev = was_streaming.replace(now_streaming);
            if prev && !now_streaming {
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
                .child(dynamic(move || {
                    let m = model.get();
                    let tone = if m.has_acp_profile && m.profile_label != "Select Engine…" {
                        Tone::Neutral
                    } else {
                        Tone::Attention
                    };
                    press_target()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .active(|s| s.opacity(0.65))
                        .child(status_pill(m.profile_label, tone))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            bot_settings_open.set(true);
                        })
                        .into_element()
                }))
                .child(
                    press_target()
                        .w(px(28.))
                        .h(px(28.))
                        .rounded(px(6.))
                        .items_center()
                        .justify_center()
                        .active(|s| s.bg(INSET))
                        .child(icon_tinted(Icon::Settings, MUTED).w(px(14.)).h(px(14.)))
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            bot_settings_open.set(true);
                        }),
                ),
        )
        .child(dynamic(move || {
            let m = model.get();
            if !m.is_chief || m.open_actions.is_empty() {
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
                        .px_4()
                        .py_2()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .active(|s| s.bg(INSET))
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
        .child(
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
                    .child(dynamic(move || {
                        let m = model.get();
                        let msgs = messages.get();
                        let is_loading = loading.get();
                        let streaming_now = is_streaming.get();
                        let now_ms = ui.now_ms();
                        let action_map: BTreeMap<String, PendingAction> = m
                            .open_actions
                            .iter()
                            .map(|a| (a.id.clone(), a.clone()))
                            .collect();
                        let mut rendered_action_ids = BTreeSet::new();

                        let mut col = view().w_full().gap_3();

                        if is_loading && msgs.is_empty() {
                            return col.child(mobile_footnote("Loading…")).into_element();
                        }

                        for (msg_idx, msg) in msgs.iter().enumerate() {
                            for p in &msg.parts {
                                if let ChatContentPart::ActionCard(card) = p {
                                    rendered_action_ids.insert(card.action_id.clone());
                                }
                            }
                            let msg_ctx = MobileMessageCtx {
                                ui,
                                state,
                                now_ms,
                                expanded_tools,
                            };
                            col = col.child(render_mobile_message(
                                msg_ctx,
                                msg,
                                msg_idx == 0,
                                &m,
                                &action_map,
                            ));
                        }

                        if !m.is_chief {
                            for act in &m.open_actions {
                                if rendered_action_ids.contains(&act.id) {
                                    continue;
                                }
                                let synthetic = ActionCard {
                                    action_id: act.id.clone(),
                                    kind: act.kind.clone(),
                                    title: act.title.clone(),
                                    body: act
                                        .payload
                                        .get("body")
                                        .or_else(|| act.payload.get("summary"))
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("")
                                        .to_owned(),
                                    status: act.status.as_str().to_owned(),
                                    options: pending_action_options(act),
                                    resource_ref: act.resource_ref.clone(),
                                    payload: act.payload.clone(),
                                };
                                col =
                                    col.child(render_mobile_action_card(ui, &synthetic, Some(act)));
                            }
                        }

                        if msgs.is_empty() && m.open_actions.is_empty() {
                            return col
                                .child(empty_state(
                                    Icon::MessageSquare,
                                    Tone::Neutral,
                                    "No messages",
                                    "",
                                    None,
                                ))
                                .into_element();
                        }

                        if streaming_now {
                            let tid_cancel = m.thread_id.clone();
                            let phase = streaming_phase_label(m.active_acp_state, &msgs);
                            col = col.child(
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
                                            .child(pulsing_dots(pulse_tick))
                                            .child(
                                                text(phase)
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(ACCENT),
                                            ),
                                    )
                                    .child(mobile_inline_button(
                                        "Cancel",
                                        Variant::Quiet,
                                        move |_| {
                                            dispatch(
                                                ui,
                                                "chat.cancel",
                                                json!({ "thread_id": tid_cancel }),
                                            );
                                        },
                                    )),
                            );
                        }

                        col.into_element()
                    })),
            ),
        )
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
                                    .w(px(32.))
                                    .h(px(32.))
                                    .rounded(px(8.))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.bg(INSET))
                                    .child(icon_tinted(Icon::Close, MUTED).w(px(14.)).h(px(14.)))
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
                        .px_2()
                        .py_1()
                        .rounded_full()
                        .bg(SURFACE)
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(icon_tinted(Icon::Paperclip, ACCENT).w(px(12.)).h(px(12.)))
                        .child(
                            text(chip_name)
                                .text_size(px(12.))
                                .text_color(TEXT)
                                .truncate(),
                        )
                        .child(
                            press_target()
                                .w(px(18.))
                                .h(px(18.))
                                .items_center()
                                .justify_center()
                                .child(icon_tinted(Icon::Close, MUTED).w(px(11.)).h(px(11.)))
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
        .child(dynamic({
            let send_submit = send_or_queue.clone();
            let steer_action = steer_now.clone();
            move || {
                let has_acp = model.get().has_acp_profile;
                let streaming_now = is_streaming.get();
                let bottom_pad = px(if is_mobile_os() {
                    safe_area().bottom.0.max(10.0)
                } else {
                    10.0
                });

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
                        .child(mobile_footnote("No AI Engine configured"))
                        .child(mobile_inline_button(
                            "Configure",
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
                let steer_btn = steer_action.clone();
                let mut bar = view()
                    .w_full()
                    .px_3()
                    .pt_2()
                    .pb(bottom_pad)
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(BACKGROUND)
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        view().flex_1().min_w(px(0.)).child(
                            mobile_field(
                                draft,
                                if streaming_now {
                                    "Queue or steer…"
                                } else {
                                    "Message…"
                                },
                            )
                            .text_size(px(MOBILE_BODY))
                            .on_submit(move |_: &str| send_enter()),
                        ),
                    );

                if streaming_now {
                    bar = bar
                        .child(
                            press_target()
                                .h(px(42.))
                                .px_3()
                                .rounded(px(10.))
                                .bg(SURFACE)
                                .items_center()
                                .justify_center()
                                .disabled(move || {
                                    sending.get()
                                        || (draft.with(|d| d.trim().is_empty())
                                            && attached_images.with(Vec::is_empty))
                                })
                                .disabled_style(|s| s.opacity(0.4))
                                .child(
                                    text("Queue")
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT),
                                )
                                .on_press(move |_: &()| send_btn()),
                        )
                        .child(
                            press_target()
                                .h(px(42.))
                                .px_3()
                                .rounded(px(10.))
                                .bg(ACCENT_FILL)
                                .items_center()
                                .justify_center()
                                .disabled(move || {
                                    sending.get()
                                        || (draft.with(|d| d.trim().is_empty())
                                            && attached_images.with(Vec::is_empty)
                                            && queued.with(Vec::is_empty))
                                })
                                .disabled_style(|s| s.opacity(0.4))
                                .child(
                                    text("Steer")
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ON_ACCENT),
                                )
                                .on_press(move |_: &()| steer_btn()),
                        );
                } else {
                    bar = bar.child(
                        press_target()
                            .h(px(42.))
                            .px_3p5()
                            .rounded(px(10.))
                            .bg(ACCENT_FILL)
                            .items_center()
                            .justify_center()
                            .disabled(move || {
                                sending.get()
                                    || (draft.with(|d| d.trim().is_empty())
                                        && attached_images.with(Vec::is_empty))
                            })
                            .disabled_style(|s| s.opacity(0.4))
                            .child(
                                text("Send")
                                    .text_size(px(14.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(ON_ACCENT),
                            )
                            .on_press(move |_: &()| send_btn()),
                    );
                }

                bar.into_element()
            }
        }))
        .child(dynamic(move || {
            if bot_settings_open.get() {
                let m = model.get_untracked();
                let close_cb: Rc<dyn Fn()> = Rc::new(move || {
                    bot_settings_open.set(false);
                    ui.chats.drawer_open.set(false);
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
                        .h(px(36.))
                        .px_2()
                        .flex_row()
                        .items_center()
                        .gap_1()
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
                    text(move || model.get().title)
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT)
                        .truncate(),
                )
                .child(
                    menu_button()
                        .title("Workspace")
                        .accessibility_label(Some(SharedString::from("Workspace menu")))
                        .items(vec![
                            MenuButtonItem::new("bot_settings", "Bot Settings"),
                            MenuButtonItem::new("board", "Board"),
                            MenuButtonItem::new("diff", "Diff"),
                            MenuButtonItem::new("files", "Files"),
                            MenuButtonItem::new("shell", "Shell"),
                        ])
                        .on_select(move |id: &SharedString| {
                            let m = model.get_untracked();
                            handle_workbench_action(ui, state, &m, id.as_ref(), bot_settings_open);
                        })
                        .child(
                            view()
                                .w(px(36.))
                                .h(px(36.))
                                .items_center()
                                .justify_center()
                                .child(icon_tinted(Icon::More, ACCENT).w(px(18.)).h(px(18.))),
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
    let mut btn_row = view().flex_row().flex_wrap().items_center().gap_1p5();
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
            .disabled(move || host_offline || ui.is_method_pending("action.resolve")),
        );
    }

    view()
        .w_full()
        .px_4()
        .py_2()
        .gap_1p5()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(act.title.clone())
                        .text_size(px(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(TEXT)
                        .truncate(),
                )
                .children(host_offline.then(|| status_pill("Host offline", Tone::Attention))),
        )
        .child(btn_row)
}

#[derive(Clone, Copy)]
struct MobileMessageCtx {
    ui: Ui,
    state: MobileState,
    now_ms: u64,
    expanded_tools: Signal<BTreeSet<String>>,
}

fn render_mobile_message(
    ctx: MobileMessageCtx,
    msg: &ChatMessage,
    is_first: bool,
    m: &ChatThreadViewModel,
    action_map: &BTreeMap<String, PendingAction>,
) -> View {
    let MobileMessageCtx {
        ui,
        state,
        now_ms,
        expanded_tools,
    } = ctx;
    let scope_id = m.scope_id.as_deref();
    let bot_names = &m.bot_names;
    let is_user = msg.sender_kind == ChatSenderKind::User;
    let (sender_name, sender_color) = match msg.sender_kind {
        ChatSenderKind::User => ("You".to_owned(), ACCENT),
        ChatSenderKind::Bot | ChatSenderKind::Agent => {
            if let Some((name, is_chief)) = bot_names.get(&msg.sender_id) {
                (format_bot_title(name, *is_chief), TEXT)
            } else if msg.sender_id == CHIEF_BOT_ID {
                let chief_name = bot_names
                    .values()
                    .find(|(_, is_chief)| *is_chief)
                    .map(|(name, _)| name.as_str())
                    .unwrap_or("Chief");
                (format_bot_title(chief_name, true), TEXT)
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
        ChatMessageStatus::Streaming => Some(("Writing…", Tone::Info)),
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

    let mut row = view().w_full().min_w(px(0.)).gap_2();
    if !is_first {
        row = row.pt_3().border_t_1().border_color(BORDER);
    }
    if is_user {
        row = row.pl_2p5().border_l(px(2.)).border_color(ACCENT);
    }

    row = row.child(
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        text(sender_name)
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(sender_color),
                    )
                    .children(status_pill_opt.map(|(s, t)| status_pill(s, t))),
            )
            .child(mobile_footnote(compact_age(now_ms, msg.created_at))),
    );

    let mut idx = 0usize;
    while idx < msg.parts.len() {
        let part = &msg.parts[idx];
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
            ChatContentPart::Thinking { text } => {
                if !text.trim().is_empty() {
                    row = row.child(
                        view()
                            .w_full()
                            .pl_2p5()
                            .border_l(px(2.))
                            .border_color(BORDER)
                            .child(mobile_footnote(text.clone())),
                    );
                }
            }
            ChatContentPart::Plan { steps } => {
                if !steps.is_empty() {
                    let mut list = view()
                        .w_full()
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
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(mobile_footnote(glyph))
                                .child(mobile_footnote(step.label.clone()).text_color(TEXT)),
                        );
                    }
                    row = row.child(list);
                }
            }
            ChatContentPart::ToolCall {
                id,
                name,
                status,
                output,
                error,
                ..
            } => {
                let key = if id.is_empty() {
                    format!("{}:t:{idx}", msg.id)
                } else {
                    format!("{}:{id}", msg.id)
                };
                let k_check = key.clone();
                let is_open = computed(move || expanded_tools.with(|set| set.contains(&k_check)));
                let tool_name = name.clone();
                let tool_status = status.clone();
                let tool_out = output.clone();
                let tool_err = error.clone();
                row = row.child(dynamic(move || {
                    let open = is_open.get();
                    let k = key.clone();
                    let mut box_v = view().w_full().gap_1().child(
                        press_target()
                            .w_full()
                            .py_1()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        icon_tinted(
                                            if open {
                                                Icon::ChevronDown
                                            } else {
                                                Icon::Forward
                                            },
                                            MUTED,
                                        )
                                        .w(px(12.))
                                        .h(px(12.)),
                                    )
                                    .child(
                                        text(tool_name.clone())
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(TEXT)
                                            .truncate(),
                                    ),
                            )
                            .children(
                                (!tool_status.is_empty())
                                    .then(|| status_pill(tool_status.clone(), Tone::Neutral)),
                            )
                            .on_press(move |_: &()| {
                                expanded_tools.update(|set| {
                                    if !set.remove(&k) {
                                        set.insert(k.clone());
                                    }
                                });
                            }),
                    );
                    if open {
                        if let Some(err) = tool_err.as_deref().filter(|s| !s.is_empty()) {
                            box_v = box_v
                                .child(text(err.to_owned()).text_size(px(12.5)).text_color(DANGER));
                        } else if let Some(out) = tool_out.as_ref().filter(|v| !v.is_null()) {
                            let s = out.as_str().map(str::to_owned).unwrap_or_else(|| {
                                serde_json::to_string_pretty(out).unwrap_or_default()
                            });
                            box_v = box_v.child(mobile_footnote(s));
                        }
                    }
                    box_v
                }));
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
                            .text_color(TEXT),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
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
                if embed.kind == "image" {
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
                } else {
                    let mut block = view()
                        .w_full()
                        .pl_2p5()
                        .py_1()
                        .border_l(px(2.))
                        .border_color(BORDER)
                        .gap_1()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    text(embed.title.clone())
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(TEXT),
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
                        block = block.child(mobile_footnote(sub.to_owned()));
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

    if !copy_text.is_empty() && msg.status == ChatMessageStatus::Completed {
        let tid_promote = msg.thread_id.clone();
        let mid_promote = msg.id.clone();
        let pid_promote = scope_id.map(str::to_owned);
        let copy_val = copy_text.clone();
        row = row.child(
            view()
                .flex_row()
                .items_center()
                .gap_3()
                .pt_0p5()
                .child(
                    press_target()
                        .py_0p5()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .active(|s| s.opacity(0.6))
                        .child(icon_tinted(Icon::Copy, MUTED).w(px(12.)).h(px(12.)))
                        .child(
                            text("Copy")
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            drop(set_clipboard(&copy_val));
                            ui.notify("Copied");
                        }),
                )
                .child(
                    press_target()
                        .py_0p5()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .disabled(move || ui.is_method_pending("chat.promote_to_card"))
                        .disabled_style(|s| s.opacity(0.45))
                        .active(|s| s.opacity(0.6))
                        .child(
                            text("→ Create Card")
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(MUTED),
                        )
                        .on_press(move |_: &()| {
                            trigger_haptic(Haptic::Selection);
                            if !crate::backend::is_connected() {
                                ui.notify("Card created");
                                return;
                            }
                            let mut params = json!({
                                "thread_id": tid_promote,
                                "message_id": mid_promote,
                            });
                            if let Some(pid) = pid_promote.as_deref() {
                                params["project_id"] = json!(pid);
                            }
                            dispatch_complete(ui, "chat.promote_to_card", params, move |res| {
                                match res {
                                    Ok(_) => ui.notify("Card created"),
                                    Err(err) => ui.notify(err),
                                }
                            });
                        }),
                ),
        );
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
                .py_0p5()
                .flex_row()
                .items_center()
                .gap_1p5()
                .active(|s| s.opacity(0.6))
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
        .py_0p5()
        .gap_0p5()
        .active(|s| s.opacity(0.6))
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
                .px_1p5()
                .py_0p5()
                .rounded(px(4.))
                .flex_shrink_0()
                .active(|s| s.opacity(0.6))
                .child(
                    text("Open →")
                        .text_size(px(12.))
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
                                .py_0p5()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .active(|s| s.opacity(0.6))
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
                    .child(icon_tinted(Icon::Check, SUCCESS).w(px(13.)).h(px(13.)))
                    .child(mobile_footnote(card.title.clone()).truncate()),
            )
            .child(status_pill(effective_status.as_str(), Tone::Neutral));
    }

    let mut block = view()
        .w_full()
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
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    text(card.title.clone())
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(TEXT),
                )
                .child(if host_offline {
                    status_pill("Host offline", Tone::Attention)
                } else {
                    status_pill("Needs You", Tone::Info)
                }),
        );

    if !card.body.trim().is_empty() {
        block = block.child(mobile_footnote(card.body.clone()));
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

    let mut btn_row = view().flex_row().flex_wrap().items_center().gap_2();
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
            .disabled(move || host_offline || ui.is_method_pending("action.resolve")),
        );
    }
    block = block.child(btn_row);

    block
}
