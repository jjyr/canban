use super::state::{self, ChatImageAttachment, DrawerTab, QueuedChatMessage};
use crate::files::sidebar::WorkbenchTab;
use crate::presenter::Ui;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, BotScope, CHIEF_BOT_ID, CHIEF_THREAD_ID,
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, PendingAction,
    PendingActionStatus, PermissionMode, Profile, RichEmbed, bot_thread_id,
};
use canban_ui_kit::{markdown::MarkdownInput, tokens::*, *};
use nsh_core::{file_dialog::OpenDialog, prelude::*};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const FEED_MAX_WIDTH: f32 = 780.;
const SIDEBAR_WIDTH: f32 = 224.;
const GROUP_WINDOW_MS: u64 = 300_000;

#[cfg(target_os = "macos")]
const SIDEBAR_TOGGLE_KEY: &str = "mod+\\";
#[cfg(not(target_os = "macos"))]
const SIDEBAR_TOGGLE_KEY: &str = "ctrl+\\";

#[cfg(target_os = "macos")]
const SIDEBAR_TOGGLE_TOOLTIP: &str = "Toggle channels · ⌘\\";
#[cfg(not(target_os = "macos"))]
const SIDEBAR_TOGGLE_TOOLTIP: &str = "Toggle channels · Ctrl+\\";

#[derive(Clone, PartialEq, Eq)]
struct ChannelRow {
    thread_id: String,
    bot_id: String,
    slug: String,
    display_name: String,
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
    title: String,
    handle: String,
    is_chief: bool,
    has_bot: bool,
    ai_pill: Option<String>,
    drawer_open: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ConflictModel {
    has_conflict: bool,
    chief_name: String,
    hosts: Vec<(String, String)>,
    busy: bool,
}

#[derive(Clone, PartialEq)]
struct FeedModel {
    thread_id: String,
    is_chief: bool,
    bot_display_name: String,
    bot_scope: Option<BotScope>,
    ai_pill: Option<String>,
    bot_names: BTreeMap<String, String>,
    chief_name: String,
    messages: Vec<ChatMessage>,
    pending_actions: Vec<PendingAction>,
    loading: bool,
    error: String,
    streaming_phase: Option<(String, u64)>,
    has_acp_profile: bool,
    acp_profile_count: usize,
    projects_count: usize,
    specialists_count: usize,
}

#[derive(Clone, PartialEq, Eq)]
struct ComposerFooterModel {
    thread_id: String,
    has_bot: bool,
    ai_pill: Option<String>,
    has_acp_profile: bool,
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
            let is_chief = state::is_chief_bot(bot);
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
                display_name: state::bot_display_name(bot),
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
    let drawer_open = ui.chats.drawer_open.get();
    let profiles = ui.profiles.get();
    ui.snapshot.with(|snap| {
        let bot = state::bot_for_thread(snap, &thread_id);
        let is_chief =
            state::is_chief_thread_id(&thread_id) || bot.as_ref().is_some_and(state::is_chief_bot);
        let (title, handle) = if let Some(b) = &bot {
            (state::bot_display_name(b), format!("@{}", b.slug))
        } else if is_chief {
            (state::chief_display_name(snap), "@chief".to_owned())
        } else if let Some(t) = snap.chat_threads.iter().find(|t| t.id == thread_id) {
            (t.title.clone(), String::new())
        } else {
            ("Chats".to_owned(), String::new())
        };
        let ai_pill = bot
            .as_ref()
            .and_then(|b| state::profile_pill_label(&profiles, &b.profile_id));
        HeaderModel {
            title,
            handle,
            is_chief,
            has_bot: bot.is_some(),
            ai_pill,
            drawer_open,
        }
    })
}

fn streaming_pulse_dots() -> impl IntoElement {
    let reduced = canban_ui_kit::motion::reduced();
    let mut row = view()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .pointer_events(PointerEvents::None);
    for idx in 0..3u32 {
        let dot = view()
            .w(px(5.))
            .h(px(5.))
            .rounded(px(2.5))
            .bg(ACCENT)
            .flex_shrink_0();
        if reduced {
            row = row.child(dot.opacity(0.85));
        } else {
            let phase = signal(idx);
            let tick = set_interval(Duration::from_millis(280), move || {
                phase.update(|p| *p = (*p + 1) % 3);
            });
            cleanup(move || drop(tick));
            row = row.child(dot.opacity(move || match phase.get() {
                0 => 1.0_f32,
                1 => 0.45_f32,
                _ => 0.22_f32,
            }));
        }
    }
    row
}

fn streaming_indicator_pill(ui: Ui, phase: String, started_at: u64) -> impl IntoElement {
    let elapsed_text = signal(state::format_elapsed_streaming(started_at, ui.now_ms()));
    if started_at > 0 {
        let timer = set_interval(Duration::from_millis(200), move || {
            let _ = elapsed_text.try_set(state::format_elapsed_streaming(started_at, ui.now_ms()));
        });
        cleanup(move || drop(timer));
    }

    let (bg, fg) = tone_colors(Tone::Info);
    view()
        .self_start()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_0p5()
        .rounded(px(5.))
        .bg(bg)
        .child(streaming_pulse_dots())
        .child(
            text(phase)
                .text_size(px(CAPTION_SIZE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        )
        .children((started_at > 0).then(|| {
            text(move || elapsed_text.get())
                .text_size(px(11.))
                .text_color(MUTED)
        }))
}

fn streaming_cursor() -> impl IntoElement {
    let reduced = canban_ui_kit::motion::reduced();
    let bar = view()
        .w(px(2.))
        .h(px(14.))
        .rounded(px(1.))
        .bg(ACCENT)
        .flex_shrink_0()
        .pointer_events(PointerEvents::None);
    if reduced {
        bar.opacity(0.9)
    } else {
        let on = signal(true);
        let timer = set_interval(Duration::from_millis(520), move || {
            on.update(|v| *v = !*v);
        });
        cleanup(move || drop(timer));
        bar.opacity(move || if on.get() { 1.0_f32 } else { 0.15_f32 })
    }
}

fn ai_profile_pill(ui: Ui, pill: Option<String>) -> impl IntoElement {
    let (label_text, tone) = match pill {
        Some(text) => (text, Tone::Neutral),
        None => ("Select Engine…".to_owned(), Tone::Attention),
    };
    status_button(
        label_text,
        tone,
        false,
        Some(Icon::Agent),
        true,
        move |_| {
            if ui.chats.drawer_open.get_untracked() {
                ui.chats.drawer_open.set(false);
            } else {
                state::open_drawer(ui, DrawerTab::Settings);
            }
        },
    )
}

pub fn chrome_bar(ui: Ui) -> impl IntoElement {
    let header = computed(move || build_header_model(ui));
    let collapsed = computed(move || ui.chats.sidebar_collapsed.get());
    view()
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex_row()
        .items_center()
        .window_drag(true)
        .child(when(
            move || !collapsed.get(),
            move || {
                // Left section aligned flush with channel_sidebar's right edge on both macOS and Linux.
                view()
                    .w(move || px(crate::frame::chrome_sidebar_column_width(ui, SIDEBAR_WIDTH)))
                    .h_full()
                    .flex_shrink_0()
                    .px_1p5()
                    .border_r_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .window_drag(false)
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .min_w(px(0.))
                            .child(chrome_button(
                                Icon::Sidebar,
                                SIDEBAR_TOGGLE_TOOLTIP,
                                move |_| state::toggle_sidebar(ui),
                            ))
                            .child(
                                label("Chats")
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(13.))
                                    .truncate()
                                    .min_w(px(0.)),
                            ),
                    )
                    .child(compact_action("+", Variant::Quiet, move |_| {
                        state::open_new_bot_modal(ui);
                    }))
            },
        ))
        .child(
            // Right section aligned flush with main chat area: optional sidebar toggle + Channel Name + compact AI Engine pill + subtle settings icon.
            view()
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .pl(move || px(if collapsed.get() { 4. } else { 12. }))
                .pr_3()
                .flex_row()
                .items_center()
                .gap_2()
                .window_drag(true)
                .child(when(
                    move || collapsed.get(),
                    move || {
                        chrome_button(Icon::Sidebar, SIDEBAR_TOGGLE_TOOLTIP, move |_| {
                            state::toggle_sidebar(ui)
                        })
                    },
                ))
                .child(dynamic(move || {
                    let h = header.get();
                    let channel_name = if h.is_chief || h.handle.is_empty() {
                        h.title.clone()
                    } else {
                        h.handle.clone()
                    };
                    let mut left = view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w(px(0.))
                        .window_drag(false)
                        .child(
                            label(channel_name)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(13.5))
                                .truncate()
                                .min_w(px(0.)),
                        );
                    if h.has_bot {
                        left = left.child(ai_profile_pill(ui, h.ai_pill.clone()));
                    }
                    left.into_element()
                }))
                .child(view().flex_1().h_full().window_drag(true))
                .child(dynamic(move || {
                    let h = header.get();
                    if !h.has_bot {
                        return view().into_element();
                    }
                    view()
                        .flex_row()
                        .items_center()
                        .flex_shrink_0()
                        .window_drag(false)
                        .child(chrome_button(Icon::Settings, "Bot Settings", move |_| {
                            if h.drawer_open {
                                ui.chats.drawer_open.set(false);
                            } else {
                                state::open_drawer(ui, DrawerTab::Settings);
                            }
                        }))
                        .into_element()
                })),
        )
}

