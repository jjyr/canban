//! Desktop Chats message feed, streaming status footer, tool-call groups, rich embeds,
//! and inline ActionCards.
//!
//! Owns scroll-follow feed rendering (`message_feed`), empty/onboarding states, message
//! grouping (`is_grouped_with_prev`), markdown/transcript presentation, collapsible tool-call
//! groups, diff/image previews, and worktree/PR/Card rich embeds. Never mutates composer or
//! chrome state directly outside `super::state` transitions.
use super::state;
use super::view::FEED_MAX_WIDTH;
use crate::files::sidebar::WorkbenchTab;
use crate::presenter::Ui;
use canban_types::{
    ActionCard, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, GLOBAL_PROJECT_ID,
    PendingAction, RichEmbed,
};
use canban_ui_kit::{tokens::*, *};
use nsh_core::prelude::*;
use std::collections::BTreeMap;
use std::time::Duration;

const GROUP_WINDOW_MS: u64 = 300_000;

#[derive(Clone, PartialEq)]
struct FeedModel {
    thread_id: String,
    bot_id: Option<String>,
    task_card_id: Option<String>,
    is_main: bool,
    is_conversation: bool,
    bot_display_name: String,
    empty_meta: String,
    bot_enabled: bool,
    bot_names: BTreeMap<String, String>,
    main_name: String,
    messages: Vec<ChatMessage>,
    pending_actions: Vec<PendingAction>,
    loading: bool,
    initialized: bool,
    error: String,
    has_acp_runtime: bool,
    installed_runtime_count: usize,
    has_projects: bool,
    has_schedules: bool,
    has_open_needs: bool,
}

fn streaming_pulse_dots() -> impl IntoElement {
    let reduced = canban_ui_kit::motion::reduced();
    let mut row = view()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .flex_shrink_0()
        .pointer_events(PointerEvents::None);
    let phase = (!reduced).then(|| {
        let sig = signal(0u32);
        let tick = set_interval(Duration::from_millis(280), move || {
            if let Some(p) = sig.try_get() {
                let _ = sig.try_set((p + 1) % 3);
            }
        });
        cleanup(move || drop(tick));
        sig
    });
    for idx in 0..3u32 {
        let dot = view()
            .w(px(5.))
            .h(px(5.))
            .rounded_full()
            .bg(ACCENT)
            .flex_shrink_0();
        if let Some(phase_sig) = phase {
            row = row.child(dot.opacity(move || match (phase_sig.get() + idx) % 3 {
                0 => 1.0_f32,
                1 => 0.45_f32,
                _ => 0.22_f32,
            }));
        } else {
            row = row.child(dot.opacity(0.85));
        }
    }
    row
}

fn streaming_indicator_footer(
    ui: Ui,
    streaming_state: Memo<Option<(String, u64)>>,
) -> impl IntoElement {
    let initial_started =
        streaming_state.with_untracked(|s| s.as_ref().map(|(_, t)| *t).unwrap_or(0));
    let elapsed_text = signal(if initial_started > 0 {
        state::format_elapsed_streaming(initial_started, ui.now_ms())
    } else {
        String::new()
    });
    let elapsed_timer = set_interval(Duration::from_millis(200), move || {
        let started_at =
            streaming_state.with_untracked(|s| s.as_ref().map(|(_, t)| *t).unwrap_or(0));
        let next = if started_at > 0 {
            state::format_elapsed_streaming(started_at, ui.now_ms())
        } else {
            String::new()
        };
        let _ = elapsed_text.try_set(next);
    });
    cleanup(move || drop(elapsed_timer));

    view()
        .self_start()
        .max_w(Percentage(1.0))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .tooltip(
            hint_tooltip(move || {
                streaming_state.with(|s| {
                    s.as_ref()
                        .map(|(phase, _)| super::parts::normalize_inline_text(phase))
                        .unwrap_or_default()
                })
            })
            .placement(Placement::Top),
        )
        .child(streaming_pulse_dots())
        .child(
            text(move || {
                streaming_state.with(|s| {
                    s.as_ref()
                        .map(|(phase, _)| super::parts::normalize_inline_text(phase))
                        .unwrap_or_default()
                })
            })
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(MUTED)
            .flex_1()
            .min_w(px(0.))
            .truncate(),
        )
        .child(
            text(move || elapsed_text.get())
                .font_family(MONO_FONT)
                .tabular_nums()
                .text_size(px(11.))
                .text_color(MUTED)
                .opacity(0.75)
                .flex_shrink_0(),
        )
}

