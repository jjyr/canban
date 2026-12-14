//! Unified Chat-First Card thread (`ThreadOwner::Resource { kind: "card", ... }`):
//! deterministic read-only historical comment header for legacy pre-thread comments,
//! streaming ACP messages with role attribution, collapsible Tool Calls, Diff summaries,
//! and inline ActionCards (Permission / Review Gate).
use super::*;
use canban_types::{
    AcpSessionState, ActionCard, ActionCardOption, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, Event, PendingAction, PendingActionStatus, resource_thread_id,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const GROUP_WINDOW_MS: u64 = 5 * 60 * 1000;

fn normalize_inline_text(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn status_pill(label_text: impl Into<SharedString>, tone: Tone) -> View {
    let (bg, fg) = tone_colors(tone);
    view()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .child(
            text(label_text.into())
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg),
        )
}

fn streaming_pulse_dots() -> impl IntoElement {
    let reduced = canban_ui_kit::motion::reduced();
    let mut row = view()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .flex_shrink_0()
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
                if let Some(p) = phase.try_get() {
                    let _ = phase.try_set((p + 1) % 3);
                }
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
            if let Some(v) = on.try_get() {
                let _ = on.try_set(!v);
            }
        });
        cleanup(move || drop(timer));
        bar.opacity(move || if on.get() { 0.95_f32 } else { 0.15_f32 })
    }
}

fn compact_age(ui: Ui, ts: u64) -> String {
    crate::components::activity::compact_duration(ui.now_ms().saturating_sub(ts))
}

fn is_grouped_with_prev(prev: Option<&ChatMessage>, cur: &ChatMessage) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    prev.sender_kind == cur.sender_kind
        && prev.sender_id == cur.sender_id
        && prev.profile_id == cur.profile_id
        && cur.created_at.saturating_sub(prev.created_at) <= GROUP_WINDOW_MS
}

#[derive(Clone, PartialEq)]
struct CardThreadMeta {
    thread_id: String,
    thread_created_at: Option<u64>,
    last_sequence: u64,
    unread_count: u64,
    active_acp_state: Option<AcpSessionState>,
    active_profile_id: Option<String>,
    open_actions: Vec<PendingAction>,
}

#[derive(Default)]
struct CardChatSyncState {
    loaded_thread_id: String,
    initialized: bool,
    last_loaded_seq: u64,
    in_flight_seq: Option<u64>,
    last_marked_read_seq: u64,
}

/// Resolve the Card's canonical `ChatThread` id from `Snapshot.chat_threads` (supporting
/// multi-host qualified IDs), falling back to `resource_thread_id("card", card_id)`.
pub(super) fn resolve_card_thread_id(ui: Ui, card_id: &str) -> String {
    let expected = resource_thread_id("card", card_id);
    ui.snapshot.with_untracked(|s| {
        s.chat_threads
            .iter()
            .find(|t| {
                t.id == expected
                    || (t.owner.owner_kind() == "card" && t.owner.owner_id() == card_id)
            })
            .map(|t| t.id.clone())
            .unwrap_or(expected)
    })
}

/// Returns whether the Card's `ChatThread` currently has an active ACP turn.
pub(super) fn card_thread_streaming(ui: Ui, card_id: &str) -> bool {
    let expected = resource_thread_id("card", card_id);
    ui.snapshot.with(|s| {
        let tid = s
            .chat_threads
            .iter()
            .find(|t| {
                t.id == expected
                    || (t.owner.owner_kind() == "card" && t.owner.owner_id() == card_id)
            })
            .map(|t| t.id.as_str())
            .unwrap_or(expected.as_str());
        let thread_active = s
            .chat_threads
            .iter()
            .find(|t| t.id == tid)
            .and_then(|t| t.active_acp_state)
            .is_some_and(|st| st.is_active());
        let session_active = s
            .acp_sessions
            .iter()
            .any(|a| a.thread_id == tid && a.state.is_active());
        thread_active || session_active
    })
}