pub fn screen(ui: Ui) -> impl IntoElement {
    effect(move || {
        let active = ui.page.get() == "chats"
            && ui.pane_is_active()
            && !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
            && !ui.chats.new_bot_open.get();
        if !active {
            return;
        }
        on_key_with(
            SIDEBAR_TOGGLE_KEY,
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| state::toggle_sidebar(ui),
        );
    });

    let conflict = computed(move || {
        let busy = ui.chats.conflict_busy.get();
        let (has_conflict, chief_name) = ui
            .snapshot
            .with(|s| (s.chief_conflict, state::chief_display_name(s)));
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
            chief_name,
            hosts,
            busy,
        }
    });

    view()
        .relative()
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
                .child(when(
                    move || !ui.chats.sidebar_collapsed.get(),
                    move || channel_sidebar(ui),
                ))
                .child(
                    view()
                        .flex_1()
                        .min_h(px(0.))
                        .min_w(px(0.))
                        .flex_col()
                        .bg(BACKGROUND)
                        .child(needs_you_strip(ui))
                        .child(message_feed(ui))
                        .child(composer(ui)),
                )
                .child(when(
                    move || ui.chats.drawer_open.get(),
                    move || bot_drawer(ui),
                )),
        )
        .child(when(
            move || ui.chats.new_bot_open.get(),
            move || new_bot_modal(ui),
        ))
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
            ui.open_settings_section("hosts");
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
                    label(format!(
                        "Multiple active {} hosts detected",
                        model.chief_name
                    ))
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
        .w(px(SIDEBAR_WIDTH))
        .h_full()
        .flex_shrink_0()
        .flex_col()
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
                    chief.display_name,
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
                        row.display_name,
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
                        row.display_name,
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
        .child(
            view()
                .flex_shrink_0()
                .p_2()
                .gap_0p5()
                .border_t_1()
                .border_color(BORDER)
                .child(sidebar_footer_action("+ Add Project", move || {
                    ui.navigate("new-project");
                }))
                .child(sidebar_footer_action("+ New Bot", move || {
                    state::open_new_bot_modal(ui);
                })),
        )
}

fn sidebar_footer_action(
    label_text: &'static str,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    press_target()
        .w_full()
        .h(px(28.))
        .px_2()
        .rounded(px(6.))
        .flex_row()
        .items_center()
        .hover(|s| s.bg(INSET))
        .on_press(on_click)
        .child(muted(label_text).text_size(px(12.)))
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
        row = row.child(live_dot(ACCENT));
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

#[derive(Clone, PartialEq)]
struct NeedsYouStripModel {
    is_chief: bool,
    open_actions: Vec<PendingAction>,
    resolved_actions: Vec<PendingAction>,
}

fn needs_you_strip(ui: Ui) -> impl IntoElement {
    let seen_open_ids: Stored<BTreeSet<String>> = stored(BTreeSet::new());
    let strip = computed(move || {
        let _ = ui.chats.epoch.get();
        let thread_id = ui.chats.selected_thread.get();
        ui.snapshot.with(|snap| {
            let bot = state::bot_for_thread(snap, &thread_id);
            let is_chief = state::is_chief_thread_id(&thread_id)
                || bot.as_ref().is_some_and(state::is_chief_bot);
            if !is_chief {
                return NeedsYouStripModel {
                    is_chief: false,
                    open_actions: Vec::new(),
                    resolved_actions: Vec::new(),
                };
            }
            let mut open_actions = Vec::new();
            let mut resolved_actions = Vec::new();
            for act in &snap.pending_actions {
                if act.status == PendingActionStatus::Open {
                    seen_open_ids.with(|s| {
                        s.insert(act.id.clone());
                    });
                    open_actions.push(act.clone());
                } else if seen_open_ids.with(|s| s.contains(&act.id)) {
                    resolved_actions.push(act.clone());
                }
            }
            NeedsYouStripModel {
                is_chief: true,
                open_actions,
                resolved_actions,
            }
        })
    });

    dynamic(move || {
        let m = strip.get();
        if !m.is_chief || (m.open_actions.is_empty() && m.resolved_actions.is_empty()) {
            return view().into_element();
        }
        let collapsed = ui.chats.needs_you_collapsed.get();
        let open_count = m.open_actions.len();

        let header =
            view()
                .w_full()
                .max_w(px(FEED_MAX_WIDTH))
                .px_5()
                .py_1p5()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    press_target()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .on_press(move |_: &()| {
                            ui.chats.needs_you_collapsed.update(|c| *c = !*c);
                        })
                        .child(
                            muted(if collapsed { "▸" } else { "▾" })
                                .text_size(px(11.5))
                                .flex_shrink_0(),
                        )
                        .child(status_dot(if open_count > 0 { ATTENTION } else { SUCCESS }))
                        .child(
                            label(if open_count > 0 {
                                format!("Needs You ({open_count})")
                            } else {
                                "Needs You".to_owned()
                            })
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(12.))
                            .text_color(if open_count > 0 { TEXT } else { MUTED }),
                        ),
                )
                .children((open_count == 0).then(|| {
                    compact_action("×", Variant::Quiet, move |_| {
                        seen_open_ids.with(|s| s.clear());
                        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
                    })
                }));

        let mut bar = view()
            .w_full()
            .flex_shrink_0()
            .bg(SURFACE)
            .border_b_1()
            .border_color(BORDER)
            .items_center()
            .child(header);

        if !collapsed {
            let mut list = view().w_full().max_w(px(FEED_MAX_WIDTH)).px_5().pb_2();
            for act in m.open_actions {
                list = list.child(render_strip_open_action(ui, act));
            }
            for act in m.resolved_actions {
                list = list.child(render_resolved_action_line(
                    ui,
                    &act.title,
                    act.resource_ref,
                ));
            }
            bar = bar.child(list);
        }

        bar.into_element()
    })
}

fn render_strip_open_action(ui: Ui, act: PendingAction) -> impl IntoElement {
    let host_offline = act.host_offline;
    let action_id = act.id.clone();
    let options: Vec<ActionCardOption> = act
        .payload
        .get("options")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .filter(|v: &Vec<ActionCardOption>| !v.is_empty())
        .unwrap_or_else(|| {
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
        });

    let mut actions_row = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(res) = act.resource_ref.clone() {
        actions_row = actions_row.child(compact_action("Open", Variant::Quiet, move |_| {
            state::open_resource_ref(ui, &res);
        }));
    }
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
        actions_row = actions_row.child(
            compact_action(opt.label.clone(), variant, move |_| {
                state::resolve_action(ui, aid.clone(), opt_id.clone(), opt_label.clone());
            })
            .disabled(move || {
                host_offline || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))
            }),
        );
    }

    view()
        .w_full()
        .py_1p5()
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
                .gap_1p5()
                .min_w(px(0.))
                .flex_1()
                .child(
                    label(act.title)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(12.5))
                        .truncate()
                        .min_w(px(0.)),
                )
                .children(host_offline.then(|| status("Offline", Tone::Neutral))),
        )
        .child(actions_row)
}

fn render_resolved_action_line(
    ui: Ui,
    title: &str,
    resource_ref: Option<canban_types::ResourceRef>,
) -> impl IntoElement {
    view()
        .w_full()
        .py_1()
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
                .gap_1p5()
                .min_w(px(0.))
                .flex_1()
                .child(
                    text("✓")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(SUCCESS)
                        .flex_shrink_0(),
                )
                .child(
                    muted(title.to_owned())
                        .text_size(px(12.))
                        .truncate()
                        .min_w(px(0.)),
                ),
        )
        .children(resource_ref.map(|res| {
            compact_action("Open", Variant::Quiet, move |_| {
                state::open_resource_ref(ui, &res);
            })
        }))
}