pub(super) fn message_feed(ui: Ui) -> impl IntoElement {
    let scroll_ref = element_ref();
    let follow = signal(true);
    let show_latest = signal(false);
    let last_layout_height = stored(0.0_f32);
    let last_scroll_offset_y = stored(0.0_f32);
    // `(prev_content_height, prev_msg_count)` armed while loading older messages so
    // `on_layout` shifts `offset_y` by `+Δh` without yanking the user's live scroll position.
    let pending_prepend_anchor: Stored<Option<(f32, usize)>> = stored(None);

    let last_thread = stored(String::new());
    effect(move || {
        let tid = ui.chats.selected_thread.get();
        if last_thread.replace(tid.clone()) != tid {
            pending_prepend_anchor.replace(None);
            follow.set(true);
            show_latest.set(false);
            last_layout_height.replace(0.0);
            last_scroll_offset_y.replace(0.0);
            scroll_ref.scroll_to_end(false);
        }
    });

    // Narrow reactive state for the top "Load earlier" control — isolated outside `FeedModel`
    // so `loading_older` transitions never remount the message feed or break hover stability.
    let older_history_bar = computed(move || {
        let tid = ui.chats.selected_thread.get();
        ui.chats.threads.with(|m| {
            m.get(&tid).map_or((false, false), |st| {
                (
                    st.has_more_before && !st.messages.is_empty(),
                    st.loading_older,
                )
            })
        })
    });
    let show_load_earlier = computed(move || older_history_bar.with(|(show, _)| *show));
    let loading_older_sig = computed(move || older_history_bar.with(|(_, loading)| *loading));

    // Clear a stale prepend anchor if an older-page load finishes with an error or 0 new rows.
    let prev_loading_older = stored(false);
    effect(move || {
        let is_loading = loading_older_sig.get();
        let was_loading = prev_loading_older.replace(is_loading);
        if was_loading && !is_loading {
            let tid = ui.chats.selected_thread.get_untracked();
            let cur_len = ui
                .chats
                .threads
                .with_untracked(|m| m.get(&tid).map_or(0, |st| st.messages.len()));
            if let Some((_, prev_len)) = pending_prepend_anchor.get()
                && cur_len <= prev_len
            {
                pending_prepend_anchor.replace(None);
            }
        }
    });

    let streaming_state = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let pending_started = ui
            .chats
            .pending_turns
            .with(|m| m.get(&thread_id).map(|p| p.started_at_ms));
        let (has_streaming_msg, has_active_running_tool, fallback_started_at, streaming_phase) =
            ui.chats.threads.with(|m| {
                let msgs = m
                    .get(&thread_id)
                    .map(|st| st.messages.as_slice())
                    .unwrap_or(&[]);
                let streaming_msg = msgs
                    .iter()
                    .rev()
                    .find(|msg| msg.status == ChatMessageStatus::Streaming);
                let (waiting_permission, phase) = ui.snapshot.with(|snap| {
                    (
                        state::thread_active_acp_state(snap, &thread_id)
                            == Some(canban_types::AcpSessionState::WaitingPermission),
                        state::streaming_phase_and_start(snap, &thread_id, msgs),
                    )
                });
                let active_tool = !waiting_permission
                    && streaming_msg.is_some_and(state::is_trailing_tool_group_active);
                (
                    streaming_msg.is_some(),
                    active_tool,
                    streaming_msg.map(|msg| msg.created_at).unwrap_or(0),
                    phase,
                )
            });
        if has_streaming_msg {
            if has_active_running_tool {
                None
            } else {
                Some(
                    streaming_phase
                        .unwrap_or_else(|| ("Thinking…".to_owned(), fallback_started_at)),
                )
            }
        } else {
            pending_started.map(|started_at| {
                streaming_phase.unwrap_or_else(|| ("Thinking…".to_owned(), started_at))
            })
        }
    });
    let is_streaming = computed(move || streaming_state.with(Option::is_some));

    let feed = computed(move || {
        let thread_id = ui.chats.selected_thread.get();
        let thread_state = ui
            .chats
            .threads
            .with(|m| m.get(&thread_id).cloned().unwrap_or_default());
        let profiles = ui.runtimes.get();
        let hosts = ui.hosts.get();
        let thread_host = ui.snapshot.with(|snap| {
            state::bot_for_thread(snap, &thread_id)
                .map(|b| snap.host_of(&b.id).to_owned())
                .unwrap_or_else(|| snap.host_of(&thread_id).to_owned())
        });
        let runtimes = state::acp_runtimes_for_host(ui, &thread_host);
        let has_acp_runtime = state::has_available_acp_runtime(&runtimes, &profiles);
        let installed_runtime_count = runtimes.installed_count();
        ui.snapshot.with(|snap| {
            let thread = snap.chat_threads.iter().find(|t| t.id == thread_id);
            let task_card = state::card_for_thread(snap, &thread_id);
            let is_task_thread =
                task_card.is_some() || state::card_id_for_thread(snap, &thread_id).is_some();
            let is_conversation = !is_task_thread
                && (thread.is_some_and(|t| t.owner.is_conversation())
                    || state::strip_host_prefix(&thread_id).starts_with("thread:conv-"));
            let bot = state::bot_for_thread(snap, &thread_id);
            let is_main = !is_conversation
                && !is_task_thread
                && (state::is_main_thread_id(&thread_id)
                    || bot.as_ref().is_some_and(state::is_main_bot));
            let main_name = snap
                .bots
                .iter()
                .find(|b| state::is_main_bot(b) && snap.host_of(&b.id) == thread_host)
                .map(state::bot_display_name)
                .unwrap_or_else(|| "Bot".to_owned());
            let bot_display_name = if let Some(card) = task_card {
                let title = if !card.title.trim().is_empty() {
                    card.title.trim()
                } else if let Some(t) = thread.filter(|t| !t.title.trim().is_empty()) {
                    t.title.trim()
                } else {
                    "Task"
                };
                if card.number > 0 {
                    format!("#{} {title}", card.number)
                } else {
                    title.to_owned()
                }
            } else if is_conversation {
                thread
                    .map(|t| t.title.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "New conversation".to_owned())
            } else {
                bot.as_ref()
                    .map(state::bot_display_name)
                    .unwrap_or_else(|| {
                        if is_main {
                            main_name.clone()
                        } else if let Some(t) = thread.filter(|t| !t.title.trim().is_empty()) {
                            t.title.clone()
                        } else {
                            "Chats".to_owned()
                        }
                    })
            };
            let is_multi_host = state::is_multi_host_workspace(snap, &hosts);
            let host_label = is_multi_host
                .then(|| state::resolve_host_display_name(snap, &hosts, &thread_host))
                .filter(|s| !s.trim().is_empty());
            let acp_label = if let Some(t) = thread {
                state::thread_acp_pill_label(t, bot.as_ref(), &runtimes)
            } else if let Some(b) = &bot {
                state::bot_acp_pill_label(b, &runtimes)
            } else {
                String::new()
            };
            let mut meta_parts: Vec<String> = Vec::new();
            if let Some(card) = task_card {
                let stage_name = snap
                    .projects
                    .iter()
                    .find(|p| p.id == card.project_id)
                    .and_then(|p| p.workflow.stages.iter().find(|st| st.id == card.stage))
                    .map(|st| st.name.clone())
                    .unwrap_or_else(|| card.stage.clone());
                if !stage_name.trim().is_empty() {
                    meta_parts.push(stage_name);
                }
                if !acp_label.trim().is_empty() {
                    meta_parts.push(acp_label);
                }
                if let Some(h) = host_label {
                    meta_parts.push(h);
                }
            } else if is_conversation {
                if let Some(t) = thread {
                    let scope_label = match state::conversation_project_id(t) {
                        Some(ref pid) if state::is_global_project(pid) => {
                            state::general_display_name(snap, snap.host_of(&t.id))
                        }
                        Some(ref pid) => snap.project_display_name(pid),
                        None => state::general_display_name(snap, snap.host_of(&t.id)),
                    };
                    if !scope_label.trim().is_empty() {
                        meta_parts.push(scope_label);
                    }
                }
                if !acp_label.trim().is_empty() {
                    meta_parts.push(acp_label);
                }
                if let Some(h) = host_label {
                    meta_parts.push(h);
                }
            } else if !is_main && bot.is_some() {
                if !acp_label.trim().is_empty() {
                    meta_parts.push(acp_label);
                }
                if let Some(h) = host_label {
                    meta_parts.push(h);
                }
            }
            let empty_meta = meta_parts.join(" · ");
            let mut bot_names: BTreeMap<String, String> = snap
                .bots
                .iter()
                .map(|b| {
                    (
                        state::strip_host_prefix(&b.id).to_owned(),
                        state::bot_display_name(b),
                    )
                })
                .collect();
            for b in snap
                .bots
                .iter()
                .filter(|b| snap.host_of(&b.id) == thread_host)
            {
                bot_names.insert(
                    state::strip_host_prefix(&b.id).to_owned(),
                    state::bot_display_name(b),
                );
            }
            let pending_actions: Vec<PendingAction> = snap
                .pending_actions
                .iter()
                .filter(|a| {
                    if is_main {
                        state::pending_action_host(snap, a) == thread_host
                    } else {
                        a.thread_id == thread_id
                    }
                })
                .cloned()
                .collect();
            let bot_enabled = bot.as_ref().is_none_or(|b| b.enabled);
            let bot_id = bot.as_ref().map(|b| b.id.clone());
            let task_card_id = state::card_id_for_thread(snap, &thread_id);
            let has_projects = !snap.projects.is_empty();
            let has_schedules = !snap.bot_schedules.is_empty() || !snap.schedule_states.is_empty();
            let has_open_needs = state::needs_you_count(snap) > 0;
            FeedModel {
                thread_id,
                bot_id,
                task_card_id,
                is_main,
                is_conversation,
                bot_display_name,
                empty_meta,
                bot_enabled,
                bot_names,
                main_name,
                messages: thread_state.messages,
                pending_actions,
                loading: thread_state.loading,
                initialized: thread_state.initialized,
                error: thread_state.error,
                has_acp_runtime,
                installed_runtime_count,
                has_projects,
                has_schedules,
                has_open_needs,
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
                    last_scroll_offset_y.replace(e.offset.y.0);
                    let dist = e.content_size.height.0 - e.offset.y.0 - e.size.height.0;
                    let near_bottom =
                        canban_types::next_chat_follow_state(follow.get_untracked(), dist, 48.);
                    if near_bottom {
                        pending_prepend_anchor.replace(None);
                    }
                    follow.set(near_bottom);
                    show_latest
                        .set(!near_bottom && e.content_size.height.0 > e.size.height.0 + 48.);
                    // Auto-load earlier history when scrolled near the top (suppressed on error so
                    // failed RPCs never spam retries; explicit button press retries).
                    if !near_bottom && e.offset.y.0 <= 120.0 {
                        let tid = ui.chats.selected_thread.get_untracked();
                        let can_auto_load = ui.chats.threads.with_untracked(|m| {
                            m.get(&tid).is_some_and(|st| {
                                st.has_more_before
                                    && !st.loading_older
                                    && st.error.is_empty()
                                    && !st.messages.is_empty()
                            })
                        });
                        if can_auto_load {
                            let prev_len = ui
                                .chats
                                .threads
                                .with_untracked(|m| m.get(&tid).map_or(0, |st| st.messages.len()));
                            pending_prepend_anchor
                                .replace(Some((last_layout_height.get(), prev_len)));
                            state::load_older_thread_messages(ui, tid);
                        }
                    }
                })
                .child(
                    view()
                        .w_full()
                        .on_layout(move |bounds: &Bounds<Points>| {
                            let next_h = bounds.size.height.0;
                            let prev_h = last_layout_height.get();
                            if (next_h - prev_h).abs() > 0.5 {
                                last_layout_height.replace(next_h);
                                if let Some((anchor_h, _)) = pending_prepend_anchor.get() {
                                    if next_h > anchor_h + 0.5 {
                                        pending_prepend_anchor.replace(None);
                                        let delta_h = next_h - anchor_h;
                                        let target_y =
                                            (last_scroll_offset_y.get() + delta_h).max(0.0);
                                        last_scroll_offset_y.replace(target_y);
                                        scroll_ref.scroll_to_offset(px(target_y), false);
                                    }
                                } else if follow.get_untracked() {
                                    scroll_ref.scroll_to_end(false);
                                }
                            }
                        })
                        .child(when(
                            move || show_load_earlier.get(),
                            move || {
                                centered_feed_wrapper(
                                    view()
                                        .w_full()
                                        .max_w(px(FEED_MAX_WIDTH))
                                        .px_6()
                                        .pt_3()
                                        .pb_0()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            compact_action(
                                                move || {
                                                    if loading_older_sig.get() {
                                                        "Loading earlier…"
                                                    } else {
                                                        "Load earlier"
                                                    }
                                                },
                                                Variant::Quiet,
                                                move |_| {
                                                    let tid =
                                                        ui.chats.selected_thread.get_untracked();
                                                    let prev_len =
                                                        ui.chats.threads.with_untracked(|m| {
                                                            m.get(&tid)
                                                                .map_or(0, |st| st.messages.len())
                                                        });
                                                    follow.set(false);
                                                    pending_prepend_anchor.replace(Some((
                                                        last_layout_height.get(),
                                                        prev_len,
                                                    )));
                                                    state::load_older_thread_messages(ui, tid);
                                                },
                                            )
                                            .disabled(move || loading_older_sig.get()),
                                        ),
                                )
                            },
                        ))
                        .child(dynamic(move || {
                            let f = feed.get();
                            let mut container = view()
                                .w_full()
                                .max_w(px(FEED_MAX_WIDTH))
                                .px_6()
                                .pt_4()
                                .pb_6()
                                .gap_0()
                                .min_w(px(0.));

                            if !f.error.is_empty() {
                                let retry_tid = f.thread_id.clone();
                                let archive_tid = f.thread_id.clone();
                                let mut banner = view()
                                    .w_full()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        view()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .child(notice(f.error.clone(), Tone::Attention)),
                                    )
                                    .child(compact_action(
                                        "Retry",
                                        Variant::Secondary,
                                        move |_| {
                                            state::load_thread_messages(
                                                ui,
                                                retry_tid.clone(),
                                                false,
                                            );
                                        },
                                    ));
                                if f.is_conversation {
                                    banner = banner.child(compact_action(
                                        "Archive",
                                        Variant::Quiet,
                                        move |_| {
                                            state::update_conversation(
                                                ui,
                                                archive_tid.clone(),
                                                None,
                                                Some(true),
                                                None,
                                                None,
                                            );
                                        },
                                    ));
                                }
                                container = container.child(banner);
                            }

                            if f.messages.is_empty() {
                                if f.loading && !f.initialized {
                                    container = container.child(
                                        view()
                                            .py_8()
                                            .items_center()
                                            .child(muted("Loading…").text_size(px(13.))),
                                    );
                                } else if !f.has_acp_runtime {
                                    container = container.child(onboarding_checklist(ui, &f));
                                } else {
                                    container = container.child(empty_thread_state(ui, &f));
                                }
                            } else {
                                let now_ms = ui.now_ms();
                                let mut last_user_text: Option<String> = None;
                                let mut prev_rendered: Option<&ChatMessage> = None;
                                for (msg_idx, msg) in f.messages.iter().enumerate() {
                                    if matches!(
                                        msg.sender_kind,
                                        ChatSenderKind::User | ChatSenderKind::External
                                    ) {
                                        let text = state::extract_message_copy_text(msg);
                                        if !text.trim().is_empty() {
                                            last_user_text = Some(text);
                                        }
                                    }
                                    let has_subsequent_user_turn =
                                        f.messages[msg_idx + 1..].iter().any(|m| {
                                            matches!(
                                                m.sender_kind,
                                                ChatSenderKind::User | ChatSenderKind::External
                                            )
                                        });
                                    let has_visible_content = message_has_visible_content(msg);

                                    // 4-Tier Steer / Stop / Interrupted Rule:
                                    // Case 1: Superseded Interrupted with ZERO visible content -> skip ghost row.
                                    if msg.status == ChatMessageStatus::Interrupted
                                        && msg.sender_kind != ChatSenderKind::User
                                        && has_subsequent_user_turn
                                        && !has_visible_content
                                    {
                                        continue;
                                    }

                                    let (retry_prompt, can_continue, pin_actions) = if f.bot_enabled
                                    {
                                        match msg.status {
                                            ChatMessageStatus::Interrupted
                                                if msg.sender_kind != ChatSenderKind::User =>
                                            {
                                                if has_subsequent_user_turn {
                                                    // Case 2: Superseded Interrupted with partial content -> no Retry/Continue.
                                                    (None, false, false)
                                                } else if has_visible_content {
                                                    // Case 3a: Latest Interrupted with content -> Continue only.
                                                    (None, true, true)
                                                } else {
                                                    // Case 3b: Latest Interrupted without content -> Retry only.
                                                    let rp = last_user_text
                                                        .clone()
                                                        .filter(|t| !t.trim().is_empty());
                                                    let has_rp = rp.is_some();
                                                    (rp, false, has_rp)
                                                }
                                            }
                                            ChatMessageStatus::Failed => {
                                                // Case 4: Failed -> pin Retry ONLY when latest (!has_subsequent_user_turn).
                                                let rp = if msg.sender_kind == ChatSenderKind::User
                                                {
                                                    Some(state::extract_message_copy_text(msg))
                                                } else {
                                                    last_user_text.clone()
                                                }
                                                .filter(|t| !t.trim().is_empty());
                                                let pin = rp.is_some() && !has_subsequent_user_turn;
                                                (rp, false, pin)
                                            }
                                            ChatMessageStatus::Interrupted => {
                                                let rp =
                                                    Some(state::extract_message_copy_text(msg))
                                                        .filter(|t| !t.trim().is_empty());
                                                let pin = rp.is_some() && !has_subsequent_user_turn;
                                                (rp, false, pin)
                                            }
                                            _ => (None, false, false),
                                        }
                                    } else {
                                        (None, false, false)
                                    };

                                    let layout = super::presenters::MessageLayoutFlags {
                                        is_first: prev_rendered.is_none(),
                                        grouped: prev_rendered
                                            .is_some_and(|prev| is_grouped_with_prev(prev, msg)),
                                        is_new_turn: prev_rendered.is_some_and(|prev| {
                                            prev.sender_kind != ChatSenderKind::User
                                                && msg.sender_kind == ChatSenderKind::User
                                        }),
                                    };
                                    prev_rendered = Some(msg);
                                    let ctx = MessageThreadContext {
                                        thread_id: &f.thread_id,
                                        thread_bot_id: f.bot_id.as_deref(),
                                        task_card_id: f.task_card_id.as_deref(),
                                        bot_names: &f.bot_names,
                                        main_name: &f.main_name,
                                        pending_actions: &f.pending_actions,
                                        now_ms,
                                    };
                                    let retry = MessageRetryControls {
                                        retry_prompt,
                                        can_continue,
                                        always_show_retry: pin_actions,
                                    };
                                    container = container.child(render_message(
                                        ui,
                                        &ctx,
                                        msg.clone(),
                                        retry,
                                        layout,
                                    ));
                                }
                            }

                            centered_feed_wrapper(container).into_element()
                        }))
                        .child(when(
                            move || is_streaming.get(),
                            move || {
                                centered_feed_wrapper(
                                    view()
                                        .w_full()
                                        .max_w(px(FEED_MAX_WIDTH))
                                        .px_6()
                                        .pb_6()
                                        .min_w(px(0.))
                                        .child(streaming_indicator_footer(ui, streaming_state)),
                                )
                            },
                        )),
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
                                pending_prepend_anchor.replace(None);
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
    let acp_ok = f.has_acp_runtime;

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
                    ),
            )
            .child(checklist_row(
                acp_ok,
                "Agent Runtime",
                if acp_ok {
                    format!("{} installed", f.installed_runtime_count.max(1))
                } else {
                    "None detected".to_owned()
                },
                "Agent Runtimes",
                if acp_ok {
                    Variant::Quiet
                } else {
                    Variant::Primary
                },
                move || ui.open_settings_section("agents"),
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
    let mut root = view().w_full().py_8().items_center().gap_2().child(
        label(f.bot_display_name.clone())
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(16.)),
    );
    if !f.empty_meta.is_empty() {
        root = root.child(muted(f.empty_meta.clone()).text_size(px(12.)));
    }

    if let Some(cid) = f.task_card_id.clone() {
        let chips = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                compact_action("Inspect diff", Variant::Secondary, move |_| {
                    state::send_text_prompt(
                        ui,
                        "Inspect the current diff and summarize changes".to_owned(),
                    );
                })
                .disabled(!f.bot_enabled),
            )
            .child(
                compact_action("Run checks", Variant::Secondary, move |_| {
                    state::send_text_prompt(ui, "Run checks and tests for this task".to_owned());
                })
                .disabled(!f.bot_enabled),
            )
            .child(compact_action("Open Task ↗", Variant::Quiet, move |_| {
                ui.focused_pane().open_card(cid.clone());
            }));
        return root.child(view().pt_1().child(chips));
    }

    if f.is_main {
        let mut chips = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap_2();
        if f.has_projects || f.has_schedules || f.has_open_needs {
            chips = chips.child(
                compact_action("Daily briefing", Variant::Secondary, move |_| {
                    state::send_text_prompt(ui, "Daily briefing".to_owned());
                })
                .disabled(!f.bot_enabled),
            );
            if f.has_schedules {
                chips = chips.child(
                    compact_action("Check schedules", Variant::Secondary, move |_| {
                        state::send_text_prompt(ui, "Check schedules".to_owned());
                    })
                    .disabled(!f.bot_enabled),
                );
            }
            if f.has_open_needs {
                chips = chips.child(
                    compact_action("Open needs", Variant::Secondary, move |_| {
                        state::send_text_prompt(ui, "Show open needs".to_owned());
                    })
                    .disabled(!f.bot_enabled),
                );
            }
        } else {
            chips = chips
                .child(
                    compact_action("Create a schedule", Variant::Secondary, move |_| {
                        state::send_text_prompt(ui, "Help me create a daily schedule".to_owned());
                    })
                    .disabled(!f.bot_enabled),
                )
                .child(
                    compact_action(
                        move || {
                            if state::is_creating_conversation(ui, GLOBAL_PROJECT_ID) {
                                "Creating…"
                            } else {
                                "+ New conversation"
                            }
                        },
                        Variant::Secondary,
                        move |_| {
                            state::create_conversation(ui, GLOBAL_PROJECT_ID.to_owned());
                        },
                    )
                    .disabled(move || state::is_creating_conversation(ui, GLOBAL_PROJECT_ID)),
                );
        }
        return root.child(view().pt_1().child(chips));
    }

    root
}

