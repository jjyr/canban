use super::state::{self, ChiefFilter, DrawerTab};
use crate::presenter::Ui;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, BotScope, CHIEF_BOT_ID, CHIEF_THREAD_ID,
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, PendingAction,
    PendingActionStatus, PermissionMode, RichEmbed, bot_thread_id,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;

#[derive(Clone, PartialEq, Eq)]
struct ChannelRow {
    thread_id: String,
    bot_id: String,
    slug: String,
    name: String,
    scope: BotScope,
    unread_count: u64,
    active_state: Option<AcpSessionState>,
    is_chief: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct SidebarModel {
    chief: Option<ChannelRow>,
    projects: Vec<ChannelRow>,
    specialists: Vec<ChannelRow>,
    needs_you: usize,
    selected_thread: String,
}

#[derive(Clone, PartialEq, Eq)]
struct HeaderModel {
    thread_id: String,
    title: String,
    handle: String,
    is_chief: bool,
    has_bot: bool,
    streaming: bool,
    needs_you: usize,
    filter: ChiefFilter,
    drawer_open: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ConflictModel {
    has_conflict: bool,
    hosts: Vec<(String, String)>,
    busy: bool,
}

#[derive(Clone, PartialEq)]
struct FeedModel {
    thread_id: String,
    is_chief: bool,
    filter: ChiefFilter,
    messages: Vec<ChatMessage>,
    pending_actions: Vec<PendingAction>,
    loading: bool,
    error: String,
    streaming: bool,
}

fn build_sidebar_model(ui: Ui) -> SidebarModel {
    let selected_thread = ui.chats.selected_thread.get();
    ui.snapshot.with(|snap| {
        let needs_you = state::needs_you_count(snap);
        let mut chief = None;
        let mut projects = Vec::new();
        let mut specialists = Vec::new();

        for bot in &snap.bots {
            if !bot.enabled {
                continue;
            }
            let is_chief = state::strip_host_prefix(&bot.id) == CHIEF_BOT_ID;
            let thread = snap.chat_threads.iter().find(|t| {
                t.bot_id.as_deref() == Some(bot.id.as_str())
                    || (is_chief && state::is_chief_thread_id(&t.id))
            });
            let thread_id = thread
                .map(|t| t.id.clone())
                .unwrap_or_else(|| bot_thread_id(&bot.id));
            let row = ChannelRow {
                thread_id,
                bot_id: bot.id.clone(),
                slug: bot.slug.clone(),
                name: bot.name.clone(),
                scope: bot.scope,
                unread_count: thread.map(|t| t.unread_count).unwrap_or(0),
                active_state: thread.and_then(|t| t.active_acp_state),
                is_chief,
            };
            if is_chief {
                if chief.is_none() {
                    chief = Some(row);
                }
            } else {
                match bot.scope {
                    BotScope::Global => {
                        if chief.is_none() {
                            chief = Some(row);
                        }
                    }
                    BotScope::Project => projects.push(row),
                    BotScope::Specialist => specialists.push(row),
                }
            }
        }

        projects.sort_by(|a, b| a.slug.cmp(&b.slug));
        specialists.sort_by(|a, b| a.slug.cmp(&b.slug));

        SidebarModel {
            chief,
            projects,
            specialists,
            needs_you,
            selected_thread,
        }
    })
}

fn build_header_model(ui: Ui) -> HeaderModel {
    let thread_id = ui.chats.selected_thread.get();
    let filter = ui.chats.chief_filter.get();
    let drawer_open = ui.chats.drawer_open.get();
    let messages_streaming = ui.chats.threads.with(|m| {
        m.get(&thread_id).is_some_and(|st| {
            st.messages
                .iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        })
    });
    ui.snapshot.with(|snap| {
        let bot = state::bot_for_thread(snap, &thread_id);
        let is_chief = state::is_chief_thread_id(&thread_id)
            || bot
                .as_ref()
                .is_some_and(|b| state::strip_host_prefix(&b.id) == CHIEF_BOT_ID);
        let (title, handle) = if is_chief {
            ("* Chief".to_owned(), "@chief".to_owned())
        } else if let Some(b) = &bot {
            (b.name.clone(), format!("@{}", b.slug))
        } else if let Some(t) = snap.chat_threads.iter().find(|t| t.id == thread_id) {
            (t.title.clone(), String::new())
        } else {
            ("Chats".to_owned(), String::new())
        };
        let streaming = messages_streaming || state::thread_is_streaming(snap, &thread_id, &[]);
        HeaderModel {
            thread_id,
            title,
            handle,
            is_chief,
            has_bot: bot.is_some(),
            streaming,
            needs_you: state::needs_you_count(snap),
            filter,
            drawer_open,
        }
    })
}

pub fn chrome_bar(ui: Ui) -> impl IntoElement {
    let header = computed(move || build_header_model(ui));
    view()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex_row()
        .items_center()
        .gap_2()
        .pl_2()
        .window_drag(true)
        .child(dynamic(move || {
            let h = header.get();
            let mut left = view()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .window_drag(false)
                .child(
                    label(h.title.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(13.5))
                        .truncate()
                        .min_w(px(0.)),
                );
            if !h.handle.is_empty() && !h.is_chief {
                left = left.child(muted(h.handle).text_size(px(12.)));
            }
            if h.streaming {
                left = left.child(status("Streaming", Tone::Info));
            }
            if h.is_chief {
                let needs_label = if h.needs_you > 0 {
                    format!("Needs You ({})", h.needs_you)
                } else {
                    "Needs You".to_owned()
                };
                left = left.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .pl_2()
                        .child(compact_segment(
                            "All",
                            None,
                            move || ui.chats.chief_filter.get() == ChiefFilter::All,
                            move |_| ui.chats.chief_filter.set(ChiefFilter::All),
                        ))
                        .child(compact_segment(
                            needs_label,
                            None,
                            move || ui.chats.chief_filter.get() == ChiefFilter::NeedsYou,
                            move |_| ui.chats.chief_filter.set(ChiefFilter::NeedsYou),
                        ))
                        .child(compact_segment(
                            "Briefings",
                            None,
                            move || ui.chats.chief_filter.get() == ChiefFilter::Briefings,
                            move |_| ui.chats.chief_filter.set(ChiefFilter::Briefings),
                        )),
                );
            }
            left.into_element()
        }))
        .child(view().flex_1().h_full().window_drag(true))
        .child(dynamic(move || {
            let h = header.get();
            let tid = h.thread_id.clone();
            let mut right = view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .window_drag(false);
            if !tid.is_empty() {
                let tid_ctx = tid.clone();
                right = right.child(compact_action("New Context", Variant::Quiet, move |_| {
                    state::new_context(ui, tid_ctx.clone())
                }));
            }
            if h.has_bot {
                right = right
                    .child(compact_action(
                        "Memory",
                        if h.drawer_open && ui.chats.drawer_tab.get() == DrawerTab::Memory {
                            Variant::Secondary
                        } else {
                            Variant::Quiet
                        },
                        move |_| {
                            if ui.chats.drawer_open.get_untracked()
                                && ui.chats.drawer_tab.get_untracked() == DrawerTab::Memory
                            {
                                ui.chats.drawer_open.set(false);
                            } else {
                                state::open_drawer(ui, DrawerTab::Memory);
                            }
                        },
                    ))
                    .child(compact_action(
                        "Bot",
                        if h.drawer_open && ui.chats.drawer_tab.get() == DrawerTab::Settings {
                            Variant::Secondary
                        } else {
                            Variant::Quiet
                        },
                        move |_| {
                            if ui.chats.drawer_open.get_untracked()
                                && ui.chats.drawer_tab.get_untracked() == DrawerTab::Settings
                            {
                                ui.chats.drawer_open.set(false);
                            } else {
                                state::open_drawer(ui, DrawerTab::Settings);
                            }
                        },
                    ));
            }
            right.into_element()
        }))
}

pub fn screen(ui: Ui) -> impl IntoElement {
    let conflict = computed(move || {
        let busy = ui.chats.conflict_busy.get();
        let has_conflict = ui.snapshot.with(|s| s.chief_conflict);
        let hosts = if has_conflict {
            let active = crate::backend::active_chief_hosts();
            ui.hosts.with(|all| {
                let ids: Vec<String> = if active.is_empty() {
                    all.iter()
                        .filter(|h| !h.is_offline())
                        .map(|h| h.id.clone())
                        .collect()
                } else {
                    active
                };
                ids.into_iter()
                    .map(|id| {
                        let name = all
                            .iter()
                            .find(|h| h.id == id)
                            .map(|h| h.name.clone())
                            .unwrap_or_else(|| id.clone());
                        (id, name)
                    })
                    .collect()
            })
        } else {
            Vec::new()
        };
        ConflictModel {
            has_conflict,
            hosts,
            busy,
        }
    });

    view()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .flex_col()
        .child(dynamic(move || {
            let c = conflict.get();
            if !c.has_conflict {
                return view().into_element();
            }
            chief_conflict_banner(ui, c).into_element()
        }))
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .flex_row()
                .child(channel_sidebar(ui))
                .child(
                    view()
                        .flex_1()
                        .min_h(px(0.))
                        .min_w(px(0.))
                        .flex_col()
                        .bg(BACKGROUND)
                        .child(message_feed(ui))
                        .child(composer(ui)),
                )
                .child(when(
                    move || ui.chats.drawer_open.get(),
                    move || bot_drawer(ui),
                )),
        )
}