fn build_thread_meta(ui: Ui, card_id: &str) -> CardThreadMeta {
    let expected = resource_thread_id("card", card_id);
    ui.snapshot.with(|s| {
        let thread = s.chat_threads.iter().find(|t| {
            t.id == expected || (t.owner.owner_kind() == "card" && t.owner.owner_id() == card_id)
        });
        let thread_id = thread
            .map(|t| t.id.clone())
            .unwrap_or_else(|| expected.clone());
        let active_session = s
            .acp_sessions
            .iter()
            .find(|a| a.thread_id == thread_id && a.state.is_active());
        let active_acp_state = active_session
            .map(|a| a.state)
            .or_else(|| thread.and_then(|t| t.active_acp_state));
        let active_profile_id = active_session.map(|a| a.profile_id.clone());
        let open_actions = s
            .pending_actions
            .iter()
            .filter(|a| {
                a.status.is_open()
                    && (a.thread_id == thread_id
                        || a.resource_ref
                            .as_ref()
                            .is_some_and(|r| r.kind == "card" && r.id == card_id))
            })
            .cloned()
            .collect();
        CardThreadMeta {
            thread_id,
            thread_created_at: thread.map(|t| t.created_at),
            last_sequence: thread.map(|t| t.last_sequence).unwrap_or(0),
            unread_count: thread.map(|t| t.unread_count).unwrap_or(0),
            active_acp_state,
            active_profile_id,
            open_actions,
        }
    })
}

fn is_legacy_comment_event(e: &Event) -> bool {
    matches!(
        e.kind.as_str(),
        "comment.created"
            | "comment.replied"
            | "github.comment"
            | "github.pr.commented"
            | "github.pr.reviewed"
            | "execution.reported"
    )
}

fn legacy_comment_body(e: &Event) -> String {
    for key in ["body", "projected_body", "report", "summary"] {
        if let Some(s) = e.data.get(key).and_then(serde_json::Value::as_str)
            && !s.trim().is_empty()
        {
            return s.to_owned();
        }
    }
    e.message.clone()
}

