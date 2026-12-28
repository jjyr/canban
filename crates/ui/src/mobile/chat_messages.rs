//! Mobile Chat message feed rendering: markdown/code blocks, image previews, streaming phases,
//! sticky Needs-You rows, inline ActionCards, Diff summaries, tool groups, and rich embeds.
//!
//! ## Boundary Contracts & Invariants
//! - **Shared presenter parity with Desktop**: ActionCards, Diff summaries, workflow briefs,
//!   outcome reports, subagent/swarm anchors, and streaming/tool-group labels delegate directly
//!   to `crate::chats::{parts, presenters, state}` with `ChatDensity::Mobile` so status semantics
//!   and DST wire-to-DOM projections never diverge across platforms.
//! - **Reactive fan-out isolation**: Per-thread message rendering receives pre-computed
//!   `MobileVisibleMsgItem` grouping flags and a thread-scoped `MessageRenderEnv` snapshot so
//!   streaming deltas and tool-fold toggles do not trigger full-snapshot scans per message row.
//! - **Pure clock & deterministic formatting**: Elapsed streaming durations and relative
//!   timestamps derive exclusively from the caller-supplied `now_ms` parameter (never wall-clock
//!   reads) to preserve DST determinism.
//! - **Touch-first safe navigation**: Markdown links, image previews, workspace file references,
//!   and `ResourceRef` taps route through Mobile's stack/sheet navigation (`MobileState`) with
//!   selection haptics rather than desktop split panes.
use super::{
    CardSegment, MobileSheet, MobileState, MobileTab,
    chats::{compact_age, is_global_project, status_pill},
    chrome::{
        MOBILE_BODY, mobile_code_block, mobile_footnote, mobile_inline_button, trigger_haptic,
    },
};
use crate::chats::{
    parts::{
        self as chat_parts, OutcomeReportData as MobileOutcomeReportData,
        outcome_data_from_embed as mobile_outcome_data_from_embed,
        outcome_data_from_tool_call as mobile_outcome_data_from_tool_call,
    },
    presenters::{
        self as chat_presenters, SubagentRenderContext, SwarmAnchorData, format_bot_title,
        message_has_visible_content as mobile_message_has_visible_content, streaming_phase_label,
        title_case_status,
    },
    state::{self as chat_state, is_main_bot_id, strip_host_prefix},
    turn_engine,
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, PendingAction, ResourceRef, RichEmbed,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::{Haptic, prelude::*};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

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

/// Renders chat markdown prose and fenced code blocks with cached markdown parsing and
/// mobile-routed link taps (`open_mobile_file_link`) scoped to `thread_id` for relative paths.
pub(super) fn render_mobile_markdown(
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
/// Renders a tappable thumbnail for an attached or received chat image that opens the
/// full-screen `MobileSheet::ImagePreview` sheet; shared by both the message feed and composer.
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
                    .rounded(px(RADIUS))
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

pub(super) fn format_mobile_elapsed_short(started_at_ms: u64, now_ms: u64) -> String {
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

pub(super) fn pulsing_dots() -> View {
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

pub(super) fn chat_thread_loading_skeleton() -> View {
    let bar = |width_pct: f32, height: f32| {
        view()
            .w(Percentage(width_pct))
            .h(px(height))
            .rounded(px(RADIUS_MD))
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
            .rounded(px(RADIUS))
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

/// Navigates to a `ResourceRef` (`card`, `project`, or workspace file) inside Mobile's tab and
/// sheet stack, switching tabs and syncing `ui.project` when required.
pub(super) fn open_mobile_resource_ref(ui: Ui, state: MobileState, resource: &ResourceRef) {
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

/// Renders the pinned Needs-You banner row above the message list for a pending thread action,
/// exposing inline resolution buttons synchronized with `ui.chats.actions_and_folds.resolving_actions`.
pub(super) fn render_sticky_needs_you_row(ui: Ui, state: MobileState, act: &PendingAction) -> View {
    let fallback_reject = if act.kind == "channel_pairing" {
        ActionCardOption {
            id: "reject".to_owned(),
            label: "Reject".to_owned(),
            style: Some("danger".to_owned()),
        }
    } else {
        ActionCardOption {
            id: "deny".to_owned(),
            label: "Deny".to_owned(),
            style: Some("danger".to_owned()),
        }
    };
    let banner = chat_presenters::build_pending_action_banner_vm(act, fallback_reject);
    let host_offline = banner.host_offline;
    let options = banner.options;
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
        let variant = crate::chats::parts::action_option_variant(&opt);
        btn_row = btn_row.child(
            mobile_inline_button(opt.label, variant, move |_| {
                trigger_haptic(Haptic::Selection);
                chat_state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .min_h(px(44.))
            .disabled(move || {
                ui.chats
                    .actions_and_folds
                    .resolving_actions
                    .with(|s| s.contains(&aid_busy))
            }),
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

    let display_title = banner.display_title;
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
                        .children(banner.pairing_platform.map(|plat| {
                            let plat_label = match plat {
                                canban_types::ChannelPlatform::Telegram => "Telegram",
                                canban_types::ChannelPlatform::Discord => "Discord",
                                canban_types::ChannelPlatform::Slack => "Slack",
                                canban_types::ChannelPlatform::Feishu => "Feishu",
                            };
                            view()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(RADIUS_SM))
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

fn render_mobile_card_embed(ui: Ui, state: MobileState, embed: &RichEmbed) -> View {
    let card_id = crate::chats::parts::card_embed_id(embed);
    let tappable = !card_id.is_empty();
    let live_info = crate::chats::parts::resolve_card_embed_vm(ui, embed, true);
    crate::chats::parts::render_card_embed(
        ui,
        crate::chats::parts::ChatDensity::Mobile,
        live_info,
        tappable,
        move || {
            if !card_id.is_empty() {
                trigger_haptic(Haptic::Selection);
                state.push_card(card_id.clone(), CardSegment::Conversation);
            }
        },
    )
}

/// Pre-grouped message row item carrying consecutive-sender clustering flags and retry eligibility
/// computed once over the visible feed so individual rows stay O(1) to render.
#[derive(Clone, PartialEq)]
pub(super) struct MobileVisibleMsgItem {
    pub(super) msg: ChatMessage,
    pub(super) is_first_in_group: bool,
    pub(super) is_last_in_group: bool,
    pub(super) has_subsequent_user_turn: bool,
    pub(super) retry_prompt: Option<String>,
}

/// Per-row rendering context binding explicit `now_ms` (pure clock), per-thread tool expansion
/// state, sender-group boundaries, and optional retry callback for failed/interrupted turns.
#[derive(Clone)]
pub(super) struct MobileMessageCtx {
    pub(super) ui: Ui,
    pub(super) state: MobileState,
    pub(super) now_ms: u64,
    pub(super) expanded_tools: Signal<BTreeSet<String>>,
    pub(super) is_first_in_group: bool,
    pub(super) is_last_in_group: bool,
    pub(super) has_subsequent_user_turn: bool,
    pub(super) retry_prompt: Option<String>,
    pub(super) on_retry: Option<Rc<dyn Fn(String)>>,
}

/// Thread-scoped snapshot projection shared across all visible rows in a render pass
/// (resolved bot display names, live `PendingAction` map, active ACP session state, and
/// bot-enabled status) so each row avoids re-scanning `ui.snapshot`.
#[derive(Clone, PartialEq)]
pub(super) struct MessageRenderEnv {
    pub(super) bot_id: Option<String>,
    pub(super) card_id: Option<String>,
    pub(super) bot_names: BTreeMap<String, (String, bool)>,
    pub(super) action_map: BTreeMap<String, PendingAction>,
    pub(super) active_acp_state: Option<AcpSessionState>,
    pub(super) bot_enabled: bool,
}

/// Renders a single visible chat message row (user bubble, bot/agent/external turn, inline
/// tool groups, diff summaries, ActionCards, embeds, and streaming/interrupted indicators)
/// using the pre-computed `ctx` and `env` without mutating global snapshot state.
pub(super) fn render_mobile_message(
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
        ChatSenderKind::Agent => {
            let label = if msg.sender_id == "agent" {
                "Agent".to_owned()
            } else {
                "Task Agent".to_owned()
            };
            (label, TEXT)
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

    let is_optimistic = msg.id.starts_with("optimistic:") || msg.id.starts_with("offline:");
    let is_offline_queued =
        turn_engine::is_optimistic_message_offline_queued(ui, &msg.thread_id, msg);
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

    if crate::chats::parts::is_workflow_task_start_message(msg) {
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
                                .rounded(px(RADIUS_SM))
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
            ChatSenderKind::Agent if env.bot_id.is_none() && msg.sender_id != "agent" => {
                Some(sender_name)
            }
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
                SubagentRenderContext {
                    ui,
                    thread_id: &msg.thread_id,
                    msg_id: &msg.id,
                    pending_actions: &pending_actions_list,
                    expanded_keys: expanded_tools,
                },
                state,
                start,
                &msg.parts[start..idx],
                msg_streaming,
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
                if crate::chats::state::is_outcome_report_tool(name) {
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
                    chat_parts::DiffSummaryData {
                        summary,
                        files_changed: *files_changed,
                        insertions: *insertions,
                        deletions: *deletions,
                        files,
                    },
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
                    let summary_line =
                        crate::chats::parts::extract_workflow_brief_summary(&raw_prompt);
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
                                .rounded(px(RADIUS))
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
                    SubagentRenderContext {
                        ui,
                        thread_id: &msg.thread_id,
                        msg_id: &msg.id,
                        pending_actions: &pending_actions_list,
                        expanded_keys: expanded_tools,
                    },
                    state,
                    &format!("{}:subagent:{idx}", msg.id),
                    part,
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
                    SwarmAnchorData {
                        swarm_id,
                        title,
                        status,
                        started_at: *started_at,
                        finished_at: *finished_at,
                        roster,
                        board_message_count: *board_message_count,
                        latest_board_preview: latest_board_preview.as_ref(),
                        attention_count: *attention_count,
                        plan_progress: *plan_progress,
                    },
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
                    .rounded(px(RADIUS))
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
                    .rounded(px(RADIUS))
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
                    .rounded(px(RADIUS))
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
            .rounded(px(RADIUS))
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
                            .rounded(px(RADIUS))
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

fn render_mobile_diff_summary(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
    diff_key: &str,
    data: chat_parts::DiffSummaryData<'_>,
    expanded_tools: Signal<BTreeSet<String>>,
) -> AnyElement {
    let expand_key = format!("{diff_key}:open");
    let show_all_key = format!("{diff_key}:all");
    let expand_check = expand_key.clone();
    let show_all_check = show_all_key.clone();
    let expanded = computed(move || expanded_tools.with(|set| set.contains(&expand_check)));
    let show_all = computed(move || expanded_tools.with(|set| set.contains(&show_all_check)));
    let tid_owned = thread_id.to_owned();

    chat_parts::render_diff_summary(
        chat_parts::ChatDensity::Mobile,
        data,
        chat_parts::DiffSummaryInteraction {
            expanded,
            show_all,
            on_toggle_expand: std::rc::Rc::new(move || {
                trigger_haptic(Haptic::Selection);
                toggle_mobile_key(expanded_tools, expand_key.clone());
            }),
            on_toggle_show_all: std::rc::Rc::new(move || {
                trigger_haptic(Haptic::Selection);
                toggle_mobile_key(expanded_tools, show_all_key.clone());
            }),
            on_open_diff: None,
            on_open_file: std::rc::Rc::new(move |file_path| {
                trigger_haptic(Haptic::Selection);
                super::file_preview::open_mobile_workspace_path(
                    ui,
                    state,
                    Some(&tid_owned),
                    None,
                    &file_path,
                );
            }),
        },
    )
}

/// Renders an inline `ActionCard` using Desktop/Mobile shared `chats::parts::render_action_card`
/// at `ChatDensity::Mobile`, wiring haptic feedback and `open_mobile_resource_ref` navigation.
pub(crate) fn render_mobile_action_card(
    ui: Ui,
    state: MobileState,
    card: &ActionCard,
    live_action: Option<&PendingAction>,
) -> View {
    crate::chats::parts::render_action_card(
        ui,
        crate::chats::parts::ChatDensity::Mobile,
        card,
        live_action,
        Some(std::rc::Rc::new(|| trigger_haptic(Haptic::Selection))),
        std::rc::Rc::new(move |res| {
            trigger_haptic(Haptic::Selection);
            open_mobile_resource_ref(ui, state, res);
        }),
    )
}

fn render_mobile_workflow_task_start(
    ui: Ui,
    msg: &ChatMessage,
    timestamp: &str,
    expanded_tools: Signal<BTreeSet<String>>,
    bot_names: &BTreeMap<String, (String, bool)>,
) -> AnyElement {
    let flat_names: BTreeMap<String, String> = bot_names
        .iter()
        .map(|(k, (name, is_main))| (k.clone(), format_bot_title(name, *is_main)))
        .collect();
    let vm = crate::chats::parts::build_workflow_brief_vm(ui, msg, timestamp, &flat_names);
    render_mobile_task_brief_block(
        vm.expand_key,
        vm.header_meta,
        vm.summary_line,
        vm.raw_prompt,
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
    let toggle_key = expand_key;
    crate::chats::parts::render_task_brief_block(
        crate::chats::parts::ChatDensity::Mobile,
        header_meta,
        summary_line,
        raw_prompt,
        is_open,
        move || {
            trigger_haptic(Haptic::Selection);
            expanded_tools.update(|set| {
                if !set.remove(&toggle_key) {
                    set.insert(toggle_key.clone());
                }
            });
        },
    )
    .into_element()
}

fn render_mobile_outcome_report(
    ui: Ui,
    state: MobileState,
    thread_id: &str,
    data: MobileOutcomeReportData,
    timestamp: &str,
) -> View {
    let tid = thread_id.to_owned();
    crate::chats::parts::render_outcome_report(
        crate::chats::parts::ChatDensity::Mobile,
        data,
        timestamp,
        move |summary| render_mobile_markdown(ui, state, Some(tid), summary).into_element(),
        move |cid| {
            let cid_diff = cid.clone();
            let cid_open = cid;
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
                ))
                .into_element()
        },
    )
}

fn render_mobile_tool_group(
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    msg_is_streaming: bool,
    trailing_in_streaming_msg: bool,
    expanded_tools: Signal<std::collections::BTreeSet<String>>,
) -> AnyElement {
    let group = crate::chats::parts::prepare_tool_group(
        msg_id,
        "m-tool-group",
        start_idx,
        parts,
        msg_is_streaming,
        trailing_in_streaming_msg,
    );
    let group_key = group.group_key;
    let k_check = group_key.clone();
    let is_open = computed(move || expanded_tools.with(|set| set.contains(&k_check)));

    let is_running = group.summary.is_active;
    let show_failed_style = group.summary.last_tool_failed;
    let summary_label = group.summary.label;
    let owned_parts = group.owned_parts;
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
        })
        .child(crate::chats::parts::render_tool_group_status_indicator(
            crate::chats::parts::ChatDensity::Mobile,
            is_running,
            show_failed_style,
        ));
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

    let format_json_mono = crate::chats::parts::format_json_mono;
    let render_tool_status_indicator = |status: &str| -> AnyElement {
        crate::chats::parts::render_tool_status_indicator(
            crate::chats::parts::ChatDensity::Mobile,
            status,
            msg_is_streaming,
        )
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
        let item_name = crate::chats::parts::normalize_inline_text(name);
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
                    let raw_item_name = crate::chats::parts::normalize_inline_text(name);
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