fn chief_conflict_banner(ui: Ui, model: ConflictModel) -> impl IntoElement {
    let mut actions = view().flex_row().flex_wrap().items_center().gap_1p5();
    for (host_id, host_name) in model.hosts {
        let hid = host_id.clone();
        actions = actions.child(
            compact_action(format!("Keep {host_name}"), Variant::Secondary, move |_| {
                state::resolve_chief_conflict(ui, hid.clone())
            })
            .disabled(model.busy),
        );
    }
    actions = actions.child(compact_action(
        "Hosts Settings",
        Variant::Quiet,
        move |_| {
            ui.settings_section.set("hosts".into());
            ui.navigate("settings");
        },
    ));

    view()
        .w_full()
        .flex_shrink_0()
        .px_4()
        .py_2()
        .bg(ATTENTION_SURFACE)
        .border_b_1()
        .border_color(ATTENTION)
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(
                    icon_tinted(Icon::TriangleAlert, ATTENTION)
                        .w(px(15.))
                        .h(px(15.)),
                )
                .child(
                    label("Multiple active * Chief hosts detected")
                        .text_color(ATTENTION)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5)),
                ),
        )
        .child(actions)
}

fn channel_sidebar(ui: Ui) -> impl IntoElement {
    let model = computed(move || build_sidebar_model(ui));
    view()
        .w(px(224.))
        .h_full()
        .flex_shrink_0()
        .bg(SURFACE)
        .border_r_1()
        .border_color(BORDER)
        .child(scroll().flex_1().min_h(px(0.)).child(dynamic(move || {
            let m = model.get();
            let mut col = view().p_2().gap_0p5().min_w(px(0.));

            if let Some(chief) = m.chief {
                let selected = m.selected_thread == chief.thread_id
                    || state::is_chief_thread_id(&m.selected_thread);
                let tid = chief.thread_id.clone();
                col = col.child(channel_item(
                    "* Chief",
                    selected,
                    m.needs_you,
                    chief.active_state.is_some_and(AcpSessionState::is_active),
                    true,
                    move || state::open_thread(ui, tid.clone()),
                ));
            } else {
                let tid = CHIEF_THREAD_ID.to_owned();
                let selected = state::is_chief_thread_id(&m.selected_thread);
                col = col.child(channel_item(
                    "* Chief",
                    selected,
                    m.needs_you,
                    false,
                    true,
                    move || state::open_thread(ui, tid.clone()),
                ));
            }

            if !m.projects.is_empty() {
                col = col.child(sidebar_section_heading("PROJECTS"));
                for row in m.projects {
                    let selected = m.selected_thread == row.thread_id;
                    let tid = row.thread_id.clone();
                    col = col.child(channel_item(
                        format!("@{}", row.slug),
                        selected,
                        row.unread_count as usize,
                        row.active_state.is_some_and(AcpSessionState::is_active),
                        false,
                        move || state::open_thread(ui, tid.clone()),
                    ));
                }
            }

            if !m.specialists.is_empty() {
                col = col.child(sidebar_section_heading("SPECIALIST BOTS"));
                for row in m.specialists {
                    let selected = m.selected_thread == row.thread_id;
                    let tid = row.thread_id.clone();
                    col = col.child(channel_item(
                        format!("@{}", row.slug),
                        selected,
                        row.unread_count as usize,
                        row.active_state.is_some_and(AcpSessionState::is_active),
                        false,
                        move || state::open_thread(ui, tid.clone()),
                    ));
                }
            }

            col.into_element()
        })))
}

