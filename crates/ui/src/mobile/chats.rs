//! Mobile Chats root tab & pushed Chat thread view:
//! - Root list: pinned `* Chief` (with `Needs You` badge), `PROJECTS`, `BOTS`, and Chief split-brain banner.
//! - Pushed thread (`MobileRoute::Chat { thread_id }`): `[All | Needs You]` filter pills,
//!   inline `ActionCard` buttons wired to `action.resolve`, collapsible Tool Calls, Diff summaries,
//!   `⋯` header menu (`Board` / `Diff` / `Files` / `Shell`), and bottom composer (`chat.send` / `chat.cancel`).
use super::{
    CardSegment, MobileSheet, MobileState, MobileTab,
    chrome::{
        MOBILE_BODY, empty_state, hairline_divider, hairline_list_inset, is_android, is_ios,
        is_mobile_os, mobile_body, mobile_field, mobile_footnote, mobile_inline_button,
        mobile_segmented_control, mobile_title, offline_sync_banner, section_header, surface_block,
        tab_scroll_bottom_pad, trigger_haptic,
    },
};
use crate::presenter::*;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, Bot, BotScope, CHIEF_BOT_ID, CHIEF_THREAD_ID,
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, PendingAction,
    PendingActionStatus, bot_thread_id,
};
use canban_ui_kit::{tokens::*, *};
use nsh_base::{MenuButtonItem, menu_button, nav_page};
use nsh_core::{
    Haptic,
    element::{desktop::MenuItem, header::HeaderItem},
    prelude::*,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

fn status_pill(label_text: impl Into<SharedString>, tone: Tone) -> View {
    let (bg, fg) = tone_colors(tone);
    view().px_1p5().py_0p5().rounded_full().bg(bg).child(
        text(label_text.into())
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg),
    )
}

fn compact_age(ts: u64) -> String {
    crate::components::activity::compact_duration(canban_types::now().saturating_sub(ts))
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
    title: String,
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
    chief: Option<BotChannelRow>,
    projects: Vec<BotChannelRow>,
    specialists: Vec<BotChannelRow>,
}

fn build_chats_list_model(ui: Ui) -> ChatsListModel {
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
                title: if bot.is_chief() {
                    "* Chief".to_owned()
                } else {
                    bot.name.clone()
                },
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

        // Always surface pinned `* Chief` even before snapshot bots populate.
        if chief.is_none() {
            let thread = s
                .chat_threads
                .iter()
                .find(|t| t.id == CHIEF_THREAD_ID || t.bot_id.as_deref() == Some(CHIEF_BOT_ID));
            chief = Some(BotChannelRow {
                bot_id: CHIEF_BOT_ID.to_owned(),
                thread_id: thread
                    .map(|t| t.id.clone())
                    .unwrap_or_else(|| CHIEF_THREAD_ID.to_owned()),
                slug: "chief".to_owned(),
                title: "* Chief".to_owned(),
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

        ChatsListModel {
            chief_conflict: s.chief_conflict,
            chief,
            projects,
            specialists,
        }
    })
}

fn channel_row(row: BotChannelRow, state: MobileState) -> AnyElement {
    let tid = row.thread_id.clone();
    let is_active = row.active_state.is_some_and(|st| st.is_active());
    let title = if row.is_chief {
        "* Chief".to_owned()
    } else {
        format!("@{}", row.slug)
    };
    let subtitle = row.preview.clone().unwrap_or_else(|| {
        if row.is_chief {
            String::new()
        } else {
            row.title.clone()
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
                        ),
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

/// Root `Chats` tab screen.
pub fn screen(ui: Ui, state: MobileState) -> impl IntoElement {
    let model = computed(move || build_chats_list_model(ui));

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
                                .child(view().px_3().child(section_header("BOTS", None)))
                                .child(hairline_divider())
                                .child(hairline_list_inset(rows, 16.0))
                                .child(hairline_divider()),
                        );
                    }

                    col
                })),
        )
}