pub(super) fn render(ui: Ui, reading: Reading) -> impl IntoElement {
    let card_id = untracked(|| ui.card_id());
    let meta = computed({
        let cid = card_id.clone();
        move || build_thread_meta(ui, &cid)
    });

    let messages: Signal<Vec<ChatMessage>> = signal(Vec::new());
    let loading = signal(false);
    let load_error = signal(String::new());
    let history_open = signal(false);
    let expanded_tools: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let expanded_thinking: Signal<BTreeSet<String>> = signal(BTreeSet::new());
    let fetch_epoch = stored(0u64);
    let sync_state = stored(CardChatSyncState::default());

    // Fetch paginated chat messages whenever thread_id changes or last_sequence advances.
    // Once initialized, fetch incrementally via `after_sequence` and skip unrelated metadata
    // changes (e.g. `active_acp_state`, `open_actions`) when `last_sequence` has not advanced.
    effect(move || {
        let m = meta.get();
        let tid = m.thread_id.clone();
        let seq = m.last_sequence;
        let unread_count = m.unread_count;

        if !crate::backend::is_connected() {
            return;
        }

        let fetch_plan = sync_state.with(|st| {
            if st.loaded_thread_id != tid {
                st.loaded_thread_id = tid.clone();
                st.initialized = false;
                st.last_loaded_seq = 0;
                st.in_flight_seq = Some(seq);
                st.last_marked_read_seq = 0;
                Some(None)
            } else if st.in_flight_seq.is_some_and(|in_flight| in_flight >= seq) {
                None
            } else if !st.initialized {
                st.in_flight_seq = Some(seq);
                Some(None)
            } else if seq > st.last_loaded_seq {
                st.in_flight_seq = Some(seq);
                Some(Some(st.last_loaded_seq))
            } else {
                None
            }
        });

        let Some(after_seq) = fetch_plan else {
            if unread_count > 0 && seq > 0 {
                let should_mark_read = sync_state.with(|st| {
                    if st.loaded_thread_id == tid && seq > st.last_marked_read_seq {
                        st.last_marked_read_seq = seq;
                        true
                    } else {
                        false
                    }
                });
                if should_mark_read {
                    let tid_read = tid.clone();
                    ui.spawn(async move {
                        let _ = blocking(move || {
                            crate::backend::call_routed(
                                "chat.mark_read",
                                json!({ "thread_id": tid_read, "sequence": seq }),
                                None,
                            )
                        })
                        .await;
                    });
                }
            }
            return;
        };

        let ticket = fetch_epoch.get().wrapping_add(1);
        fetch_epoch.replace(ticket);

        if after_seq.is_none() && messages.with_untracked(Vec::is_empty) {
            loading.set(true);
        }
        ui.spawn(async move {
            let tid_req = tid.clone();
            let mut params = json!({ "thread_id": tid_req, "limit": 200 });
            if let Some(after) = after_seq {
                params["after_sequence"] = json!(after.saturating_sub(1));
            }
            let result =
                blocking(move || crate::backend::call_routed("chat.messages.list", params, None))
                    .await;
            if fetch_epoch.get() != ticket {
                return;
            }
            loading.set(false);
            match result {
                Ok(Ok(val)) => {
                    let parsed: Vec<ChatMessage> = val
                        .get("messages")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    let last_seq = parsed
                        .last()
                        .map(|msg| msg.sequence)
                        .unwrap_or(seq)
                        .max(seq);
                    if after_seq.is_none() {
                        messages.set(parsed);
                    } else if !parsed.is_empty() {
                        messages.update(|existing| {
                            for msg in parsed {
                                if let Some(slot) = existing.iter_mut().find(|m| m.id == msg.id) {
                                    *slot = msg;
                                } else {
                                    existing.push(msg);
                                }
                            }
                            existing.sort_by_key(|m| (m.sequence, m.created_at));
                        });
                    }
                    let should_mark_read = sync_state.with(|st| {
                        if st.loaded_thread_id == tid {
                            st.initialized = true;
                            st.last_loaded_seq = st.last_loaded_seq.max(last_seq);
                            st.in_flight_seq = None;
                            if unread_count > 0
                                && last_seq > 0
                                && last_seq > st.last_marked_read_seq
                            {
                                st.last_marked_read_seq = last_seq;
                                return true;
                            }
                        }
                        false
                    });
                    load_error.set(String::new());
                    if should_mark_read {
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
                    if reading.follow.get_untracked() {
                        reading.latest();
                    }
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    sync_state.with(|st| {
                        if st.loaded_thread_id == tid {
                            st.in_flight_seq = None;
                            if msg.contains("Chat thread not found") {
                                st.initialized = true;
                                st.last_loaded_seq = st.last_loaded_seq.max(seq);
                            }
                        }
                    });
                    // Thread may not be materialized yet on cards that only have legacy comments.
                    if !msg.contains("Chat thread not found") {
                        load_error.set(msg);
                    }
                }
                Err(err) => {
                    sync_state.with(|st| {
                        if st.loaded_thread_id == tid {
                            st.in_flight_seq = None;
                        }
                    });
                    load_error.set(err.to_string());
                }
            }
        });
    });

    // Deterministic read-only historical comments created before the Card's ChatThread.
    let legacy_comments = computed({
        let cid = card_id.clone();
        move || {
            let cutoff = meta.with(|m| m.thread_created_at);
            let mut events: Vec<Event> = ui
                .card_timelines
                .with(|m| m.get(&cid).map(|st| st.events.clone()).unwrap_or_default())
                .into_iter()
                .filter(|e| {
                    is_legacy_comment_event(e)
                        && cutoff.is_some_and(|created| e.created_at <= created)
                })
                .collect();
            events.sort_by_key(|e| (e.sequence, e.created_at));
            events
        }
    });

    // Human notes posted via `comment.add` (either before any ChatThread exists or after
    // `thread_created_at`) stay directly visible in the Card conversation feed.
    let recent_notes = computed({
        let cid = card_id.clone();
        move || {
            let cutoff = meta.with(|m| m.thread_created_at);
            let mut events: Vec<Event> = ui
                .card_timelines
                .with(|m| m.get(&cid).map(|st| st.events.clone()).unwrap_or_default())
                .into_iter()
                .filter(|e| {
                    is_legacy_comment_event(e)
                        && cutoff.is_none_or(|created| e.created_at > created)
                })
                .collect();
            events.sort_by_key(|e| (e.sequence, e.created_at));
            events
        }
    });

    let cid_for_actions = card_id.clone();
    view()
        .w_full()
        .gap_3()
        .child(render_legacy_header(
            ui,
            legacy_comments,
            history_open,
            reading,
        ))
        .child(when(
            move || !load_error.with(String::is_empty),
            move || notice(move || load_error.get(), Tone::Danger),
        ))
        .child(dynamic(move || {
            let m = meta.get();
            let msgs = messages.get();
            let notes = recent_notes.get();
            let is_loading = loading.get();
            let has_legacy = legacy_comments.with(|v| !v.is_empty());

            let action_map: BTreeMap<String, PendingAction> = m
                .open_actions
                .iter()
                .map(|a| (a.id.clone(), a.clone()))
                .collect();
            let mut rendered_action_ids = BTreeSet::new();

            let mut col = view().w_full().gap_1p5();

            if is_loading && msgs.is_empty() && notes.is_empty() {
                return col.child(muted("Loading thread…")).into_element();
            }

            if msgs.is_empty() && m.open_actions.is_empty() && notes.is_empty() {
                if has_legacy {
                    return col.into_element();
                }
                return col
                    .py_4()
                    .items_center()
                    .child(muted("No messages"))
                    .into_element();
            }

            for (msg_idx, msg) in msgs.iter().enumerate() {
                for part in &msg.parts {
                    if let ChatContentPart::ActionCard(card) = part {
                        rendered_action_ids.insert(card.action_id.clone());
                    }
                }
                let prev = msg_idx.checked_sub(1).and_then(|i| msgs.get(i));
                let grouped = is_grouped_with_prev(prev, msg);
                col = col.child(render_message_row(
                    ui,
                    msg,
                    MessageRowLayout {
                        is_first: msg_idx == 0,
                        grouped,
                    },
                    &action_map,
                    expanded_tools,
                    expanded_thinking,
                    &cid_for_actions,
                ));
            }

            // Surface any open PendingActions bound to this card not yet embedded in a message.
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
                        .or_else(|| act.payload.get("description"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    status: act.status.as_str().to_owned(),
                    options: action_options_from_pending(act),
                    resource_ref: act.resource_ref.clone(),
                    payload: act.payload.clone(),
                };
                col = col.child(render_action_card(ui, &synthetic, Some(act)));
            }

            // Streaming status bar when an ACP session is active.
            if let Some(state) = m.active_acp_state.filter(|s| s.is_active()) {
                let role_label = m
                    .active_profile_id
                    .as_deref()
                    .map(|p| format!("@{p}"))
                    .unwrap_or_else(|| "Task Bot".to_owned());
                let state_text = match state {
                    AcpSessionState::Starting => format!("{role_label} starting…"),
                    AcpSessionState::WaitingPermission => {
                        format!("{role_label} awaiting approval")
                    }
                    _ => format!("{role_label} responding…"),
                };
                let tid_cancel = m.thread_id.clone();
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
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(streaming_pulse_dots())
                                .child(
                                    muted(state_text)
                                        .text_size(px(12.))
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate(),
                                ),
                        )
                        .child(compact_action("Cancel", Variant::Quiet, move |_| {
                            dispatch(ui, "chat.cancel", json!({ "thread_id": tid_cancel }));
                        })),
                );
            }

            for ev in &notes {
                let actor = if ev.actor.trim().is_empty() {
                    "You".to_owned()
                } else {
                    ev.actor.clone()
                };
                let body = legacy_comment_body(ev);
                col = col.child(
                    view()
                        .w_full()
                        .pt_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .gap_1()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    label(actor)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(MUTED),
                                )
                                .child(muted(compact_age(ui, ev.created_at)).text_size(px(11.))),
                        )
                        .child(super::markdown(ui, move || body.clone())),
                );
            }

            col.into_element()
        }))
}