fn sidebar_section_heading(title: &'static str) -> impl IntoElement {
    view().pt_3().pb_1().px_2().child(
        muted(title)
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD),
    )
}

fn channel_item(
    title: impl Into<SharedString>,
    selected: bool,
    badge_count: usize,
    streaming: bool,
    is_chief: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    let title: SharedString = title.into();
    let mut row = press_target()
        .w_full()
        .min_h(px(30.))
        .px_2()
        .py_1()
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .justify_between()
        .gap_1p5()
        .bg(if selected { INSET } else { CLEAR })
        .hover(|s| s.bg(INSET))
        .on_press(on_click)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(0.))
                .flex_1()
                .child(
                    icon_tinted(
                        if is_chief {
                            Icon::MessageSquare
                        } else {
                            Icon::Agent
                        },
                        if selected { ACCENT } else { MUTED },
                    )
                    .w(px(13.))
                    .h(px(13.))
                    .flex_shrink_0(),
                )
                .child(
                    label(title)
                        .text_size(px(13.))
                        .font_weight(if selected || is_chief {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .truncate()
                        .min_w(px(0.)),
                ),
        );

    if streaming {
        row = row.child(status_dot(ACCENT));
    }
    if badge_count > 0 {
        row = row.child(status(
            badge_count.to_string(),
            if is_chief {
                Tone::Attention
            } else {
                Tone::Info
            },
        ));
    }
    row
}