fn message_has_visible_content(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|part| match part {
        ChatContentPart::Text { text } => !text.trim().is_empty(),
        ChatContentPart::Thinking { text } => !text.trim().is_empty(),
        ChatContentPart::Plan { steps } => !steps.is_empty(),
        ChatContentPart::ToolCall { .. }
        | ChatContentPart::Subagent { .. }
        | ChatContentPart::SwarmAnchor { .. }
        | ChatContentPart::ActionCard(_)
        | ChatContentPart::Image { .. }
        | ChatContentPart::RichEmbed(_)
        | ChatContentPart::DiffSummary { .. } => true,
    })
}

pub(super) fn is_grouped_with_prev(prev: &ChatMessage, curr: &ChatMessage) -> bool {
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

pub(super) fn chat_rich_reader_pub(ui: Ui, thread_id: &str, body: &str) -> View {
    chat_rich_reader(ui, thread_id, body)
}

#[derive(Clone, Copy)]
struct MessageThreadContext<'a> {
    thread_id: &'a str,
    thread_bot_id: Option<&'a str>,
    task_card_id: Option<&'a str>,
    bot_names: &'a BTreeMap<String, String>,
    main_name: &'a str,
    pending_actions: &'a [PendingAction],
    now_ms: u64,
}

#[derive(Default)]
struct MessageRetryControls {
    retry_prompt: Option<String>,
    can_continue: bool,
    always_show_retry: bool,
}