fn message_feed(ui: Ui) -> impl IntoElement {
    let scroll_ref = element_ref();
    let follow = signal(true);
    let show_latest = signal(false);

    let last_thread = stored(String::new());
    effect(move || {
        let tid = ui.chats.selected_thread.get();
        if last_thread.replace(tid) != ui.chats.selected_thread.get_untracked() {
            follow.set(true);
            show_latest.set(false);
        }
    });

    let feed = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let thread_state = ui
            .chats
            .threads
            .with(|m| m.get(&thread_id).cloned().unwrap_or_default());
        let profiles = ui.profiles.get();
        let acp_profile_count = profiles.iter().filter(|p| p.enabled).count();
        let has_acp_profile = acp_profile_count > 0;
        ui.snapshot.with(|snap| {
            let bot = state::bot_for_thread(snap, &thread_id);
            let is_chief = state::is_chief_thread_id(&thread_id)
                || bot.as_ref().is_some_and(state::is_chief_bot);
            let chief_name = state::chief_display_name(snap);
            let bot_display_name = bot
                .as_ref()
                .map(state::bot_display_name)
                .unwrap_or_else(|| {
                    if is_chief {
                        chief_name.clone()
                    } else {
                        "Chats".to_owned()
                    }
                });
            let ai_pill = bot
                .as_ref()
                .and_then(|b| state::profile_pill_label(&profiles, &b.profile_id));
            let bot_names: BTreeMap<String, String> = snap
                .bots
                .iter()
                .map(|b| {
                    (
                        state::strip_host_prefix(&b.id).to_owned(),
                        state::bot_display_name(b),
                    )
                })
                .collect();
            let pending_actions: Vec<PendingAction> = snap
                .pending_actions
                .iter()
                .filter(|a| is_chief || a.thread_id == thread_id)
                .cloned()
                .collect();
            let streaming_phase =
                state::streaming_phase_and_start(snap, &thread_id, &thread_state.messages);
            let projects_count = snap.projects.len();
            let specialists_count = snap
                .bots
                .iter()
                .filter(|b| b.enabled && b.scope == BotScope::Specialist)
                .count();
            FeedModel {
                thread_id,
                is_chief,
                bot_display_name,
                bot_scope: bot.map(|b| b.scope),
                ai_pill,
                bot_names,
                chief_name,
                messages: thread_state.messages,
                pending_actions,
                loading: thread_state.loading,
                error: thread_state.error,
                streaming_phase,
                has_acp_profile,
                acp_profile_count,
                projects_count,
                specialists_count,
            }
        })
    });

    view()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .min_w(px(0.))
        .child(
            scroll()
                .element_ref(&scroll_ref)
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .on_scroll(move |e: &ScrollEvent| {
                    let dist = e.content_size.height.0 - e.offset.y.0 - e.size.height.0;
                    let near_bottom = dist <= 48.;
                    follow.set(near_bottom);
                    show_latest
                        .set(!near_bottom && e.content_size.height.0 > e.size.height.0 + 48.);
                })
                .child(
                    view()
                        .w_full()
                        .on_layout(move |_: &Bounds<Points>| {
                            if follow.get_untracked() {
                                scroll_ref.scroll_to_end(false);
                            }
                        })
                        .child(dynamic(move || {
                            let f = feed.get();
                            let mut container = view()
                                .w_full()
                                .max_w(px(FEED_MAX_WIDTH))
                                .px_5()
                                .py_4()
                                .gap_0()
                                .min_w(px(0.));

                            if !f.error.is_empty() {
                                container =
                                    container.child(notice(f.error.clone(), Tone::Attention));
                            }

                            if f.messages.is_empty() {
                                if f.loading {
                                    container = container.child(
                                        view()
                                            .py_8()
                                            .items_center()
                                            .child(muted("Loading…").text_size(px(13.))),
                                    );
                                } else if !f.has_acp_profile || f.projects_count == 0 {
                                    container = container.child(onboarding_checklist(ui, &f));
                                } else {
                                    container = container.child(empty_thread_state(ui, &f));
                                }
                            } else {
                                let now_ms = ui.now_ms();
                                let mut last_user_text: Option<String> = None;
                                for (msg_idx, msg) in f.messages.iter().enumerate() {
                                    if msg.sender_kind == ChatSenderKind::User {
                                        let text = state::extract_message_copy_text(msg);
                                        if !text.trim().is_empty() {
                                            last_user_text = Some(text);
                                        }
                                    }
                                    let retry_prompt = match msg.status {
                                        ChatMessageStatus::Failed
                                        | ChatMessageStatus::Interrupted => {
                                            if msg.sender_kind == ChatSenderKind::User {
                                                Some(state::extract_message_copy_text(msg))
                                            } else {
                                                last_user_text.clone()
                                            }
                                            .filter(|t| !t.trim().is_empty())
                                        }
                                        _ => None,
                                    };
                                    let grouped = msg_idx > 0
                                        && is_grouped_with_prev(&f.messages[msg_idx - 1], msg);
                                    container = container.child(render_message(
                                        ui,
                                        msg.clone(),
                                        &f.bot_names,
                                        &f.chief_name,
                                        &f.pending_actions,
                                        f.streaming_phase.as_ref(),
                                        retry_prompt,
                                        now_ms,
                                        msg_idx == 0,
                                        grouped,
                                    ));
                                }
                            }

                            // Surface any open pending actions for non-Chief threads not already embedded in a message.
                            if !f.is_chief {
                                let embedded_ids: BTreeSet<&str> = f
                                    .messages
                                    .iter()
                                    .flat_map(|m| m.parts.iter())
                                    .filter_map(|p| match p {
                                        ChatContentPart::ActionCard(c) => {
                                            Some(c.action_id.as_str())
                                        }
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
                            }

                            centered_feed_wrapper(container).into_element()
                        })),
                ),
        )
        .child(when(
            move || show_latest.get(),
            move || {
                view()
                    .absolute()
                    .bottom(px(12.))
                    .left_0()
                    .right_0()
                    .items_center()
                    .pointer_events(PointerEvents::BoxNone)
                    .child(
                        press_target()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(SURFACE)
                            .border_1()
                            .border_color(BORDER)
                            .hover(|s| s.bg(INSET))
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .on_press(move |_: &()| {
                                follow.set(true);
                                show_latest.set(false);
                                scroll_ref.scroll_to_end(false);
                            })
                            .child(
                                text("↓ Latest")
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(TEXT),
                            ),
                    )
            },
        ))
}

fn centered_feed_wrapper(inner: impl IntoElement) -> impl IntoElement {
    view().w_full().items_center().child(inner)
}

fn onboarding_checklist(ui: Ui, f: &FeedModel) -> impl IntoElement {
    let acp_ok = f.has_acp_profile;
    let projects_ok = f.projects_count > 0;
    let specialists_ok = f.specialists_count > 0;

    view().w_full().py_8().items_center().child(
        view()
            .w_full()
            .max_w(px(520.))
            .gap_3()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pb_1()
                    .border_b_1()
                    .border_color(BORDER)
                    .child(
                        label(f.bot_display_name.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(15.)),
                    )
                    .child(ai_profile_pill(ui, f.ai_pill.clone())),
            )
            .child(checklist_row(
                acp_ok,
                "ACP Agent",
                if acp_ok {
                    format!("{} configured", f.acp_profile_count)
                } else {
                    "Not configured".to_owned()
                },
                "Configure",
                if acp_ok {
                    Variant::Quiet
                } else {
                    Variant::Primary
                },
                move || ui.open_settings_section("agents"),
            ))
            .child(checklist_row(
                projects_ok,
                "Projects",
                if projects_ok {
                    format!("{}", f.projects_count)
                } else {
                    "None".to_owned()
                },
                "Add Project",
                if !projects_ok && acp_ok {
                    Variant::Primary
                } else {
                    Variant::Secondary
                },
                move || ui.navigate("new-project"),
            ))
            .child(checklist_row(
                specialists_ok,
                "Specialist Bots",
                if specialists_ok {
                    format!("{}", f.specialists_count)
                } else {
                    "None".to_owned()
                },
                "New Bot",
                Variant::Quiet,
                move || state::open_new_bot_modal(ui),
            )),
    )
}

fn checklist_row(
    done: bool,
    title: &'static str,
    state_label: String,
    action_label: &'static str,
    variant: Variant,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .w_full()
        .py_2p5()
        .border_b_1()
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.))
                .child(status_dot(if done { SUCCESS } else { ATTENTION }))
                .child(
                    label(title)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(13.)),
                )
                .child(muted(state_label).text_size(px(12.))),
        )
        .child(compact_action(action_label, variant, move |_| on_click()))
}