fn message_feed(ui: Ui) -> impl IntoElement {
    let feed = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let filter = ui.chats.chief_filter.get();
        let thread_state = ui
            .chats
            .threads
            .with(|m| m.get(&thread_id).cloned().unwrap_or_default());
        ui.snapshot.with(|snap| {
            let is_chief = state::is_chief_thread_id(&thread_id);
            let pending_actions: Vec<PendingAction> = snap
                .pending_actions
                .iter()
                .filter(|a| is_chief || a.thread_id == thread_id)
                .cloned()
                .collect();
            let streaming = state::thread_is_streaming(snap, &thread_id, &thread_state.messages);
            FeedModel {
                thread_id,
                is_chief,
                filter,
                messages: thread_state.messages,
                pending_actions,
                loading: thread_state.loading,
                error: thread_state.error,
                streaming,
            }
        })
    });

    scroll()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(dynamic(move || {
            let f = feed.get();
            let mut container = view()
                .w_full()
                .max_w(px(860.))
                .px_5()
                .py_4()
                .gap_0()
                .min_w(px(0.));

            if !f.error.is_empty() {
                container = container.child(notice(f.error.clone(), Tone::Attention));
            }

            if f.is_chief && f.filter == ChiefFilter::NeedsYou {
                let open_actions: Vec<PendingAction> = f
                    .pending_actions
                    .iter()
                    .filter(|a| a.status == PendingActionStatus::Open)
                    .cloned()
                    .collect();
                if open_actions.is_empty() {
                    return container
                        .child(
                            view()
                                .py_8()
                                .items_center()
                                .child(muted("No open actions").text_size(px(13.))),
                        )
                        .into_element();
                }
                for act in open_actions {
                    container = container.child(render_pending_action_row(ui, act));
                }
                return container.into_element();
            }

            let visible_messages: Vec<ChatMessage> = f
                .messages
                .iter()
                .filter(|m| {
                    if !f.is_chief {
                        return true;
                    }
                    match f.filter {
                        ChiefFilter::All => true,
                        ChiefFilter::NeedsYou => state::message_has_action_card(m),
                        ChiefFilter::Briefings => state::thread_is_briefing_message(m),
                    }
                })
                .cloned()
                .collect();

            if visible_messages.is_empty() {
                let empty_label = if f.loading {
                    "Loading…"
                } else if f.is_chief && f.filter == ChiefFilter::Briefings {
                    "No briefings"
                } else {
                    "No messages"
                };
                container = container.child(
                    view()
                        .py_8()
                        .items_center()
                        .child(muted(empty_label).text_size(px(13.))),
                );
            } else {
                for msg in visible_messages {
                    container = container.child(render_message(ui, msg, &f.pending_actions));
                }
            }

            // Surface any open pending actions for this thread that are not already embedded in a message.
            let embedded_ids: std::collections::BTreeSet<&str> = f
                .messages
                .iter()
                .flat_map(|m| m.parts.iter())
                .filter_map(|p| match p {
                    ChatContentPart::ActionCard(c) => Some(c.action_id.as_str()),
                    _ => None,
                })
                .collect();
            let unembedded_open: Vec<PendingAction> = f
                .pending_actions
                .iter()
                .filter(|a| {
                    a.status == PendingActionStatus::Open
                        && a.thread_id == f.thread_id
                        && !embedded_ids.contains(a.id.as_str())
                })
                .cloned()
                .collect();
            for act in unembedded_open {
                container = container.child(render_pending_action_row(ui, act));
            }

            container.into_element()
        }))
}

fn render_message(ui: Ui, msg: ChatMessage, pending_actions: &[PendingAction]) -> impl IntoElement {
    let sender_label = match msg.sender_kind {
        ChatSenderKind::User => "You".to_owned(),
        ChatSenderKind::Bot => {
            if state::strip_host_prefix(&msg.sender_id) == CHIEF_BOT_ID {
                "* Chief".to_owned()
            } else {
                format!("@{}", state::strip_host_prefix(&msg.sender_id))
            }
        }
        ChatSenderKind::Agent => msg
            .profile_id
            .as_deref()
            .map(|p| format!("@{p}"))
            .unwrap_or_else(|| "Agent".to_owned()),
        ChatSenderKind::System => "System".to_owned(),
    };

    let status_badge = match msg.status {
        ChatMessageStatus::Streaming => Some(("Streaming", Tone::Info)),
        ChatMessageStatus::Interrupted => Some(("Interrupted", Tone::Attention)),
        ChatMessageStatus::Failed => Some(("Failed", Tone::Attention)),
        ChatMessageStatus::Completed => None,
    };

    let mut header = view().flex_row().items_center().gap_2().child(
        label(sender_label)
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(12.5))
            .text_color(match msg.sender_kind {
                ChatSenderKind::User => ACCENT,
                _ => TEXT,
            }),
    );
    if let Some((text, tone)) = status_badge {
        header = header.child(status(text, tone));
    }

    let mut body = view().gap_2().min_w(px(0.));
    for (idx, part) in msg.parts.iter().enumerate() {
        let part_key = format!("{}:{idx}", msg.id);
        body = body.child(render_part(ui, &part_key, part, pending_actions));
    }

    view()
        .w_full()
        .py_3()
        .border_b_1()
        .border_color(BORDER)
        .gap_1p5()
        .min_w(px(0.))
        .child(header)
        .child(body)
}