fn render_legacy_header(
    ui: Ui,
    legacy_comments: Memo<Vec<Event>>,
    history_open: Signal<bool>,
    reading: Reading,
) -> impl IntoElement {
    dynamic(move || {
        let items = legacy_comments.get();
        if items.is_empty() {
            return view().into_element();
        }
        let open = history_open.get();
        let count = items.len();
        let mut container = view()
            .w_full()
            .pb_2()
            .border_b_1()
            .border_color(BORDER)
            .gap_2()
            .child(
                press_target()
                    .w_full()
                    .py_1()
                    .rounded(px(4.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .accessibility_label(format!("Historical comments ({count})"))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                icon_tinted(
                                    if open {
                                        Icon::ChevronDown
                                    } else {
                                        Icon::Forward
                                    },
                                    MUTED,
                                )
                                .w(px(13.))
                                .h(px(13.)),
                            )
                            .child(
                                muted(format!("Historical comments ({count})"))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM),
                            ),
                    )
                    .on_press(move |_: &()| {
                        reading.pause_follow();
                        history_open.update(|v| *v = !*v);
                    }),
            );

        if open {
            for ev in items {
                let body = legacy_comment_body(&ev);
                let seq = ev.sequence;
                let row_ref = element_ref();
                let actor = if ev.actor.trim().is_empty() {
                    "System".to_owned()
                } else {
                    ev.actor.clone()
                };
                container = container.child(
                    view()
                        .element_ref(&row_ref)
                        .on_layout(move |_: &Bounds<Points>| {
                            let target = row_ref;
                            ui.spawn(async move {
                                if let Some(bounds) = reading.bounds(target).await {
                                    reading.reader.row(ui, seq, bounds);
                                }
                            });
                        })
                        .w_full()
                        .pt_2()
                        .border_t_1()
                        .border_color(BORDER)
                        .gap_1()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    label(actor)
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(MUTED),
                                )
                                .child(muted(compact_age(ui, ev.created_at)).text_size(px(11.))),
                        )
                        .child(super::markdown(ui, move || body.clone())),
                );
            }
        }
        container.into_element()
    })
}