fn empty_thread_state(ui: Ui, f: &FeedModel) -> impl IntoElement {
    let starters: [&'static str; 3] = if f.is_chief {
        ["Daily briefing", "Show open needs", "Check schedules"]
    } else {
        ["Summarize repo", "List open cards", "Propose a card"]
    };

    let mut chips = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_center()
        .gap_2();
    for prompt in starters {
        chips = chips.child(compact_action(prompt, Variant::Secondary, move |_| {
            state::send_text_prompt(ui, prompt.to_owned());
        }));
    }

    view()
        .w_full()
        .py_8()
        .items_center()
        .gap_3()
        .child(
            label(f.bot_display_name.clone())
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(16.)),
        )
        .child(ai_profile_pill(ui, f.ai_pill.clone()))
        .child(view().pt_1().child(chips))
}

fn is_grouped_with_prev(prev: &ChatMessage, curr: &ChatMessage) -> bool {
    if prev.sender_kind != curr.sender_kind
        || prev.sender_id != curr.sender_id
        || prev.profile_id != curr.profile_id
    {
        return false;
    }
    if curr.status != ChatMessageStatus::Completed {
        return false;
    }
    if prev.created_at == 0 || curr.created_at == 0 {
        return false;
    }
    curr.created_at.saturating_sub(prev.created_at) <= GROUP_WINDOW_MS
}

#[allow(clippy::too_many_arguments)]
fn render_message(
    ui: Ui,
    msg: ChatMessage,
    bot_names: &BTreeMap<String, String>,
    chief_name: &str,
    pending_actions: &[PendingAction],
    streaming_phase: Option<&(String, u64)>,
    retry_prompt: Option<String>,
    now_ms: u64,
    is_first: bool,
    grouped: bool,
) -> impl IntoElement {
    let is_user = msg.sender_kind == ChatSenderKind::User;
    let is_streaming_msg = msg.status == ChatMessageStatus::Streaming;
    let sender_label = match msg.sender_kind {
        ChatSenderKind::User => "You".to_owned(),
        ChatSenderKind::Bot => {
            let bare = state::strip_host_prefix(&msg.sender_id);
            if let Some(name) = bot_names.get(bare) {
                name.clone()
            } else if bare == CHIEF_BOT_ID {
                chief_name.to_owned()
            } else {
                format!("@{bare}")
            }
        }
        ChatSenderKind::Agent => msg
            .profile_id
            .as_deref()
            .map(|p| format!("@{p}"))
            .unwrap_or_else(|| "Agent".to_owned()),
        ChatSenderKind::System => "System".to_owned(),
    };

    let timestamp = state::format_message_timestamp(msg.created_at, now_ms);
    let copy_text = state::extract_message_copy_text(&msg);

    let hovered = signal(false);
    let always_show_retry = retry_prompt.is_some();

    let mut right_actions = view()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_shrink_0()
        .opacity(move || {
            if hovered.get() || always_show_retry {
                1.0_f32
            } else {
                0.0_f32
            }
        })
        .pointer_events(move || {
            if hovered.get() || always_show_retry {
                PointerEvents::Auto
            } else {
                PointerEvents::None
            }
        });
    if let Some(prompt) = retry_prompt {
        right_actions =
            right_actions.child(compact_action("Retry", Variant::Secondary, move |_| {
                state::send_text_prompt(ui, prompt.clone());
            }));
    }
    if !copy_text.is_empty() {
        right_actions = right_actions.child(copy_icon_button(
            "Copy message",
            "Copy",
            24.,
            13.,
            INSET,
            Placement::Top,
            move || {
                drop(set_clipboard(&copy_text));
                ui.notify("Copied");
            },
        ));
    }
    if !msg.id.is_empty() && !msg.thread_id.is_empty() && !is_streaming_msg {
        let promote_tid = msg.thread_id.clone();
        let promote_mid = msg.id.clone();
        right_actions = right_actions.child(
            compact_action("→ Create Card", Variant::Quiet, move |_| {
                state::promote_message_to_card(ui, promote_tid.clone(), promote_mid.clone());
            })
            .disabled(move || ui.is_method_pending("chat.promote_to_card")),
        );
    }

    let last_text_idx = msg
        .parts
        .iter()
        .rposition(|p| matches!(p, ChatContentPart::Text { .. }));
    let mut body_parts = view().gap_2().min_w(px(0.));
    let mut idx = 0usize;
    while idx < msg.parts.len() {
        if matches!(msg.parts[idx], ChatContentPart::ToolCall { .. }) {
            let start = idx;
            while idx < msg.parts.len()
                && matches!(msg.parts[idx], ChatContentPart::ToolCall { .. })
            {
                idx += 1;
            }
            body_parts = body_parts.child(render_tool_call_group(
                ui,
                &msg.id,
                start,
                &msg.parts[start..idx],
            ));
        } else if matches!(msg.parts[idx], ChatContentPart::Subagent { .. }) {
            let start = idx;
            while idx < msg.parts.len()
                && matches!(msg.parts[idx], ChatContentPart::Subagent { .. })
            {
                idx += 1;
            }
            body_parts = body_parts.child(render_subagent_group(
                ui,
                &msg.id,
                start,
                &msg.parts[start..idx],
                ui.chats.expanded_tools,
            ));
        } else {
            let part_key = format!("{}:{idx}", msg.id);
            let is_streaming_tail = is_streaming_msg && last_text_idx == Some(idx);
            body_parts = body_parts.child(render_part(
                ui,
                &part_key,
                &msg.parts[idx],
                pending_actions,
                is_streaming_tail,
            ));
            idx += 1;
        }
    }
    if is_streaming_msg && last_text_idx.is_none() {
        body_parts = body_parts.child(
            view()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(streaming_cursor()),
        );
    }

    let body = if is_user {
        view()
            .w_full()
            .min_w(px(0.))
            .bg(INSET)
            .rounded(px(10.))
            .px_3p5()
            .py_2p5()
            .child(body_parts)
    } else {
        body_parts
    };

    let mut row = view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .gap_2()
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false));

    row = if is_first {
        row.pt_0()
    } else if grouped {
        row.pt_1p5()
    } else {
        row.pt_3()
    };

    if grouped {
        row.child(body).child(
            view()
                .absolute()
                .top(px(6.))
                .right(px(6.))
                .child(right_actions),
        )
    } else {
        let mut left_meta = view().flex_row().items_center().gap_2().child(
            label(sender_label)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(12.5))
                .text_color(if is_user { ACCENT } else { TEXT }),
        );
        if !timestamp.is_empty() {
            left_meta = left_meta.child(muted(timestamp).text_size(px(11.)));
        }
        match msg.status {
            ChatMessageStatus::Streaming => {
                let (phase, started_at) = streaming_phase
                    .cloned()
                    .unwrap_or_else(|| ("Thinking…".to_owned(), msg.created_at));
                left_meta = left_meta.child(streaming_indicator_pill(ui, phase, started_at));
            }
            ChatMessageStatus::Interrupted => {
                left_meta = left_meta.child(status("Interrupted", Tone::Attention));
            }
            ChatMessageStatus::Failed => {
                left_meta = left_meta.child(status("Failed", Tone::Attention));
            }
            ChatMessageStatus::Completed => {}
        }

        let header = view()
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left_meta)
            .child(right_actions);

        row.child(header).child(body)
    }
}

fn is_tool_done(status: &str) -> bool {
    matches!(status, "completed" | "ok" | "done" | "failed" | "error")
}

fn is_tool_failed(status: &str) -> bool {
    matches!(status, "failed" | "error")
}

fn render_tool_call_group(
    ui: Ui,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
) -> AnyElement {
    let count = parts.len();
    let group_key = format!("{msg_id}:tool-group:{start_idx}");
    let toggle_key = group_key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&group_key)));

    let mut running_tool: Option<String> = None;
    let mut any_failed = false;
    let mut single_name = String::new();
    for part in parts {
        if let ChatContentPart::ToolCall { name, status, .. } = part {
            let trimmed = name.trim();
            if count == 1 {
                single_name = trimmed.to_owned();
            }
            if !is_tool_done(status) {
                running_tool = Some(if trimmed.is_empty() {
                    "tool".to_owned()
                } else {
                    trimmed.to_owned()
                });
            }
            if is_tool_failed(status) {
                any_failed = true;
            }
        }
    }

    let summary_text = if let Some(active) = &running_tool {
        if count == 1 {
            format!("Running {active}")
        } else {
            format!("Running {active} · {count} tools")
        }
    } else if count == 1 {
        if single_name.is_empty() {
            "Ran 1 tool".to_owned()
        } else {
            single_name
        }
    } else {
        format!("Ran {count} tools")
    };

    let is_running = running_tool.is_some();
    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();
    let msg_id_owned = msg_id.to_owned();

    let mut summary_btn = press_target()
        .self_start()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1p5()
        .rounded(px(5.))
        .hover(|s| s.bg(INSET))
        .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()));

    summary_btn = if is_running {
        summary_btn.child(live_dot(ACCENT))
    } else if any_failed {
        summary_btn.child(
            text("×")
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(ATTENTION)
                .flex_shrink_0(),
        )
    } else {
        summary_btn.child(
            text("✓")
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(SUCCESS)
                .flex_shrink_0(),
        )
    };

    summary_btn = summary_btn
        .child(
            label(summary_text)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_running { TEXT } else { MUTED }),
        )
        .child(muted(move || if expanded.get() { "▾" } else { "▸" }).text_size(px(11.)));

    view()
        .pl_2p5()
        .border_l(px(2.))
        .border_color(if is_running {
            ACCENT
        } else if any_failed {
            ATTENTION
        } else {
            BORDER
        })
        .gap_1()
        .child(summary_btn)
        .child(when(
            move || expanded.get(),
            move || {
                if owned_parts.len() == 1 {
                    let (_, part) = &owned_parts[0];
                    render_single_tool_details(part).into_element()
                } else {
                    let mut list = view().gap_1().pt_0p5().pl_2();
                    for (part_idx, part) in &owned_parts {
                        let key = format!("{msg_id_owned}:{part_idx}");
                        list = list.child(render_single_tool_row(ui, &key, part));
                    }
                    list.into_element()
                }
            },
        ))
        .into_element()
}