pub(super) fn render_transcript_message(
    ui: Ui,
    thread_id: &str,
    msg: ChatMessage,
    now_ms: u64,
    layout: super::presenters::MessageLayoutFlags,
) -> AnyElement {
    let empty_bots = BTreeMap::new();
    let bot_id = (msg.sender_kind == ChatSenderKind::Bot).then(|| msg.sender_id.clone());
    let ctx = MessageThreadContext {
        thread_id,
        thread_bot_id: bot_id.as_deref(),
        task_card_id: None,
        bot_names: &empty_bots,
        main_name: "",
        pending_actions: &[],
        now_ms,
    };
    render_message(ui, &ctx, msg, MessageRetryControls::default(), layout).into_element()
}

fn chat_rich_reader(ui: Ui, thread_id: &str, body: &str) -> View {
    let tid = thread_id.to_owned();
    canban_ui_kit::markdown::rich_reader_with_handlers(
        body,
        move || {
            ui.notify("Copied");
        },
        move |href| crate::links::open_chat_link(ui, &tid, href),
        move |src, theme| ui.render_mermaid_cached(src, theme),
        Some(crate::links::mermaid_expand_handler(ui)),
    )
}

fn render_message(
    ui: Ui,
    ctx: &MessageThreadContext<'_>,
    msg: ChatMessage,
    retry: MessageRetryControls,
    layout: super::presenters::MessageLayoutFlags,
) -> impl IntoElement {
    let MessageThreadContext {
        thread_id,
        thread_bot_id,
        task_card_id: _,
        bot_names,
        main_name,
        pending_actions,
        now_ms,
    } = *ctx;
    let MessageRetryControls {
        retry_prompt,
        can_continue,
        always_show_retry,
    } = retry;
    let super::presenters::MessageLayoutFlags {
        is_first,
        grouped,
        is_new_turn,
    } = layout;
    let is_user = msg.sender_kind == ChatSenderKind::User;
    let sender_label = super::presenters::resolve_message_sender_label(&msg, bot_names, main_name);

    let timestamp = state::format_message_timestamp(msg.created_at, now_ms);
    let copy_text = state::extract_message_copy_text(&msg);

    let hovered = signal(false);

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
    if can_continue {
        right_actions =
            right_actions.child(compact_action("Continue", Variant::Primary, move |_| {
                state::send_text_prompt(ui, "Continue.".to_owned());
            }));
    }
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
                drop(set_clipboard_text(&copy_text));
                ui.notify("Copied");
            },
        ));
    }

    let mut body_parts = view().gap_2().min_w(px(0.));
    let mut has_body_children = false;
    let mut idx = 0usize;
    while idx < msg.parts.len() {
        if state::is_tool_activity_part(&msg.parts[idx]) {
            let start = idx;
            while idx < msg.parts.len() && state::is_tool_activity_part(&msg.parts[idx]) {
                idx += 1;
            }
            let slice = &msg.parts[start..idx];
            if slice
                .iter()
                .any(|p| matches!(p, ChatContentPart::ToolCall { .. }))
            {
                let msg_is_streaming = msg.status == ChatMessageStatus::Streaming;
                let trailing_in_streaming_msg = msg_is_streaming && idx == msg.parts.len();
                let active_started_at = if msg_is_streaming { msg.created_at } else { 0 };
                body_parts = body_parts.child(render_tool_call_group(
                    ui,
                    &msg.id,
                    start,
                    slice,
                    active_started_at,
                    msg_is_streaming,
                    trailing_in_streaming_msg,
                ));
                has_body_children = true;
            } else {
                for (offset, part) in slice.iter().enumerate() {
                    if matches!(
                        part,
                        ChatContentPart::Text { text } | ChatContentPart::Thinking { text }
                            if text.trim().is_empty()
                    ) {
                        continue;
                    }
                    let part_idx = start + offset;
                    let part_key = format!("{}:{part_idx}", msg.id);
                    body_parts = body_parts
                        .child(render_part(ui, ctx, &msg.id, &part_key, part, &timestamp));
                    has_body_children = true;
                }
            }
        } else if matches!(msg.parts[idx], ChatContentPart::Subagent { .. }) {
            let start = idx;
            while idx < msg.parts.len()
                && matches!(msg.parts[idx], ChatContentPart::Subagent { .. })
            {
                idx += 1;
            }
            let subagent_ctx = super::presenters::SubagentRenderContext {
                ui,
                thread_id,
                msg_id: &msg.id,
                pending_actions,
                expanded_keys: ui.chats.expanded_tools,
            };
            body_parts = body_parts.child(super::orchestration::render_subagent_group(
                subagent_ctx,
                start,
                &msg.parts[start..idx],
                msg.status == ChatMessageStatus::Streaming,
            ));
            has_body_children = true;
        } else if matches!(&msg.parts[idx], ChatContentPart::Plan { steps } if steps.is_empty()) {
            idx += 1;
        } else {
            let part_key = format!("{}:{idx}", msg.id);
            body_parts = body_parts.child(render_part(
                ui,
                ctx,
                &msg.id,
                &part_key,
                &msg.parts[idx],
                &timestamp,
            ));
            has_body_children = true;
            idx += 1;
        }
    }

    let mut row = view()
        .relative()
        .w_full()
        .min_w(px(0.))
        .gap_1p5()
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false));

    row = if is_first {
        row.pt_0()
    } else if grouped {
        row.pt_1p5()
    } else if is_new_turn {
        row.pt_6()
    } else {
        row.pt_3p5()
    };

    if super::parts::is_workflow_task_start_message(&msg) {
        return row.child(render_collapsible_system_brief(
            ui, &msg, &timestamp, bot_names,
        ));
    }

    if msg.sender_kind == ChatSenderKind::System
        && msg.parts.len() == 1
        && let ChatContentPart::Text { text: notice } = &msg.parts[0]
    {
        return row.child(
            view()
                .w_full()
                .min_w(px(0.))
                .py_1()
                .flex_row()
                .items_center()
                .gap_3()
                .child(view().flex_1().min_w(px(12.)).h(px(1.)).bg(BORDER))
                .child(
                    muted(notice.clone())
                        .text_size(px(11.5))
                        .min_w(px(0.))
                        .max_w(Percentage(0.85))
                        .truncate(),
                )
                .child(view().flex_1().min_w(px(12.)).h(px(1.)).bg(BORDER)),
        );
    }

    if is_user {
        let is_optimistic = msg.id.starts_with("optimistic:");
        let is_offline_queued = state::is_message_offline_queued(ui, &msg.thread_id, &msg);
        let is_pending_bubble = is_optimistic || is_offline_queued;
        let mut bubble = view()
            .max_w(Percentage(0.78))
            .min_w(px(0.))
            .bg(SELECTED)
            .rounded(px(RADIUS))
            .px_3p5()
            .py_2p5()
            .child(body_parts);
        if is_pending_bubble {
            bubble = bubble.opacity(0.75);
        }

        let inline_meta = is_pending_bubble || always_show_retry;
        let mut hover_meta = view()
            .flex_row()
            .items_center()
            .justify_end()
            .gap_1p5()
            .opacity(move || {
                if inline_meta || hovered.get() {
                    1.0_f32
                } else {
                    0.0_f32
                }
            })
            .pointer_events(move || {
                if inline_meta || hovered.get() {
                    PointerEvents::Auto
                } else {
                    PointerEvents::None
                }
            });
        if !inline_meta {
            hover_meta = hover_meta
                .absolute()
                .top(px(2.))
                .right_0()
                .bg(BACKGROUND)
                .rounded(px(RADIUS_MD))
                .px_1p5()
                .py_0p5()
                .z_index(10);
        }
        if is_offline_queued {
            hover_meta = hover_meta.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(status_dot(ATTENTION))
                    .child(muted("Queued").text_size(px(11.)).text_color(ATTENTION)),
            );
        } else if is_optimistic {
            hover_meta = hover_meta.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(live_dot(MUTED))
                    .child(muted("Sending…").text_size(px(11.))),
            );
        } else if !timestamp.is_empty() {
            hover_meta = hover_meta.child(muted(timestamp).tabular_nums().text_size(px(11.)));
        }
        hover_meta = hover_meta.child(right_actions);

        row.child(
            view()
                .w_full()
                .min_w(px(0.))
                .flex_row()
                .justify_end()
                .child(bubble),
        )
        .child(hover_meta)
    } else {
        let is_external =
            msg.sender_kind == ChatSenderKind::External || msg.external_sender.is_some();
        let source_tag: Option<String> = if is_external {
            Some(
                msg.external_sender
                    .as_ref()
                    .map(|m| m.display_name.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(sender_label),
            )
        } else {
            match msg.sender_kind {
                ChatSenderKind::System => Some("System".to_owned()),
                ChatSenderKind::Bot => {
                    let msg_bare = state::strip_host_prefix(&msg.sender_id);
                    let thread_bare = thread_bot_id.map(state::strip_host_prefix);
                    if thread_bare.is_some_and(|tb| tb != msg_bare) {
                        Some(format!("From {sender_label}"))
                    } else if thread_bare.is_none() && !grouped {
                        Some(sender_label)
                    } else {
                        None
                    }
                }
                ChatSenderKind::Agent
                    if thread_bot_id.is_none() && !grouped && msg.sender_id != "agent" =>
                {
                    Some(sender_label)
                }
                _ => None,
            }
        };

        let status_el: Option<AnyElement> = match msg.status {
            ChatMessageStatus::Streaming => None,
            ChatMessageStatus::Interrupted => Some(status("Stopped", Tone::Neutral).into_element()),
            ChatMessageStatus::Failed => Some(status("Failed", Tone::Danger).into_element()),
            ChatMessageStatus::Completed => None,
        };

        if source_tag.is_some() || is_external || status_el.is_some() {
            let mut left_meta = view().flex_row().items_center().gap_1p5();
            if let Some(tag) = source_tag {
                left_meta = left_meta.child(
                    muted(tag)
                        .font_weight(FontWeight::MEDIUM)
                        .text_size(px(11.5))
                        .text_color(if is_external { TEXT } else { MUTED }),
                );
            }
            if is_external {
                left_meta = left_meta.child(status("External", Tone::Neutral));
            }
            if let Some(el) = status_el {
                left_meta = left_meta.child(el);
            }
            row = row.child(left_meta);
        }

        let mut hover_meta = view()
            .flex_row()
            .items_center()
            .gap_1p5()
            .opacity(move || {
                if always_show_retry || hovered.get() {
                    1.0_f32
                } else {
                    0.0_f32
                }
            })
            .pointer_events(move || {
                if always_show_retry || hovered.get() {
                    PointerEvents::Auto
                } else {
                    PointerEvents::None
                }
            });
        if !always_show_retry {
            hover_meta = hover_meta
                .absolute()
                .top(px(2.))
                .right_0()
                .bg(BACKGROUND)
                .rounded(px(RADIUS_MD))
                .px_1p5()
                .py_0p5()
                .z_index(10);
        }
        hover_meta = hover_meta.child(right_actions);
        if !timestamp.is_empty() {
            hover_meta = hover_meta.child(muted(timestamp).tabular_nums().text_size(px(11.)));
        }

        row.children(has_body_children.then_some(body_parts))
            .child(hover_meta)
    }
}