fn sender_display(msg: &ChatMessage) -> (String, ThemeColor) {
    match msg.sender_kind {
        ChatSenderKind::User => ("You".to_owned(), TEXT),
        ChatSenderKind::Agent | ChatSenderKind::Bot => {
            if let Some(prof) = msg.profile_id.as_deref().filter(|p| !p.is_empty()) {
                (format!("@{prof}"), ACCENT)
            } else if !msg.sender_id.trim().is_empty() {
                (format!("@{}", msg.sender_id), ACCENT)
            } else {
                ("Agent".to_owned(), ACCENT)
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
    }
}

#[derive(Clone)]
struct ToolCallEntry {
    key: String,
    name: String,
    status: String,
    arguments: serde_json::Value,
    output: Option<serde_json::Value>,
    error: Option<String>,
}

fn is_tool_running(status: &str) -> bool {
    matches!(status, "" | "running" | "pending" | "in_progress")
}

fn is_tool_failed(status: &str) -> bool {
    matches!(status, "failed" | "error")
}

#[derive(Clone, Copy)]
struct MessageRowLayout {
    is_first: bool,
    grouped: bool,
}

fn render_message_row(
    ui: Ui,
    msg: &ChatMessage,
    layout: MessageRowLayout,
    action_map: &BTreeMap<String, PendingAction>,
    expanded_tools: Signal<BTreeSet<String>>,
    expanded_thinking: Signal<BTreeSet<String>>,
    card_id: &str,
) -> View {
    let MessageRowLayout { is_first, grouped } = layout;
    let is_user = msg.sender_kind == ChatSenderKind::User;
    let is_streaming_msg = msg.status == ChatMessageStatus::Streaming;
    let (sender_label, sender_color) = sender_display(msg);
    let status_badge: Option<(&'static str, Tone)> = match msg.status {
        ChatMessageStatus::Streaming => None,
        ChatMessageStatus::Interrupted => Some(("Interrupted", Tone::Attention)),
        ChatMessageStatus::Failed => Some(("Failed", Tone::Danger)),
        ChatMessageStatus::Completed => None,
    };

    let mut content = view().w_full().min_w(px(0.)).gap_2();

    let last_text_idx = msg
        .parts
        .iter()
        .rposition(|p| matches!(p, ChatContentPart::Text { .. }));

    let mut idx = 0;
    while idx < msg.parts.len() {
        match &msg.parts[idx] {
            ChatContentPart::Text { text } => {
                if !text.trim().is_empty() {
                    let mut text_block = view().w_full().min_w(px(0.)).gap_1().child(
                        canban_ui_kit::markdown::rich_reader(text, move || {
                            ui.notify("Copied");
                        }),
                    );
                    if is_streaming_msg && last_text_idx == Some(idx) {
                        text_block = text_block
                            .child(view().flex_row().items_center().child(streaming_cursor()));
                    }
                    content = content.child(text_block);
                }
                idx += 1;
            }
            ChatContentPart::Image {
                name,
                mime_type,
                data_base64,
                ..
            } => {
                let uri = format!("data:{mime_type};base64,{data_base64}");
                let caption = if name.trim().is_empty() {
                    "Image".to_owned()
                } else {
                    name.clone()
                };
                content = content.child(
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
                        .child(muted(caption).text_size(px(11.))),
                );
                idx += 1;
            }
            ChatContentPart::Thinking { text } => {
                if !text.trim().is_empty() {
                    let key = format!("{}:think:{idx}", msg.id);
                    let body = text.clone();
                    content =
                        content.child(render_collapsible_thinking(key, body, expanded_thinking));
                }
                idx += 1;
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
                        let tone = match step.status.as_str() {
                            "completed" | "done" => SUCCESS,
                            "in_progress" | "running" => ACCENT,
                            _ => MUTED,
                        };
                        list = list.child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .child(text(glyph).text_size(px(11.5)).text_color(tone))
                                .child(label(step.label.clone()).text_size(px(12.5))),
                        );
                    }
                    content = content.child(list);
                }
                idx += 1;
            }
            ChatContentPart::ToolCall { .. } => {
                let group_start = idx;
                let mut group = Vec::new();
                while idx < msg.parts.len() {
                    let ChatContentPart::ToolCall {
                        id,
                        name,
                        arguments,
                        status,
                        output,
                        error,
                    } = &msg.parts[idx]
                    else {
                        break;
                    };
                    let key = if id.is_empty() {
                        format!("{}:tool:{idx}", msg.id)
                    } else {
                        format!("{}:{}", msg.id, id)
                    };
                    group.push(ToolCallEntry {
                        key,
                        name: name.clone(),
                        status: status.clone(),
                        arguments: arguments.clone(),
                        output: output.clone(),
                        error: error.clone(),
                    });
                    idx += 1;
                }
                let group_key = format!("{}:toolgroup:{group_start}", msg.id);
                content = content.child(render_collapsible_tool_group(
                    group_key,
                    group,
                    expanded_tools,
                ));
            }
            ChatContentPart::DiffSummary {
                summary,
                files_changed,
                insertions,
                deletions,
                files,
            } => {
                let cid = card_id.to_owned();
                let mut diff_box = view()
                    .w_full()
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
                                        label(if summary.trim().is_empty() {
                                            format!("{files_changed} files changed")
                                        } else {
                                            summary.clone()
                                        })
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(
                                        text(format!("+{insertions}"))
                                            .text_size(px(11.5))
                                            .text_color(SUCCESS)
                                            .tabular_nums(),
                                    )
                                    .child(
                                        text(format!("-{deletions}"))
                                            .text_size(px(11.5))
                                            .text_color(DANGER)
                                            .tabular_nums(),
                                    ),
                            )
                            .child(compact_action("Diff", Variant::Quiet, move |_| {
                                crate::review::open_card_pr(ui, &cid);
                            })),
                    );
                for f in files.iter().take(6) {
                    diff_box = diff_box.child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(muted(f.path.clone()).text_size(px(11.5)).truncate())
                            .child(
                                muted(format!("+{} -{}", f.insertions, f.deletions))
                                    .text_size(px(11.))
                                    .tabular_nums(),
                            ),
                    );
                }
                content = content.child(diff_box);
                idx += 1;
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
                                label(embed.title.clone())
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD),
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
                    block = block.child(muted(sub.to_owned()).text_size(px(12.)));
                }
                for field in &embed.fields {
                    block = block.child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(muted(field.label.clone()).text_size(px(11.5)))
                            .child(label(field.value.clone()).text_size(px(11.5))),
                    );
                }
                content = content.child(block);
                idx += 1;
            }
            ChatContentPart::ActionCard(card) => {
                let live_action = action_map.get(&card.action_id);
                content = content.child(render_action_card(ui, card, live_action));
                idx += 1;
            }
            ChatContentPart::Subagent { .. } => {
                let start = idx;
                while idx < msg.parts.len()
                    && matches!(msg.parts[idx], ChatContentPart::Subagent { .. })
                {
                    idx += 1;
                }
                content = content.child(crate::chats::render_subagent_group(
                    ui,
                    &msg.id,
                    start,
                    &msg.parts[start..idx],
                    expanded_tools,
                ));
            }
        }
    }

    if is_streaming_msg && last_text_idx.is_none() {
        content = content.child(view().flex_row().items_center().child(streaming_cursor()));
    }

    let mut row = view().w_full().min_w(px(0.)).gap_1p5();
    row = if is_first {
        row.pt_1()
    } else if grouped {
        row.pt_0p5()
    } else {
        row.pt_3()
    };

    if !grouped {
        let mut left_meta = view().flex_row().items_center().gap_1p5().child(
            label(sender_label)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(sender_color),
        );
        if is_streaming_msg {
            left_meta = left_meta.child(streaming_pulse_dots());
        } else if let Some((text_val, tone)) = status_badge {
            left_meta = left_meta.child(status_pill(text_val, tone));
        }
        let header = view()
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(left_meta)
            .child(muted(compact_age(ui, msg.created_at)).text_size(px(11.)));
        row = row.child(header);
    } else if is_streaming_msg {
        row = row.child(
            view()
                .flex_row()
                .items_center()
                .child(streaming_pulse_dots()),
        );
    } else if let Some((text_val, tone)) = status_badge {
        row = row.child(
            view()
                .flex_row()
                .items_center()
                .child(status_pill(text_val, tone)),
        );
    }

    if is_user {
        row.child(
            view()
                .w_full()
                .min_w(px(0.))
                .px_3()
                .py_2p5()
                .rounded(px(10.))
                .bg(INSET)
                .child(content),
        )
    } else {
        row.child(content)
    }
}