fn render_part(
    ui: Ui,
    part_key: &str,
    part: &ChatContentPart,
    pending_actions: &[PendingAction],
) -> AnyElement {
    match part {
        ChatContentPart::Text { text } => view()
            .min_w(px(0.))
            .child(read_text(text.clone()))
            .into_element(),
        ChatContentPart::Thinking { text } => {
            let key = part_key.to_owned();
            let toggle_key = key.clone();
            let text_body = text.clone();
            let expanded = computed(move || ui.chats.expanded_thinking.with(|s| s.contains(&key)));
            view()
                .pl_2p5()
                .border_l(px(2.))
                .border_color(BORDER)
                .gap_1()
                .child(
                    press_target()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .on_press(move || state::toggle_thinking_expanded(ui, toggle_key.clone()))
                        .child(
                            muted(move || {
                                if expanded.get() {
                                    "▾ Thinking"
                                } else {
                                    "▸ Thinking"
                                }
                            })
                            .text_size(px(11.5)),
                        ),
                )
                .child(when(
                    move || expanded.get(),
                    move || muted(text_body.clone()).text_size(px(12.)).select_text(),
                ))
                .into_element()
        }
        ChatContentPart::Plan { steps } => {
            let mut col = view()
                .pl_2p5()
                .border_l(px(2.))
                .border_color(ACCENT)
                .gap_1()
                .child(
                    muted("Plan")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD),
                );
            for step in steps {
                let marker = match step.status.as_str() {
                    "done" | "completed" => "✓",
                    "running" | "in_progress" => "●",
                    "failed" => "×",
                    _ => "○",
                };
                col = col.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(muted(marker).text_size(px(12.)))
                        .child(label(step.label.clone()).text_size(px(12.5))),
                );
            }
            col.into_element()
        }
        ChatContentPart::ToolCall {
            id,
            name,
            arguments,
            status,
            output,
            error,
        } => {
            let key = if id.is_empty() {
                part_key.to_owned()
            } else {
                id.clone()
            };
            let toggle_key = key.clone();
            let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&key)));
            let args_text = state::format_json_compact(arguments);
            let out_text = output
                .as_ref()
                .map(state::format_json_compact)
                .unwrap_or_default();
            let err_text = error.clone().unwrap_or_default();
            let tone = match status.as_str() {
                "failed" | "error" => Tone::Attention,
                "completed" | "ok" | "done" => Tone::Success,
                _ => Tone::Info,
            };
            let tool_name = name.clone();
            let status_text = if status.is_empty() {
                "running".to_owned()
            } else {
                status.clone()
            };
            view()
                .pl_2p5()
                .py_1()
                .border_l(px(2.))
                .border_color(BORDER)
                .gap_1()
                .child(
                    press_target()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()))
                        .child(
                            muted(move || if expanded.get() { "▾" } else { "▸" })
                                .text_size(px(11.5)),
                        )
                        .child(
                            label(tool_name)
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(canban_ui_kit::status(status_text, tone)),
                )
                .child(when(
                    move || expanded.get(),
                    move || {
                        let mut details = view().gap_1p5().pt_1().pl_3();
                        if !args_text.is_empty() {
                            details = details
                                .child(muted("Arguments").text_size(px(11.)))
                                .child(label(args_text.clone()).text_size(px(11.5)).select_text());
                        }
                        if !out_text.is_empty() {
                            details = details
                                .child(muted("Output").text_size(px(11.)))
                                .child(label(out_text.clone()).text_size(px(11.5)).select_text());
                        }
                        if !err_text.is_empty() {
                            details = details.child(
                                label(err_text.clone())
                                    .text_size(px(11.5))
                                    .text_color(ATTENTION)
                                    .select_text(),
                            );
                        }
                        details
                    },
                ))
                .into_element()
        }
        ChatContentPart::DiffSummary {
            summary,
            files_changed,
            insertions,
            deletions,
            files,
        } => {
            let mut col = view()
                .pl_2p5()
                .py_1p5()
                .border_l(px(2.))
                .border_color(ACCENT)
                .gap_1()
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
                                .gap_2()
                                .child(
                                    label(if summary.is_empty() {
                                        format!("{files_changed} files changed")
                                    } else {
                                        summary.clone()
                                    })
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_size(px(12.5)),
                                )
                                .child(
                                    muted(format!("+{insertions} / -{deletions}"))
                                        .text_size(px(12.)),
                                ),
                        )
                        .child(compact_action("Open Diff", Variant::Quiet, move |_| {
                            crate::files::sidebar::open_tab(
                                ui,
                                crate::files::sidebar::WorkbenchTab::Diff,
                            );
                        })),
                );
            for file in files.iter().take(8) {
                col = col.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(muted(file.path.clone()).text_size(px(11.5)).truncate())
                        .child(
                            muted(format!("+{} -{}", file.insertions, file.deletions))
                                .text_size(px(11.5)),
                        ),
                );
            }
            col.into_element()
        }
        ChatContentPart::RichEmbed(embed) => render_rich_embed(ui, embed).into_element(),
        ChatContentPart::ActionCard(card) => {
            let matched = pending_actions.iter().find(|a| a.id == card.action_id);
            render_action_card(ui, card, matched).into_element()
        }
    }
}

