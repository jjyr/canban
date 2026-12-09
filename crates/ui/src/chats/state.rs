use crate::presenter::{Ui, dispatch_complete};
use base64::{Engine, engine::general_purpose::STANDARD};
use canban_types::{
    AcpSessionState, Bot, BotMemory, CHIEF_BOT_ID, CHIEF_THREAD_ID, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, DEFAULT_PROJECT_TOOLSETS, PendingActionStatus,
    PermissionPolicy, Profile, ResourceRef, Snapshot, ThreadOwner, bot_thread_id,
};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub const ALL_BOT_TOOLSETS: &[&str] = &[
    "core",
    "bot_routing",
    "schedule",
    "workflow",
    "kanban",
    "git",
    "cross_host",
    "permission",
];

const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChiefFilter {
    #[default]
    All,
    NeedsYou,
    Briefings,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DrawerTab {
    #[default]
    Settings,
    Memory,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatImageAttachment {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

impl ChatImageAttachment {
    pub fn to_rpc_json(&self) -> Value {
        json!({
            "name": self.name,
            "mime_type": self.mime_type,
            "data_base64": self.data_base64,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueuedChatMessage {
    pub id: String,
    pub text: String,
    pub images: Vec<ChatImageAttachment>,
}

impl QueuedChatMessage {
    pub fn preview(&self, max_chars: usize) -> String {
        let trimmed = self.text.trim();
        let raw = if !trimmed.is_empty() {
            trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
        } else if !self.images.is_empty() {
            format!(
                "[{} image{}]",
                self.images.len(),
                if self.images.len() == 1 { "" } else { "s" }
            )
        } else {
            String::new()
        };
        let count = raw.chars().count();
        if count <= max_chars {
            raw
        } else {
            let truncated: String = raw.chars().take(max_chars.saturating_sub(1)).collect();
            format!("{truncated}…")
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadMessagesState {
    pub messages: Vec<ChatMessage>,
    pub loading: bool,
    pub initialized: bool,
    pub highwater_sequence: u64,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BotSettingsDraft {
    pub bot_id: String,
    pub name: String,
    pub profile_id: String,
    pub role_instruction: String,
    pub permission_policy: PermissionPolicy,
    pub saving: bool,
    pub dirty: bool,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotMemoryDraft {
    pub bot_id: String,
    pub content: String,
    pub revision: u64,
    pub loading: bool,
    pub saving: bool,
    pub dirty: bool,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewBotDraft {
    pub name: String,
    pub slug: String,
    pub profile_id: String,
    pub role_instruction: String,
    pub enabled_toolsets: Vec<String>,
    pub saving: bool,
    pub error: String,
}

#[derive(Clone, Copy)]
pub struct State {
    pub selected_thread: Signal<String>,
    pub sidebar_collapsed: Signal<bool>,
    pub chief_filter: Signal<ChiefFilter>,
    pub needs_you_collapsed: Signal<bool>,
    pub draft: Signal<String>,
    pub drafts_by_thread: Signal<BTreeMap<String, String>>,
    pub images_by_thread: Signal<BTreeMap<String, Vec<ChatImageAttachment>>>,
    pub queued_messages: Signal<BTreeMap<String, Vec<QueuedChatMessage>>>,
    pub cancelled_threads: Signal<BTreeSet<String>>,
    pub pending_send_key: Signal<Option<String>>,
    pub resolution_keys: Stored<BTreeMap<(String, String), String>>,
    pub resolving_actions: Signal<BTreeSet<String>>,
    pub expanded_tools: Signal<BTreeSet<String>>,
    pub expanded_thinking: Signal<BTreeSet<String>>,
    pub threads: Signal<BTreeMap<String, ThreadMessagesState>>,
    pub drawer_open: Signal<bool>,
    pub drawer_tab: Signal<DrawerTab>,
    pub bot_settings: Signal<BotSettingsDraft>,
    pub bot_memory: Signal<BotMemoryDraft>,
    pub new_bot_open: Signal<bool>,
    pub new_bot: Signal<NewBotDraft>,
    pub epoch: Signal<u64>,
    pub composer_focus: Signal<u64>,
    pub conflict_busy: Signal<bool>,
    request_seq: Stored<u64>,
}

impl State {
    pub fn new() -> Self {
        Self {
            selected_thread: signal(CHIEF_THREAD_ID.to_owned()),
            sidebar_collapsed: signal(false),
            chief_filter: signal(ChiefFilter::All),
            needs_you_collapsed: signal(false),
            draft: signal(String::new()),
            drafts_by_thread: signal(BTreeMap::new()),
            images_by_thread: signal(BTreeMap::new()),
            queued_messages: signal(BTreeMap::new()),
            cancelled_threads: signal(BTreeSet::new()),
            pending_send_key: signal(None),
            resolution_keys: stored(BTreeMap::new()),
            resolving_actions: signal(BTreeSet::new()),
            expanded_tools: signal(BTreeSet::new()),
            expanded_thinking: signal(BTreeSet::new()),
            threads: signal(BTreeMap::new()),
            drawer_open: signal(false),
            drawer_tab: signal(DrawerTab::Settings),
            bot_settings: signal(BotSettingsDraft::default()),
            bot_memory: signal(BotMemoryDraft::default()),
            new_bot_open: signal(false),
            new_bot: signal(NewBotDraft::default()),
            epoch: signal(0),
            composer_focus: signal(0),
            conflict_busy: signal(false),
            request_seq: stored(0),
        }
    }

    pub(crate) fn for_pane(self) -> Self {
        Self {
            selected_thread: signal(self.selected_thread.get_untracked()),
            sidebar_collapsed: signal(false),
            chief_filter: signal(ChiefFilter::All),
            needs_you_collapsed: signal(false),
            draft: signal(String::new()),
            pending_send_key: signal(None),
            drawer_open: signal(false),
            drawer_tab: signal(DrawerTab::Settings),
            new_bot_open: signal(false),
            composer_focus: signal(0),
            ..self
        }
    }

    fn next_request_key(self, prefix: &str, now_ms: u64) -> String {
        let seq = self.request_seq.with(|n| *n).wrapping_add(1);
        self.request_seq.replace(seq);
        format!("{prefix}-{now_ms}-{seq}")
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// Count of open `PendingAction` records requiring human attention.
pub fn needs_you_count(snapshot: &Snapshot) -> usize {
    snapshot
        .pending_actions
        .iter()
        .filter(|a| a.status == PendingActionStatus::Open)
        .count()
}

pub fn is_chief_thread_id(thread_id: &str) -> bool {
    let bare = thread_id
        .split_once("::")
        .map_or(thread_id, |(_, rest)| rest);
    bare == CHIEF_THREAD_ID
}

pub fn is_chief_bot(bot: &Bot) -> bool {
    strip_host_prefix(&bot.id) == CHIEF_BOT_ID
}

pub fn bot_display_name(bot: &Bot) -> String {
    let name = bot.name.trim();
    if is_chief_bot(bot) {
        if name.is_empty() {
            "* Chief".to_owned()
        } else if name.starts_with("* ") {
            name.to_owned()
        } else {
            format!("* {name}")
        }
    } else if name.is_empty() {
        format!("@{}", bot.slug)
    } else {
        name.to_owned()
    }
}

pub fn chief_display_name(snapshot: &Snapshot) -> String {
    snapshot
        .bots
        .iter()
        .find(|b| is_chief_bot(b))
        .map(bot_display_name)
        .unwrap_or_else(|| "* Chief".to_owned())
}

pub fn profile_backend_label(profile: &Profile) -> String {
    if let Some(preset) = profile.preset.as_deref().filter(|s| !s.trim().is_empty()) {
        return preset.trim().to_owned();
    }
    let (_, name) = crate::profiles::provider(profile);
    name
}

pub fn profile_model_label(profile: &Profile) -> Option<String> {
    if profile.is_orchestrator() {
        let m = profile.effective_model();
        (!m.trim().is_empty()).then_some(m)
    } else {
        profile
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }
}

pub fn profile_pill_label(profiles: &[Profile], profile_id: &str) -> Option<String> {
    let profile = profiles
        .iter()
        .find(|p| p.enabled && p.id == profile_id)
        .or_else(|| {
            if profile_id.trim().is_empty() {
                None
            } else {
                profiles.iter().find(|p| p.id == profile_id)
            }
        })?;
    let backend = profile_backend_label(profile);
    match profile_model_label(profile) {
        Some(model) if !backend.is_empty() => Some(format!("{backend} · {model}")),
        Some(model) => Some(model),
        None if !backend.is_empty() => Some(format!("{} · {backend}", profile.id)),
        None => Some(profile.id.clone()),
    }
}

pub fn has_configured_acp_profile(profiles: &[Profile]) -> bool {
    profiles.iter().any(|p| p.enabled)
}

pub fn find_chief_thread_id(snapshot: &Snapshot) -> String {
    snapshot
        .chat_threads
        .iter()
        .find(|t| {
            t.bot_id
                .as_deref()
                .is_some_and(|id| strip_host_prefix(id) == CHIEF_BOT_ID)
                || is_chief_thread_id(&t.id)
        })
        .map(|t| t.id.clone())
        .unwrap_or_else(|| CHIEF_THREAD_ID.to_owned())
}

pub fn strip_host_prefix(id: &str) -> &str {
    id.split_once("::").map_or(id, |(_, rest)| rest)
}

pub fn bot_for_thread(snapshot: &Snapshot, thread_id: &str) -> Option<Bot> {
    if let Some(summary) = snapshot.chat_threads.iter().find(|t| t.id == thread_id)
        && let Some(bot_id) = summary.bot_id.as_deref()
        && let Some(bot) = snapshot.bots.iter().find(|b| b.id == bot_id)
    {
        return Some(bot.clone());
    }
    if is_chief_thread_id(thread_id) {
        return snapshot.bots.iter().find(|b| is_chief_bot(b)).cloned();
    }
    snapshot
        .bots
        .iter()
        .find(|b| {
            let expected = bot_thread_id(strip_host_prefix(&b.id));
            strip_host_prefix(thread_id) == expected
        })
        .cloned()
}

pub fn thread_is_streaming(snapshot: &Snapshot, thread_id: &str, messages: &[ChatMessage]) -> bool {
    let summary_active = snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .and_then(|t| t.active_acp_state)
        .is_some_and(AcpSessionState::is_active);
    let session_active = snapshot
        .acp_sessions
        .iter()
        .any(|s| s.thread_id == thread_id && s.state.is_active());
    let msg_streaming = messages
        .iter()
        .any(|m| m.status == ChatMessageStatus::Streaming);
    summary_active || session_active || msg_streaming
}

/// Whether a `ChatContentPart::Subagent` status string represents a terminal or inactive state.
pub fn is_subagent_terminal(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "done"
            | "ok"
            | "failed"
            | "error"
            | "cancelled"
            | "canceled"
            | "interrupted"
            | "delegated"
    )
}

/// Derive the live streaming phase (`Thinking…`, `Running <tool>…`, `Running <role>…`, `Writing…`) and start timestamp.
pub fn streaming_phase_and_start(
    snapshot: &Snapshot,
    thread_id: &str,
    messages: &[ChatMessage],
) -> Option<(String, u64)> {
    if !thread_is_streaming(snapshot, thread_id, messages) {
        return None;
    }
    let streaming_msg = messages
        .iter()
        .rev()
        .find(|m| m.status == ChatMessageStatus::Streaming);
    let phase = if let Some(msg) = streaming_msg {
        let active_subagent = msg.parts.iter().rev().find_map(|part| match part {
            ChatContentPart::Subagent { role, status, .. } if !is_subagent_terminal(status) => {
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
                if !is_subagent_terminal(status) =>
            {
                let name = role.trim();
                if name.is_empty() {
                    "Running subagent…".to_owned()
                } else {
                    format!("Running {name}…")
                }
            }
            Some(ChatContentPart::ToolCall { name, status, .. })
                if !matches!(
                    status.as_str(),
                    "completed" | "ok" | "done" | "failed" | "error"
                ) =>
            {
                let tool = name.trim();
                if tool.is_empty() {
                    "Running tool…".to_owned()
                } else {
                    format!("Running {tool}…")
                }
            }
            Some(ChatContentPart::Thinking { .. }) => {
                active_subagent.unwrap_or_else(|| "Thinking…".to_owned())
            }
            Some(ChatContentPart::Text { text }) if !text.is_empty() => "Writing…".to_owned(),
            _ => active_subagent.unwrap_or_else(|| "Thinking…".to_owned()),
        }
    } else {
        "Thinking…".to_owned()
    };
    let started_at = streaming_msg
        .map(|m| m.created_at)
        .filter(|&ts| ts > 0)
        .or_else(|| {
            snapshot
                .acp_sessions
                .iter()
                .find(|s| s.thread_id == thread_id && s.state.is_active())
                .map(|s| s.created_at)
        })
        .unwrap_or(0);
    Some((phase, started_at))
}

pub fn format_elapsed_streaming(started_at_ms: u64, now_ms: u64) -> String {
    if started_at_ms == 0 || now_ms <= started_at_ms {
        return "0.0s".to_owned();
    }
    let elapsed_ms = now_ms.saturating_sub(started_at_ms);
    if elapsed_ms < 60_000 {
        format!("{:.1}s", elapsed_ms as f64 / 1000.0)
    } else {
        let secs = elapsed_ms / 1000;
        let mins = secs / 60;
        let rem = secs % 60;
        format!("{mins}m {rem}s")
    }
}

pub fn format_message_timestamp(ts_ms: u64, now_ms: u64) -> String {
    if ts_ms == 0 {
        return String::new();
    }
    let elapsed_secs = now_ms.saturating_sub(ts_ms) / 1000;
    if elapsed_secs < 45 {
        "now".to_owned()
    } else if elapsed_secs < 3600 {
        format!("{}m ago", elapsed_secs / 60)
    } else if elapsed_secs < 86_400 {
        format!("{}h ago", elapsed_secs / 3600)
    } else {
        format!("{}d ago", elapsed_secs / 86_400)
    }
}

pub fn extract_message_copy_text(msg: &ChatMessage) -> String {
    let mut chunks = Vec::new();
    for part in &msg.parts {
        match part {
            ChatContentPart::Text { text } if !text.trim().is_empty() => {
                chunks.push(text.clone());
            }
            ChatContentPart::RichEmbed(e) if !e.title.trim().is_empty() => {
                chunks.push(e.title.clone());
            }
            ChatContentPart::ActionCard(c) if !c.title.trim().is_empty() => {
                if c.body.trim().is_empty() {
                    chunks.push(c.title.clone());
                } else {
                    chunks.push(format!("{}\n{}", c.title, c.body));
                }
            }
            _ => {}
        }
    }
    chunks.join("\n\n")
}

pub fn open_chief(ui: Ui) {
    let tid = ui.snapshot.with_untracked(find_chief_thread_id);
    open_thread(ui, tid);
}

pub fn open_thread(ui: Ui, thread_id: String) {
    let prev_tid = ui.chats.selected_thread.get_untracked();
    let prev_draft = ui.chats.draft.get_untracked();
    let selected = thread_id.clone();
    batch(move || {
        if !prev_tid.is_empty() && prev_tid != selected {
            ui.chats.drafts_by_thread.update(|map| {
                if prev_draft.is_empty() {
                    map.remove(&prev_tid);
                } else {
                    map.insert(prev_tid, prev_draft);
                }
            });
            let next_draft = ui
                .chats
                .drafts_by_thread
                .with_untracked(|map| map.get(&selected).cloned().unwrap_or_default());
            ui.chats.draft.set(next_draft);
        }
        ui.chats.selected_thread.set(selected);
        ui.chats.pending_send_key.set(None);
        ui.chats.drawer_open.set(false);
        if ui.page.get_untracked() != "chats" {
            ui.navigate("chats");
        }
    });
    load_thread_messages(ui, thread_id, false);
}

pub fn toggle_sidebar(ui: Ui) {
    ui.chats.sidebar_collapsed.update(|c| *c = !*c);
}

pub fn init(ui: Ui) {
    // Auto-collapse channel sidebar on narrow windows or when the right workbench opens,
    // while keeping manual toggles working in either state.
    let prev_auto = stored((false, false));
    effect(move || {
        let narrow = ui.narrow.get();
        let workbench = ui.files.sidebar_open.get();
        let (was_narrow, was_workbench) = prev_auto.replace((narrow, workbench));
        if (narrow && !was_narrow) || (workbench && !was_workbench) {
            ui.chats.sidebar_collapsed.set(true);
        } else if !narrow && !workbench && (was_narrow || was_workbench) {
            ui.chats.sidebar_collapsed.set(false);
        }
    });

    // Keep per-thread draft map synchronized with the active thread's draft.
    effect(move || {
        let tid = ui.chats.selected_thread.get();
        let text = ui.chats.draft.get();
        if tid.is_empty() {
            return;
        }
        ui.chats.drafts_by_thread.update(|map| {
            let needs_update = match map.get(&tid) {
                Some(existing) => existing != &text,
                None => !text.is_empty(),
            };
            if needs_update {
                if text.is_empty() {
                    map.remove(&tid);
                } else {
                    map.insert(tid, text);
                }
            }
        });
    });

    // Auto-drain FIFO queue when a streaming turn finishes naturally.
    let was_streaming: Stored<BTreeMap<String, bool>> = stored(BTreeMap::new());
    let active_stream_state = computed(move || {
        let tid = ui.chats.selected_thread.get();
        let msg_streaming = ui.chats.threads.with(|m| {
            m.get(&tid).is_some_and(|st| {
                st.messages
                    .iter()
                    .any(|msg| msg.status == ChatMessageStatus::Streaming)
            })
        });
        let streaming = msg_streaming || ui.snapshot.with(|s| thread_is_streaming(s, &tid, &[]));
        (tid, streaming)
    });
    effect(move || {
        let (tid, now_streaming) = active_stream_state.get();
        if tid.is_empty() {
            return;
        }
        let prev = was_streaming.with(|m| {
            let prev = m.get(&tid).copied().unwrap_or(false);
            m.insert(tid.clone(), now_streaming);
            prev
        });
        if prev && !now_streaming {
            let was_cancelled = ui
                .chats
                .cancelled_threads
                .with_untracked(|s| s.contains(&tid));
            if was_cancelled {
                ui.chats.cancelled_threads.update(|s| {
                    s.remove(&tid);
                });
                return;
            }
            let next_item = ui
                .chats
                .queued_messages
                .with_untracked(|q| q.get(&tid).and_then(|items| items.first().cloned()));
            if let Some(item) = next_item {
                ui.chats.queued_messages.update(|q| {
                    if let Some(items) = q.get_mut(&tid) {
                        if !items.is_empty() {
                            items.remove(0);
                        }
                        if items.is_empty() {
                            q.remove(&tid);
                        }
                    }
                });
                send_payload(ui, tid, item.text, item.images, "chat.send", false);
            }
        }
    });

    let selected = computed(move || {
        let on_chats = ui.page.get() == "chats";
        let tid = ui.chats.selected_thread.get();
        let epoch = ui.chats.epoch.get();
        let ready = ui.snapshot_ready.get();
        (on_chats, tid, epoch, ready)
    });
    effect(move || {
        let (on_chats, tid, _, ready) = selected.get();
        if !on_chats || !ready {
            return;
        }
        let resolved_tid = if tid.is_empty()
            || !ui
                .snapshot
                .with_untracked(|s| s.chat_threads.iter().any(|t| t.id == tid))
        {
            let chief = ui.snapshot.with_untracked(find_chief_thread_id);
            if chief != tid {
                ui.chats.selected_thread.set(chief.clone());
            }
            chief
        } else {
            tid
        };
        if !resolved_tid.is_empty() {
            load_thread_messages(ui, resolved_tid, true);
        }
    });
}

pub fn load_thread_messages(ui: Ui, thread_id: String, incremental: bool) {
    if !ui.has_rpc_dispatcher() {
        return;
    }
    let already_loading = ui
        .chats
        .threads
        .with_untracked(|map| map.get(&thread_id).is_some_and(|st| st.loading));
    if already_loading {
        return;
    }
    let after_seq = if incremental {
        ui.chats.threads.with_untracked(|map| {
            map.get(&thread_id)
                .filter(|st| st.initialized && st.highwater_sequence > 0)
                .map(|st| st.highwater_sequence)
        })
    } else {
        None
    };

    ui.chats.threads.update(|map| {
        let entry = map.entry(thread_id.clone()).or_default();
        entry.loading = true;
        entry.error.clear();
    });

    let mut params = json!({
        "thread_id": thread_id,
        "limit": 100,
    });
    if let Some(after) = after_seq {
        // Re-fetch from the last known sequence - 1 so in-place streaming updates on the latest
        // message are picked up cleanly without missing chunks.
        params["after_sequence"] = json!(after.saturating_sub(1));
    }

    let tid_cb = thread_id.clone();
    ui.spawn(async move {
        let res = ui.call_pane_rpc("chat.messages.list", params).await;
        match res {
            Ok(val) => {
                let incoming: Vec<ChatMessage> =
                    serde_json::from_value(val["messages"].clone()).unwrap_or_default();
                let mut latest_seq = 0u64;
                if let Some(mut map) = ui.chats.threads.try_get() {
                    let entry = map.entry(tid_cb.clone()).or_default();
                    entry.loading = false;
                    entry.initialized = true;
                    entry.error.clear();
                    if after_seq.is_none() {
                        entry.messages = incoming;
                    } else {
                        for msg in incoming {
                            if let Some(existing) =
                                entry.messages.iter_mut().find(|m| m.id == msg.id)
                            {
                                *existing = msg;
                            } else {
                                entry.messages.push(msg);
                            }
                        }
                        entry.messages.sort_by_key(|m| m.sequence);
                    }
                    entry.highwater_sequence = entry
                        .messages
                        .iter()
                        .map(|m| m.sequence)
                        .max()
                        .unwrap_or(entry.highwater_sequence);
                    latest_seq = entry.highwater_sequence;
                    let _ = ui.chats.threads.try_set(map);
                }
                if latest_seq > 0 {
                    mark_thread_read(ui, tid_cb, latest_seq);
                }
            }
            Err(err) => {
                if let Some(mut map) = ui.chats.threads.try_get() {
                    let entry = map.entry(tid_cb.clone()).or_default();
                    entry.loading = false;
                    entry.error = err.to_string();
                    let _ = ui.chats.threads.try_set(map);
                }
            }
        }
    });
}

fn mark_thread_read(ui: Ui, thread_id: String, sequence: u64) {
    let unread = ui.snapshot.with_untracked(|s| {
        s.chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.unread_count)
            .unwrap_or(0)
    });
    if unread == 0 {
        return;
    }
    dispatch_complete(
        ui,
        "chat.mark_read",
        json!({ "thread_id": thread_id, "sequence": sequence }),
        |_| {},
    );
}

fn current_thread_images(ui: Ui, thread_id: &str) -> Vec<ChatImageAttachment> {
    ui.chats
        .images_by_thread
        .with_untracked(|map| map.get(thread_id).cloned().unwrap_or_default())
}

fn clear_thread_composer(ui: Ui, thread_id: &str) {
    let tid = thread_id.to_owned();
    batch(move || {
        if ui.chats.selected_thread.get_untracked() == tid {
            let _ = ui.chats.draft.try_set(String::new());
        }
        ui.chats.drafts_by_thread.update(|m| {
            m.remove(&tid);
        });
        ui.chats.images_by_thread.update(|m| {
            m.remove(&tid);
        });
        let _ = ui.chats.pending_send_key.try_set(None);
    });
}

pub fn is_selected_thread_streaming(ui: Ui) -> bool {
    let tid = ui.chats.selected_thread.get_untracked();
    if tid.is_empty() {
        return false;
    }
    let msg_streaming = ui.chats.threads.with_untracked(|m| {
        m.get(&tid).is_some_and(|st| {
            st.messages
                .iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        })
    });
    msg_streaming
        || ui
            .snapshot
            .with_untracked(|s| thread_is_streaming(s, &tid, &[]))
}

/// Exact `Cmd+Enter` shortcut semantics:
/// - Not streaming: send immediately (`chat.send`).
/// - Streaming + composer non-empty: push into FIFO queue and clear composer.
/// - Streaming + composer empty + queue non-empty: immediately steer by popping/combining queue (`chat.steer`).
pub fn handle_submit_shortcut(ui: Ui) {
    if !ui
        .profiles
        .with_untracked(|p| has_configured_acp_profile(p))
    {
        return;
    }
    let tid = ui.chats.selected_thread.get_untracked();
    if tid.is_empty() {
        return;
    }
    let streaming = is_selected_thread_streaming(ui);
    let has_text = ui.chats.draft.with_untracked(|d| !d.trim().is_empty());
    let has_images = !current_thread_images(ui, &tid).is_empty();
    let composer_non_empty = has_text || has_images;

    if !streaming {
        if composer_non_empty {
            send_message(ui);
        }
        return;
    }

    if composer_non_empty {
        enqueue_current(ui);
    } else {
        let has_queue = ui
            .chats
            .queued_messages
            .with_untracked(|q| q.get(&tid).is_some_and(|items| !items.is_empty()));
        if has_queue {
            steer_queue(ui, tid);
        }
    }
}

/// Exact `Shift+Cmd+Enter` shortcut semantics:
/// Immediately steer with composer content if non-empty, otherwise pop/combine queue and steer.
pub fn handle_steer_shortcut(ui: Ui) {
    if !ui
        .profiles
        .with_untracked(|p| has_configured_acp_profile(p))
    {
        return;
    }
    steer_now(ui);
}

pub fn enqueue_current(ui: Ui) {
    let tid = ui.chats.selected_thread.get_untracked();
    if tid.is_empty() {
        return;
    }
    let text = ui.chats.draft.get_untracked();
    let trimmed = text.trim().to_owned();
    let images = current_thread_images(ui, &tid);
    if trimmed.is_empty() && images.is_empty() {
        return;
    }
    let now_ms = ui.now_ms();
    let qid = ui.chats.next_request_key("queue", now_ms);
    let item = QueuedChatMessage {
        id: qid,
        text: trimmed,
        images,
    };
    ui.chats.queued_messages.update(|q| {
        q.entry(tid.clone()).or_default().push(item);
    });
    clear_thread_composer(ui, &tid);
}

pub fn steer_now(ui: Ui) {
    let tid = ui.chats.selected_thread.get_untracked();
    if tid.is_empty() {
        return;
    }
    let text = ui.chats.draft.get_untracked();
    let trimmed = text.trim().to_owned();
    let images = current_thread_images(ui, &tid);
    if !trimmed.is_empty() || !images.is_empty() {
        send_payload(ui, tid, trimmed, images, "chat.steer", true);
    } else {
        steer_queue(ui, tid);
    }
}

pub fn steer_queue(ui: Ui, thread_id: String) {
    if thread_id.is_empty() {
        return;
    }
    let items = ui
        .chats
        .queued_messages
        .with_untracked(|q| q.get(&thread_id).cloned().unwrap_or_default());
    if items.is_empty() {
        return;
    }
    ui.chats.queued_messages.update(|q| {
        q.remove(&thread_id);
    });
    let combined_text = items
        .iter()
        .map(|i| i.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let combined_images: Vec<ChatImageAttachment> =
        items.into_iter().flat_map(|i| i.images).collect();
    send_payload(
        ui,
        thread_id,
        combined_text,
        combined_images,
        "chat.steer",
        false,
    );
}

pub fn edit_queued_head(ui: Ui, thread_id: String) {
    if thread_id.is_empty() {
        return;
    }
    let head = ui
        .chats
        .queued_messages
        .with_untracked(|q| q.get(&thread_id).and_then(|items| items.first().cloned()));
    let Some(item) = head else {
        return;
    };
    batch(move || {
        ui.chats.queued_messages.update(|q| {
            if let Some(items) = q.get_mut(&thread_id) {
                if !items.is_empty() {
                    items.remove(0);
                }
                if items.is_empty() {
                    q.remove(&thread_id);
                }
            }
        });
        if ui.chats.selected_thread.get_untracked() == thread_id {
            ui.chats.draft.set(item.text.clone());
        }
        ui.chats.drafts_by_thread.update(|m| {
            if item.text.is_empty() {
                m.remove(&thread_id);
            } else {
                m.insert(thread_id.clone(), item.text);
            }
        });
        if !item.images.is_empty() {
            ui.chats.images_by_thread.update(|m| {
                m.entry(thread_id.clone()).or_default().extend(item.images);
            });
        }
        ui.chats.composer_focus.update(|n| *n = n.wrapping_add(1));
    });
}

pub fn remove_queued_head(ui: Ui, thread_id: String) {
    ui.chats.queued_messages.update(|q| {
        if let Some(items) = q.get_mut(&thread_id) {
            if !items.is_empty() {
                items.remove(0);
            }
            if items.is_empty() {
                q.remove(&thread_id);
            }
        }
    });
}

pub fn send_text_prompt(ui: Ui, text: String) {
    let tid = ui.chats.selected_thread.get_untracked();
    let trimmed = text.trim().to_owned();
    if tid.is_empty() || trimmed.is_empty() {
        return;
    }
    send_payload(ui, tid, trimmed, Vec::new(), "chat.send", false);
}

pub fn send_message(ui: Ui) {
    let thread_id = ui.chats.selected_thread.get_untracked();
    if thread_id.is_empty() {
        return;
    }
    let text = ui.chats.draft.get_untracked();
    let trimmed = text.trim().to_owned();
    let images = current_thread_images(ui, &thread_id);
    if trimmed.is_empty() && images.is_empty() {
        return;
    }
    send_payload(ui, thread_id, trimmed, images, "chat.send", true);
}

pub fn send_payload(
    ui: Ui,
    thread_id: String,
    text: String,
    images: Vec<ChatImageAttachment>,
    method: &'static str,
    clear_composer: bool,
) {
    if thread_id.is_empty() || (text.trim().is_empty() && images.is_empty()) {
        return;
    }
    let now_ms = ui.now_ms();
    let req_key = if clear_composer && method == "chat.send" {
        ui.chats
            .pending_send_key
            .get_untracked()
            .unwrap_or_else(|| {
                let k = ui.chats.next_request_key("chat-send", now_ms);
                ui.chats.pending_send_key.set(Some(k.clone()));
                k
            })
    } else {
        ui.chats.next_request_key(
            if method == "chat.steer" {
                "chat-steer"
            } else {
                "chat-send"
            },
            now_ms,
        )
    };

    if !ui.has_rpc_dispatcher() {
        // Gallery / offline preview fallback.
        let next_seq = ui.chats.threads.with_untracked(|m| {
            m.get(&thread_id)
                .map(|s| s.highwater_sequence + 1)
                .unwrap_or(1)
        });
        let mut parts = Vec::new();
        if !text.trim().is_empty() {
            parts.push(ChatContentPart::Text {
                text: text.trim().to_owned(),
            });
        }
        for img in &images {
            parts.push(ChatContentPart::Image {
                name: img.name.clone(),
                mime_type: img.mime_type.clone(),
                data_base64: img.data_base64.clone(),
                width: None,
                height: None,
            });
        }
        let msg = ChatMessage {
            id: format!("preview-{next_seq}"),
            thread_id: thread_id.clone(),
            sequence: next_seq,
            client_request_key: Some(req_key),
            sender_kind: ChatSenderKind::User,
            sender_id: "user".into(),
            profile_id: None,
            parts,
            status: ChatMessageStatus::Completed,
            created_at: now_ms,
            updated_at: now_ms,
        };
        ui.chats.threads.update(|map| {
            let entry = map.entry(thread_id.clone()).or_default();
            entry.messages.push(msg);
            entry.highwater_sequence = next_seq;
            entry.initialized = true;
        });
        if clear_composer {
            clear_thread_composer(ui, &thread_id);
        }
        return;
    }

    let profile_id = ui
        .snapshot
        .with_untracked(|s| bot_for_thread(s, &thread_id).map(|b| b.profile_id))
        .filter(|id| !id.trim().is_empty());

    let mut params = json!({
        "thread_id": thread_id,
        "text": text,
        "client_request_key": req_key,
    });
    if let Some(pid) = profile_id {
        params["profile_id"] = json!(pid);
    }
    if !images.is_empty() {
        let encoded: Vec<Value> = images
            .iter()
            .map(ChatImageAttachment::to_rpc_json)
            .collect();
        params["images"] = Value::Array(encoded);
    }

    ui.chats.cancelled_threads.update(|s| {
        s.remove(&thread_id);
    });

    let tid_cb = thread_id.clone();
    dispatch_complete(ui, method, params, move |res| {
        if let Ok(val) = res {
            if let Ok(msg) = serde_json::from_value::<ChatMessage>(val["message"].clone())
                && let Some(mut map) = ui.chats.threads.try_get()
            {
                let entry = map.entry(tid_cb.clone()).or_default();
                if let Some(existing) = entry.messages.iter_mut().find(|m| m.id == msg.id) {
                    *existing = msg;
                } else {
                    entry.messages.push(msg);
                }
                entry.messages.sort_by_key(|m| m.sequence);
                entry.highwater_sequence = entry
                    .messages
                    .iter()
                    .map(|m| m.sequence)
                    .max()
                    .unwrap_or(entry.highwater_sequence);
                entry.initialized = true;
                let _ = ui.chats.threads.try_set(map);
            }
            if clear_composer {
                clear_thread_composer(ui, &tid_cb);
            }
            if let Some(e) = ui.chats.epoch.try_get() {
                let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
            }
        }
    });
}

pub fn attach_pasted_and_paths(ui: Ui, files: Vec<nsh_core::PastedFile>, paths: Vec<PathBuf>) {
    let tid = ui.chats.selected_thread.get_untracked();
    if tid.is_empty() {
        return;
    }
    let now_ms = ui.now_ms();
    let mut added = Vec::new();
    for file in files {
        if file.data.len() > MAX_IMAGE_BYTES {
            ui.operation_error
                .set(format!("{} exceeds 8 MiB image limit", file.name));
            continue;
        }
        let mime = if file.mime.starts_with("image/") {
            file.mime.clone()
        } else if let Some(img) = nsh_core::platform::clipboard::Image::sniff(&file.data) {
            img.mime.to_owned()
        } else {
            continue;
        };
        added.push(ChatImageAttachment {
            id: ui.chats.next_request_key("img", now_ms),
            name: if file.name.trim().is_empty() {
                "pasted-image.png".to_owned()
            } else {
                file.name
            },
            mime_type: mime,
            data_base64: STANDARD.encode(&file.data),
        });
    }
    if !added.is_empty() {
        let tid_now = tid.clone();
        ui.chats.images_by_thread.update(|map| {
            map.entry(tid_now).or_default().extend(added);
        });
    }
    if paths.is_empty() {
        return;
    }
    let tid_async = tid;
    ui.spawn(async move {
        let loaded = tokio::task::spawn_blocking(
            move || -> Vec<Result<(String, String, String), String>> {
                let mut out = Vec::new();
                for path in paths {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "image.png".to_owned());
                    let meta = match std::fs::metadata(&path) {
                        Ok(m) => m,
                        Err(err) => {
                            out.push(Err(format!("Failed to read {name}: {err}")));
                            continue;
                        }
                    };
                    if meta.len() as usize > MAX_IMAGE_BYTES {
                        out.push(Err(format!("{name} exceeds 8 MiB image limit")));
                        continue;
                    }
                    let data = match std::fs::read(&path) {
                        Ok(d) => d,
                        Err(err) => {
                            out.push(Err(format!("Failed to read {name}: {err}")));
                            continue;
                        }
                    };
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
                                "bmp" => Some("image/bmp".to_owned()),
                                _ => None,
                            }
                        });
                    let Some(mime) = mime else {
                        out.push(Err(format!("{name} is not a supported image")));
                        continue;
                    };
                    out.push(Ok((name, mime, STANDARD.encode(&data))));
                }
                out
            },
        )
        .await;

        let Ok(results) = loaded else {
            return;
        };
        let mut ready = Vec::new();
        for res in results {
            match res {
                Ok((name, mime_type, data_base64)) => {
                    ready.push(ChatImageAttachment {
                        id: ui.chats.next_request_key("img", ui.now_ms()),
                        name,
                        mime_type,
                        data_base64,
                    });
                }
                Err(err) => {
                    let _ = ui.operation_error.try_set(err);
                }
            }
        }
        if !ready.is_empty()
            && let Some(mut map) = ui.chats.images_by_thread.try_get()
        {
            map.entry(tid_async).or_default().extend(ready);
            let _ = ui.chats.images_by_thread.try_set(map);
        }
    });
}

pub fn remove_image_attachment(ui: Ui, thread_id: String, attachment_id: String) {
    ui.chats.images_by_thread.update(|map| {
        if let Some(items) = map.get_mut(&thread_id) {
            items.retain(|img| img.id != attachment_id);
            if items.is_empty() {
                map.remove(&thread_id);
            }
        }
    });
}

pub fn cancel_streaming(ui: Ui, thread_id: String) {
    if thread_id.is_empty() {
        return;
    }
    ui.chats.cancelled_threads.update(|s| {
        s.insert(thread_id.clone());
    });
    dispatch_complete(
        ui,
        "chat.cancel",
        json!({ "thread_id": thread_id }),
        move |res| {
            if res.is_ok()
                && let Some(e) = ui.chats.epoch.try_get()
            {
                let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
            }
        },
    );
}

pub fn promote_message_to_card(ui: Ui, thread_id: String, message_id: String) {
    if thread_id.is_empty() || message_id.is_empty() {
        return;
    }
    dispatch_complete(
        ui,
        "chat.promote_to_card",
        json!({
            "thread_id": thread_id,
            "message_id": message_id,
        }),
        move |res| match res {
            Ok(val) => {
                ui.notify("Card created");
                if let Some(card_id) = val["card"]["id"]
                    .as_str()
                    .or_else(|| val["card_id"].as_str())
                    .or_else(|| val["id"].as_str())
                {
                    ui.open_card(card_id.to_owned());
                }
            }
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        },
    );
}

pub fn resolve_action(ui: Ui, action_id: String, option_id: String, decision_label: String) {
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
    let now_ms = ui.now_ms();
    let key_pair = (action_id.clone(), option_id.clone());
    let resolution_request_key = ui
        .chats
        .resolution_keys
        .with(|map| map.get(&key_pair).cloned())
        .unwrap_or_else(|| {
            let k = ui.chats.next_request_key("action-res", now_ms);
            ui.chats.resolution_keys.with(|map| {
                map.insert(key_pair.clone(), k.clone());
            });
            k
        });

    ui.chats.resolving_actions.update(|s| {
        s.insert(action_id.clone());
    });

    let aid_cb = action_id.clone();
    let params = json!({
        "action_id": action_id,
        "resolution_request_key": resolution_request_key,
        "option_id": option_id,
        "decision": option_id,
        "choice": decision_label,
    });
    dispatch_complete(ui, "action.resolve", params, move |res| {
        if let Some(mut s) = ui.chats.resolving_actions.try_get() {
            s.remove(&aid_cb);
            let _ = ui.chats.resolving_actions.try_set(s);
        }
        if res.is_ok() {
            let _ = ui.chats.resolution_keys.try_with(|map| {
                map.remove(&key_pair);
            });
            if let Some(e) = ui.chats.epoch.try_get() {
                let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
            }
        }
    });
}

pub fn toggle_tool_expanded(ui: Ui, key: String) {
    ui.chats.expanded_tools.update(|set| {
        if !set.remove(&key) {
            set.insert(key);
        }
    });
}

pub fn toggle_thinking_expanded(ui: Ui, key: String) {
    ui.chats.expanded_thinking.update(|set| {
        if !set.remove(&key) {
            set.insert(key);
        }
    });
}

pub fn open_drawer(ui: Ui, tab: DrawerTab) {
    let tid = ui.chats.selected_thread.get_untracked();
    let bot = ui.snapshot.with_untracked(|s| bot_for_thread(s, &tid));
    let Some(bot) = bot else {
        return;
    };
    let bot_id = bot.id.clone();
    batch(move || {
        // Mutual exclusion: opening Bot Drawer closes right Workbench.
        ui.files.sidebar_open.set(false);
        ui.files.sidebar_focused.set(false);
        ui.chats.drawer_tab.set(tab);
        ui.chats.drawer_open.set(true);
        ui.chats.bot_settings.set(BotSettingsDraft {
            bot_id: bot.id.clone(),
            name: bot.name.clone(),
            profile_id: bot.profile_id.clone(),
            role_instruction: bot.role_instruction.clone(),
            permission_policy: bot.permission_policy.clone(),
            saving: false,
            dirty: false,
            error: String::new(),
        });
    });
    if tab == DrawerTab::Memory {
        load_bot_memory(ui, bot_id);
    }
}

pub fn open_new_bot_modal(ui: Ui) {
    let default_profile = ui.profiles.with_untracked(|ps| {
        ps.iter()
            .find(|p| p.enabled)
            .map(|p| p.id.clone())
            .unwrap_or_default()
    });
    batch(move || {
        ui.chats.new_bot.set(NewBotDraft {
            name: String::new(),
            slug: String::new(),
            profile_id: default_profile,
            role_instruction: String::new(),
            enabled_toolsets: DEFAULT_PROJECT_TOOLSETS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            saving: false,
            error: String::new(),
        });
        ui.chats.new_bot_open.set(true);
    });
}

pub fn close_new_bot_modal(ui: Ui) {
    ui.chats.new_bot_open.set(false);
}

pub fn toggle_new_bot_toolset(ui: Ui, toolset: &'static str) {
    ui.chats.new_bot.update(|draft| {
        if let Some(pos) = draft.enabled_toolsets.iter().position(|t| t == toolset) {
            draft.enabled_toolsets.remove(pos);
        } else {
            draft.enabled_toolsets.push(toolset.to_owned());
        }
    });
}

pub fn create_new_bot(ui: Ui) {
    let draft = ui.chats.new_bot.get_untracked();
    if draft.saving {
        return;
    }
    let name = draft.name.trim().to_owned();
    if name.is_empty() {
        ui.chats.new_bot.update(|d| {
            d.error = "Bot name is required".into();
        });
        return;
    }
    ui.chats.new_bot.update(|d| {
        d.saving = true;
        d.error.clear();
    });
    let mut params = json!({
        "name": name,
        "scope": "specialist",
        "role_instruction": draft.role_instruction,
        "enabled_toolsets": draft.enabled_toolsets,
    });
    let slug = draft.slug.trim();
    if !slug.is_empty() {
        params["slug"] = json!(slug);
    }
    let profile_id = draft.profile_id.trim();
    if !profile_id.is_empty() {
        params["profile_id"] = json!(profile_id);
    }
    dispatch_complete(ui, "bot.create", params, move |res| match res {
        Ok(val) => {
            if let Some(mut d) = ui.chats.new_bot.try_get() {
                d.saving = false;
                d.error.clear();
                let _ = ui.chats.new_bot.try_set(d);
            }
            let _ = ui.chats.new_bot_open.try_set(false);
            ui.notify("Bot created");
            if let Some(tid) = val["thread"]["id"].as_str() {
                open_thread(ui, tid.to_owned());
            } else if let Some(e) = ui.chats.epoch.try_get() {
                let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
            }
        }
        Err(err) => {
            if let Some(mut d) = ui.chats.new_bot.try_get() {
                d.saving = false;
                d.error = err;
                let _ = ui.chats.new_bot.try_set(d);
            }
        }
    });
}

pub fn switch_drawer_tab(ui: Ui, tab: DrawerTab) {
    ui.chats.drawer_tab.set(tab);
    if tab == DrawerTab::Memory {
        let bot_id = ui.chats.bot_settings.with_untracked(|s| s.bot_id.clone());
        if !bot_id.is_empty() {
            let loaded = ui
                .chats
                .bot_memory
                .with_untracked(|m| m.bot_id == bot_id && !m.loading && m.revision > 0);
            if !loaded {
                load_bot_memory(ui, bot_id);
            }
        }
    }
}

pub fn load_bot_memory(ui: Ui, bot_id: String) {
    ui.chats.bot_memory.set(BotMemoryDraft {
        bot_id: bot_id.clone(),
        content: String::new(),
        revision: 0,
        loading: true,
        saving: false,
        dirty: false,
        error: String::new(),
    });
    if !ui.has_rpc_dispatcher() {
        ui.chats.bot_memory.update(|m| {
            m.loading = false;
            m.revision = 1;
        });
        return;
    }
    let bid_cb = bot_id.clone();
    ui.spawn(async move {
        let res = ui
            .call_pane_rpc("bot.memory.get", json!({ "bot_id": bot_id }))
            .await;
        match res {
            Ok(val) => {
                let mem: BotMemory =
                    serde_json::from_value(val["memory"].clone()).unwrap_or(BotMemory {
                        bot_id: bid_cb.clone(),
                        content: String::new(),
                        revision: 1,
                        updated_at: 0,
                    });
                let _ = ui.chats.bot_memory.try_set(BotMemoryDraft {
                    bot_id: bid_cb,
                    content: mem.content,
                    revision: mem.revision,
                    loading: false,
                    saving: false,
                    dirty: false,
                    error: String::new(),
                });
            }
            Err(err) => {
                if let Some(mut m) = ui.chats.bot_memory.try_get() {
                    m.loading = false;
                    m.error = err.to_string();
                    let _ = ui.chats.bot_memory.try_set(m);
                }
            }
        }
    });
}

pub fn select_bot_profile(ui: Ui, profile_id: String) {
    let trimmed = profile_id.trim().to_owned();
    if trimmed.is_empty() {
        return;
    }
    let bot_id = ui.chats.bot_settings.with_untracked(|s| s.bot_id.clone());
    ui.chats.bot_settings.update(|s| {
        s.profile_id = trimmed.clone();
        s.error.clear();
    });
    if bot_id.is_empty() {
        return;
    }
    let params = json!({
        "bot_id": bot_id,
        "profile_id": trimmed,
    });
    dispatch_complete(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.notify("AI engine updated");
        }
        Err(err) => {
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.error = err.to_string();
                let _ = ui.chats.bot_settings.try_set(s);
            }
        }
    });
}

pub fn save_bot_settings(ui: Ui) {
    let draft = ui.chats.bot_settings.get_untracked();
    if draft.bot_id.is_empty() || draft.saving {
        return;
    }
    ui.chats.bot_settings.update(|s| {
        s.saving = true;
        s.error.clear();
    });
    let params = json!({
        "bot_id": draft.bot_id,
        "name": draft.name.trim(),
        "profile_id": draft.profile_id.trim(),
        "role_instruction": draft.role_instruction,
        "permission_policy": draft.permission_policy,
    });
    dispatch_complete(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.saving = false;
                s.dirty = false;
                s.error.clear();
                let _ = ui.chats.bot_settings.try_set(s);
            }
            ui.notify("Bot settings saved");
        }
        Err(err) => {
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.saving = false;
                s.error = err.to_string();
                let _ = ui.chats.bot_settings.try_set(s);
            }
        }
    });
}

pub fn save_bot_memory(ui: Ui) {
    let draft = ui.chats.bot_memory.get_untracked();
    if draft.bot_id.is_empty() || draft.saving {
        return;
    }
    ui.chats.bot_memory.update(|m| {
        m.saving = true;
        m.error.clear();
    });
    let mut params = json!({
        "bot_id": draft.bot_id,
        "content": draft.content,
    });
    if draft.revision > 0 {
        params["expected_revision"] = json!(draft.revision);
    }
    dispatch_complete(ui, "bot.memory.update", params, move |res| match res {
        Ok(val) => {
            let rev = val["memory"]["revision"]
                .as_u64()
                .unwrap_or(draft.revision + 1);
            if let Some(mut m) = ui.chats.bot_memory.try_get() {
                m.saving = false;
                m.dirty = false;
                m.revision = rev;
                m.error.clear();
                let _ = ui.chats.bot_memory.try_set(m);
            }
            ui.notify("Bot memory saved");
        }
        Err(err) => {
            if let Some(mut m) = ui.chats.bot_memory.try_get() {
                m.saving = false;
                m.error = err.to_string();
                let _ = ui.chats.bot_memory.try_set(m);
            }
        }
    });
}

/// Resolve a Chief split-brain conflict by keeping `keep_host_id` as Primary Host and
/// demoting all other active Chief hosts.
pub fn resolve_chief_conflict(ui: Ui, keep_host_id: String) {
    if ui.chats.conflict_busy.get_untracked() {
        return;
    }
    ui.chats.conflict_busy.set(true);
    let active_hosts = crate::backend::active_chief_hosts();
    ui.spawn(async move {
        let keep = keep_host_id.clone();
        let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            for hid in active_hosts {
                if hid == keep {
                    continue;
                }
                let _ = crate::backend::migrate_chief(&hid, &keep, true);
            }
            Ok(())
        })
        .await;
        let _ = ui.chats.conflict_busy.try_set(false);
        match res {
            Ok(Ok(())) => {
                ui.notify("Primary Host updated");
                crate::presenter::refresh(ui);
            }
            Ok(Err(err)) => {
                ui.operation_error.set(err.to_string());
            }
            Err(err) => {
                ui.operation_error.set(err.to_string());
            }
        }
    });
}

pub fn thread_is_briefing_message(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|p| match p {
        ChatContentPart::RichEmbed(e) => {
            e.kind.contains("briefing") || e.kind.contains("digest") || e.kind.contains("summary")
        }
        ChatContentPart::Text { text } => {
            text.starts_with("# Briefing") || text.starts_with("## Briefing")
        }
        _ => false,
    })
}

pub fn message_has_action_card(msg: &ChatMessage) -> bool {
    msg.parts
        .iter()
        .any(|p| matches!(p, ChatContentPart::ActionCard(_)))
}

pub fn open_resource_ref(ui: Ui, resource: &ResourceRef) {
    match resource.kind.as_str() {
        "card" => {
            if let Some(scope) = resource.scope_id.as_deref()
                && !scope.is_empty()
            {
                ui.project.set(scope.to_owned());
            }
            ui.open_card(resource.id.clone());
        }
        "project" => {
            ui.project.set(resource.id.clone());
            ui.open_board();
        }
        _ => {}
    }
}

pub fn thread_scope_project_id(snapshot: &Snapshot, thread_id: &str) -> Option<String> {
    snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .and_then(|t| match &t.owner {
            ThreadOwner::Resource(r) => r.scope_id.clone(),
            ThreadOwner::Bot { .. } => t.scope_id.clone(),
        })
}

pub fn format_json_compact(value: &Value) -> String {
    if value.is_null() {
        return String::new();
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}