fn render_collapsible_tool_group(
    group_key: String,
    tools: Vec<ToolCallEntry>,
    expanded: Signal<BTreeSet<String>>,
) -> impl IntoElement {
    let key_check = group_key.clone();
    let is_open = computed(move || expanded.with(|set| set.contains(&key_check)));
    let count = tools.len();
    let running_name = tools
        .iter()
        .rev()
        .find(|t| is_tool_running(&t.status))
        .map(|t| {
            let normalized = normalize_inline_text(&t.name);
            if normalized.is_empty() {
                "tool".to_owned()
            } else {
                normalized
            }
        });
    let failed_count = tools.iter().filter(|t| is_tool_failed(&t.status)).count();
    let first_name = tools
        .first()
        .map(|t| normalize_inline_text(&t.name))
        .unwrap_or_default();
    let is_running = running_name.is_some();
    let (summary_main, summary_count) = if let Some(ref active) = running_name {
        let count_suffix = (count > 1).then(|| format!("· {count} tools"));
        (format!("Running {active}"), count_suffix)
    } else if failed_count > 0 {
        let main = if count == 1 {
            if first_name.is_empty() {
                "Tool failed".to_owned()
            } else {
                format!("{first_name} failed")
            }
        } else {
            format!("Ran {count} tools ({failed_count} failed)")
        };
        (main, None)
    } else if count == 1 {
        let main = if first_name.is_empty() {
            "Ran 1 tool".to_owned()
        } else {
            format!("Ran 1 tool · {first_name}")
        };
        (main, None)
    } else {
        (format!("Ran {count} tools"), None)
    };
    let full_summary = if let Some(ref count_text) = summary_count {
        format!("{summary_main} {count_text}")
    } else {
        summary_main.clone()
    };

    dynamic(move || {
        let open = is_open.get();
        let k = group_key.clone();
        let chevron = if open { "▾" } else { "▸" };
        let mut trigger = press_target()
            .self_start()
            .max_w(Percentage(1.0))
            .min_w(px(0.))
            .overflow_hidden()
            .py_0p5()
            .rounded(px(4.))
            .flex_row()
            .items_center()
            .gap_1p5()
            .focus(|s| s.border_1().border_color(ACCENT))
            .tooltip(hint_tooltip(full_summary.clone()).placement(Placement::Top))
            .accessibility_label(full_summary.clone());
        trigger = if is_running {
            trigger.child(streaming_pulse_dots())
        } else if failed_count > 0 {
            trigger.child(
                text("×")
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(DANGER)
                    .flex_shrink_0(),
            )
        } else {
            trigger.child(
                text("✓")
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(SUCCESS)
                    .flex_shrink_0(),
            )
        };
        trigger = trigger.child(
            text(summary_main.clone())
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if failed_count > 0 && !is_running {
                    DANGER
                } else if is_running {
                    TEXT
                } else {
                    MUTED
                })
                .flex_1()
                .min_w(px(0.))
                .truncate(),
        );
        if let Some(ref count_text) = summary_count {
            trigger = trigger.child(
                text(count_text.clone())
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(MUTED)
                    .flex_shrink_0(),
            );
        }
        trigger = trigger
            .child(
                text(chevron)
                    .text_size(px(11.))
                    .text_color(MUTED)
                    .flex_shrink_0(),
            )
            .on_press(move |_: &()| {
                expanded.update(|set| {
                    if !set.remove(&k) {
                        set.insert(k.clone());
                    }
                });
            });

        let mut col = view()
            .w_full()
            .max_w(Percentage(1.0))
            .min_w(px(0.))
            .overflow_hidden()
            .gap_1()
            .child(trigger);
        if open {
            let mut list = view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .pl_2p5()
                .border_l(px(2.))
                .border_color(BORDER)
                .gap_1();
            for tool in &tools {
                list = list.child(render_collapsible_tool_call(
                    tool.key.clone(),
                    tool.name.clone(),
                    tool.status.clone(),
                    tool.arguments.clone(),
                    tool.output.clone(),
                    tool.error.clone(),
                    expanded,
                ));
            }
            col = col.child(list);
        }
        col
    })
}

