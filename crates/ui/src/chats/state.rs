use crate::presenter::{Ui, dispatch_complete};
use canban_types::{
    AcpSessionState, Bot, BotMemory, CHIEF_BOT_ID, CHIEF_THREAD_ID, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, PendingActionStatus, PermissionPolicy, ResourceRef,
    Snapshot, ThreadOwner, bot_thread_id,
};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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

#[derive(Clone, Copy)]
pub struct State {
    pub selected_thread: Signal<String>,
    pub chief_filter: Signal<ChiefFilter>,
    pub draft: Signal<String>,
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
    pub epoch: Signal<u64>,
    pub composer_focus: Signal<u64>,
    pub conflict_busy: Signal<bool>,
    request_seq: Stored<u64>,
}

impl State {
    pub fn new() -> Self {
        Self {
            selected_thread: signal(CHIEF_THREAD_ID.to_owned()),
            chief_filter: signal(ChiefFilter::All),
            draft: signal(String::new()),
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
            epoch: signal(0),
            composer_focus: signal(0),
            conflict_busy: signal(false),
            request_seq: stored(0),
        }
    }

    pub(crate) fn for_pane(self) -> Self {
        Self {
            selected_thread: signal(self.selected_thread.get_untracked()),
            chief_filter: signal(ChiefFilter::All),
            draft: signal(String::new()),
            pending_send_key: signal(None),
            drawer_open: signal(false),
            drawer_tab: signal(DrawerTab::Settings),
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
        return snapshot
            .bots
            .iter()
            .find(|b| strip_host_prefix(&b.id) == CHIEF_BOT_ID)
            .cloned();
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

pub fn open_chief(ui: Ui) {
    let tid = ui.snapshot.with_untracked(find_chief_thread_id);
    open_thread(ui, tid);
}

pub fn open_thread(ui: Ui, thread_id: String) {
    let selected = thread_id.clone();
    batch(move || {
        ui.chats.selected_thread.set(selected);
        ui.chats.pending_send_key.set(None);
        ui.chats.drawer_open.set(false);
        if ui.page.get_untracked() != "chats" {
            ui.navigate("chats");
        }
    });
    load_thread_messages(ui, thread_id, false);
}

pub fn init(ui: Ui) {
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

pub fn send_message(ui: Ui) {
    let text = ui.chats.draft.get_untracked();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let thread_id = ui.chats.selected_thread.get_untracked();
    if thread_id.is_empty() {
        return;
    }
    let now_ms = ui.now_ms();
    let req_key = ui
        .chats
        .pending_send_key
        .get_untracked()
        .unwrap_or_else(|| {
            let k = ui.chats.next_request_key("chat-send", now_ms);
            ui.chats.pending_send_key.set(Some(k.clone()));
            k
        });

    if !ui.has_rpc_dispatcher() {
        // Gallery / offline preview fallback.
        let next_seq = ui.chats.threads.with_untracked(|m| {
            m.get(&thread_id)
                .map(|s| s.highwater_sequence + 1)
                .unwrap_or(1)
        });
        let msg = ChatMessage {
            id: format!("preview-{next_seq}"),
            thread_id: thread_id.clone(),
            sequence: next_seq,
            client_request_key: Some(req_key),
            sender_kind: ChatSenderKind::User,
            sender_id: "user".into(),
            profile_id: None,
            parts: vec![ChatContentPart::Text {
                text: trimmed.to_owned(),
            }],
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
        ui.chats.draft.set(String::new());
        ui.chats.pending_send_key.set(None);
        return;
    }

    let tid_cb = thread_id.clone();
    let params = json!({
        "thread_id": thread_id,
        "text": trimmed,
        "client_request_key": req_key,
    });
    dispatch_complete(ui, "chat.send", params, move |res| {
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
            let _ = ui.chats.draft.try_set(String::new());
            let _ = ui.chats.pending_send_key.try_set(None);
            if let Some(e) = ui.chats.epoch.try_get() {
                let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
            }
        }
    });
}

pub fn cancel_streaming(ui: Ui, thread_id: String) {
    if thread_id.is_empty() {
        return;
    }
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

pub fn new_context(ui: Ui, thread_id: String) {
    if thread_id.is_empty() {
        return;
    }
    dispatch_complete(
        ui,
        "chat.new_context",
        json!({ "thread_id": thread_id }),
        move |res| {
            if res.is_ok() {
                ui.notify("Started new context");
                if let Some(e) = ui.chats.epoch.try_get() {
                    let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
                }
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