fn render_rich_embed(ui: Ui, embed: &RichEmbed) -> impl IntoElement {
    let mut header = view()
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
                .child(
                    label(embed.title.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(13.))
                        .truncate(),
                )
                .children(embed.status.as_ref().map(|s| status(s.clone(), Tone::Info))),
        );
    if let Some(res) = embed.resource_ref.clone() {
        header = header.child(compact_action("Open", Variant::Quiet, move |_| {
            state::open_resource_ref(ui, &res);
        }));
    }

    let mut body = view()
        .pl_3()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(ACCENT)
        .gap_1()
        .child(header);

    if let Some(sub) = &embed.subtitle
        && !sub.is_empty()
    {
        body = body.child(muted(sub.clone()).text_size(px(12.)));
    }
    for f in &embed.fields {
        body = body.child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(muted(format!("{}:", f.label)).text_size(px(12.)))
                .child(label(f.value.clone()).text_size(px(12.))),
        );
    }
    body
}

fn render_action_card(ui: Ui, card: &ActionCard, live: Option<&PendingAction>) -> impl IntoElement {
    let host_offline = live.is_some_and(|a| a.host_offline);
    let effective_status = live.map(|a| a.status.as_str()).unwrap_or_else(|| {
        if card.status.is_empty() {
            "open"
        } else {
            card.status.as_str()
        }
    });
    let is_open = effective_status == "open";
    let action_id = card.action_id.clone();

    let mut header = view()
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
                .child(
                    label(card.title.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(13.))
                        .truncate(),
                )
                .child(status(
                    effective_status.to_owned(),
                    if is_open {
                        Tone::Attention
                    } else {
                        Tone::Success
                    },
                ))
                .children(host_offline.then(|| status("Offline", Tone::Neutral))),
        );
    if let Some(res) = card.resource_ref.clone() {
        header = header.child(compact_action("Open", Variant::Quiet, move |_| {
            state::open_resource_ref(ui, &res);
        }));
    }

    let mut box_view = view()
        .pl_3()
        .pr_3()
        .py_2p5()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(if host_offline {
            MUTED
        } else if is_open {
            ATTENTION
        } else {
            BORDER
        })
        .gap_2()
        .child(header);

    if !card.body.is_empty() {
        box_view = box_view.child(read_text(card.body.clone()));
    }

    if is_open {
        let mut btn_row = view().flex_row().flex_wrap().items_center().gap_1p5();
        let options = if card.options.is_empty() {
            vec![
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
            ]
        } else {
            card.options.clone()
        };
        for opt in options {
            let aid = action_id.clone();
            let aid_busy = action_id.clone();
            let opt_id = opt.id.clone();
            let opt_label = opt.label.clone();
            let variant = match opt.style.as_deref() {
                Some("primary") => Variant::Primary,
                Some("danger") => Variant::Danger,
                Some("quiet") => Variant::Quiet,
                _ => Variant::Secondary,
            };
            btn_row = btn_row.child(
                compact_action(opt.label.clone(), variant, move |_| {
                    state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
                })
                .disabled(move || {
                    host_offline || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))
                }),
            );
        }
        box_view = box_view.child(btn_row);
    }

    box_view
}