fn render_collapsible_thinking(
    key: String,
    body: String,
    expanded: Signal<BTreeSet<String>>,
) -> impl IntoElement {
    let key_check = key.clone();
    let is_open = computed(move || expanded.with(|set| set.contains(&key_check)));
    dynamic(move || {
        let open = is_open.get();
        let k = key.clone();
        let mut col = view().w_full().gap_1().child(
            press_target()
                .py_0p5()
                .rounded(px(4.))
                .flex_row()
                .items_center()
                .gap_1()
                .focus(|s| s.border_1().border_color(ACCENT))
                .accessibility_label("Thinking")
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
                .child(muted("Thinking").text_size(px(11.5)))
                .on_press(move |_: &()| {
                    expanded.update(|set| {
                        if !set.remove(&k) {
                            set.insert(k.clone());
                        }
                    });
                }),
        );
        if open {
            col = col.child(
                view()
                    .w_full()
                    .pl_2p5()
                    .border_l(px(2.))
                    .border_color(BORDER)
                    .child(muted(body.clone()).text_size(px(12.)).select_text()),
            );
        }
        col
    })
}

fn render_collapsible_tool_call(
    key: String,
    name: String,
    status: String,
    arguments: serde_json::Value,
    output: Option<serde_json::Value>,
    error: Option<String>,
    expanded: Signal<BTreeSet<String>>,
) -> impl IntoElement {
    let key_check = key.clone();
    let is_open = computed(move || expanded.with(|set| set.contains(&key_check)));
    dynamic(move || {
        let open = is_open.get();
        let k = key.clone();
        let tone = match status.as_str() {
            "completed" | "ok" | "success" => Tone::Success,
            "failed" | "error" => Tone::Danger,
            "running" | "pending" => Tone::Info,
            _ => Tone::Neutral,
        };
        let display_name = normalize_inline_text(&name);
        let mut col = view()
            .w_full()
            .min_w(px(0.))
            .overflow_hidden()
            .gap_1()
            .child(
                press_target()
                    .w_full()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .py_1()
                    .rounded(px(4.))
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .focus(|s| s.border_1().border_color(ACCENT))
                    .tooltip(hint_tooltip(display_name.clone()).placement(Placement::Top))
                    .accessibility_label(display_name.clone())
                    .child(
                        view()
                            .flex_1()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w(px(0.))
                            .overflow_hidden()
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
                                .h(px(12.))
                                .flex_shrink_0(),
                            )
                            .child(
                                label(display_name)
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate(),
                            ),
                    )
                    .children((!status.is_empty()).then(|| status_pill(status.clone(), tone)))
                    .on_press(move |_: &()| {
                        expanded.update(|set| {
                            if !set.remove(&k) {
                                set.insert(k.clone());
                            }
                        });
                    }),
            );

        if open {
            let mut detail = view()
                .w_full()
                .min_w(px(0.))
                .overflow_hidden()
                .pl_2p5()
                .border_l(px(2.))
                .border_color(BORDER)
                .gap_1();
            if !arguments.is_null() {
                let pretty = serde_json::to_string_pretty(&arguments).unwrap_or_default();
                if !pretty.is_empty() && pretty != "{}" {
                    detail = detail.child(muted(pretty).text_size(px(11.5)).select_text());
                }
            }
            if let Some(err) = error.as_deref().filter(|s| !s.is_empty()) {
                detail = detail.child(
                    text(err.to_owned())
                        .text_size(px(11.5))
                        .text_color(DANGER)
                        .select_text(),
                );
            } else if let Some(out) = output.as_ref().filter(|v| !v.is_null()) {
                let pretty = match out.as_str() {
                    Some(s) => s.to_owned(),
                    None => serde_json::to_string_pretty(out).unwrap_or_default(),
                };
                if !pretty.is_empty() {
                    detail = detail.child(muted(pretty).text_size(px(11.5)).select_text());
                }
            }
            col = col.child(detail);
        }
        col
    })
}