fn render_collapsible_system_brief(
    ui: Ui,
    msg: &ChatMessage,
    timestamp: &str,
    bot_names: &BTreeMap<String, String>,
) -> View {
    let vm = super::parts::build_workflow_brief_vm(ui, msg, timestamp, bot_names);
    render_task_brief_block(
        ui,
        vm.expand_key,
        vm.header_meta,
        vm.summary_line,
        vm.raw_prompt,
    )
}

fn render_task_brief_block(
    ui: Ui,
    expand_key: String,
    header_meta: String,
    summary_line: String,
    raw_prompt: String,
) -> View {
    let toggle_key = expand_key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&expand_key)));
    super::parts::render_task_brief_block(
        super::parts::ChatDensity::Desktop,
        header_meta,
        summary_line,
        raw_prompt,
        expanded,
        move || state::toggle_tool_expanded(ui, toggle_key.clone()),
    )
}

use super::parts::{OutcomeReportData, outcome_data_from_embed, outcome_data_from_tool_call};

fn render_outcome_report(
    ui: Ui,
    thread_id: &str,
    data: OutcomeReportData,
    timestamp: &str,
) -> View {
    let tid = thread_id.to_owned();
    super::parts::render_outcome_report(
        super::parts::ChatDensity::Desktop,
        data,
        timestamp,
        move |summary| chat_rich_reader(ui, &tid, summary).into_element(),
        move |cid_open| {
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(compact_action("Diff", Variant::Quiet, move |_| {
                    crate::files::sidebar::open_tab(ui, WorkbenchTab::Diff);
                }))
                .child(compact_action("Task ↗", Variant::Quiet, move |_| {
                    crate::files::sidebar::open_task(ui, cid_open.clone());
                }))
                .into_element()
        },
    )
}