fn render_single_tool_details(part: &ChatContentPart) -> View {
    let ChatContentPart::ToolCall {
        arguments,
        status,
        output,
        error,
        ..
    } = part
    else {
        return view();
    };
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
    let status_text = if status.is_empty() {
        "running".to_owned()
    } else {
        status.clone()
    };
    let mut details = view().gap_1p5().pt_1().pl_2().child(
        view()
            .self_start()
            .child(canban_ui_kit::status(status_text, tone)),
    );
    if !args_text.is_empty() {
        details = details
            .child(muted("Arguments").text_size(px(11.)))
            .child(label(args_text).text_size(px(11.5)).select_text());
    }
    if !out_text.is_empty() {
        details = details
            .child(muted("Output").text_size(px(11.)))
            .child(label(out_text).text_size(px(11.5)).select_text());
    }
    if !err_text.is_empty() {
        details = details.child(
            label(err_text)
                .text_size(px(11.5))
                .text_color(ATTENTION)
                .select_text(),
        );
    }
    details
}

fn render_single_tool_row(ui: Ui, part_key: &str, part: &ChatContentPart) -> AnyElement {
    let ChatContentPart::ToolCall {
        id,
        name,
        arguments,
        status,
        output,
        error,
    } = part
    else {
        return view().into_element();
    };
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
                .child(muted(move || if expanded.get() { "▾" } else { "▸" }).text_size(px(11.5)))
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubagentVisualState {
    Running,
    Done,
    Failed,
    Delegated,
    Cancelled,
}

fn classify_subagent_status(status: &str) -> SubagentVisualState {
    match status.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "ok" => SubagentVisualState::Done,
        "failed" | "error" => SubagentVisualState::Failed,
        "delegated" => SubagentVisualState::Delegated,
        "cancelled" | "canceled" | "interrupted" => SubagentVisualState::Cancelled,
        _ => SubagentVisualState::Running,
    }
}

fn subagent_accent_color(state: SubagentVisualState) -> ThemeColor {
    match state {
        SubagentVisualState::Running => ACCENT,
        SubagentVisualState::Done => SUCCESS,
        SubagentVisualState::Failed => ATTENTION,
        SubagentVisualState::Delegated | SubagentVisualState::Cancelled => MUTED,
    }
}

fn subagent_status_indicator(state: SubagentVisualState) -> AnyElement {
    match state {
        SubagentVisualState::Running => live_dot(ACCENT).into_element(),
        SubagentVisualState::Done => text("✓")
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(SUCCESS)
            .flex_shrink_0()
            .into_element(),
        SubagentVisualState::Failed => text("!")
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(ATTENTION)
            .flex_shrink_0()
            .into_element(),
        SubagentVisualState::Delegated => text("→")
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(MUTED)
            .flex_shrink_0()
            .into_element(),
        SubagentVisualState::Cancelled => text("–")
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(MUTED)
            .flex_shrink_0()
            .into_element(),
    }
}