fn action_options_from_pending(act: &PendingAction) -> Vec<ActionCardOption> {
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

fn render_action_card(ui: Ui, card: &ActionCard, live_action: Option<&PendingAction>) -> View {
    let effective_status = live_action
        .map(|a| a.status)
        .unwrap_or_else(|| PendingActionStatus::from_str_lossy(&card.status));
    let host_offline = live_action.is_some_and(|a| a.host_offline);
    let is_open = effective_status.is_open();
    let accent = if is_open { ACCENT } else { BORDER };

    let mut block = view()
        .w_full()
        .pl_3()
        .py_2()
        .border_l(px(2.))
        .border_color(accent)
        .bg(if is_open { SELECTED } else { INSET })
        .rounded(px(RADIUS))
        .gap_1p5()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    label(card.title.clone())
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD),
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
        block = block.child(muted(card.body.clone()).text_size(px(12.)));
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

        let mut btn_row = view()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .pt_1();
        for opt in options {
            let aid = card.action_id.clone();
            let aid_busy = card.action_id.clone();
            let opt_id = opt.id.clone();
            let opt_label = opt.label.clone();
            let variant = match opt.style.as_deref() {
                Some("primary") => Variant::Primary,
                Some("danger") => Variant::Danger,
                _ => Variant::Quiet,
            };
            btn_row = btn_row.child(
                compact_action(opt.label.clone(), variant, move |_| {
                    crate::chats::resolve_action(
                        ui,
                        aid.clone(),
                        opt_id.clone(),
                        opt_label.clone(),
                    );
                })
                .disabled(move || {
                    host_offline || ui.chats.resolving_actions.with(|s| s.contains(&aid_busy))
                }),
            );
        }
        block = block.child(btn_row);
    }

    block
}