#[derive(Clone, PartialEq)]
struct ChatThreadViewModel {
    thread_id: String,
    title: String,
    is_chief: bool,
    scope_id: Option<String>,
    card_id: Option<String>,
    last_sequence: u64,
    active_acp_state: Option<AcpSessionState>,
    open_actions: Vec<PendingAction>,
    shell_terminal_id: Option<String>,
}

fn build_thread_view_model(ui: Ui, thread_id: &str) -> ChatThreadViewModel {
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
        let title = if is_chief {
            "* Chief".to_owned()
        } else if let Some(b) = bot {
            format!("@{}", b.slug)
        } else if let Some(t) = thread {
            t.title.clone()
        } else {
            "Chat".to_owned()
        };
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

        ChatThreadViewModel {
            thread_id: thread_id.to_owned(),
            title,
            is_chief,
            scope_id,
            card_id,
            last_sequence: thread.map(|t| t.last_sequence).unwrap_or(0),
            active_acp_state,
            open_actions,
            shell_terminal_id,
        }
    })
}

fn handle_workbench_action(ui: Ui, state: MobileState, m: &ChatThreadViewModel, action: &str) {
    trigger_haptic(Haptic::Selection);
    match action {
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

    let filter_idx = signal(0usize); // 0 = All, 1 = Needs You
    let messages: Signal<Vec<ChatMessage>> = signal(Vec::new());
    let loading = signal(false);
    let load_error = signal(String::new());
    let draft = signal(String::new());
    let sending = signal(false);
    let expanded_tools: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let fetch_epoch = stored(0u64);
    let send_seq = stored(0u64);

    effect(move || {
        let m = model.get();
        let tid = m.thread_id.clone();
        let seq = m.last_sequence;
        let ticket = fetch_epoch.get().wrapping_add(1);
        fetch_epoch.replace(ticket);

        if !crate::backend::is_connected() {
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

    let tid_send = thread_id.clone();
    let send_msg = move || {
        let text_val = draft.get_untracked().trim().to_owned();
        if text_val.is_empty() || sending.get_untracked() {
            return;
        }
        trigger_haptic(Haptic::Selection);
        let req_num = send_seq.get().wrapping_add(1);
        send_seq.replace(req_num);
        let client_request_key = format!("mob-chat:{tid_send}:{req_num}");

        if !crate::backend::is_connected() {
            let local_msg = ChatMessage {
                id: format!("local-{req_num}"),
                thread_id: tid_send.clone(),
                sequence: req_num,
                client_request_key: Some(client_request_key),
                sender_kind: ChatSenderKind::User,
                sender_id: "user".to_owned(),
                profile_id: None,
                parts: vec![ChatContentPart::Text { text: text_val }],
                status: ChatMessageStatus::Completed,
                created_at: canban_types::now(),
                updated_at: canban_types::now(),
            };
            messages.update(|list| list.push(local_msg));
            draft.set(String::new());
            return;
        }

        sending.set(true);
        let tid = tid_send.clone();
        dispatch_complete(
            ui,
            "chat.send",
            json!({
                "thread_id": tid,
                "text": text_val,
                "client_request_key": client_request_key,
            }),
            move |res| {
                sending.set(false);
                if res.is_ok() {
                    draft.set(String::new());
                }
            },
        );
    };

    let body = view()
        .size_full()
        .flex_col()
        .min_h(px(0.))
        .bg(BACKGROUND)
        .child(
            view()
                .w_full()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(BORDER)
                .child(mobile_segmented_control(
                    &["All", "Needs You"],
                    move || filter_idx.get(),
                    move |idx| filter_idx.set(idx),
                )),
        )
        .child(
            scroll()
                .w_full()
                .flex_1()
                .min_h(px(0.))
                .child(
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
                            let only_needs_you = filter_idx.get() == 1;
                            let is_loading = loading.get();

                            let action_map: BTreeMap<String, PendingAction> = m
                                .open_actions
                                .iter()
                                .map(|a| (a.id.clone(), a.clone()))
                                .collect();
                            let mut rendered_action_ids = BTreeSet::new();

                            let mut col = view().w_full().gap_2p5();

                            if is_loading && msgs.is_empty() {
                                return col.child(mobile_footnote("Loading…")).into_element();
                            }

                            let visible_msgs: Vec<&ChatMessage> = if only_needs_you {
                                msgs.iter()
                                    .filter(|msg| {
                                        msg.parts.iter().any(|p| {
                                            matches!(
                                                p,
                                                ChatContentPart::ActionCard(card)
                                                    if action_map.contains_key(&card.action_id)
                                                        || PendingActionStatus::from_str_lossy(&card.status).is_open()
                                            )
                                        })
                                    })
                                    .collect()
                            } else {
                                msgs.iter().collect()
                            };

                            for msg in &visible_msgs {
                                for p in &msg.parts {
                                    if let ChatContentPart::ActionCard(card) = p {
                                        rendered_action_ids.insert(card.action_id.clone());
                                    }
                                }
                                col = col.child(render_mobile_message(
                                    ui,
                                    msg,
                                    &action_map,
                                    expanded_tools,
                                ));
                            }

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
                                col = col.child(render_mobile_action_card(
                                    ui,
                                    &synthetic,
                                    Some(act),
                                ));
                            }

                            if visible_msgs.is_empty() && m.open_actions.is_empty() {
                                return col
                                    .child(empty_state(
                                        Icon::MessageSquare,
                                        Tone::Neutral,
                                        if only_needs_you {
                                            "No pending actions"
                                        } else {
                                            "No messages"
                                        },
                                        "",
                                        None,
                                    ))
                                    .into_element();
                            }

                            if let Some(st) = m.active_acp_state.filter(|s| s.is_active()) {
                                let tid_cancel = m.thread_id.clone();
                                let label_txt = match st {
                                    AcpSessionState::Starting => "Starting…",
                                    AcpSessionState::WaitingPermission => "Awaiting approval",
                                    _ => "Responding…",
                                };
                                col = col.child(
                                    view()
                                        .w_full()
                                        .pt_2()
                                        .border_t_1()
                                        .border_color(BORDER)
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .child(live_dot(ACCENT))
                                                .child(mobile_footnote(label_txt)),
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
        .child(
            view()
                .w_full()
                .px_3()
                .pt_2()
                .pb(move || {
                    px(if is_mobile_os() {
                        safe_area().bottom.0.max(10.0)
                    } else {
                        10.0
                    })
                })
                .border_t_1()
                .border_color(BORDER)
                .bg(BACKGROUND)
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    view().flex_1().min_w(px(0.)).child(
                        mobile_field(draft, "Message…")
                            .text_size(px(MOBILE_BODY))
                            .on_submit({
                                let send = send_msg.clone();
                                move |_: &str| send()
                            }),
                    ),
                )
                .child(
                    press_target()
                        .h(px(42.))
                        .px_3p5()
                        .rounded(px(10.))
                        .bg(ACCENT_FILL)
                        .items_center()
                        .justify_center()
                        .disabled(move || {
                            sending.get() || draft.with(|d| d.trim().is_empty())
                        })
                        .disabled_style(|s| s.opacity(0.4))
                        .child(
                            text("Send")
                                .text_size(px(14.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(ON_ACCENT),
                        )
                        .on_press(move |_: &()| send_msg()),
                ),
        );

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
            let m_board = m.clone();
            let m_diff = m.clone();
            let m_files = m.clone();
            let m_shell = m.clone();
            vec![
                HeaderItem::symbol("ellipsis.circle")
                    .key("chat-workbench-menu")
                    .label("Workspace")
                    .menu(vec![
                        MenuItem::new("Board")
                            .symbol("rectangle.3.group")
                            .on_select(move || {
                                handle_workbench_action(ui, state, &m_board, "board")
                            }),
                        MenuItem::new("Diff")
                            .symbol("arrow.left.arrow.right")
                            .on_select(move || handle_workbench_action(ui, state, &m_diff, "diff")),
                        MenuItem::new("Files").symbol("folder").on_select(move || {
                            handle_workbench_action(ui, state, &m_files, "files")
                        }),
                        MenuItem::new("Shell")
                            .symbol("terminal")
                            .on_select(move || {
                                handle_workbench_action(ui, state, &m_shell, "shell")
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
                    MenuButtonItem::new("board", "Board"),
                    MenuButtonItem::new("diff", "Diff"),
                    MenuButtonItem::new("files", "Files"),
                    MenuButtonItem::new("shell", "Shell"),
                ])
                .on_select(move |id: &SharedString| {
                    let m = model.get_untracked();
                    handle_workbench_action(ui, state, &m, id.as_ref());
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
                            MenuButtonItem::new("board", "Board"),
                            MenuButtonItem::new("diff", "Diff"),
                            MenuButtonItem::new("files", "Files"),
                            MenuButtonItem::new("shell", "Shell"),
                        ])
                        .on_select(move |id: &SharedString| {
                            let m = model.get_untracked();
                            handle_workbench_action(ui, state, &m, id.as_ref());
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

fn render_mobile_message(
    ui: Ui,
    msg: &ChatMessage,
    action_map: &BTreeMap<String, PendingAction>,
    expanded_tools: Signal<BTreeSet<String>>,
) -> View {
    let (sender_name, sender_color) = match msg.sender_kind {
        ChatSenderKind::User => ("You".to_owned(), TEXT),
        ChatSenderKind::Bot | ChatSenderKind::Agent => {
            if let Some(prof) = msg.profile_id.as_deref().filter(|p| !p.is_empty()) {
                (format!("@{prof}"), ACCENT)
            } else if msg.sender_id == CHIEF_BOT_ID {
                ("* Chief".to_owned(), ACCENT)
            } else if !msg.sender_id.trim().is_empty() {
                (format!("@{}", msg.sender_id), ACCENT)
            } else {
                ("Bot".to_owned(), ACCENT)
            }
        }
        ChatSenderKind::System => ("System".to_owned(), MUTED),
    };

    let status_pill_opt: Option<(&'static str, Tone)> = match msg.status {
        ChatMessageStatus::Streaming => Some(("Streaming", Tone::Info)),
        ChatMessageStatus::Interrupted => Some(("Interrupted", Tone::Attention)),
        ChatMessageStatus::Failed => Some(("Failed", Tone::Danger)),
        ChatMessageStatus::Completed => None,
    };

    let mut row = view()
        .w_full()
        .pt_2p5()
        .border_t_1()
        .border_color(BORDER)
        .gap_1p5()
        .child(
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
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(sender_color),
                        )
                        .children(status_pill_opt.map(|(s, t)| status_pill(s, t))),
                )
                .child(mobile_footnote(compact_age(msg.created_at))),
        );

    for (idx, part) in msg.parts.iter().enumerate() {
        match part {
            ChatContentPart::Text { text } => {
                if !text.trim().is_empty() {
                    row = row.child(mobile_body(text.clone()));
                }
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
            ChatContentPart::ActionCard(card) => {
                let live = action_map.get(&card.action_id);
                row = row.child(render_mobile_action_card(ui, card, live));
            }
        }
    }

    row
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

    let mut block = surface_block().p_3().gap_2().child(
        view()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                text(card.title.clone())
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(TEXT),
            )
            .child(if host_offline {
                status_pill("Host offline", Tone::Attention)
            } else if !is_open {
                status_pill(effective_status.as_str(), Tone::Neutral)
            } else {
                status_pill("Needs You", Tone::Info)
            }),
    );

    if !card.body.trim().is_empty() {
        block = block.child(mobile_footnote(card.body.clone()));
    }

    if is_open {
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
                    trigger_haptic(Haptic::Selection);
                    let req_key = format!("mob-act:{aid}:{opt_id}");
                    let approved = matches!(
                        opt_id.as_str(),
                        "approve" | "allow" | "allow_once" | "allow_always" | "dispatch"
                    );
                    dispatch(
                        ui,
                        "action.resolve",
                        json!({
                            "action_id": aid,
                            "resolution_request_key": req_key,
                            "option_id": opt_id,
                            "decision": opt_id,
                            "choice": opt_id,
                            "approved": approved,
                        }),
                    );
                })
                .disabled(move || host_offline || ui.is_method_pending("action.resolve")),
            );
        }
        block = block.child(btn_row);
    }

    block
}