fn render_tool_call_group(
    ui: Ui,
    msg_id: &str,
    start_idx: usize,
    parts: &[ChatContentPart],
    active_started_at: u64,
    msg_is_streaming: bool,
    trailing_in_streaming_msg: bool,
) -> AnyElement {
    let group = super::parts::prepare_tool_group(
        msg_id,
        "tool-group",
        start_idx,
        parts,
        msg_is_streaming,
        trailing_in_streaming_msg,
    );
    let group_key = group.group_key;
    let toggle_key = group_key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&group_key)));

    let is_running = group.summary.is_active;
    let show_failed_style = group.summary.last_tool_failed;
    let summary_label = group.summary.label;
    let owned_parts = group.owned_parts;
    let msg_id_owned = msg_id.to_owned();

    let mut summary_btn = press_target()
        .self_start()
        .max_w(Percentage(1.0))
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1p5()
        .rounded(px(RADIUS_SM))
        .hover(|s| s.bg(INSET))
        .tooltip(hint_tooltip(summary_label.clone()).placement(Placement::Top))
        .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()))
        .child(super::parts::render_tool_group_status_indicator(
            super::parts::ChatDensity::Desktop,
            is_running,
            show_failed_style,
        ));

    summary_btn = summary_btn.child(
        label(summary_label)
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if is_running { TEXT } else { MUTED })
            .flex_1()
            .min_w(px(0.))
            .truncate(),
    );
    if is_running && active_started_at > 0 {
        let elapsed_text = signal(state::format_elapsed_streaming(
            active_started_at,
            ui.now_ms(),
        ));
        let elapsed_timer = set_interval(Duration::from_millis(200), move || {
            let next = state::format_elapsed_streaming(active_started_at, ui.now_ms());
            let _ = elapsed_text.try_set(next);
        });
        cleanup(move || drop(elapsed_timer));
        summary_btn = summary_btn.child(
            text(move || elapsed_text.get())
                .font_family(MONO_FONT)
                .tabular_nums()
                .text_size(px(11.))
                .text_color(MUTED)
                .opacity(0.75)
                .flex_shrink_0(),
        );
    }
    summary_btn = summary_btn.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );

    view()
        .w_full()
        .max_w(Percentage(1.0))
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1()
        .child(summary_btn)
        .child(when(
            move || expanded.get(),
            move || {
                if owned_parts.len() == 1
                    && matches!(owned_parts[0].1, ChatContentPart::ToolCall { .. })
                {
                    let (_, part) = &owned_parts[0];
                    view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .pl_2p5()
                        .border_l(px(1.))
                        .border_color(if is_running {
                            ACCENT
                        } else if show_failed_style {
                            DANGER
                        } else {
                            BORDER
                        })
                        .child(render_single_tool_details(part, msg_is_streaming))
                        .into_element()
                } else {
                    let mut list = view()
                        .w_full()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .gap_1()
                        .pt_0p5()
                        .pl_2p5()
                        .border_l(px(1.))
                        .border_color(if is_running {
                            ACCENT
                        } else if show_failed_style {
                            DANGER
                        } else {
                            BORDER
                        });
                    for (part_idx, part) in &owned_parts {
                        let key = format!("{msg_id_owned}:{part_idx}");
                        match part {
                            ChatContentPart::ToolCall { .. } => {
                                list = list.child(render_single_tool_row(
                                    ui,
                                    &key,
                                    part,
                                    msg_is_streaming,
                                ));
                            }
                            ChatContentPart::Thinking { text: thought } => {
                                let non_empty_lines: Vec<&str> = thought
                                    .lines()
                                    .map(str::trim)
                                    .filter(|l| !l.is_empty())
                                    .collect();
                                let first_line = non_empty_lines.first().copied().unwrap_or("");
                                let has_more_lines = non_empty_lines.len() > 1;
                                let truncated = first_line.chars().count() > 100;
                                let snippet = if truncated {
                                    let head: String = first_line.chars().take(100).collect();
                                    format!("{head}…")
                                } else if has_more_lines {
                                    format!("{first_line}…")
                                } else {
                                    first_line.to_owned()
                                };
                                let thought_key = format!("{key}:thought");
                                let thought_toggle = thought_key.clone();
                                let thought_open = computed(move || {
                                    ui.chats.expanded_tools.with(|s| s.contains(&thought_key))
                                });
                                let full_thought = thought.trim().to_owned();
                                list = list.child(
                                    view()
                                        .gap_1()
                                        .child(
                                            press_target()
                                                .flex_row()
                                                .items_center()
                                                .gap_1p5()
                                                .py_0p5()
                                                .px_1()
                                                .rounded(px(RADIUS_SM))
                                                .hover(|s| s.bg(INSET))
                                                .on_press(move || {
                                                    state::toggle_tool_expanded(
                                                        ui,
                                                        thought_toggle.clone(),
                                                    );
                                                })
                                                .child(
                                                    muted(move || {
                                                        if thought_open.get() {
                                                            "▾"
                                                        } else {
                                                            "▸"
                                                        }
                                                    })
                                                    .text_size(px(11.))
                                                    .flex_shrink_0(),
                                                )
                                                .child(
                                                    muted("Thought")
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    muted(snippet)
                                                        .text_size(px(11.5))
                                                        .truncate()
                                                        .min_w(px(0.))
                                                        .flex_1(),
                                                ),
                                        )
                                        .child(when(
                                            move || thought_open.get(),
                                            move || {
                                                view().pl_4().pb_1().child(
                                                    label(full_thought.clone())
                                                        .text_size(px(11.5))
                                                        .text_color(MUTED)
                                                        .select_text(),
                                                )
                                            },
                                        )),
                                );
                            }
                            _ => {}
                        }
                    }
                    list.into_element()
                }
            },
        ))
        .into_element()
}

fn format_tool_status(raw: &str) -> (&'static str, Tone) {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "running" | "in_progress" | "pending" | "started" => ("Running", Tone::Info),
        "completed" | "ok" | "done" | "succeeded" => ("Completed", Tone::Success),
        "failed" | "error" => ("Failed", Tone::Danger),
        "cancelled" | "canceled" => ("Cancelled", Tone::Neutral),
        "interrupted" | "stopped" => ("Interrupted", Tone::Neutral),
        _ => ("Running", Tone::Info),
    }
}

fn extract_tool_inline_summary(arguments: &serde_json::Value) -> Option<String> {
    let obj = arguments.as_object()?;
    for target in [
        "toolsummary",
        "commandline",
        "command",
        "cmd",
        "path",
        "file_path",
        "filepath",
        "targetfile",
        "pattern",
        "query",
        "searchpath",
        "searchdirectory",
        "url",
        "detail",
    ] {
        if let Some(val) = obj
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(target))
            .and_then(|(_, v)| v.as_str())
        {
            let norm = super::parts::normalize_inline_text(val);
            if !norm.is_empty() {
                if norm.chars().count() > 80 {
                    let head: String = norm.chars().take(79).collect();
                    return Some(format!("{head}…"));
                }
                return Some(norm);
            }
        }
    }
    None
}

fn render_tool_status_glyph(raw: &str) -> AnyElement {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "running" | "in_progress" | "pending" | "started" => {
            live_dot(ACCENT).flex_shrink_0().into_element()
        }
        "completed" | "ok" | "done" | "succeeded" => text("✓")
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(SUCCESS)
            .opacity(0.85)
            .flex_shrink_0()
            .into_element(),
        "failed" | "error" => text("×")
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(DANGER)
            .flex_shrink_0()
            .into_element(),
        _ => text("—")
            .text_size(px(11.5))
            .text_color(MUTED)
            .flex_shrink_0()
            .into_element(),
    }
}

fn render_tool_mono_well(content: String, color: ThemeColor) -> View {
    view()
        .w_full()
        .min_w(px(0.))
        .rounded(px(RADIUS_MD))
        .bg(CODE_BG)
        .overflow_hidden()
        .child(
            scroll().w_full().max_h(px(220.)).child(
                view().w_full().px_2p5().py_2().child(
                    label(content)
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(color)
                        .select_text(),
                ),
            ),
        )
}

fn render_single_tool_details(part: &ChatContentPart, msg_is_streaming: bool) -> View {
    let ChatContentPart::ToolCall {
        name,
        arguments,
        status,
        output,
        error,
        ..
    } = part
    else {
        return view();
    };
    let effective_status = state::effective_tool_call_status(status, msg_is_streaming);
    let tool_name = super::parts::normalize_inline_text(name);
    let display_name = if tool_name.is_empty() {
        "tool".to_owned()
    } else {
        crate::tool_display::format_tool_display_name(&tool_name)
    };
    let inline_summary =
        extract_tool_inline_summary(arguments).filter(|s| !display_name.contains(s.as_str()));
    let args_text = state::format_json_compact(arguments);
    let out_text = output
        .as_ref()
        .map(state::format_json_compact)
        .unwrap_or_default();
    let err_text = error.clone().unwrap_or_default();
    let (status_text, tone) = format_tool_status(effective_status);
    let mut name_group = view()
        .flex_1()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5();
    if let Some(summary) = inline_summary {
        name_group = name_group
            .child(
                label(display_name)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .max_w(Percentage(0.55))
                    .min_w(px(0.))
                    .truncate(),
            )
            .child(
                muted(summary)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .flex_1()
                    .min_w(px(0.))
                    .truncate(),
            );
    } else {
        name_group = name_group.child(
            label(display_name)
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        );
    }
    let header = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .child(render_tool_status_glyph(effective_status))
        .child(name_group)
        .child(
            view()
                .flex_shrink_0()
                .child(canban_ui_kit::status(status_text, tone)),
        );
    let mut details = view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .gap_1p5()
        .pt_1()
        .pl_2()
        .child(header);
    if !args_text.is_empty() {
        details = details
            .child(muted("Arguments").text_size(px(11.)))
            .child(render_tool_mono_well(args_text, TEXT));
    }
    if !out_text.is_empty() {
        details = details
            .child(muted("Output").text_size(px(11.)))
            .child(render_tool_mono_well(out_text, TEXT));
    }
    if !err_text.is_empty() {
        details = details.child(render_tool_mono_well(err_text, DANGER));
    }
    details
}