fn truncate_inline(raw: &str, max_chars: usize) -> String {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= max_chars {
        compact
    } else {
        let prefix: String = compact.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

fn toggle_key_in_set(keys: Signal<BTreeSet<String>>, key: String) {
    keys.update(|set| {
        if !set.remove(&key) {
            set.insert(key);
        }
    });
}

fn format_subagent_group_header(parts: &[ChatContentPart]) -> (String, SubagentVisualState) {
    let mut running = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut delegated = 0usize;
    let mut cancelled = 0usize;
    for part in parts {
        if let ChatContentPart::Subagent { status, .. } = part {
            match classify_subagent_status(status) {
                SubagentVisualState::Running => running += 1,
                SubagentVisualState::Done => done += 1,
                SubagentVisualState::Failed => failed += 1,
                SubagentVisualState::Delegated => delegated += 1,
                SubagentVisualState::Cancelled => cancelled += 1,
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
    let summary = if segments.is_empty() {
        format!("Subagents · {}", parts.len())
    } else {
        format!("Subagents · {}", segments.join(", "))
    };
    let group_state = if running > 0 {
        SubagentVisualState::Running
    } else if failed > 0 {
        SubagentVisualState::Failed
    } else if done > 0 {
        SubagentVisualState::Done
    } else if delegated > 0 {
        SubagentVisualState::Delegated
    } else {
        SubagentVisualState::Cancelled
    };
    (summary, group_state)
}

pub(crate) fn render_subagent_group(
    ui: Ui,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    expanded_keys: Signal<BTreeSet<String>>,
) -> AnyElement {
    if parts.len() == 1 {
        let key = format!("{msg_id}:subagent:{start_idx}");
        return render_single_subagent_row(ui, &key, &parts[0], expanded_keys);
    }

    let collapse_key = format!("{msg_id}:subagent-group-collapsed:{start_idx}");
    let toggle_key = collapse_key.clone();
    let collapsed = computed(move || expanded_keys.with(|s| s.contains(&collapse_key)));
    let (header_label, group_state) = format_subagent_group_header(parts);
    let owned_parts: Vec<(usize, ChatContentPart)> = parts
        .iter()
        .enumerate()
        .map(|(offset, part)| (start_idx + offset, part.clone()))
        .collect();
    let msg_id_owned = msg_id.to_owned();

    let header_btn = press_target()
        .self_start()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1p5()
        .rounded(px(5.))
        .hover(|s| s.bg(INSET))
        .on_press(move || toggle_key_in_set(expanded_keys, toggle_key.clone()))
        .child(subagent_status_indicator(group_state))
        .child(
            label(header_label)
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if group_state == SubagentVisualState::Running {
                    TEXT
                } else {
                    MUTED
                }),
        )
        .child(muted(move || if collapsed.get() { "▸" } else { "▾" }).text_size(px(11.)));

    view()
        .w_full()
        .min_w(px(0.))
        .gap_1p5()
        .child(header_btn)
        .child(when(
            move || !collapsed.get(),
            move || {
                let mut list = view().w_full().min_w(px(0.)).gap_1p5().pl_2();
                for (part_idx, part) in &owned_parts {
                    let key = format!("{msg_id_owned}:subagent:{part_idx}");
                    list = list.child(render_single_subagent_row(ui, &key, part, expanded_keys));
                }
                list
            },
        ))
        .into_element()
}

fn render_single_subagent_row(
    ui: Ui,
    part_key: &str,
    part: &ChatContentPart,
    expanded_keys: Signal<BTreeSet<String>>,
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
    let expanded = computed(move || expanded_keys.with(|s| s.contains(&row_key_check)));

    let steps_key = format!("{row_key}:steps");
    let toggle_steps_key = steps_key.clone();
    let steps_key_check = steps_key.clone();
    let steps_expanded = computed(move || expanded_keys.with(|s| s.contains(&steps_key_check)));

    let visual_state = classify_subagent_status(status);
    let accent = subagent_accent_color(visual_state);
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
            muted(state::format_elapsed_streaming(start, end))
                .text_size(px(11.))
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        (Some(start), None) if start > 0 && visual_state == SubagentVisualState::Running => {
            let elapsed_sig = signal(state::format_elapsed_streaming(start, ui.now_ms()));
            let timer = set_interval(Duration::from_millis(500), move || {
                let _ = elapsed_sig.try_set(state::format_elapsed_streaming(start, ui.now_ms()));
            });
            cleanup(move || drop(timer));
            Some(
                text(move || elapsed_sig.get())
                    .text_size(px(11.))
                    .text_color(MUTED)
                    .tabular_nums()
                    .flex_shrink_0()
                    .into_element(),
            )
        }
        (Some(start), None) if start > 0 => Some(
            muted(state::format_elapsed_streaming(start, ui.now_ms()))
                .text_size(px(11.))
                .tabular_nums()
                .flex_shrink_0()
                .into_element(),
        ),
        _ => None,
    };

    let (preview_text, preview_is_error) = if visual_state == SubagentVisualState::Failed {
        if let Some(err) = error.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(err, 96)), true)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 96)), false)
        } else {
            (None, false)
        }
    } else if visual_state == SubagentVisualState::Done {
        if let Some(sum) = summary.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(sum, 96)), false)
        } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
            (Some(truncate_inline(act, 96)), false)
        } else if !task.trim().is_empty() {
            (Some(truncate_inline(task, 96)), false)
        } else {
            (None, false)
        }
    } else if let Some(act) = latest_activity.as_deref().filter(|s| !s.trim().is_empty()) {
        (Some(truncate_inline(act, 96)), false)
    } else if !task.trim().is_empty() {
        (Some(truncate_inline(task, 96)), false)
    } else {
        (None, false)
    };

    let mut header_press = press_target()
        .flex_1()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1()
        .rounded(px(4.))
        .hover(|s| s.bg(INSET))
        .on_press(move || toggle_key_in_set(expanded_keys, toggle_row_key.clone()))
        .child(subagent_status_indicator(visual_state))
        .child(
            label(role_text)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(TEXT)
                .flex_shrink_0(),
        );

    if let Some(m) = model_text {
        header_press = header_press.child(
            view()
                .px_1p5()
                .py(px(1.))
                .rounded(px(4.))
                .bg(INSET)
                .flex_shrink_0()
                .child(muted(m).text_size(px(10.5))),
        );
    }

    if let Some(elapsed) = elapsed_el {
        header_press = header_press.child(elapsed);
    }

    if let Some(preview) = preview_text {
        let preview_label = label(preview)
            .text_size(px(11.5))
            .text_color(if preview_is_error { ATTENTION } else { MUTED })
            .truncate()
            .min_w(px(0.))
            .flex_1();
        header_press = header_press.child(preview_label);
    } else {
        header_press = header_press.child(view().flex_1().min_w(px(0.)));
    }

    header_press = header_press.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );

    let mut header_row = view()
        .w_full()
        .min_w(px(0.))
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(header_press);

    if let Some(tid) = target_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let open_tid = tid.to_owned();
        header_row = header_row.child(compact_action("Open →", Variant::Quiet, move |_| {
            state::open_thread(ui, open_tid.clone());
        }));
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
        .gap_0p5()
        .child(header_row)
        .child(when(
            move || expanded.get(),
            move || {
                let mut detail = view()
                    .w_full()
                    .min_w(px(0.))
                    .pl_1()
                    .pt_1()
                    .pb_0p5()
                    .gap_1p5();
                if !task_owned.is_empty() {
                    detail =
                        detail.child(muted(task_owned.clone()).text_size(px(12.)).select_text());
                }
                if !steps_owned.is_empty() {
                    let count = steps_owned.len();
                    let steps_label = if count == 1 {
                        "Ran 1 tool".to_owned()
                    } else {
                        format!("Ran {count} tools")
                    };
                    let toggle_steps = toggle_steps_key.clone();
                    let steps_list_data = steps_owned.clone();
                    detail = detail
                        .child(
                            press_target()
                                .self_start()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .py_0p5()
                                .px_1()
                                .rounded(px(4.))
                                .hover(|s| s.bg(INSET))
                                .on_press(move || {
                                    toggle_key_in_set(expanded_keys, toggle_steps.clone())
                                })
                                .child(
                                    muted(steps_label)
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .child(
                                    muted(move || if steps_expanded.get() { "▾" } else { "▸" })
                                        .text_size(px(10.5)),
                                ),
                        )
                        .child(when(
                            move || steps_expanded.get(),
                            move || {
                                let mut col = view().w_full().min_w(px(0.)).pl_2().gap_1();
                                for step in &steps_list_data {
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
                                                .text_size(px(11.))
                                                .text_color(color)
                                                .flex_shrink_0(),
                                        )
                                        .child(
                                            label(step.name.clone())
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .flex_shrink_0(),
                                        );
                                    if let Some(step_detail) = step
                                        .detail
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        step_row = step_row.child(
                                            muted(truncate_inline(step_detail, 96))
                                                .text_size(px(11.5))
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
                    detail = detail.child(canban_ui_kit::markdown::rich_reader(sum, move || {
                        ui.notify("Copied");
                    }));
                }
                if let Some(err) = error_owned.as_deref() {
                    detail = detail.child(
                        label(err.to_owned())
                            .text_size(px(12.))
                            .text_color(ATTENTION)
                            .select_text(),
                    );
                }
                detail
            },
        ))
        .into_element()
}

pub(crate) fn render_image_preview(name: &str, mime_type: &str, data_base64: &str) -> View {
    let uri = format!("data:{mime_type};base64,{data_base64}");
    let caption = if name.trim().is_empty() {
        "Image".to_owned()
    } else {
        name.to_owned()
    };
    view()
        .self_start()
        .gap_1()
        .py_1()
        .child(
            image(uri)
                .max_w(px(360.))
                .max_h(px(240.))
                .rounded(px(6.))
                .overflow_hidden(),
        )
        .child(muted(caption).text_size(px(11.)))
}

fn render_part(
    ui: Ui,
    part_key: &str,
    part: &ChatContentPart,
    pending_actions: &[PendingAction],
    is_streaming_tail: bool,
) -> AnyElement {
    match part {
        ChatContentPart::Text { text } => {
            let mut block =
                view()
                    .min_w(px(0.))
                    .gap_1()
                    .child(canban_ui_kit::markdown::rich_reader(text, move || {
                        ui.notify("Copied");
                    }));
            if is_streaming_tail {
                block = block.child(view().flex_row().items_center().child(streaming_cursor()));
            }
            block.into_element()
        }
        ChatContentPart::Image {
            name,
            mime_type,
            data_base64,
            ..
        } => render_image_preview(name, mime_type, data_base64).into_element(),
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
        ChatContentPart::ToolCall { .. } => render_single_tool_row(ui, part_key, part),
        ChatContentPart::Subagent { .. } => {
            render_single_subagent_row(ui, part_key, part, ui.chats.expanded_tools)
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
                            crate::files::sidebar::open_tab(ui, WorkbenchTab::Diff);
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
        ChatContentPart::RichEmbed(embed) => {
            if embed.kind == "image"
                && let (Some(mime), Some(data)) = (
                    embed.payload["mime_type"].as_str(),
                    embed.payload["data_base64"].as_str(),
                )
            {
                let name = embed.payload["name"]
                    .as_str()
                    .unwrap_or(embed.title.as_str());
                return render_image_preview(name, mime, data).into_element();
            }
            render_rich_embed(ui, embed).into_element()
        }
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
    if !is_open {
        return view()
            .w_full()
            .pl_2p5()
            .py_1()
            .border_l(px(2.))
            .border_color(SUCCESS)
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
                        text("✓")
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(SUCCESS)
                            .flex_shrink_0(),
                    )
                    .child(
                        muted(card.title.clone())
                            .text_size(px(12.))
                            .truncate()
                            .min_w(px(0.)),
                    ),
            )
            .children(card.resource_ref.clone().map(|res| {
                compact_action("Open", Variant::Quiet, move |_| {
                    state::open_resource_ref(ui, &res);
                })
            }));
    }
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
        .pt_3()
        .child(render_action_card(ui, &card, Some(&act)))
}

fn parse_file_uris(uris: &[String]) -> Vec<std::path::PathBuf> {
    uris.iter()
        .filter_map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
        .collect()
}

fn composer(ui: Ui) -> impl IntoElement {
    let editor = MarkdownInput::new();
    let covered = computed(move || {
        ui.quick_open.get() || !ui.utility_popup.get().is_empty() || ui.chats.new_bot_open.get()
    });
    let current = computed(move || ui.page.get() == "chats" && !ui.files.sidebar_focused.get());
    editor.restore_after(covered, current);

    let last_focus = stored(ui.chats.composer_focus.get_untracked());
    effect(move || {
        let ticket = ui.chats.composer_focus.get();
        if last_focus.replace(ticket) != ticket && ui.page.get_untracked() == "chats" {
            spawn(async move {
                next_frame().await;
                editor.focus();
            });
        }
    });

    let shortcut_allowed = move || {
        ui.page.get() == "chats"
            && !ui.files.sidebar_focused.get()
            && !ui.quick_open.get()
            && ui.utility_popup.get().is_empty()
            && !ui.chats.new_bot_open.get()
    };

    editor.on_submit(shortcut_allowed, move || {
        state::handle_submit_shortcut(ui);
    });

    // Shift+Cmd+Enter -> immediate Steer via `chat.steer`.
    effect(move || {
        if !editor.active.get() || editor.held.get() || !shortcut_allowed() {
            return;
        }
        on_key_with(
            "mod+shift+enter",
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| {
                if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                    api.hide_completions();
                }
                state::handle_steer_shortcut(ui);
            },
        );
    });

    // Up arrow on an empty composer pulls the queued head back into the editor.
    effect(move || {
        let tid = ui.chats.selected_thread.get();
        let has_queue = ui
            .chats
            .queued_messages
            .with(|q| q.get(&tid).is_some_and(|items| !items.is_empty()));
        let draft_empty = ui.chats.draft.with(String::is_empty);
        if !editor.active.get()
            || editor.held.get()
            || !shortcut_allowed()
            || !draft_empty
            || !has_queue
        {
            return;
        }
        on_key_with(
            "up",
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| {
                let current_tid = ui.chats.selected_thread.get_untracked();
                if ui.chats.draft.with_untracked(String::is_empty) {
                    state::edit_queued_head(ui, current_tid);
                }
            },
        );
    });

    editor.on_paste_files(move |files, uris| {
        state::attach_pasted_and_paths(ui, files, parse_file_uris(&uris));
    });

    let scope_project = computed(move || {
        let tid = ui.chats.selected_thread.get();
        ui.snapshot
            .with(|s| state::thread_scope_project_id(s, &tid))
            .unwrap_or_else(|| ui.project.get())
    });

    let (source, reference_error) = crate::references::attach(
        ui,
        editor,
        editor.source(ui.chats.draft, "Message", "Message @bot, #Card, or #file…"),
        ui.chats.draft,
        scope_project,
        crate::references::ReferenceFormat::Markdown,
        None,
    );

    let picker_requested = signal(false);
    effect(move || {
        if !picker_requested.get() || editor.focused.get() {
            return;
        }
        picker_requested.set(false);
        ui.spawn(async move {
            ui.native_modal.set(true);
            next_frame().await;
            let result = pick_paths(
                OpenDialog::files()
                    .multiple(true)
                    .title("Attach images")
                    .button_label("Attach"),
            )
            .await;
            ui.native_modal.set(false);
            if !editor.held.try_set(false) {
                return;
            }
            match result {
                Ok(Some(paths)) => state::attach_pasted_and_paths(ui, Vec::new(), paths),
                Ok(None) => {}
                Err(err) => {
                    let _ = ui.operation_error.try_set(err);
                }
            }
            editor.focus();
        });
    });

    let footer_model = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let profiles = ui.profiles.get();
        let has_acp_profile = state::has_configured_acp_profile(&profiles);
        let msg_streaming = ui.chats.threads.with(|m| {
            m.get(&thread_id).is_some_and(|st| {
                st.messages
                    .iter()
                    .any(|msg| msg.status == ChatMessageStatus::Streaming)
            })
        });
        ui.snapshot.with(|snap| {
            let bot = state::bot_for_thread(snap, &thread_id);
            let ai_pill = bot
                .as_ref()
                .and_then(|b| state::profile_pill_label(&profiles, &b.profile_id));
            let streaming = msg_streaming || state::thread_is_streaming(snap, &thread_id, &[]);
            ComposerFooterModel {
                thread_id,
                has_bot: bot.is_some(),
                ai_pill,
                has_acp_profile,
                streaming,
            }
        })
    });

    let queued_for_thread = computed(move || {
        let tid = ui.chats.selected_thread.get();
        let items: Vec<QueuedChatMessage> = ui
            .chats
            .queued_messages
            .with(|q| q.get(&tid).cloned().unwrap_or_default());
        (tid, items)
    });

    let images_for_thread = computed(move || {
        let tid = ui.chats.selected_thread.get();
        let items: Vec<ChatImageAttachment> = ui
            .chats
            .images_by_thread
            .with(|m| m.get(&tid).cloned().unwrap_or_default());
        (tid, items)
    });

    let composer_non_empty = computed(move || {
        let has_text = ui.chats.draft.with(|d| !d.trim().is_empty());
        let has_images = images_for_thread.with(|(_, imgs)| !imgs.is_empty());
        has_text || has_images
    });

    let max_height = signal(180.);

    view()
        .w_full()
        .flex_shrink_0()
        .px_5()
        .pt_1()
        .pb_3()
        .bg(BACKGROUND)
        .items_center()
        .on_file_drop(move |e: &nsh_core::element::FileDropEvent| {
            state::attach_pasted_and_paths(ui, Vec::new(), parse_file_uris(&e.uris));
        })
        .on_press_down(move || {
            if ui.files.sidebar_focused.get_untracked() {
                ui.files.sidebar_focused.set(false);
            }
        })
        .child(
            view()
                .w_full()
                .max_w(px(FEED_MAX_WIDTH))
                .rounded(px(10.))
                .bg(SURFACE)
                .border_1()
                .border_color(move || if editor.focused.get() { ACCENT } else { BORDER })
                .overflow_hidden()
                .px_3()
                .py_2()
                .gap_1p5()
                .child(dynamic(move || {
                    let (tid, items) = queued_for_thread.get();
                    if items.is_empty() {
                        return view().into_element();
                    }
                    let count = items.len();
                    let preview = items.first().map(|i| i.preview(72)).unwrap_or_default();
                    let tid_steer = tid.clone();
                    let tid_edit = tid.clone();
                    let tid_rm = tid;
                    view()
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .bg(INSET)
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
                                .gap_1p5()
                                .min_w(px(0.))
                                .flex_1()
                                .child(
                                    label(format!("Queued ({count}):"))
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(ACCENT)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    muted(format!("\"{preview}\""))
                                        .text_size(px(12.))
                                        .truncate()
                                        .min_w(px(0.)),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(compact_action("Steer", Variant::Primary, move |_| {
                                    state::steer_queue(ui, tid_steer.clone());
                                }))
                                .child(compact_action("Edit", Variant::Quiet, move |_| {
                                    state::edit_queued_head(ui, tid_edit.clone());
                                }))
                                .child(compact_action("×", Variant::Quiet, move |_| {
                                    state::remove_queued_head(ui, tid_rm.clone());
                                })),
                        )
                        .into_element()
                }))
                .child(dynamic(move || {
                    let (tid, imgs) = images_for_thread.get();
                    if imgs.is_empty() {
                        return view().into_element();
                    }
                    let mut row = view().flex_row().flex_wrap().items_center().gap_1p5();
                    for img in imgs {
                        let tid_rm = tid.clone();
                        let img_id = img.id.clone();
                        row = row.child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .py_0p5()
                                .rounded(px(6.))
                                .bg(INSET)
                                .max_w(px(220.))
                                .child(
                                    icon_tinted(Icon::Paperclip, MUTED)
                                        .w(px(12.))
                                        .h(px(12.))
                                        .flex_shrink_0(),
                                )
                                .child(label(img.name).text_size(px(11.5)).truncate().min_w(px(0.)))
                                .child(compact_action("×", Variant::Quiet, move |_| {
                                    state::remove_image_attachment(
                                        ui,
                                        tid_rm.clone(),
                                        img_id.clone(),
                                    );
                                })),
                        );
                    }
                    row.into_element()
                }))
                .child(editor.render_embedded(ui.chats.draft, source, true, max_height))
                .child(when(
                    move || !reference_error.get().is_empty(),
                    move || notice(move || reference_error.get(), Tone::Attention),
                ))
                .child(dynamic(move || {
                    let fm = footer_model.get();
                    let mut left = view()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .min_w(px(0.))
                        .child(chrome_button_disabled(
                            Icon::Paperclip,
                            "Attach images",
                            move || editor.held.get(),
                            move |_| {
                                editor.held.set(true);
                                picker_requested.set(true);
                                if let Some(api) = editor.editor.api::<nsh_base::EditorApi>() {
                                    api.blur();
                                }
                            },
                        ));
                    if fm.has_bot {
                        left = left.child(ai_profile_pill(ui, fm.ai_pill.clone()));
                    }

                    let mut right = view().flex_row().items_center().gap_1p5().flex_shrink_0();
                    if !fm.has_acp_profile {
                        right =
                            right.child(compact_action("Setup AI", Variant::Primary, move |_| {
                                ui.open_settings_section("agents")
                            }));
                    } else if fm.streaming {
                        let tid_cancel = fm.thread_id.clone();
                        right = right
                            .child(
                                compact_action("Queue", Variant::Secondary, move |_| {
                                    state::enqueue_current(ui);
                                })
                                .disabled(move || !composer_non_empty.get()),
                            )
                            .child(
                                compact_action("Steer", Variant::Primary, move |_| {
                                    state::steer_now(ui);
                                })
                                .disabled(move || {
                                    !composer_non_empty.get()
                                        && queued_for_thread.with(|(_, items)| items.is_empty())
                                        || ui.is_method_pending("chat.steer")
                                }),
                            )
                            .child(compact_action("Stop", Variant::Danger, move |_| {
                                state::cancel_streaming(ui, tid_cancel.clone());
                            }));
                    } else {
                        right = right.child(
                            compact_action("Send", Variant::Primary, move |_| {
                                state::send_message(ui);
                            })
                            .disabled(move || {
                                !composer_non_empty.get() || ui.is_method_pending("chat.send")
                            }),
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
                })),
        )
}

fn profile_selector_list(
    ui: Ui,
    selected_id: impl Fn() -> String + Copy + 'static,
    on_select: impl Fn(String) + Copy + 'static,
) -> impl IntoElement {
    let enabled_profiles = computed(move || {
        ui.profiles.with(|ps| {
            ps.iter()
                .filter(|p| p.enabled)
                .cloned()
                .collect::<Vec<Profile>>()
        })
    });

    view()
        .gap_1p5()
        .min_w(px(0.))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(muted("AI Engine").text_size(px(11.5)))
                .child(compact_action(
                    "Manage Engines…",
                    Variant::Quiet,
                    move |_| {
                        ui.open_settings_section("agents");
                    },
                )),
        )
        .child(dynamic(move || {
            let profiles = enabled_profiles.get();
            let current = selected_id();
            if profiles.is_empty() {
                return view()
                    .py_2()
                    .border_b_1()
                    .border_color(BORDER)
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(muted("No AI engines configured").text_size(px(12.)))
                    .child(compact_action("Configure", Variant::Primary, move |_| {
                        ui.open_settings_section("agents");
                    }))
                    .into_element();
            }
            let mut list = view().gap_0().min_w(px(0.));
            for profile in profiles {
                let is_sel = profile.id == current;
                let (provider_icon, _) = crate::profiles::provider(&profile);
                let backend = state::profile_backend_label(&profile);
                let model = state::profile_model_label(&profile).unwrap_or_default();
                let pid = profile.id.clone();
                let meta = if model.is_empty() {
                    backend
                } else if backend.is_empty() {
                    model
                } else {
                    format!("{backend} · {model}")
                };
                list = list.child(
                    press_target()
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .border_b_1()
                        .border_color(BORDER)
                        .bg(if is_sel { SELECTED } else { CLEAR })
                        .hover(|s| s.bg(if is_sel { SELECTED } else { INSET }))
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .on_press(move || on_select(pid.clone()))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .min_w(px(0.))
                                .flex_1()
                                .child(icon(provider_icon).w(px(14.)).h(px(14.)).flex_shrink_0())
                                .child(
                                    view()
                                        .min_w(px(0.))
                                        .flex_1()
                                        .gap_0()
                                        .child(
                                            label(profile.id.clone())
                                                .text_size(px(12.5))
                                                .font_weight(if is_sel {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .truncate(),
                                        )
                                        .children(
                                            (!meta.is_empty())
                                                .then(|| muted(meta).text_size(px(11.)).truncate()),
                                        ),
                                ),
                        )
                        .children(is_sel.then(|| {
                            icon_tinted(Icon::Check, ACCENT)
                                .w(px(13.))
                                .h(px(13.))
                                .flex_shrink_0()
                        })),
                );
            }
            list.into_element()
        }))
}

fn bot_drawer(ui: Ui) -> impl IntoElement {
    let tab = computed(move || ui.chats.drawer_tab.get());
    let saving = computed(move || ui.chats.bot_settings.with(|s| s.saving));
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
        .child(when(
            move || tab.get() == DrawerTab::Settings,
            move || {
                view()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(BORDER)
                    .bg(SURFACE)
                    .flex_row()
                    .justify_end()
                    .child(
                        compact_action("Save", Variant::Primary, move |_| {
                            state::save_bot_settings(ui);
                        })
                        .disabled(move || saving.get()),
                    )
            },
        ))
}

fn bot_settings_panel(ui: Ui) -> impl IntoElement {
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
        .child(profile_selector_list(
            ui,
            move || ui.chats.bot_settings.with(|s| s.profile_id.clone()),
            move |pid| {
                state::select_bot_profile(ui, pid);
            },
        ))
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

fn new_bot_modal(ui: Ui) -> impl IntoElement {
    let saving = computed(move || ui.chats.new_bot.with(|d| d.saving));
    let err = computed(move || ui.chats.new_bot.with(|d| d.error.clone()));
    let toolsets = computed(move || ui.chats.new_bot.with(|d| d.enabled_toolsets.clone()));

    effect(move || {
        if !ui.chats.new_bot_open.get() {
            return;
        }
        on_key_with(
            "escape",
            KeyOptions {
                when: nsh_core::keymap::When::Always,
                over_focused: nsh_core::keymap::OverFocused::Always,
                ..Default::default()
            },
            move |_| state::close_new_bot_modal(ui),
        );
    });

    view()
        .absolute()
        .inset_0()
        .bg(rgba(0x00000055))
        .items_center()
        .justify_center()
        .p_5()
        .child(
            view()
                .absolute()
                .inset_0()
                .on_press_down(move || state::close_new_bot_modal(ui)),
        )
        .child(
            view()
                .relative()
                .w(px(460.))
                .max_w(Percentage(0.92))
                .max_h(Percentage(0.86))
                .bg(SURFACE)
                .border_1()
                .border_color(BORDER)
                .rounded(px(10.))
                .overflow_hidden()
                .flex_col()
                .child(
                    view()
                        .h(px(42.))
                        .px_4()
                        .flex_shrink_0()
                        .border_b_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            label("New Bot")
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(13.5)),
                        )
                        .child(chrome_button(Icon::Close, "Close", move |_| {
                            state::close_new_bot_modal(ui);
                        })),
                )
                .child(
                    scroll().flex_1().min_h(px(0.)).child(
                        view()
                            .p_4()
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
                                        move || ui.chats.new_bot.with(|d| d.name.clone()),
                                        move |v| {
                                            ui.chats.new_bot.update(|d| {
                                                d.name = v.to_owned();
                                                d.error.clear();
                                            });
                                        },
                                        "Release Bot",
                                    )),
                            )
                            .child(
                                view()
                                    .gap_1()
                                    .child(muted("Slug").text_size(px(11.5)))
                                    .child(bound_field(
                                        move || ui.chats.new_bot.with(|d| d.slug.clone()),
                                        move |v| {
                                            ui.chats.new_bot.update(|d| {
                                                d.slug = v.to_owned();
                                            });
                                        },
                                        "release-bot",
                                    )),
                            )
                            .child(profile_selector_list(
                                ui,
                                move || ui.chats.new_bot.with(|d| d.profile_id.clone()),
                                move |pid| {
                                    ui.chats.new_bot.update(|d| {
                                        d.profile_id = pid;
                                    });
                                },
                            ))
                            .child(
                                view()
                                    .gap_1()
                                    .child(muted("Role Instruction").text_size(px(11.5)))
                                    .child(
                                        nsh_base::input()
                                            .multiline(true)
                                            .value(move || {
                                                ui.chats
                                                    .new_bot
                                                    .with(|d| d.role_instruction.clone())
                                            })
                                            .on_change(move |v: &str| {
                                                ui.chats.new_bot.update(|d| {
                                                    d.role_instruction = v.to_owned();
                                                });
                                            })
                                            .min_h(px(84.))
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
                                    .child(muted("Enabled Toolsets").text_size(px(11.5)))
                                    .child(dynamic(move || {
                                        let enabled = toolsets.get();
                                        let mut chips =
                                            view().flex_row().flex_wrap().items_center().gap_1();
                                        for ts in state::ALL_BOT_TOOLSETS {
                                            let active = enabled.iter().any(|t| t == ts);
                                            chips = chips.child(compact_segment(
                                                *ts,
                                                None,
                                                move || active,
                                                move |_| state::toggle_new_bot_toolset(ui, ts),
                                            ));
                                        }
                                        chips.into_element()
                                    })),
                            ),
                    ),
                )
                .child(
                    view()
                        .px_4()
                        .py_3()
                        .flex_shrink_0()
                        .border_t_1()
                        .border_color(BORDER)
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(compact_action("Cancel", Variant::Quiet, move |_| {
                            state::close_new_bot_modal(ui);
                        }))
                        .child(
                            compact_action("Create Bot", Variant::Primary, move |_| {
                                state::create_new_bot(ui);
                            })
                            .disabled(move || {
                                saving.get() || ui.chats.new_bot.with(|d| d.name.trim().is_empty())
                            }),
                        ),
                ),
        )
}