fn render_pending_action_row(ui: Ui, act: PendingAction) -> impl IntoElement {
    let options: Vec<ActionCardOption> = act
        .payload
        .get("options")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let body = act
        .payload
        .get("message")
        .or_else(|| act.payload.get("body"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    let card = ActionCard {
        action_id: act.id.clone(),
        kind: act.kind.clone(),
        title: act.title.clone(),
        body,
        status: act.status.as_str().to_owned(),
        options,
        resource_ref: act.resource_ref.clone(),
        payload: act.payload.clone(),
    };
    view()
        .py_2()
        .border_b_1()
        .border_color(BORDER)
        .child(render_action_card(ui, &card, Some(&act)))
}

fn composer(ui: Ui) -> impl IntoElement {
    let input_ref = element_ref();
    let last_focus = stored(ui.chats.composer_focus.get_untracked());
    effect(move || {
        let ticket = ui.chats.composer_focus.get();
        if last_focus.replace(ticket) != ticket && ui.page.get_untracked() == "chats" {
            let target = input_ref;
            spawn(async move {
                next_frame().await;
                target.focus();
            });
        }
    });

    let is_streaming = computed(move || {
        let tid = ui.chats.selected_thread.get();
        let msg_streaming = ui.chats.threads.with(|m| {
            m.get(&tid).is_some_and(|st| {
                st.messages
                    .iter()
                    .any(|msg| msg.status == ChatMessageStatus::Streaming)
            })
        });
        msg_streaming
            || ui
                .snapshot
                .with(|s| state::thread_is_streaming(s, &tid, &[]))
    });

    let input = nsh_base::input()
        .element_ref(&input_ref)
        .multiline(true)
        .value(move || ui.chats.draft.get())
        .on_change(move |v: &str| {
            ui.chats.draft.set(v.to_owned());
            ui.chats.pending_send_key.set(None);
        })
        .placeholder("Message…")
        .flex_1()
        .min_h(px(40.))
        .max_h(px(160.))
        .px_3()
        .py_2()
        .bg(SURFACE)
        .text_size(px(13.))
        .text_color(TEXT);

    view()
        .w_full()
        .flex_shrink_0()
        .px_5()
        .py_3()
        .border_t_1()
        .border_color(BORDER)
        .bg(SURFACE)
        .child(
            view()
                .w_full()
                .max_w(px(860.))
                .flex_row()
                .items_end()
                .gap_2()
                .child(input)
                .child(dynamic(move || {
                    if is_streaming.get() {
                        let tid = ui.chats.selected_thread.get_untracked();
                        compact_action("Stop", Variant::Danger, move |_| {
                            state::cancel_streaming(ui, tid.clone());
                        })
                        .into_element()
                    } else {
                        compact_action("Send", Variant::Primary, move |_| {
                            state::send_message(ui);
                        })
                        .disabled(move || {
                            ui.chats.draft.with(|d| d.trim().is_empty())
                                || ui.is_method_pending("chat.send")
                        })
                        .into_element()
                    }
                })),
        )
}

fn bot_drawer(ui: Ui) -> impl IntoElement {
    let tab = computed(move || ui.chats.drawer_tab.get());
    view()
        .w(px(320.))
        .h_full()
        .flex_shrink_0()
        .bg(SURFACE)
        .border_l_1()
        .border_color(BORDER)
        .flex_col()
        .child(
            view()
                .h(px(40.))
                .px_3()
                .flex_shrink_0()
                .border_b_1()
                .border_color(BORDER)
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(compact_segment(
                            "Settings",
                            None,
                            move || tab.get() == DrawerTab::Settings,
                            move |_| state::switch_drawer_tab(ui, DrawerTab::Settings),
                        ))
                        .child(compact_segment(
                            "Memory",
                            None,
                            move || tab.get() == DrawerTab::Memory,
                            move |_| state::switch_drawer_tab(ui, DrawerTab::Memory),
                        )),
                )
                .child(chrome_button(Icon::Close, "Close", move |_| {
                    ui.chats.drawer_open.set(false);
                })),
        )
        .child(
            scroll()
                .flex_1()
                .min_h(px(0.))
                .child(dynamic(move || match tab.get() {
                    DrawerTab::Settings => bot_settings_panel(ui).into_element(),
                    DrawerTab::Memory => bot_memory_panel(ui).into_element(),
                })),
        )
}

fn bot_settings_panel(ui: Ui) -> impl IntoElement {
    let saving = computed(move || ui.chats.bot_settings.with(|s| s.saving));
    let err = computed(move || ui.chats.bot_settings.with(|s| s.error.clone()));
    let policy = computed(move || ui.chats.bot_settings.with(|s| s.permission_policy.clone()));

    view()
        .p_3()
        .gap_3()
        .min_w(px(0.))
        .child(when(
            move || !err.get().is_empty(),
            move || notice(move || err.get(), Tone::Attention),
        ))
        .child(
            view()
                .gap_1()
                .child(muted("Name").text_size(px(11.5)))
                .child(bound_field(
                    move || ui.chats.bot_settings.with(|s| s.name.clone()),
                    move |v| {
                        ui.chats.bot_settings.update(|s| {
                            s.name = v.to_owned();
                            s.dirty = true;
                        });
                    },
                    "Bot name",
                )),
        )
        .child(
            view()
                .gap_1()
                .child(muted("Profile").text_size(px(11.5)))
                .child(bound_field(
                    move || ui.chats.bot_settings.with(|s| s.profile_id.clone()),
                    move |v| {
                        ui.chats.bot_settings.update(|s| {
                            s.profile_id = v.to_owned();
                            s.dirty = true;
                        });
                    },
                    "planner",
                )),
        )
        .child(
            view()
                .gap_1()
                .child(muted("Role Instruction").text_size(px(11.5)))
                .child(
                    nsh_base::input()
                        .multiline(true)
                        .value(move || ui.chats.bot_settings.with(|s| s.role_instruction.clone()))
                        .on_change(move |v: &str| {
                            ui.chats.bot_settings.update(|s| {
                                s.role_instruction = v.to_owned();
                                s.dirty = true;
                            });
                        })
                        .min_h(px(96.))
                        .px_2p5()
                        .py_2()
                        .bg(BACKGROUND)
                        .border_1()
                        .border_color(BORDER)
                        .rounded(px(RADIUS))
                        .text_size(px(12.5))
                        .text_color(TEXT),
                ),
        )
        .child(
            view()
                .gap_1p5()
                .pt_1()
                .border_t_1()
                .border_color(BORDER)
                .child(
                    muted("Permissions")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(permission_row(
                    "Read",
                    move || policy.get().read,
                    move |m| {
                        ui.chats.bot_settings.update(|s| {
                            s.permission_policy.read = m;
                            s.dirty = true;
                        });
                    },
                ))
                .child(permission_row(
                    "Memory",
                    move || policy.get().memory,
                    move |m| {
                        ui.chats.bot_settings.update(|s| {
                            s.permission_policy.memory = m;
                            s.dirty = true;
                        });
                    },
                ))
                .child(permission_row(
                    "Dispatch",
                    move || policy.get().dispatch,
                    move |m| {
                        ui.chats.bot_settings.update(|s| {
                            s.permission_policy.dispatch = m;
                            s.dirty = true;
                        });
                    },
                ))
                .child(permission_row(
                    "Decision",
                    move || policy.get().decision,
                    move |m| {
                        ui.chats.bot_settings.update(|s| {
                            s.permission_policy.decision = m;
                            s.dirty = true;
                        });
                    },
                ))
                .child(permission_row(
                    "Config",
                    move || policy.get().config,
                    move |m| {
                        ui.chats.bot_settings.update(|s| {
                            s.permission_policy.config = m;
                            s.dirty = true;
                        });
                    },
                )),
        )
        .child(
            view().pt_2().flex_row().justify_end().child(
                compact_action("Save", Variant::Primary, move |_| {
                    state::save_bot_settings(ui);
                })
                .disabled(move || saving.get()),
            ),
        )
}

fn permission_row(
    name: &'static str,
    current: impl Fn() -> PermissionMode + Copy + 'static,
    on_set: impl Fn(PermissionMode) + Copy + 'static,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .py_0p5()
        .child(label(name).text_size(px(12.5)))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(compact_segment(
                    "Auto",
                    None,
                    move || current() == PermissionMode::AutoApprove,
                    move |_| on_set(PermissionMode::AutoApprove),
                ))
                .child(compact_segment(
                    "Ask",
                    None,
                    move || current() == PermissionMode::RequireApproval,
                    move |_| on_set(PermissionMode::RequireApproval),
                )),
        )
}

fn bot_memory_panel(ui: Ui) -> impl IntoElement {
    let loading = computed(move || ui.chats.bot_memory.with(|m| m.loading));
    let saving = computed(move || ui.chats.bot_memory.with(|m| m.saving));
    let rev = computed(move || ui.chats.bot_memory.with(|m| m.revision));
    let err = computed(move || ui.chats.bot_memory.with(|m| m.error.clone()));

    view()
        .p_3()
        .gap_3()
        .min_w(px(0.))
        .child(when(
            move || !err.get().is_empty(),
            move || notice(move || err.get(), Tone::Attention),
        ))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    muted("Memory")
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(muted(move || format!("Rev {}", rev.get())).text_size(px(11.5))),
        )
        .child(when(
            move || loading.get(),
            move || muted("Loading…").text_size(px(12.5)),
        ))
        .child(
            nsh_base::input()
                .multiline(true)
                .value(move || ui.chats.bot_memory.with(|m| m.content.clone()))
                .on_change(move |v: &str| {
                    ui.chats.bot_memory.update(|m| {
                        m.content = v.to_owned();
                        m.dirty = true;
                    });
                })
                .min_h(px(260.))
                .px_2p5()
                .py_2()
                .bg(BACKGROUND)
                .border_1()
                .border_color(BORDER)
                .rounded(px(RADIUS))
                .text_size(px(12.5))
                .text_color(TEXT),
        )
        .child(
            view().flex_row().justify_end().child(
                compact_action("Save Memory", Variant::Primary, move |_| {
                    state::save_bot_memory(ui);
                })
                .disabled(move || loading.get() || saving.get()),
            ),
        )
}