fn render_single_tool_row(
    ui: Ui,
    part_key: &str,
    part: &ChatContentPart,
    msg_is_streaming: bool,
) -> AnyElement {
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
    let effective_status = state::effective_tool_call_status(status, msg_is_streaming);
    let args_text = state::format_json_compact(arguments);
    let out_text = output
        .as_ref()
        .map(state::format_json_compact)
        .unwrap_or_default();
    let err_text = error.clone().unwrap_or_default();
    let (status_label, _) = format_tool_status(effective_status);
    let raw_tool_name = super::parts::normalize_inline_text(name);
    let tool_name = if raw_tool_name.is_empty() {
        "tool".to_owned()
    } else {
        crate::tool_display::format_tool_display_name(&raw_tool_name)
    };
    let inline_summary =
        extract_tool_inline_summary(arguments).filter(|s| !tool_name.contains(s.as_str()));
    let tooltip_text = match &inline_summary {
        Some(s) => format!("{tool_name} · {s} ({status_label})"),
        None => format!("{tool_name} ({status_label})"),
    };
    let mut header_btn = press_target()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .flex_row()
        .items_center()
        .gap_1p5()
        .py_0p5()
        .px_1()
        .rounded(px(RADIUS_SM))
        .hover(|s| s.bg(INSET))
        .tooltip(hint_tooltip(tooltip_text).placement(Placement::Top))
        .on_press(move || state::toggle_tool_expanded(ui, toggle_key.clone()))
        .child(render_tool_status_glyph(effective_status));
    if let Some(summary) = inline_summary {
        header_btn = header_btn
            .child(
                label(tool_name)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .max_w(Percentage(0.55))
                    .min_w(px(0.))
                    .truncate(),
            )
            .child(
                muted(summary)
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .flex_1()
                    .min_w(px(0.))
                    .truncate(),
            );
    } else {
        header_btn = header_btn.child(
            label(tool_name)
                .font_family(MONO_FONT)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        );
    }
    header_btn = header_btn.child(
        muted(move || if expanded.get() { "▾" } else { "▸" })
            .text_size(px(11.))
            .flex_shrink_0(),
    );
    view()
        .w_full()
        .min_w(px(0.))
        .overflow_hidden()
        .py_0p5()
        .gap_1()
        .child(header_btn)
        .child(when(
            move || expanded.get(),
            move || {
                let mut details = view()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .gap_1p5()
                    .pt_1()
                    .pl_3();
                if !args_text.is_empty() {
                    details = details
                        .child(muted("Arguments").text_size(px(11.)))
                        .child(render_tool_mono_well(args_text.clone(), TEXT));
                }
                if !out_text.is_empty() {
                    details = details
                        .child(muted("Output").text_size(px(11.)))
                        .child(render_tool_mono_well(out_text.clone(), TEXT));
                }
                if !err_text.is_empty() {
                    details = details.child(render_tool_mono_well(err_text.clone(), DANGER));
                }
                details
            },
        ))
        .into_element()
}

pub(crate) fn render_image_preview(
    ui: Ui,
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
    let uri = crate::image_preview::data_uri(&preview.mime_type, &preview.data_base64);
    let caption = preview.display_name();
    let dims = preview.resolved_dimensions();
    let (box_w, box_h) = crate::image_preview::fit_image_box(dims, 360.0, 240.0, 240.0, 160.0);
    let preview_for_open = preview;
    view()
        .self_start()
        .gap_1()
        .py_1()
        .child(
            press_target()
                .self_start()
                .accessibility_label(Some(SharedString::from(format!("Preview {caption}"))))
                .rounded(px(RADIUS_MD))
                .overflow_hidden()
                .bg(INSET)
                .cursor(Cursor::Pointer)
                .active(|s| s.opacity(0.85))
                .on_press(move |_: &()| {
                    let _ = ui
                        .overlays
                        .image_preview
                        .try_set(Some(preview_for_open.clone()));
                })
                .child(
                    image(uri)
                        .w(px(box_w))
                        .h(px(box_h))
                        .object_fit(nsh_core::ResizeMode::Contain),
                ),
        )
        .child(muted(caption).text_size(px(11.)))
}

fn render_diff_summary(
    ui: Ui,
    part_key: &str,
    data: super::parts::DiffSummaryData<'_>,
) -> AnyElement {
    let expand_key = format!("{part_key}:diff");
    let show_all_key = format!("{part_key}:diff:all");
    let toggle_expand_key = expand_key.clone();
    let toggle_all_key = show_all_key.clone();
    let expanded = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&expand_key)));
    let show_all = computed(move || ui.chats.expanded_tools.with(|s| s.contains(&show_all_key)));

    super::parts::render_diff_summary(
        super::parts::ChatDensity::Desktop,
        data,
        super::parts::DiffSummaryInteraction {
            expanded,
            show_all,
            on_toggle_expand: std::rc::Rc::new(move || {
                state::toggle_tool_expanded(ui, toggle_expand_key.clone())
            }),
            on_toggle_show_all: std::rc::Rc::new(move || {
                state::toggle_tool_expanded(ui, toggle_all_key.clone())
            }),
            on_open_diff: Some(std::rc::Rc::new(move || {
                crate::files::sidebar::open_tab(ui, WorkbenchTab::Diff);
            })),
            on_open_file: std::rc::Rc::new(move |path| {
                crate::files::sidebar::open_diff_file(ui, path);
            }),
        },
    )
}

fn render_part(
    ui: Ui,
    ctx: &MessageThreadContext<'_>,
    msg_id: &str,
    part_key: &str,
    part: &ChatContentPart,
    timestamp: &str,
) -> AnyElement {
    let thread_id = ctx.thread_id;
    let pending_actions = ctx.pending_actions;
    let task_card_id = ctx.task_card_id;
    match part {
        ChatContentPart::Text { text } => view()
            .min_w(px(0.))
            .gap_1()
            .child(chat_rich_reader(ui, thread_id, text))
            .into_element(),
        ChatContentPart::Image {
            name,
            mime_type,
            data_base64,
            width,
            height,
        } => render_image_preview(ui, name, mime_type, data_base64, *width, *height).into_element(),
        ChatContentPart::Thinking { text } => {
            if text.trim().is_empty() {
                return view().into_element();
            }
            let key = part_key.to_owned();
            let toggle_key = key.clone();
            let text_body = text.clone();
            let expanded = computed(move || {
                ui.chats
                    .actions_and_folds
                    .expanded_thinking
                    .with(|s| s.contains(&key))
            });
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
            if steps.is_empty() {
                return view().into_element();
            }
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
            name,
            arguments,
            status,
            output,
            error,
            ..
        } => {
            if state::is_outcome_report_tool(name) {
                let data = outcome_data_from_tool_call(
                    arguments,
                    status,
                    output.as_ref(),
                    error.as_deref(),
                    task_card_id,
                );
                render_outcome_report(ui, thread_id, data, timestamp).into_element()
            } else {
                render_single_tool_row(ui, part_key, part, false)
            }
        }
        ChatContentPart::Subagent { .. } => super::orchestration::render_single_subagent_row(
            super::presenters::SubagentRenderContext {
                ui,
                thread_id,
                msg_id,
                pending_actions,
                expanded_keys: ui.chats.expanded_tools,
            },
            part_key,
            part,
        ),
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
        } => super::orchestration::render_swarm_anchor(
            ui,
            thread_id,
            super::presenters::SwarmAnchorData {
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
        ),
        ChatContentPart::DiffSummary {
            summary,
            files_changed,
            insertions,
            deletions,
            files,
        } => render_diff_summary(
            ui,
            part_key,
            super::parts::DiffSummaryData {
                summary,
                files_changed: *files_changed,
                insertions: *insertions,
                deletions: *deletions,
                files,
            },
        ),
        ChatContentPart::RichEmbed(embed) => {
            if embed.kind.eq_ignore_ascii_case("task_outcome") {
                let data = outcome_data_from_embed(embed, task_card_id);
                return render_outcome_report(ui, thread_id, data, timestamp).into_element();
            }
            if embed.kind.eq_ignore_ascii_case("task_step_start") {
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
                    Some(s) if !timestamp.is_empty() => format!("Step · {s} · {timestamp}"),
                    Some(s) => format!("Step · {s}"),
                    None if !timestamp.is_empty() => format!("Workflow Step · {timestamp}"),
                    None => "Workflow Step".to_owned(),
                };
                let summary_line = super::parts::extract_workflow_brief_summary(&raw_prompt);
                return render_task_brief_block(
                    ui,
                    format!("wf-prompt:{part_key}"),
                    header_meta,
                    summary_line,
                    raw_prompt,
                )
                .into_element();
            }
            if embed.kind == "image"
                && let (Some(mime), Some(data)) = (
                    embed.payload["mime_type"].as_str(),
                    embed.payload["data_base64"].as_str(),
                )
            {
                let name = embed.payload["name"]
                    .as_str()
                    .unwrap_or(embed.title.as_str());
                return render_image_preview(ui, name, mime, data, None, None).into_element();
            }
            render_rich_embed(ui, embed).into_element()
        }
        ChatContentPart::ActionCard(card) => {
            let matched = pending_actions.iter().find(|a| a.id == card.action_id);
            render_action_card(ui, card, matched).into_element()
        }
    }
}

pub(super) fn worktree_target_from_embed(
    embed: &RichEmbed,
) -> Option<crate::files::WorkbenchWorktreeTarget> {
    let project_id = embed.payload["project_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            embed
                .resource_ref
                .as_ref()
                .and_then(|r| r.scope_id.as_deref().or(Some(r.id.as_str())))
                .filter(|s| !s.is_empty())
        })?
        .to_owned();
    let worktree_path = embed.payload["worktree_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let branch = embed.payload["branch"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(embed.title.as_str())
        .to_owned();
    Some(crate::files::WorkbenchWorktreeTarget {
        project_id,
        worktree_path,
        branch,
    })
}

fn render_worktree_embed(ui: Ui, embed: &RichEmbed) -> View {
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
    let target = worktree_target_from_embed(embed);

    let mut summary = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1p5()
        .min_w(px(0.))
        .flex_1()
        .child(
            label(format!("⎇ {branch}"))
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(12.5))
                .truncate(),
        );
    if !project.is_empty() {
        summary = summary
            .child(muted("·").text_size(px(12.)))
            .child(muted(project).text_size(px(12.)).truncate());
    }
    summary = summary
        .child(muted("·").text_size(px(12.)))
        .child(
            text(format!("+{insertions}"))
                .text_size(px(12.))
                .text_color(SUCCESS)
                .tabular_nums(),
        )
        .child(
            text(format!("-{deletions}"))
                .text_size(px(12.))
                .text_color(DANGER)
                .tabular_nums(),
        )
        .child(muted("·").text_size(px(12.)))
        .child(muted(files_label).text_size(px(12.)).tabular_nums());

    let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(wt) = target {
        let wt_diff = wt.clone();
        let wt_files = wt.clone();
        let wt_shell = wt;
        actions = actions
            .child(compact_action("Diff", Variant::Quiet, move |_| {
                crate::files::sidebar::open_worktree_tab(ui, wt_diff.clone(), WorkbenchTab::Diff);
            }))
            .child(compact_action("Files", Variant::Quiet, move |_| {
                crate::files::sidebar::open_worktree_tab(ui, wt_files.clone(), WorkbenchTab::Files);
            }))
            .child(
                compact_action(">_", Variant::Quiet, move |_| {
                    crate::files::sidebar::open_worktree_tab(
                        ui,
                        wt_shell.clone(),
                        WorkbenchTab::Shell,
                    );
                })
                .accessibility_label(|| Some("Open terminal".into())),
            );
    }

    view()
        .w_full()
        .pl_3()
        .pr_2()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
        .border_color(BORDER)
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(summary)
        .child(actions)
}

fn render_pr_embed(ui: Ui, embed: &RichEmbed) -> View {
    let number = embed.payload["number"].as_u64().unwrap_or(0);
    let title = embed.payload["title"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(embed.title.as_str())
        .to_owned();
    let pr_status_raw = embed.payload["status"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(embed.status.as_deref())
        .unwrap_or("open");
    let pr_status_lower = pr_status_raw.trim().to_ascii_lowercase();
    let pr_status = match pr_status_lower.as_str() {
        "open" => "Open".to_owned(),
        "merged" => "Merged".to_owned(),
        "closed" => "Closed".to_owned(),
        "draft" => "Draft".to_owned(),
        _ => title_case_status(pr_status_raw),
    };
    let url = embed.payload["url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let target = worktree_target_from_embed(embed);

    let heading = if number > 0 {
        format!("PR #{number} · {title}")
    } else {
        title
    };
    let status_tone = match pr_status_lower.as_str() {
        "merged" => Tone::Success,
        "closed" => Tone::Danger,
        "draft" => Tone::Neutral,
        _ => Tone::Info,
    };

    let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
    if let Some(wt) = target {
        actions = actions.child(compact_action("Diff", Variant::Quiet, move |_| {
            crate::files::sidebar::open_worktree_tab(ui, wt.clone(), WorkbenchTab::Diff);
        }));
    }
    if let Some(pr_url) = url {
        actions = actions.child(compact_action("Open PR", Variant::Quiet, move |_| {
            crate::github::open_url(ui, pr_url.clone());
        }));
    }

    view()
        .w_full()
        .pl_3()
        .pr_2()
        .py_2()
        .bg(INSET)
        .border_l(px(2.))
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
                    label(heading)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.5))
                        .truncate()
                        .min_w(px(0.)),
                )
                .child(status(pr_status, status_tone)),
        )
        .child(actions)
}

fn render_card_embed(ui: Ui, embed: &RichEmbed) -> View {
    let card_id = super::parts::card_embed_id(embed);
    let res_ref = embed.resource_ref.clone();
    let tappable = !card_id.is_empty() || res_ref.is_some();
    let live_info = super::parts::resolve_card_embed_vm(ui, embed, false);
    super::parts::render_card_embed(
        ui,
        super::parts::ChatDensity::Desktop,
        live_info,
        tappable,
        move || {
            if !card_id.is_empty() {
                ui.focused_pane().open_card(card_id.clone());
            } else if let Some(ref res) = res_ref {
                state::open_resource_ref(ui, res);
            }
        },
    )
}

fn render_rich_embed(ui: Ui, embed: &RichEmbed) -> impl IntoElement {
    if embed.kind == "card"
        || embed.kind == "card_status"
        || embed
            .resource_ref
            .as_ref()
            .is_some_and(|r| r.kind == "card")
    {
        return render_card_embed(ui, embed);
    }
    if embed.kind == "worktree" {
        return render_worktree_embed(ui, embed);
    }
    if embed.kind == "pr" {
        return render_pr_embed(ui, embed);
    }
    if embed.kind == "autopilot"
        || embed
            .resource_ref
            .as_ref()
            .is_some_and(|r| r.kind == "autopilot")
    {
        return crate::autopilot::render_autopilot_embed(
            ui,
            embed,
            crate::chats::parts::ChatDensity::Desktop,
            move |tid| super::state::open_thread(ui, tid),
            move |pid| {
                if !pid.is_empty() {
                    ui.project.set(pid);
                    ui.open_board();
                }
            },
        );
    }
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
                .children(
                    embed
                        .status
                        .as_ref()
                        .map(|s| status(title_case_status(s), embed_status_tone(s))),
                ),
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
        .border_color(BORDER)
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

fn title_case_status(raw: &str) -> String {
    let trimmed = raw.trim().replace('_', " ");
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn embed_status_tone(raw: &str) -> Tone {
    match raw.trim().to_ascii_lowercase().as_str() {
        "failed" | "error" | "blocked" | "denied" | "rejected" | "closed" => Tone::Danger,
        "completed" | "merged" | "succeeded" | "approved" | "done" | "ok" | "passed" => {
            Tone::Success
        }
        "warning" | "attention" | "waiting" | "pending" | "interrupted" => Tone::Attention,
        "cancelled" | "canceled" | "draft" | "skipped" | "offline" => Tone::Neutral,
        _ => Tone::Info,
    }
}

fn render_action_card(ui: Ui, card: &ActionCard, live: Option<&PendingAction>) -> impl IntoElement {
    super::parts::render_action_card(
        ui,
        super::parts::ChatDensity::Desktop,
        card,
        live,
        None,
        std::rc::Rc::new(move |res| state::open_resource_ref(ui, res)),
    )
}
