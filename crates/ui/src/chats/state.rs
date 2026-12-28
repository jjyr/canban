//! Chats surface reactive state container, thread cache/delta sync, conversation CRUD, and composer dispatch.
//!
//! ## Owned Invariants & Boundaries
//! - **Cross-crate reactive contract**: The 22 `pub` fields on [`State`] are directly observed by
//!   `crates/sim` DST harnesses and Desktop/Mobile views; purely internal UI/sync signals are
//!   grouped into cohesive `pub(crate)` sub-structs (`catalog`, `popovers`, `turn_sync`,
//!   `sync_cursors`, `composer`, `actions_and_folds`, `bot_editor`, `channel`).
//! - **Split-pane isolation**: [`State::for_pane`] creates pane-local selection, composer draft,
//!   popover, and command signals while sharing host-wide thread caches, ACP runtimes, and sync cursors.
//! - **Delegated domain ownership**: ACP runtime/model catalog lives in [`super::acp_catalog`],
//!   Bot Settings & schedule CRUD lives in [`super::bot_settings`], and pure multi-host snapshot
//!   projections live in [`super::projection`] (re-exported here for path stability).
use crate::InFlightMutationKind;
use crate::presenter::{Ui, dispatch_complete_concurrent};
use base64::{Engine, engine::general_purpose::STANDARD};
use canban_types::{
    AcpSessionState, AppEvent, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThread, ChatThreadSummary, GLOBAL_PROJECT_ID, HostConnectionState,
    MAIN_THREAD_ID, OrchestratorConfig, PendingActionStatus, ResourceRef, Snapshot,
    ThreadOwner,
};
use nsh_core::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

use super::turn_engine::{
    self, DeltaTurnSettlement, FetchPageMode, FetchedMessagesReconcileInput, ThreadConfigQueue,
    TurnDispatchMode, TurnDispatchRequest, delta_matches_pending_turn, placeholder_request_key,
    send_payload_fingerprint_attachments, settled_highwater_sequence,
};
pub use super::turn_engine::{
    PendingTurnState, SettledTurnMarker, dispatch_thread_config_update, is_message_offline_queued,
    should_skip_thread_fetch, snapshot_active_suppressed_by_settled, thread_is_streaming_in_ui,
    thread_is_streaming_reactive,
};
pub(crate) use super::turn_engine::{
    apply_incremental_delta_to_messages, is_placeholder_message, merge_chat_messages_monotonic,
    reconcile_settled_turns_with_snapshot, send_payload_fingerprint,
    should_skip_thread_fetch_in_ui, sort_chat_messages_preserving_order,
};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use super::acp_catalog::{
    AGY_PLANNER_PREFERRED_MODELS, AGY_WORKER_PREFERRED_MODELS, effort_matches_level,
    extract_collapsed_model_effort,
};
pub(crate) use super::acp_catalog::{
    AcpCatalogState, acp_model_display_name, acp_model_options_for_runtime,
    acp_orchestrator_pill_summary, acp_orchestrator_role_models, canonical_acp_effort_value,
    collapse_acp_model_options, default_effort_for_acp_model, default_orchestrator_role_model,
    format_effort_label, is_any_orchestrator_model_id, is_effort_supported,
    normalize_selected_model_id, split_model_effort_suffix,
    supported_efforts_for_orchestrator_role,
};
pub use super::acp_catalog::{
    AcpChoiceOption, AcpRuntimeCapabilities, AcpRuntimeEntry, AcpRuntimesState, BotCommandsState,
    acp_runtimes_for_host, acp_runtimes_for_host_untracked, bot_acp_pill_label,
    bot_effective_acp_agent, bot_supports_image, commands_scope_key_for_thread,
    effective_acp_agent_for_thread, ensure_acp_runtimes_for_host, force_refresh_acp_runtimes,
    force_refresh_acp_runtimes_for_host, format_acp_pill_label, format_session_default_model_label,
    format_session_pill_label, has_available_acp_runtime, load_acp_commands,
    reasoning_effort_short_label, refresh_acp_runtimes, refresh_acp_runtimes_for_host,
    resolve_effective_display_effort, resolve_ui_session_config,
    resolve_ui_session_config_from_layers, set_default_acp_runtime,
    set_default_acp_runtime_for_host, supported_efforts_for_acp_model, thread_acp_pill_label,
    thread_bot_default_model_label, thread_default_effort_button_label, thread_effective_acp_agent,
    thread_effective_acp_model, thread_effective_orchestrator, thread_effective_reasoning_effort,
    thread_inherited_bot_effort, thread_supports_image,
};
pub(crate) use super::bot_settings::BotEditorState;
pub use super::bot_settings::{
    AcpAgentSelection, BotActivation, BotDraftMode, BotEditIdentity, BotOrigin, BotSettingsDraft,
    DeleteConfirmation, DraftSaveState, NewScheduleDraft, ScheduleActionState, ScheduleDraftState,
    create_bot_schedule, delete_bot, delete_bot_schedule, enable_bot,
    hydrate_and_record_created_bot, open_create_bot_drawer, open_create_bot_drawer_for_host,
    open_drawer, open_edit_bot_drawer, qualify_created_bot_value,
    reconcile_bot_settings_for_runtimes, run_bot_schedule, save_bot_settings, set_create_bot_host,
    switch_drawer_tab, toggle_bot_schedule, update_bot_acp_config, update_bot_orchestrator,
};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use super::projection::channel_platform_icon;
pub use super::projection::{
    MachineChatGroup, MachineProjectGroup, MultihostBotsProjection, ProjectedBot, ToolGroupSummary,
    bot_display_name, bot_for_thread, bot_has_custom_name, bot_is_primary_visible,
    bot_schedule_matches_bot, card_for_thread, card_id_for_thread, channel_account_belongs_to_host,
    channel_account_matches_bot, channel_binding_belongs_to_host, channel_binding_matches_bot,
    channel_pairing_belongs_to_host, collect_multihost_bots, conversation_project_id,
    effective_tool_call_status, external_thread_matches_bot, extract_message_copy_text,
    fallback_bot_thread_id, find_bot_primary_thread, find_bot_primary_thread_id,
    find_main_thread_id, find_main_thread_id_for_host, format_elapsed_streaming,
    format_json_compact, format_message_timestamp, group_chat_machines, group_projects_by_machine,
    is_disabled_host_connection, is_global_project, is_host_offline, is_main_bot, is_main_bot_id,
    is_main_thread_id, is_multi_host_workspace, is_operating_host_main_bot, is_outcome_report_tool,
    is_subagent_terminal, is_tool_activity_part, is_tool_call_done, is_tool_call_failed,
    is_trailing_tool_group_active, is_visible_chat_thread, is_visible_pending_action,
    is_visible_pending_action_for_host, main_display_name, needs_you_count,
    needs_you_count_all_hosts, needs_you_count_for_host, operating_host_id,
    operating_host_id_from_snapshot, ordered_target_hosts, pending_action_host,
    pending_action_matches_bot, rendered_chat_thread_ids, rendered_chat_thread_ids_all_hosts,
    resolve_card_thread_id, resolve_host_display_name, streaming_phase_and_start,
    streaming_phase_for_message, strip_host_prefix, summarize_tool_call_group,
    thread_active_acp_state, thread_is_streaming, thread_matches_bot, thread_scope_project_id,
    visible_chats_unread_count, visible_chats_unread_count_all_hosts,
    visible_chats_unread_count_for_host,
};

pub const LEGACY_CHIEF_BOT_ID: &str = "chief";
pub const LEGACY_CHIEF_THREAD_ID: &str = "thread:bot:chief";

pub const DESKTOP_CHAT_CACHE_MAX_THREADS: usize = 24;
pub const DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD: usize = 300;
pub const DESKTOP_CHAT_CACHE_MAX_EXPANDED_MESSAGES_PER_THREAD: usize = 4_000;
const DESKTOP_CHAT_EXPANDED_UI_MAX_ENTRIES: usize = 256;

const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DrawerTab {
    #[default]
    General,
    Channels,
    Schedules,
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

pub const INPUT_HISTORY_CAP: usize = 100;

/// Bounded, deterministic composer prompt history with live-draft stashing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputHistory {
    entries: VecDeque<String>,
    cursor: Option<usize>,
    stashed_draft: Option<String>,
    last_applied: Option<String>,
}

impl InputHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> &VecDeque<String> {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn stashed_draft(&self) -> Option<&str> {
        self.stashed_draft.as_deref()
    }

    pub fn push(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.back().map(String::as_str) != Some(trimmed) {
            self.entries.push_back(trimmed.to_owned());
            while self.entries.len() > INPUT_HISTORY_CAP {
                self.entries.pop_front();
            }
        }
        self.reset_cursor();
    }

    pub fn navigate_up(&mut self, current_draft: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        if self.cursor.is_none() && !current_draft.is_empty() {
            return None;
        }
        let next_idx = match self.cursor {
            None => {
                self.stashed_draft = Some(current_draft.to_owned());
                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(idx) => idx - 1,
        };
        self.cursor = Some(next_idx);
        let value = self.entries.get(next_idx).cloned()?;
        self.last_applied = Some(value.clone());
        Some(value)
    }

    pub fn navigate_down(&mut self, _current_draft: &str) -> Option<String> {
        let idx = self.cursor?;
        if idx + 1 < self.entries.len() {
            let next_idx = idx + 1;
            self.cursor = Some(next_idx);
            let value = self.entries.get(next_idx).cloned()?;
            self.last_applied = Some(value.clone());
            Some(value)
        } else {
            self.cursor = None;
            let restored = self.stashed_draft.take().unwrap_or_default();
            self.last_applied = None;
            Some(restored)
        }
    }

    pub fn reset_cursor(&mut self) {
        self.cursor = None;
        self.stashed_draft = None;
        self.last_applied = None;
    }

    pub fn on_draft_changed(&mut self, draft: &str) {
        if self.cursor.is_some() && self.last_applied.as_deref() != Some(draft) {
            self.reset_cursor();
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadMessagesState {
    pub messages: Vec<ChatMessage>,
    pub loading: bool,
    pub initialized: bool,
    pub highwater_sequence: u64,
    pub has_more_before: bool,
    pub loading_older: bool,
    pub history_expanded: bool,
    pub error: String,
}

/// Per-pane UI popover and inline rename dialog state.
#[derive(Clone, Copy)]
pub(crate) struct ChatPopoverState {
    pub(crate) needs_you_collapsed: Signal<bool>,
    pub(crate) acp_picker_open: Signal<bool>,
    pub(crate) conv_menu_open: Signal<bool>,
    pub(crate) branch_picker_open: Signal<bool>,
    pub(crate) rename_conv_open: Signal<bool>,
    pub(crate) rename_conv_thread_id: Signal<String>,
    pub(crate) rename_conv_title: Signal<String>,
}

impl ChatPopoverState {
    pub(crate) fn new() -> Self {
        Self {
            needs_you_collapsed: signal(false),
            acp_picker_open: signal(false),
            conv_menu_open: signal(false),
            branch_picker_open: signal(false),
            rename_conv_open: signal(false),
            rename_conv_thread_id: signal(String::new()),
            rename_conv_title: signal(String::new()),
        }
    }
}

/// Turn dispatch, stop/creation in-flight tracking, session usage, and reload coordination.
#[derive(Clone, Copy)]
pub(crate) struct TurnSyncState {
    pub(crate) stopping_threads: Signal<BTreeSet<String>>,
    pub(crate) creating_conversations: Signal<BTreeSet<String>>,
    pub(crate) pending_send_key: Signal<Option<(String, String)>>,
    pub(crate) pending_send_keys_by_thread: Signal<BTreeMap<String, (String, String)>>,
    pub(crate) session_usage: Signal<BTreeMap<String, canban_types::SessionTokenUsage>>,
    pub(super) thread_config_queue: Stored<ThreadConfigQueue>,
    pub(super) pending_thread_reloads: Stored<BTreeSet<String>>,
    pub(super) suppress_next_drain: Stored<BTreeSet<String>>,
    pub(super) request_seq: Stored<u64>,
}

impl TurnSyncState {
    pub(crate) fn new() -> Self {
        Self {
            stopping_threads: signal(BTreeSet::new()),
            creating_conversations: signal(BTreeSet::new()),
            pending_send_key: signal(None),
            pending_send_keys_by_thread: signal(BTreeMap::new()),
            session_usage: signal(BTreeMap::new()),
            thread_config_queue: stored(ThreadConfigQueue::default()),
            pending_thread_reloads: stored(BTreeSet::new()),
            suppress_next_drain: stored(BTreeSet::new()),
            request_seq: stored(0),
        }
    }

    pub(crate) fn for_pane(self) -> Self {
        Self {
            pending_send_key: signal(None),
            ..self
        }
    }
}

/// Reconnect resync epochs, delta sequence cursors, non-delta sync notifications, and thread cache LRU.
#[derive(Clone, Copy)]
pub(crate) struct ChatSyncCursors {
    pub(crate) resync_epochs: Signal<BTreeMap<String, u64>>,
    pub(crate) pending_resync_hosts: Stored<BTreeSet<String>>,
    pub(crate) delta_seq: Signal<u64>,
    /// Monotonic `(seq, thread_id)` notification bumped exclusively by non-`ChatDelta`
    /// mutations to `threads[thread_id].messages` so Mobile's local `messages` signal stays
    /// synchronized without reacting to `ChatDelta` writes (which stay on `delta_seq`).
    pub(crate) thread_messages_sync: Signal<(u64, String)>,
    pub(super) thread_lru: Stored<VecDeque<String>>,
}

impl ChatSyncCursors {
    pub(crate) fn new() -> Self {
        Self {
            resync_epochs: signal(BTreeMap::new()),
            pending_resync_hosts: stored(BTreeSet::new()),
            delta_seq: signal(0),
            thread_messages_sync: signal((0, String::new())),
            thread_lru: stored(VecDeque::new()),
        }
    }
}

/// Per-thread stashed text drafts and image attachments.
#[derive(Clone, Copy)]
pub(crate) struct ThreadComposerBuffers {
    pub(crate) drafts_by_thread: Signal<BTreeMap<String, String>>,
    pub(crate) images_by_thread: Signal<BTreeMap<String, Vec<ChatImageAttachment>>>,
}

impl ThreadComposerBuffers {
    pub(crate) fn new() -> Self {
        Self {
            drafts_by_thread: signal(BTreeMap::new()),
            images_by_thread: signal(BTreeMap::new()),
        }
    }
}

/// ActionCard idempotency/in-flight resolution state and bounded thinking/tool expansion LRUs.
#[derive(Clone, Copy)]
pub(crate) struct ActionAndFoldState {
    pub(crate) resolution_keys: Stored<BTreeMap<(String, String), String>>,
    pub(crate) resolving_actions: Signal<BTreeSet<String>>,
    pub(crate) expanded_thinking: Signal<BTreeSet<String>>,
    pub(super) expanded_tools_lru: Stored<VecDeque<String>>,
    pub(super) expanded_thinking_lru: Stored<VecDeque<String>>,
}

impl ActionAndFoldState {
    pub(crate) fn new() -> Self {
        Self {
            resolution_keys: stored(BTreeMap::new()),
            resolving_actions: signal(BTreeSet::new()),
            expanded_thinking: signal(BTreeSet::new()),
            expanded_tools_lru: stored(VecDeque::new()),
            expanded_thinking_lru: stored(VecDeque::new()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct State {
    pub selected_thread: Signal<String>,
    pub sidebar_collapsed: Signal<bool>,
    pub draft: Signal<String>,
    pub queued_messages: Signal<BTreeMap<String, Vec<QueuedChatMessage>>>,
    pub cancelled_threads: Signal<BTreeSet<String>>,
    pub pending_turns: Signal<BTreeMap<String, PendingTurnState>>,
    pub settled_turns: Signal<BTreeMap<String, SettledTurnMarker>>,
    pub queued_stop_threads: Signal<BTreeSet<String>>,
    pub syncing_threads: Signal<BTreeSet<String>>,
    pub offline_queued_messages: Signal<BTreeMap<String, BTreeSet<String>>>,
    pub input_history: Stored<InputHistory>,
    pub input_history_browsing: Signal<bool>,
    pub expanded_tools: Signal<BTreeSet<String>>,
    pub threads: Signal<BTreeMap<String, ThreadMessagesState>>,
    pub acp_runtimes: Signal<AcpRuntimesState>,
    pub acp_runtimes_by_host: Signal<BTreeMap<String, AcpRuntimesState>>,
    pub drawer_open: Signal<bool>,
    pub drawer_tab: Signal<DrawerTab>,
    pub epoch: Signal<u64>,
    pub delta_log: Stored<VecDeque<(u64, String, ChatDeltaPatch)>>,
    pub composer_focus: Signal<u64>,
    pub bot_search: Signal<String>,
    pub orchestration: super::orchestration::OrchestrationInspectorState,
    pub(crate) channel: super::channel_state::ChannelState,
    pub(crate) catalog: AcpCatalogState,
    pub(crate) popovers: ChatPopoverState,
    pub(crate) turn_sync: TurnSyncState,
    pub(crate) sync_cursors: ChatSyncCursors,
    pub(crate) composer: ThreadComposerBuffers,
    pub(crate) actions_and_folds: ActionAndFoldState,
    pub(crate) bot_editor: BotEditorState,
}

impl State {
    pub fn new() -> Self {
        Self {
            selected_thread: signal(MAIN_THREAD_ID.to_owned()),
            sidebar_collapsed: signal(false),
            draft: signal(String::new()),
            queued_messages: signal(BTreeMap::new()),
            cancelled_threads: signal(BTreeSet::new()),
            pending_turns: signal(BTreeMap::new()),
            settled_turns: signal(BTreeMap::new()),
            queued_stop_threads: signal(BTreeSet::new()),
            syncing_threads: signal(BTreeSet::new()),
            offline_queued_messages: signal(BTreeMap::new()),
            input_history: stored(InputHistory::new()),
            input_history_browsing: signal(false),
            expanded_tools: signal(BTreeSet::new()),
            threads: signal(BTreeMap::new()),
            acp_runtimes: signal(AcpRuntimesState::default()),
            acp_runtimes_by_host: signal(BTreeMap::new()),
            drawer_open: signal(false),
            drawer_tab: signal(DrawerTab::General),
            epoch: signal(0),
            delta_log: stored(VecDeque::new()),
            composer_focus: signal(0),
            bot_search: signal(String::new()),
            orchestration: super::orchestration::OrchestrationInspectorState::new(),
            channel: super::channel_state::ChannelState::new(),
            catalog: AcpCatalogState::new(),
            popovers: ChatPopoverState::new(),
            turn_sync: TurnSyncState::new(),
            sync_cursors: ChatSyncCursors::new(),
            composer: ThreadComposerBuffers::new(),
            actions_and_folds: ActionAndFoldState::new(),
            bot_editor: BotEditorState::new(),
        }
    }

    pub(crate) fn for_pane(self) -> Self {
        Self {
            selected_thread: signal(self.selected_thread.get_untracked()),
            sidebar_collapsed: signal(false),
            draft: signal(String::new()),
            drawer_open: signal(false),
            drawer_tab: signal(DrawerTab::General),
            composer_focus: signal(0),
            bot_search: signal(String::new()),
            orchestration: self.orchestration.for_pane(),
            channel: self.channel.for_pane(),
            catalog: self.catalog.for_pane(),
            popovers: ChatPopoverState::new(),
            turn_sync: self.turn_sync.for_pane(),
            ..self
        }
    }

    pub(crate) fn next_request_key(self, prefix: &str, now_ms: u64) -> String {
        let seq = self.turn_sync.request_seq.with(|n| *n).wrapping_add(1);
        self.turn_sync.request_seq.replace(seq);
        format!("{prefix}-{now_ms}-{seq}")
    }

    pub(crate) fn mark_suppress_next_drain(self, thread_id: &str) {
        let tid = thread_id.to_owned();
        let _ = self.turn_sync.suppress_next_drain.try_with(|s| {
            s.insert(tid);
        });
    }

    pub(crate) fn take_suppress_next_drain(self, thread_id: &str) -> bool {
        self.turn_sync
            .suppress_next_drain
            .try_with(|s| s.remove(thread_id))
            .unwrap_or(false)
    }

    pub(crate) fn clear_suppress_next_drain(self, thread_id: &str) {
        let _ = self.turn_sync.suppress_next_drain.try_with(|s| {
            s.remove(thread_id);
        });
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

pub fn open_main(ui: Ui) {
    let Some(snap) = ui.snapshot.try_get() else {
        return;
    };
    let hosts = ui.hosts.get_untracked();
    let op_host = operating_host_id(&hosts, &snap);
    let tid = find_main_thread_id_for_host(&snap, &op_host);
    open_thread(ui, tid);
}

pub fn open_chief(ui: Ui) {
    open_main(ui);
}

pub fn update_conversation_orchestrator(
    ui: Ui,
    thread_id: String,
    orchestrator: Option<OrchestratorConfig>,
) {
    if thread_id.is_empty() {
        return;
    }
    let normalized = orchestrator.and_then(OrchestratorConfig::into_non_empty);
    let mut params = json!({
        "thread_id": thread_id,
        "orchestrator": match normalized.as_ref() {
            Some(cfg) => json!(cfg),
            None => Value::Null,
        },
    });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    if !ui.has_rpc_dispatcher() {
        if let Some(mut snap) = ui.snapshot.try_get() {
            if let Some(th) =
                crate::presenter::submission::ensure_thread_summary_mut(&mut snap, &thread_id)
            {
                th.orchestrator = normalized;
            }
            let _ = ui.snapshot.try_set(snap);
        }
        ui.notify("Orchestrator updated");
        return;
    }
    dispatch_thread_config_update(
        ui,
        thread_id,
        params,
        InFlightMutationKind::ThreadOrchestrator {
            orchestrator: normalized,
        },
        move |res| match res {
            Ok(_) => {
                ui.notify("Orchestrator updated");
            }
            Err(err) => {
                ui.notify_error(format!("Failed to update orchestrator: {err}"));
            }
        },
    );
}

pub fn update_conversation_effort(ui: Ui, thread_id: String, reasoning_effort: Option<String>) {
    if thread_id.is_empty() {
        return;
    }
    let normalized = reasoning_effort
        .as_deref()
        .and_then(canonical_acp_effort_value)
        .map(str::to_owned);
    let mut params = json!({
        "thread_id": thread_id,
        "reasoning_effort": match normalized.as_deref() {
            Some(v) => json!(v),
            None => Value::Null,
        },
    });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    if !ui.has_rpc_dispatcher() {
        if let Some(mut snap) = ui.snapshot.try_get() {
            if let Some(th) =
                crate::presenter::submission::ensure_thread_summary_mut(&mut snap, &thread_id)
            {
                th.reasoning_effort = normalized;
            }
            let _ = ui.snapshot.try_set(snap);
        }
        ui.notify("Effort updated");
        return;
    }
    dispatch_thread_config_update(
        ui,
        thread_id,
        params,
        InFlightMutationKind::ThreadEffort {
            reasoning_effort: normalized,
        },
        move |res| match res {
            Ok(_) => {
                ui.notify("Effort updated");
            }
            Err(err) => {
                ui.notify_error(format!("Failed to update effort: {err}"));
            }
        },
    );
}

pub fn update_thread_worktree(ui: Ui, thread_id: String, selected_worktree_path: Option<String>) {
    if thread_id.is_empty() {
        return;
    }
    let normalized = selected_worktree_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut params = json!({
        "thread_id": thread_id,
        "selected_worktree_path": match normalized.as_deref() {
            Some(v) => json!(v),
            None => Value::Null,
        },
    });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    if !ui.has_rpc_dispatcher() {
        if let Some(mut snap) = ui.snapshot.try_get() {
            if let Some(th) =
                crate::presenter::submission::ensure_thread_summary_mut(&mut snap, &thread_id)
            {
                th.selected_worktree_path = normalized;
            }
            let _ = ui.snapshot.try_set(snap);
        }
        return;
    }
    dispatch_thread_config_update(
        ui,
        thread_id,
        params,
        InFlightMutationKind::ThreadWorktree {
            selected_worktree_path: normalized,
        },
        move |res| {
            if let Err(err) = res {
                ui.notify_error(format!("Failed to switch branch: {err}"));
            }
        },
    );
}

pub fn remote_host_for_thread(ui: Ui, thread_id: &str) -> Option<String> {
    if let Some((host, _)) = canban_types::split_qualified_host_id(thread_id)
        && !host.is_empty()
        && host != "local"
    {
        return Some(host.to_owned());
    }
    ui.snapshot.with_untracked(|snap| {
        let host = snap.host_of(thread_id);
        if !host.is_empty() && host != "local" {
            return Some(host.to_owned());
        }
        if let Some(b) = bot_for_thread(snap, thread_id) {
            let bh = snap.host_of(&b.id);
            if !bh.is_empty() && bh != "local" {
                return Some(bh.to_owned());
            }
        }
        card_for_thread(snap, thread_id)
            .map(|c| snap.card_host(&c.id))
            .filter(|h| !h.is_empty() && *h != "local")
            .map(str::to_owned)
    })
}

pub fn open_thread(ui: Ui, thread_id: String) {
    open_thread_inner(ui, thread_id, true);
}

/// Resolve and open a Task (Card) conversation (`thread:card:<card_id>`) directly in Chats,
/// even if the thread summary has not yet been created in `snapshot.chat_threads`.
pub fn open_card_conversation(ui: Ui, card_id: String) {
    let tid = ui
        .snapshot
        .with_untracked(|s| resolve_card_thread_id(s, &card_id));
    open_thread(ui, tid);
}

fn open_thread_inner(ui: Ui, thread_id: String, fetch_messages: bool) {
    let Some(prev_tid) = ui.chats.selected_thread.try_get() else {
        return;
    };
    let selected = thread_id.clone();
    let prev_draft = if prev_tid != selected {
        let stashed = ui
            .chats
            .input_history
            .try_with(|h| {
                h.is_browsing()
                    .then(|| h.stashed_draft().unwrap_or_default().to_owned())
            })
            .flatten();
        reset_input_history_cursor(ui);
        stashed.unwrap_or_else(|| ui.chats.draft.try_get().unwrap_or_default())
    } else {
        ui.chats.draft.try_get().unwrap_or_default()
    };
    // Synchronously hydrate from local/client read cache BEFORE switching `selected_thread`
    // so the very first render of the target conversation shows cached messages at 0ms
    // without flashing "Loading…".
    if !selected.is_empty() {
        hydrate_thread_from_cache(ui, &selected);
    }
    let was_fetching_before = ui
        .chats
        .threads
        .with_untracked(|map| map.get(&selected).is_some_and(|st| st.loading))
        || ui
            .chats
            .syncing_threads
            .with_untracked(|s| s.contains(&selected));
    let scoped_project = ui
        .snapshot
        .with_untracked(|s| thread_scope_project_id(s, &selected));
    #[cfg(not(target_arch = "wasm32"))]
    let card_worktree = ui.snapshot.with_untracked(|s| {
        let card = card_for_thread(s, &selected)?;
        let pid = card.project_id.trim();
        if pid.is_empty() || is_global_project(pid) {
            return None;
        }
        let wt_path = card
            .worktree
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .or_else(|| {
                card.workspace
                    .as_ref()
                    .map(|w| w.path.trim())
                    .filter(|p| !p.is_empty())
            })?;
        let branch = card
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .or_else(|| {
                card.workspace
                    .as_ref()
                    .and_then(|w| w.branch.as_deref())
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
            })
            .unwrap_or_default()
            .to_owned();
        Some(crate::files::WorkbenchWorktreeTarget {
            project_id: pid.to_owned(),
            worktree_path: wt_path.to_owned(),
            branch,
        })
    });
    let switched_thread = prev_tid != selected;
    batch(move || {
        if !prev_tid.is_empty() && switched_thread {
            let mut next_draft = String::new();
            if let Some(mut map) = ui.chats.composer.drafts_by_thread.try_get() {
                if prev_draft.is_empty() {
                    map.remove(&prev_tid);
                } else {
                    map.insert(prev_tid.clone(), prev_draft.clone());
                }
                next_draft = map.get(&selected).cloned().unwrap_or_default();
                let _ = ui.chats.composer.drafts_by_thread.try_set(map);
            }
            let prev_key = ui.chats.turn_sync.pending_send_key.try_get().flatten();
            let mut next_key = None;
            if let Some(mut key_map) = ui.chats.turn_sync.pending_send_keys_by_thread.try_get() {
                if let Some(k) = prev_key
                    && !prev_draft.trim().is_empty()
                {
                    key_map.insert(prev_tid.clone(), k);
                } else if prev_draft.trim().is_empty() {
                    // Only remove when composer was cleared without a background failure restoring a key.
                    key_map.remove(&prev_tid);
                }
                next_key = key_map.get(&selected).cloned();
                let _ = ui
                    .chats
                    .turn_sync
                    .pending_send_keys_by_thread
                    .try_set(key_map);
            }
            let _ = ui.chats.draft.try_set(next_draft);
            let _ = ui.chats.turn_sync.pending_send_key.try_set(next_key);
            #[cfg(not(target_arch = "wasm32"))]
            {
                let _ = ui.files.workbench_worktree.try_set(card_worktree.clone());
                if scoped_project.is_none() {
                    let _ = ui.files.workbench_project.try_set(None);
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if card_worktree.is_some() {
                let _ = ui.files.workbench_worktree.try_set(card_worktree);
            }
            if scoped_project.is_some() {
                let _ = ui.files.workbench_project.try_set(None);
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = scoped_project;
        if switched_thread {
            ui.chats.orchestration.close();
        }
        let _ = ui.chats.selected_thread.try_set(selected);
        let _ = ui.chats.popovers.acp_picker_open.try_set(false);
        let _ = ui.chats.popovers.conv_menu_open.try_set(false);
        let _ = ui.chats.popovers.branch_picker_open.try_set(false);
        let _ = ui.chats.popovers.rename_conv_open.try_set(false);
        let _ = ui.chats.drawer_open.try_set(false);
        if ui.page.try_get().as_deref() != Some("chats") {
            ui.navigate("chats");
        }
    });
    touch_thread_lru(ui, &thread_id);
    if fetch_messages {
        let is_fetching_now = ui
            .chats
            .threads
            .with_untracked(|map| map.get(&thread_id).is_some_and(|st| st.loading))
            || ui
                .chats
                .syncing_threads
                .with_untracked(|s| s.contains(&thread_id));
        // If `init`'s reactive `selected_thread` effect already started the single fetch
        // during `batch`, do not fire a second duplicate request or queue `pending_thread_reloads`.
        if !(!was_fetching_before && is_fetching_now) {
            let already_initialized = ui
                .chats
                .threads
                .with_untracked(|map| map.get(&thread_id).is_some_and(|st| st.initialized));
            load_thread_messages_inner(ui, thread_id, already_initialized, false);
        }
    }
}

/// Returns the canonical General conversation scope key for `host_id`:
/// - `""` or `"local"` -> `GLOBAL_PROJECT_ID` (`"__global"`)
/// - remote host `<h>` -> `qualify_host_id(h, GLOBAL_PROJECT_ID)` (`"host::<h>::__global"`)
pub fn general_scope_for_host(host_id: &str) -> String {
    let trimmed = host_id.trim();
    if trimmed.is_empty() || trimmed == "local" {
        GLOBAL_PROJECT_ID.to_owned()
    } else {
        canban_types::qualify_host_id(trimmed, GLOBAL_PROJECT_ID)
    }
}

/// Returns the display label for a General thread on `host_id`, consistent with
/// `Snapshot::project_display_name` (`"General · <host>"` for remote hosts, `"General"` for local).
pub fn general_display_name(snapshot: &Snapshot, host_id: &str) -> String {
    let trimmed = host_id.trim();
    if trimmed.is_empty() || trimmed == "local" {
        "General".to_owned()
    } else {
        let display = snapshot.host_display_name(trimmed).trim();
        let label = if display.is_empty() { trimmed } else { display };
        format!("General · {label}")
    }
}

/// Canonical accessibility / tooltip label for a machine's `General [+]` button when idle.
pub fn general_create_button_label(machine_name: &str) -> String {
    format!("New {machine_name} General conversation")
}

/// Canonical accessibility / tooltip label for a machine's `General [+]` button while creating.
pub fn general_creating_button_label(machine_name: &str, ellipsis: bool) -> String {
    if ellipsis {
        format!("Creating {machine_name} General conversation…")
    } else {
        format!("Creating {machine_name} General conversation")
    }
}

/// Normalize a conversation creation scope (`GLOBAL_PROJECT_ID` for local General,
/// `host::<host>::__global` for remote General, or trimmed `project_id`).
pub fn normalize_conversation_scope(project_id: &str) -> String {
    let trimmed = project_id.trim();
    if trimmed.is_empty() {
        return GLOBAL_PROJECT_ID.to_owned();
    }
    if let Some((host, raw)) = canban_types::split_qualified_host_id(trimmed)
        && (raw.trim().is_empty() || is_global_project(raw))
    {
        return general_scope_for_host(host);
    }
    if let Some(raw) = trimmed.strip_prefix("local::")
        && (raw.trim().is_empty() || is_global_project(raw))
    {
        return GLOBAL_PROJECT_ID.to_owned();
    }
    if is_global_project(trimmed) {
        GLOBAL_PROJECT_ID.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Resolves a conversation scope against `ui`'s current operating host so unqualified
/// General scopes (`""`, `"__global"`, `"__global__"`) map to `general_scope_for_host(&operating_host)`.
pub fn resolve_conversation_scope(ui: Ui, project_id: &str) -> String {
    let normalized = normalize_conversation_scope(project_id);
    if normalized == GLOBAL_PROJECT_ID {
        let hosts = ui.hosts.get_untracked();
        let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
        general_scope_for_host(&op_host)
    } else {
        normalized
    }
}

/// Resolves the target host ID (`"local"` or a remote host ID) for a resolved conversation scope key.
pub fn conversation_scope_host(ui: Ui, scope_key: &str) -> String {
    if is_global_project(scope_key) {
        if let Some((host, _)) = canban_types::split_qualified_host_id(scope_key) {
            let trimmed = host.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        return "local".to_owned();
    }
    let resolved = ui
        .snapshot
        .with_untracked(|s| s.project_host(scope_key).to_owned());
    if resolved == "local"
        && let Some((host, _)) = canban_types::split_qualified_host_id(scope_key)
        && !host.is_empty()
    {
        host.to_owned()
    } else {
        resolved
    }
}

/// Reactively returns whether a `chat.thread.create` request is currently in flight for `project_id`.
pub fn is_creating_conversation(ui: Ui, project_id: &str) -> bool {
    let normalized = normalize_conversation_scope(project_id);
    let scope = if normalized == GLOBAL_PROJECT_ID {
        let op_host = ui.hosts.with(|hosts| {
            if hosts.iter().any(|h| h.is_local || h.id == "local") {
                Some("local".to_owned())
            } else if let Some(h) = hosts.iter().find(|h| !h.is_offline()) {
                Some(h.id.clone())
            } else {
                hosts.first().map(|h| h.id.clone())
            }
        });
        let op_host = op_host.unwrap_or_else(|| ui.snapshot.with(operating_host_id_from_snapshot));
        general_scope_for_host(&op_host)
    } else {
        normalized
    };
    ui.chats
        .turn_sync
        .creating_conversations
        .with(|set| set.contains(&scope))
}

/// Non-reactively returns whether a `chat.thread.create` request is currently in flight for `project_id`.
pub fn is_creating_conversation_untracked(ui: Ui, project_id: &str) -> bool {
    let scope = resolve_conversation_scope(ui, project_id);
    ui.chats
        .turn_sync
        .creating_conversations
        .with_untracked(|set| set.contains(&scope))
}

/// Reactively returns the set of normalized project scopes currently creating a conversation.
pub fn creating_conversation_scopes(ui: Ui) -> BTreeSet<String> {
    ui.chats.turn_sync.creating_conversations.get()
}

pub(crate) fn start_creating_conversation(ui: Ui, scope: &str) -> bool {
    if ui
        .chats
        .turn_sync
        .creating_conversations
        .with_untracked(|set| set.contains(scope))
    {
        return false;
    }
    let scope = scope.to_owned();
    ui.chats.turn_sync.creating_conversations.update(|set| {
        set.insert(scope);
    });
    true
}

pub(crate) fn finish_creating_conversation(ui: Ui, scope: &str) {
    if let Some(mut set) = ui.chats.turn_sync.creating_conversations.try_get()
        && set.remove(scope)
    {
        let _ = ui.chats.turn_sync.creating_conversations.try_set(set);
    }
}

/// Returns an error message if `host_id` refers to a remote host currently known offline.
pub fn offline_remote_host_error(ui: Ui, host_id: &str) -> Option<String> {
    let host_id = host_id.trim();
    if host_id.is_empty() || host_id == "local" {
        return None;
    }
    let summary = ui
        .hosts
        .with_untracked(|hs| hs.iter().find(|h| h.id == host_id).cloned())
        .or_else(|| {
            ui.snapshot
                .with_untracked(|s| s.client.summary_for_host(host_id).cloned())
        })?;
    if !summary.is_local && summary.is_offline() {
        let display = if summary.name.trim().is_empty() {
            host_id.to_owned()
        } else {
            summary.name
        };
        let msg = match summary.connection {
            HostConnectionState::Offline { .. } => {
                format!("Host '{display}' is currently offline")
            }
            _ => format!(
                "Host '{display}' is currently unavailable ({})",
                summary.connection.short_status()
            ),
        };
        return Some(msg);
    }
    None
}

/// Immediately create a new blank conversation under General (`GLOBAL_PROJECT_ID` or
/// `general_scope_for_host(host_id)`) or a Project, open it, and focus the composer without any modal form.
pub fn create_conversation(ui: Ui, project_id: String) {
    let scope_key = resolve_conversation_scope(ui, &project_id);
    if is_creating_conversation_untracked(ui, &scope_key) {
        return;
    }
    let target_host = conversation_scope_host(ui, &scope_key);
    let is_general = is_global_project(&scope_key);
    let rpc_project_id = if is_general {
        GLOBAL_PROJECT_ID.to_owned()
    } else {
        scope_key.clone()
    };
    let now_ms = ui.now_ms();

    if !ui.has_rpc_dispatcher() {
        let conv_id = ui.chats.next_request_key("conv", now_ms);
        let thread_id = format!("thread:{conv_id}");
        let summary = ChatThreadSummary {
            id: thread_id.clone(),
            owner: ThreadOwner::conversation(conv_id, rpc_project_id.clone()),
            scope_id: Some(rpc_project_id),
            bot_id: None,
            title: "New conversation".to_owned(),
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
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms,
        };
        if let Some(mut snap) = ui.snapshot.try_get() {
            snap.client
                .record_entity_host(thread_id.clone(), target_host.clone());
            snap.chat_threads.push(summary);
            let _ = ui.snapshot.try_set(snap);
        }
        if ui.chats.epoch.try_get().is_some() {
            ui.chats.threads.update(|map| {
                map.entry(thread_id.clone())
                    .or_insert_with(|| ThreadMessagesState {
                        initialized: true,
                        ..Default::default()
                    });
            });
            touch_thread_lru(ui, &thread_id);
            evict_chat_thread_cache_lru(ui);
        }
        open_thread_inner(ui, thread_id, false);
        if let Some(n) = ui.chats.composer_focus.try_get() {
            let _ = ui.chats.composer_focus.try_set(n.wrapping_add(1));
        }
        return;
    }

    if !start_creating_conversation(ui, &scope_key) {
        return;
    }

    let mut params = json!({ "project_id": rpc_project_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }

    dispatch_complete_concurrent(ui, "chat.thread.create", params, move |res| {
        finish_creating_conversation(ui, &scope_key);
        match res {
            Ok(val) => {
                let offline_queued = crate::presenter::is_true_offline_queued(&val);
                let created = serde_json::from_value::<ChatThread>(val["thread"].clone()).ok();
                let target_tid = created
                    .as_ref()
                    .map(|t| t.id.clone())
                    .or_else(|| val["thread"]["id"].as_str().map(str::to_owned));
                if let Some(th) = created
                    && let Some(mut snap) = ui.snapshot.try_get()
                {
                    snap.client
                        .entity_hosts
                        .entry(th.id.clone())
                        .or_insert_with(|| target_host.clone());
                    if !snap.chat_threads.iter().any(|t| t.id == th.id) {
                        snap.chat_threads.push(ChatThreadSummary {
                            id: th.id,
                            owner: th.owner,
                            scope_id: th.scope_id,
                            bot_id: th.bot_id,
                            title: th.title,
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
                            acp_agent: th.acp_agent,
                            acp_model: th.acp_model,
                            reasoning_effort: th.reasoning_effort,
                            orchestrator: th.orchestrator,
                            archived: th.archived,
                            external_channel: th.external_channel,
                            selected_worktree_path: None,
                            created_at: th.created_at,
                        });
                    }
                    let _ = ui.snapshot.try_set(snap);
                }
                if let Some(tid) = target_tid {
                    if ui.chats.epoch.try_get().is_some() {
                        ui.chats.threads.update(|map| {
                            map.entry(tid.clone())
                                .or_insert_with(|| ThreadMessagesState {
                                    initialized: true,
                                    ..Default::default()
                                });
                        });
                        touch_thread_lru(ui, &tid);
                        evict_chat_thread_cache_lru(ui);
                    }
                    open_thread_inner(ui, tid, false);
                    if let Some(n) = ui.chats.composer_focus.try_get() {
                        let _ = ui.chats.composer_focus.try_set(n.wrapping_add(1));
                    }
                } else if offline_queued {
                    if ui.toast.with_untracked(String::is_empty) {
                        ui.notify("Queued for reconnect");
                    }
                } else if let Some(e) = ui.chats.epoch.try_get() {
                    let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
                }
            }
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        }
    });
}

pub fn update_conversation(
    ui: Ui,
    thread_id: String,
    title: Option<String>,
    archived: Option<bool>,
    acp_agent: Option<Option<String>>,
    acp_model: Option<Option<String>>,
) {
    if thread_id.is_empty() {
        return;
    }
    let trimmed_title = title.and_then(|t| {
        let s = t.trim().to_owned();
        (!s.is_empty()).then_some(s)
    });
    let mut params = json!({ "thread_id": thread_id });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    if let Some(ref t) = trimmed_title {
        params["title"] = json!(t);
    }
    if let Some(a) = archived {
        params["archived"] = json!(a);
    }
    if let Some(ref agent_opt) = acp_agent {
        params["acp_agent"] = match agent_opt {
            Some(v) if !v.trim().is_empty() => json!(v.trim()),
            _ => Value::Null,
        };
        if acp_model.is_none() {
            params["acp_model"] = Value::Null;
        }
    }
    if let Some(ref model_opt) = acp_model {
        params["acp_model"] = match model_opt {
            Some(v) if !v.trim().is_empty() => json!(v.trim()),
            _ => Value::Null,
        };
    }

    let thread_host = remote_host_for_thread(ui, &thread_id).unwrap_or_else(|| {
        ui.snapshot
            .with_untracked(|s| s.host_of(&thread_id).to_owned())
    });
    let (reset_effort, clear_orchestrator) = if acp_agent.is_some() || acp_model.is_some() {
        let (thread_snap, bot_snap) = ui.snapshot.with_untracked(|snap| {
            let th = snap
                .chat_threads
                .iter()
                .find(|t| t.id == thread_id)
                .cloned();
            let b = bot_for_thread(snap, &thread_id);
            (th, b)
        });
        let rt_state = acp_runtimes_for_host_untracked(ui, &thread_host);
        let next_agent = if let Some(ref agent_opt) = acp_agent {
            agent_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    bot_snap
                        .as_ref()
                        .map(|b| bot_effective_acp_agent(b, &rt_state))
                        .unwrap_or_else(|| "agy".to_owned())
                })
        } else if let Some(ref th) = thread_snap {
            thread_effective_acp_agent(th, bot_snap.as_ref(), &rt_state)
        } else if !rt_state.default_acp_agent.trim().is_empty() {
            rt_state.default_acp_agent.clone()
        } else {
            "agy".to_owned()
        };
        let next_model: Option<String> = if let Some(ref model_opt) = acp_model {
            let explicit = model_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            explicit.or_else(|| {
                if acp_agent.is_some() {
                    None
                } else {
                    bot_snap.as_ref().and_then(|b| {
                        let bot_agent = bot_effective_acp_agent(b, &rt_state);
                        if next_agent.eq_ignore_ascii_case(&bot_agent) {
                            b.model
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        } else {
                            None
                        }
                    })
                }
            })
        } else if acp_agent.is_some() {
            None
        } else {
            thread_snap
                .as_ref()
                .and_then(|th| thread_effective_acp_model(th, bot_snap.as_ref(), &rt_state))
        };
        let current_eff = thread_snap
            .as_ref()
            .and_then(|th| th.reasoning_effort.as_deref());
        let next_is_orch = next_model
            .as_deref()
            .is_some_and(is_any_orchestrator_model_id);
        let reset_eff = if acp_agent.is_some() || next_is_orch {
            true
        } else if let Some(rt) = rt_state.runtime(&next_agent)
            && rt.capabilities.is_some()
        {
            let supported = supported_efforts_for_acp_model(rt, next_model.as_deref());
            !is_effort_supported(&supported, current_eff)
        } else {
            false
        };
        // Match backend `chat_thread_update_rpc`: whenever `acp_model` is updated to anything
        // other than an explicit orchestrator model (including `null` / reverting to Default),
        // clear the thread's own `orchestrator` override so optimistic state matches the server.
        let explicit_model_is_orch = acp_model
            .as_ref()
            .and_then(|m| m.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(is_any_orchestrator_model_id);
        let clear_orch = acp_agent.is_some() || (acp_model.is_some() && !explicit_model_is_orch);
        (reset_eff, clear_orch)
    } else {
        (false, false)
    };
    if reset_effort {
        params["reasoning_effort"] = Value::Null;
    }
    if clear_orchestrator {
        params["orchestrator"] = Value::Null;
    }

    let apply_local = {
        let tid = thread_id.clone();
        let trimmed_title = trimmed_title.clone();
        let acp_agent = acp_agent.clone();
        let acp_model = acp_model.clone();
        move || {
            if let Some(mut snap) = ui.snapshot.try_get() {
                if let Some(th) =
                    crate::presenter::submission::ensure_thread_summary_mut(&mut snap, &tid)
                {
                    if let Some(ref t) = trimmed_title {
                        th.title = t.clone();
                    }
                    if let Some(a) = archived {
                        th.archived = a;
                    }
                    if let Some(ref agent_opt) = acp_agent {
                        th.acp_agent = agent_opt
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        if acp_model.is_none() {
                            th.acp_model = None;
                        }
                    }
                    if let Some(ref model_opt) = acp_model {
                        th.acp_model = model_opt
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                    if reset_effort {
                        th.reasoning_effort = None;
                    }
                    if clear_orchestrator {
                        th.orchestrator = None;
                    }
                }
                let _ = ui.snapshot.try_set(snap);
            }
            if archived == Some(true)
                && ui.chats.selected_thread.try_get().as_deref() == Some(tid.as_str())
            {
                open_main(ui);
            }
        }
    };

    let toast_msg = if archived == Some(true) {
        "Conversation archived"
    } else if archived == Some(false) {
        "Conversation unarchived"
    } else if trimmed_title.is_some() {
        "Conversation renamed"
    } else {
        "Runtime updated"
    };

    if !ui.has_rpc_dispatcher() {
        apply_local();
        let _ = ui.chats.popovers.rename_conv_open.try_set(false);
        ui.notify(toast_msg);
        return;
    }

    if archived.is_none() && (acp_agent.is_some() || acp_model.is_some()) {
        let eff_agent = acp_agent.as_ref().and_then(|o| {
            o.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let eff_model = if let Some(ref model_opt) = acp_model {
            Some(
                model_opt
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            )
        } else if acp_agent.is_some() {
            Some(None)
        } else {
            None
        };
        let in_flight_kind = InFlightMutationKind::ThreadSettingsUpdate {
            title: trimmed_title.clone(),
            acp_agent: eff_agent,
            acp_model: eff_model,
            reasoning_effort: reset_effort.then_some(None),
            orchestrator: clear_orchestrator.then_some(None),
        };
        let _ = ui.chats.popovers.rename_conv_open.try_set(false);
        dispatch_thread_config_update(
            ui,
            thread_id,
            params,
            in_flight_kind,
            move |res| match res {
                Ok(_) => {
                    ui.notify(toast_msg);
                    refresh_acp_runtimes_for_host(ui, &thread_host);
                }
                Err(err) => {
                    ui.notify_error(format!("Failed to update conversation: {err}"));
                }
            },
        );
        return;
    }

    if ui.is_entity_mutating_untracked(&thread_id) {
        return;
    }

    let in_flight_kind = if let Some(arch) = archived {
        Some(InFlightMutationKind::ThreadArchive { archived: arch })
    } else {
        trimmed_title
            .as_ref()
            .map(|t| InFlightMutationKind::ThreadRename { title: t.clone() })
    };
    let was_selected = ui.chats.selected_thread.try_get().as_deref() == Some(thread_id.as_str());
    let guard = in_flight_kind.map(|kind| ui.begin_in_flight_guard(thread_id.clone(), kind));
    let _ = ui.chats.popovers.rename_conv_open.try_set(false);
    if archived == Some(true) && was_selected {
        open_main(ui);
    }

    let tid_cb = thread_id.clone();
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| match res {
        Ok(_) => {
            if let Some(guard) = guard {
                guard.finish(true, None);
            }
            if archived == Some(true)
                && ui.chats.selected_thread.try_get().as_deref() == Some(tid_cb.as_str())
            {
                open_main(ui);
            }
            ui.notify(toast_msg);
        }
        Err(err) => {
            let notice = Some(format!("Failed to update conversation: {err}"));
            if let Some(guard) = guard {
                guard.finish(false, notice);
            } else if let Some(msg) = notice {
                ui.notify_error(msg);
            }
            if archived == Some(true) && was_selected {
                open_thread(ui, tid_cb);
            }
        }
    });
}

fn clear_thread_local_state(ui: Ui, tid: &str) {
    turn_engine::clear_thread_turn_state(ui, tid);
}

pub fn delete_conversation(ui: Ui, thread_id: String) {
    if thread_id.is_empty() || is_main_thread_id(&thread_id) {
        return;
    }
    let remove_local = {
        let tid = thread_id.clone();
        move || {
            if let Some(mut snap) = ui.snapshot.try_get() {
                snap.chat_threads.retain(|t| t.id != tid);
                let _ = ui.snapshot.try_set(snap);
            }
            clear_thread_local_state(ui, &tid);
            if ui.chats.selected_thread.try_get().as_deref() == Some(tid.as_str()) {
                open_main(ui);
            }
        }
    };

    if !ui.has_rpc_dispatcher() {
        remove_local();
        let _ = ui.chats.popovers.conv_menu_open.try_set(false);
        ui.notify("Conversation deleted");
        return;
    }

    if ui.is_entity_mutating_untracked(&thread_id) {
        return;
    }

    let was_selected = ui.chats.selected_thread.try_get().as_deref() == Some(thread_id.as_str());
    let guard = ui.begin_in_flight_guard(thread_id.clone(), InFlightMutationKind::ThreadDelete);
    let _ = ui.chats.popovers.conv_menu_open.try_set(false);
    if was_selected {
        open_main(ui);
    }

    let mut params = json!({ "thread_id": thread_id });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    let tid_cb = thread_id.clone();
    dispatch_complete_concurrent(ui, "chat.thread.delete", params, move |res| match res {
        Ok(_) => {
            clear_thread_local_state(ui, &tid_cb);
            guard.finish(true, None);
            ui.notify("Conversation deleted");
        }
        Err(err) => {
            guard.finish(false, Some(format!("Failed to delete conversation: {err}")));
            if was_selected {
                open_thread(ui, tid_cb);
            }
        }
    });
}

pub fn open_rename_conversation(ui: Ui, thread_id: String, current_title: String) {
    batch(move || {
        let _ = ui.chats.popovers.conv_menu_open.try_set(false);
        let _ = ui.chats.popovers.rename_conv_thread_id.try_set(thread_id);
        let _ = ui.chats.popovers.rename_conv_title.try_set(current_title);
        let _ = ui.chats.popovers.rename_conv_open.try_set(true);
    });
}

pub fn close_rename_conversation(ui: Ui) {
    let _ = ui.chats.popovers.rename_conv_open.try_set(false);
}

pub fn toggle_sidebar(ui: Ui) {
    ui.chats.sidebar_collapsed.update(|c| *c = !*c);
}

pub fn init(ui: Ui) {
    // Auto-collapse workspace sidebar on narrow windows only,
    // while keeping manual toggles working and preserving the left sidebar when right workbench opens.
    let prev_narrow = stored(false);
    effect(move || {
        let narrow = ui.narrow.get();
        let was_narrow = prev_narrow.replace(narrow);
        if narrow && !was_narrow {
            ui.chats.sidebar_collapsed.set(true);
        } else if !narrow && was_narrow {
            ui.chats.sidebar_collapsed.set(false);
        }
    });

    // Keep per-thread draft map synchronized with the active thread's draft,
    // and reset composer input-history cursor whenever the user edits the draft manually.
    effect(move || {
        let tid = ui.chats.selected_thread.get();
        let text = ui.chats.draft.get();
        let _ = ui
            .chats
            .input_history
            .try_with(|h| h.on_draft_changed(&text));
        sync_input_history_browsing(ui);
        if tid.is_empty() {
            return;
        }
        ui.chats.composer.drafts_by_thread.update(|map| {
            let needs_update = match map.get(&tid) {
                Some(existing) => existing != &text,
                None => !text.is_empty(),
            };
            if needs_update {
                if text.is_empty() {
                    map.remove(&tid);
                } else {
                    map.insert(tid.clone(), text.clone());
                }
            }
        });
        let imgs = ui
            .chats
            .composer
            .images_by_thread
            .with(|m| m.get(&tid).cloned().unwrap_or_default());
        let cur_fp = send_payload_fingerprint_attachments(&text, &imgs);
        turn_engine::invalidate_stale_pending_send_key(ui, &tid, &cur_fp);
    });

    // Reconcile `queued_stop_threads` once a host reconnects or the thread is no longer streaming.
    effect(move || {
        let _ = ui.host_previews.connect_epochs.get();
        let has_queued = ui.chats.queued_stop_threads.with(|s| !s.is_empty());
        if !has_queued {
            return;
        }
        let to_clear: Vec<String> = ui.chats.queued_stop_threads.with_untracked(|queued| {
            let settled = ui.chats.settled_turns.get();
            ui.snapshot.with(|snap| {
                queued
                    .iter()
                    .filter(|tid| {
                        let host = snap.host_of(tid);
                        let host_online = !snap.is_host_offline(host);
                        let suppressed = settled
                            .get(tid.as_str())
                            .is_some_and(|m| snapshot_active_suppressed_by_settled(snap, tid, m));
                        let still_streaming = !suppressed && thread_is_streaming(snap, tid, &[]);
                        host_online && !still_streaming
                    })
                    .cloned()
                    .collect()
            })
        });
        if !to_clear.is_empty() {
            ui.chats.queued_stop_threads.update(|s| {
                for tid in &to_clear {
                    s.remove(tid);
                }
            });
        }
    });

    // Reconcile confirmed native-steer `pending_turns` (`is_native_steer && assistant_message_id.is_none()`)
    // once the snapshot reports the thread's ACP session settled non-active (`Idle` / `Failed` / `Closed`)
    // and no `Streaming` message remains. Prevents a zero-output native steer on an active or background
    // thread from stranding a stuck spinner or blocking FIFO queue auto-drain, while never pruning
    // an in-flight RPC (`is_native_steer == false`) or a mid-fallback `Interrupted` gap.
    effect(move || {
        let has_native_steer_pending = ui.chats.pending_turns.with(|m| {
            m.values()
                .any(|p| p.is_native_steer && p.assistant_message_id.is_none())
        });
        if !has_native_steer_pending {
            return;
        }
        let to_clear: Vec<String> = ui.chats.pending_turns.with_untracked(|pending_map| {
            ui.snapshot.with(|snap| {
                ui.chats.threads.with(|threads| {
                    pending_map
                        .iter()
                        .filter_map(|(tid, pending)| {
                            if !pending.is_native_steer || pending.assistant_message_id.is_some() {
                                return None;
                            }
                            if thread_active_acp_state(snap, tid).is_some() {
                                return None;
                            }
                            let summary_state = snap
                                .chat_threads
                                .iter()
                                .find(|t| t.id == *tid)
                                .and_then(|t| t.active_acp_state);
                            // Keep armed across the brief `Interrupted` window during native-steer
                            // rejection fallback (`cancel_acp_turn_and_reserve_steer -> prepare_acp_turn`)
                            // unless the user explicitly cancelled this thread.
                            if summary_state == Some(AcpSessionState::Interrupted)
                                && !ui
                                    .chats
                                    .cancelled_threads
                                    .with_untracked(|s| s.contains(tid))
                            {
                                return None;
                            }
                            let entry = threads.get(tid)?;
                            let has_streaming = entry
                                .messages
                                .iter()
                                .any(|m| m.status == ChatMessageStatus::Streaming);
                            if has_streaming {
                                return None;
                            }
                            let confirmed_user_msg = entry.messages.iter().any(|m| {
                                !is_placeholder_message(m)
                                    && m.client_request_key.as_deref()
                                        == Some(pending.request_key.as_str())
                            });
                            confirmed_user_msg.then(|| tid.clone())
                        })
                        .collect()
                })
            })
        });
        if !to_clear.is_empty() {
            ui.chats.pending_turns.update(|m| {
                for tid in &to_clear {
                    m.remove(tid);
                }
            });
        }
    });

    // Auto-drain FIFO queue across ALL threads with queued messages when a streaming turn finishes naturally.
    let was_streaming: Stored<BTreeMap<String, bool>> = stored(BTreeMap::new());
    let watched_stream_states = computed(move || {
        let mut watched: BTreeSet<String> = BTreeSet::new();
        let selected_tid = ui.chats.selected_thread.get();
        if !selected_tid.is_empty() {
            watched.insert(selected_tid);
        }
        ui.chats.queued_messages.with(|q| {
            for (tid, items) in q {
                if !tid.is_empty() && !items.is_empty() {
                    watched.insert(tid.clone());
                }
            }
        });
        ui.chats.pending_turns.with(|m| {
            for tid in m.keys() {
                if !tid.is_empty() {
                    watched.insert(tid.clone());
                }
            }
        });
        ui.chats.turn_sync.stopping_threads.with(|s| {
            for tid in s {
                if !tid.is_empty() {
                    watched.insert(tid.clone());
                }
            }
        });
        ui.chats.queued_stop_threads.with(|s| {
            for tid in s {
                if !tid.is_empty() {
                    watched.insert(tid.clone());
                }
            }
        });
        ui.chats.settled_turns.with(|m| {
            for tid in m.keys() {
                if !tid.is_empty() {
                    watched.insert(tid.clone());
                }
            }
        });

        watched
            .into_iter()
            .map(|tid| {
                let stopping = ui
                    .chats
                    .turn_sync
                    .stopping_threads
                    .with(|s| s.contains(&tid))
                    || ui.chats.queued_stop_threads.with(|s| s.contains(&tid));
                let streaming = thread_is_streaming_reactive(ui, &tid);
                (tid, streaming, stopping)
            })
            .collect::<Vec<_>>()
    });
    effect(move || {
        let states = watched_stream_states.get();
        let active_ids: BTreeSet<&str> = states.iter().map(|(tid, _, _)| tid.as_str()).collect();
        was_streaming.with(|m| {
            m.retain(|k, _| active_ids.contains(k.as_str()));
        });
        for (tid, now_streaming, is_stopping) in states {
            // While Stop (`chat.cancel`) is in flight or queued offline, NEVER consume
            // `cancelled_threads` or advance `was_streaming` on the local `pending_turns`
            // drop — otherwise the subsequent server settle triggers a double-transition
            // race and spuriously drains queued messages after Stop.
            if is_stopping {
                continue;
            }
            let prev = was_streaming.with(|m| {
                let prev = m.get(&tid).copied().unwrap_or(false);
                m.insert(tid.clone(), now_streaming);
                prev
            });
            if prev
                && !now_streaming
                && let Some(item) = turn_engine::try_auto_drain_next_queued(ui, &tid)
            {
                let restore = vec![item.clone()];
                send_payload_with_recovery(
                    ui,
                    tid,
                    item.text,
                    item.images,
                    "chat.send",
                    SendRecovery::RestoreQueue(restore),
                );
            }
        }
    });

    let selected = computed(move || {
        let on_chats = ui.page.get() == "chats";
        let tid = ui.chats.selected_thread.get();
        let epoch = ui.chats.epoch.get();
        let ready = ui.snapshot_ready.get();
        let (snapshot_catchup_seq, tid_host) = if on_chats && ready && !tid.is_empty() {
            ui.snapshot.with(|s| {
                let host = s.host_of(&tid);
                let host = if host.is_empty() {
                    "local".to_owned()
                } else {
                    host.to_owned()
                };
                let pending_local = ui
                    .chats
                    .pending_turns
                    .with_untracked(|m| m.contains_key(&tid));
                let catchup_seq = if pending_local || s.is_host_offline(&host) {
                    None
                } else {
                    s.chat_threads
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|t| t.last_sequence)
                        .filter(|&seq| {
                            ui.chats.threads.with_untracked(|m| {
                                m.get(&tid)
                                    .is_some_and(|st| st.initialized && seq > st.highwater_sequence)
                            })
                        })
                };
                (catchup_seq, host)
            })
        } else {
            (None, String::new())
        };
        let resync_epoch = if on_chats && ready && !tid_host.is_empty() {
            ui.chats.sync_cursors.resync_epochs.with(|map| {
                map.get(&tid_host)
                    .copied()
                    .unwrap_or(0)
                    .wrapping_add(map.get("*").copied().unwrap_or(0))
            })
        } else {
            0
        };
        (
            on_chats,
            tid,
            epoch,
            resync_epoch,
            ready,
            snapshot_catchup_seq,
        )
    });
    let last_actions_by_thread: Stored<BTreeMap<String, Vec<(String, PendingActionStatus)>>> =
        stored(BTreeMap::new());
    let last_selected_tid = stored(String::new());
    effect(move || {
        let (on_chats, tid, _epoch, _resync_epoch, ready, _snapshot_last_seq) = selected.get();
        if !on_chats || !ready {
            return;
        }
        let thread_valid = !tid.is_empty()
            && ui.snapshot.with_untracked(|s| {
                s.chat_threads.iter().any(|t| t.id == tid)
                    || card_for_thread(s, &tid).is_some()
                    || bot_for_thread(s, &tid).is_some()
            });
        let resolved_tid = if !thread_valid {
            let hosts = ui.hosts.get_untracked();
            let chief = ui.snapshot.with_untracked(|s| {
                let op_host = operating_host_id(&hosts, s);
                find_main_thread_id_for_host(s, &op_host)
            });
            if chief != tid {
                ui.chats.selected_thread.set(chief.clone());
            }
            chief
        } else {
            tid
        };
        if !resolved_tid.is_empty() {
            let tid_host = ui
                .snapshot
                .with_untracked(|s| s.host_of(&resolved_tid).to_owned());
            if !tid_host.is_empty() {
                ensure_acp_runtimes_for_host(ui, &tid_host);
            }
            let switched_thread = last_selected_tid.replace(resolved_tid.clone()) != resolved_tid;
            let resolved_actions: Vec<(String, PendingActionStatus)> =
                ui.snapshot.with_untracked(|s| {
                    s.pending_actions
                        .iter()
                        .filter(|a| a.thread_id == resolved_tid)
                        .map(|a| (a.id.clone(), a.status))
                        .collect()
                });
            let has_pending_action_change =
                last_actions_by_thread.with(|map| match map.get(&resolved_tid) {
                    Some(prev) if prev == &resolved_actions => false,
                    Some(_) => {
                        map.insert(resolved_tid.clone(), resolved_actions);
                        true
                    }
                    None => {
                        map.insert(resolved_tid.clone(), resolved_actions);
                        false
                    }
                });
            let offline_and_initialized = !switched_thread
                && ui
                    .snapshot
                    .with_untracked(|s| s.is_host_offline(s.host_of(&resolved_tid)))
                && ui
                    .chats
                    .threads
                    .with_untracked(|m| m.get(&resolved_tid).is_some_and(|st| st.initialized));
            if !offline_and_initialized {
                load_thread_messages_inner(ui, resolved_tid, true, has_pending_action_change);
            }
        }
        let hosts = ui.hosts.get_untracked();
        let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
        ensure_acp_runtimes_for_host(ui, &op_host);
    });

    // Keep the Right split-pane's selected thread synchronized on `ui.chats.epoch` / `resync`
    // bumps and Right-pane thread switches (even when the Left pane is on another page/thread).
    #[cfg(not(target_arch = "wasm32"))]
    {
        let right_selected = computed(move || {
            let ready = ui.snapshot_ready.get();
            let epoch = ui.chats.epoch.get();
            let other = ui.other_visible_pane().and_then(|pane| {
                let on_chats = pane.page.get() == "chats";
                let tid = pane.chats.selected_thread.get();
                (on_chats && !tid.is_empty()).then_some(tid)
            });
            let (snapshot_catchup_seq, tid_host) = other
                .as_deref()
                .filter(|_| ready)
                .map(|tid| {
                    ui.snapshot.with(|s| {
                        let host = s.host_of(tid);
                        let host = if host.is_empty() {
                            "local".to_owned()
                        } else {
                            host.to_owned()
                        };
                        let pending_local = ui
                            .chats
                            .pending_turns
                            .with_untracked(|m| m.contains_key(tid));
                        let catchup_seq = if pending_local || s.is_host_offline(&host) {
                            None
                        } else {
                            s.chat_threads
                                .iter()
                                .find(|t| t.id == tid)
                                .map(|t| t.last_sequence)
                                .filter(|&seq| {
                                    ui.chats.threads.with_untracked(|m| {
                                        m.get(tid).is_some_and(|st| {
                                            st.initialized && seq > st.highwater_sequence
                                        })
                                    })
                                })
                        };
                        (catchup_seq, host)
                    })
                })
                .unwrap_or_else(|| (None, String::new()));
            let resync_epoch = if ready && !tid_host.is_empty() {
                ui.chats.sync_cursors.resync_epochs.with(|map| {
                    map.get(&tid_host)
                        .copied()
                        .unwrap_or(0)
                        .wrapping_add(map.get("*").copied().unwrap_or(0))
                })
            } else {
                0
            };
            (ready, epoch, resync_epoch, other, snapshot_catchup_seq)
        });
        effect(move || {
            let (ready, _epoch, _resync_epoch, Some(other_tid), _snapshot_last_seq) =
                right_selected.get()
            else {
                return;
            };
            if !ready {
                return;
            }
            if ui.page.get_untracked() == "chats"
                && ui.chats.selected_thread.get_untracked() == other_tid
            {
                return;
            }
            let offline_and_initialized = ui
                .snapshot
                .with_untracked(|s| s.is_host_offline(s.host_of(&other_tid)))
                && ui
                    .chats
                    .threads
                    .with_untracked(|m| m.get(&other_tid).is_some_and(|st| st.initialized));
            if !offline_and_initialized {
                load_thread_messages_inner(ui, other_tid, true, false);
            }
        });
    }

    // Listen for `bot_commands` push events so the active Bot's slash command list
    // refreshes live whenever an ACP session advertises updated commands/skills.
    if let Some(mut events_rx) = ui.subscribe_backend() {
        ui.spawn(async move {
            while let Some(first) = events_rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = events_rx.try_recv() {
                    batch.push(more);
                }
                let mut matched = false;
                let mut last_bot_id: Option<String> = None;
                let mut saw_wildcard = false;
                for ev in batch {
                    if let Some(AppEvent::Changed {
                        topic: "bot_commands" | "resync",
                        card_id,
                    }) = ev.app_event()
                    {
                        matched = true;
                        match card_id {
                            Some(id) => last_bot_id = Some(id.clone()),
                            None => saw_wildcard = true,
                        }
                    }
                }
                if matched {
                    let Some((seq, _)) = ui.chats.catalog.commands_event.try_get() else {
                        break;
                    };
                    let target = if saw_wildcard { None } else { last_bot_id };
                    let _ = ui
                        .chats
                        .catalog
                        .commands_event
                        .try_set((seq.wrapping_add(1), target));
                }
            }
        });
    }
}

pub(super) fn touch_thread_lru(ui: Ui, thread_id: &str) {
    if thread_id.is_empty() {
        return;
    }
    let _ = ui.chats.sync_cursors.thread_lru.try_with(|lru| {
        if lru.back().map(String::as_str) == Some(thread_id) {
            return;
        }
        lru.retain(|id| id != thread_id);
        lru.push_back(thread_id.to_owned());
    });
}

/// Notifies observers (such as Mobile's `thread_view_inner`) that `threads[thread_id].messages`
/// changed outside `apply_chat_delta_event` (e.g. `load_thread_messages`, `send_payload`,
/// `hydrate_thread_from_cache`, `stop_turn`, or action-card updates).
pub(crate) fn notify_thread_messages_synced(ui: Ui, thread_id: &str) {
    if ui.chats.epoch.try_get().is_none() {
        return;
    }
    let next = ui
        .chats
        .sync_cursors
        .thread_messages_sync
        .with_untracked(|(seq, _)| seq.wrapping_add(1));
    let _ = ui
        .chats
        .sync_cursors
        .thread_messages_sync
        .try_set((next, thread_id.to_owned()));
}

fn other_pane_selected_thread(ui: Ui) -> Option<(String, bool)> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        ui.chats.epoch.try_get()?;
        ui.other_visible_pane().map(|other| {
            let tid = other.chats.selected_thread.try_get().unwrap_or_default();
            let on_chats = other.page.try_get().as_deref() == Some("chats");
            (tid, on_chats)
        })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = ui;
        None
    }
}

fn is_thread_viewed_on_chats(ui: Ui, thread_id: &str) -> bool {
    let left = ui.page.try_get().as_deref() == Some("chats")
        && ui.chats.selected_thread.try_get().as_deref() == Some(thread_id);
    if left {
        return true;
    }
    other_pane_selected_thread(ui).is_some_and(|(tid, on_chats)| on_chats && tid == thread_id)
}

pub(super) fn thread_messages_cap(entry: &ThreadMessagesState) -> usize {
    if entry.history_expanded {
        DESKTOP_CHAT_CACHE_MAX_EXPANDED_MESSAGES_PER_THREAD
    } else {
        DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD
    }
}

pub(super) fn trim_thread_messages(entry: &mut ThreadMessagesState) {
    let cap = thread_messages_cap(entry);
    if entry.messages.len() <= cap {
        return;
    }
    let before_len = entry.messages.len();
    let mut excess = entry.messages.len() - cap;
    entry.messages.retain(|m| {
        if excess > 0 && !is_placeholder_message(m) {
            excess -= 1;
            false
        } else {
            true
        }
    });
    if entry.messages.len() < before_len {
        entry.has_more_before = true;
    }
}

pub(crate) fn evict_chat_thread_cache_lru(ui: Ui) {
    if ui.chats.epoch.try_get().is_none() {
        return;
    }
    let selected_tid = ui.chats.selected_thread.try_get().unwrap_or_default();
    let other_selected_tid = other_pane_selected_thread(ui)
        .map(|(tid, _)| tid)
        .unwrap_or_default();
    let needs_work = ui.chats.threads.with_untracked(|map| {
        map.len() > DESKTOP_CHAT_CACHE_MAX_THREADS
            || map
                .values()
                .any(|st| st.messages.len() > thread_messages_cap(st))
    });
    if !needs_work {
        return;
    }
    let syncing_snapshot = ui.chats.syncing_threads.get_untracked();
    ui.chats.threads.update(|map| {
        for entry in map.values_mut() {
            trim_thread_messages(entry);
        }
        while map.len() > DESKTOP_CHAT_CACHE_MAX_THREADS {
            let can_evict = |id: &str| {
                id != selected_tid.as_str()
                    && (other_selected_tid.is_empty() || id != other_selected_tid.as_str())
                    && !syncing_snapshot.contains(id)
                    && map.get(id).is_some_and(|st| {
                        !st.loading && !st.messages.iter().any(is_placeholder_message)
                    })
            };
            let mut victim: Option<String> = None;
            let _ = ui.chats.sync_cursors.thread_lru.try_with(|lru| {
                if let Some(pos) = lru.iter().position(|id| can_evict(id.as_str())) {
                    victim = lru.remove(pos);
                }
            });
            if victim.is_none() {
                victim = map.keys().find(|k| can_evict(k.as_str())).cloned();
            }
            let Some(evict_id) = victim else {
                break;
            };
            map.remove(&evict_id);
            let _ = ui.chats.sync_cursors.thread_lru.try_with(|lru| {
                lru.retain(|id| id != &evict_id);
            });
        }
        let _ = ui.chats.sync_cursors.thread_lru.try_with(|lru| {
            lru.retain(|id| map.contains_key(id));
        });
    });
}

/// Resolve the canonical UI thread key for an incoming `ChatDelta` event from `host_id`.
///
/// Prefers `<host_id>::<tid>` when that qualified key exists in `snapshot.chat_threads`,
/// `snapshot.entity_hosts`, `cached_threads`, or `selected_thread` (collision case such as
/// `thread:bot:main`). Otherwise matches the unqualified `tid` when it belongs to `host_id`
/// or is present in `cached_threads` / `selected_thread` for a non-local thread.
pub fn resolve_chat_delta_thread_key(
    snapshot: &Snapshot,
    cached_threads: &BTreeMap<String, ThreadMessagesState>,
    selected_thread: &str,
    host_id: &str,
    thread_id: &str,
) -> String {
    let tid = thread_id.trim();
    if tid.is_empty()
        || host_id.is_empty()
        || host_id == "local"
        || canban_types::split_qualified_host_id(tid).is_some()
    {
        return tid.to_owned();
    }
    let qualified = canban_types::qualify_host_id(host_id, tid);
    let has_qualified = selected_thread == qualified
        || cached_threads.contains_key(&qualified)
        || snapshot.chat_threads.iter().any(|t| t.id == qualified)
        || snapshot.client.entity_hosts.contains_key(&qualified);
    if has_qualified {
        return qualified;
    }
    let unqualified_in_snapshot = snapshot.chat_threads.iter().any(|t| t.id == tid);
    let has_unqualified_for_host = if unqualified_in_snapshot {
        snapshot.host_of(tid) == host_id
    } else {
        snapshot.client.host_for(tid) == Some(host_id)
            || ((selected_thread == tid || cached_threads.contains_key(tid))
                && !snapshot.client.entity_hosts.contains_key(tid)
                && !is_main_thread_id(tid))
    };
    if has_unqualified_for_host {
        return tid.to_owned();
    }
    if unqualified_in_snapshot || is_main_thread_id(tid) {
        qualified
    } else {
        tid.to_owned()
    }
}

fn record_chat_delta_for_observers(ui: Ui, thread_id: &str, patch: ChatDeltaPatch) {
    let Some(prev) = ui.chats.sync_cursors.delta_seq.try_get() else {
        return;
    };
    let next = prev.wrapping_add(1);
    let _ = ui.chats.delta_log.try_with(|log| {
        log.push_back((next, thread_id.to_owned(), patch));
        while log.len() > 256 {
            log.pop_front();
        }
    });
    let _ = ui.chats.sync_cursors.delta_seq.try_set(next);
}

pub fn apply_chat_delta_event(
    ui: Ui,
    host_id: &str,
    thread_id: &str,
    patch: Option<Value>,
    message: Option<Value>,
) {
    let tid = thread_id.trim();
    if tid.is_empty() {
        return;
    }
    let selected_tid = ui.chats.selected_thread.try_get().unwrap_or_default();
    let other_pane = other_pane_selected_thread(ui);
    let other_selected_tid = other_pane
        .as_ref()
        .map(|(tid, _)| tid.as_str())
        .unwrap_or("");
    let qualified_tid = ui.snapshot.with_untracked(|snap| {
        ui.chats.threads.with_untracked(|cached| {
            let primary = resolve_chat_delta_thread_key(snap, cached, &selected_tid, host_id, tid);
            if primary != selected_tid
                && !other_selected_tid.is_empty()
                && other_selected_tid != selected_tid
            {
                let alt =
                    resolve_chat_delta_thread_key(snap, cached, other_selected_tid, host_id, tid);
                if alt == other_selected_tid {
                    return alt;
                }
            }
            primary
        })
    });

    let left_selected = selected_tid == qualified_tid;
    let right_selected = !other_selected_tid.is_empty() && other_selected_tid == qualified_tid;
    let is_selected = left_selected || right_selected;
    let on_chats = (left_selected && ui.page.try_get().as_deref() == Some("chats"))
        || (right_selected && other_pane.as_ref().is_some_and(|(_, on)| *on));

    let parsed_patch = patch
        .and_then(|v| serde_json::from_value::<ChatDeltaPatch>(v).ok())
        .or_else(|| {
            message
                .and_then(|v| serde_json::from_value::<ChatMessage>(v).ok())
                .map(|message| ChatDeltaPatch::FullMessage { message })
        });
    let Some(delta_patch) = parsed_patch else {
        if is_selected {
            load_thread_messages_inner(ui, qualified_tid, true, true);
        }
        return;
    };

    if ui.chats.epoch.try_get().is_none() {
        return;
    }

    if let ChatDeltaPatch::SessionTokenUsage { session_usage } = delta_patch {
        ui.chats.turn_sync.session_usage.update(|map| {
            if let Some(su) = session_usage {
                map.insert(qualified_tid.clone(), su);
            } else {
                map.remove(&qualified_tid);
            }
        });
        return;
    }

    let (delta_clears_pending, delta_clears_stop, terminal_settlement, streaming_resumes_id) =
        match &delta_patch {
            ChatDeltaPatch::FullMessage { message } => {
                let is_non_user = message.sender_kind != ChatSenderKind::User;
                let is_terminal = is_non_user && message.status != ChatMessageStatus::Streaming;
                let settlement = is_terminal.then(|| SettledTurnMarker {
                    message_id: message.id.clone(),
                    sequence: message.sequence,
                });
                let resumes = (is_non_user && message.status == ChatMessageStatus::Streaming)
                    .then(|| message.id.clone());
                (is_non_user, is_terminal, settlement, resumes)
            }
            // Incremental delta (`AppendText` / `AppendThinking` / `UpsertPart`) applies to
            // an active assistant message, so streaming message state now carries the turn.
            other => (true, false, None, Some(other.message_id().to_owned())),
        };

    // Hydrate cold thread from local/client read cache first so real-time `ChatDelta` can
    // apply immediately on cached threads without waiting for `chat.messages.list`.
    let mut is_initialized = ui
        .chats
        .threads
        .with_untracked(|map| map.get(&qualified_tid).is_some_and(|st| st.initialized));
    if !is_initialized {
        is_initialized = hydrate_thread_from_cache(ui, &qualified_tid);
    }

    if !is_initialized {
        let mut confirmed_request_keys: Vec<String> = Vec::new();
        let mut cold_applied = false;
        let mut target_sequence: Option<u64> = match &delta_patch {
            ChatDeltaPatch::FullMessage { message } => Some(message.sequence),
            _ => None,
        };
        if is_selected {
            ui.chats.threads.update(|map| {
                let entry = map.entry(qualified_tid.clone()).or_default();
                if let ChatDeltaPatch::FullMessage { ref message } = delta_patch {
                    if let Some(key) = message.client_request_key.as_deref() {
                        confirmed_request_keys.push(key.to_owned());
                        entry.messages.retain(|m| {
                            !(is_placeholder_message(m)
                                && m.client_request_key.as_deref() == Some(key))
                        });
                    }
                    if let Some(existing) = entry.messages.iter_mut().find(|m| m.id == message.id) {
                        *existing = canban_sync::merge_chat_message_monotonic(existing, message);
                    } else {
                        entry.messages.push(message.clone());
                    }
                    sort_chat_messages_preserving_order(&mut entry.messages);
                    cold_applied = true;
                } else {
                    let (applied, seq) =
                        apply_incremental_delta_to_messages(&mut entry.messages, &delta_patch);
                    if target_sequence.is_none() {
                        target_sequence = seq;
                    }
                    if applied {
                        cold_applied = true;
                    }
                }
                if cold_applied {
                    entry.highwater_sequence = entry
                        .messages
                        .iter()
                        .filter(|m| !is_placeholder_message(m))
                        .map(|m| m.sequence)
                        .max()
                        .unwrap_or(entry.highwater_sequence);
                    trim_thread_messages(entry);
                }
            });
        }
        if delta_clears_pending {
            ui.chats.pending_turns.update(|m| {
                if m.get(&qualified_tid)
                    .is_some_and(|p| delta_matches_pending_turn(p, &delta_patch, target_sequence))
                {
                    m.remove(&qualified_tid);
                }
            });
        }
        let has_streaming_now = ui.chats.threads.with_untracked(|map| {
            map.get(&qualified_tid).is_some_and(|st| {
                st.messages
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming)
            })
        });
        turn_engine::apply_delta_turn_settlement(
            ui,
            DeltaTurnSettlement {
                thread_id: &qualified_tid,
                delta_patch: &delta_patch,
                has_streaming_now,
                terminal_settlement,
                streaming_resumes_id: streaming_resumes_id.as_deref(),
                clear_stop_intent: delta_clears_stop,
                confirmed_request_keys: &confirmed_request_keys,
            },
        );
        record_chat_delta_for_observers(ui, &qualified_tid, delta_patch);
        if is_selected {
            load_thread_messages_inner(ui, qualified_tid, true, true);
        }
        return;
    }

    let mut needs_fallback = false;
    let mut mark_read_seq = None;
    let mut clear_pending_turn = false;
    let mut clear_stop_intent = false;
    let mut has_streaming_after_apply = false;
    let mut target_sequence: Option<u64> = match &delta_patch {
        ChatDeltaPatch::FullMessage { message } => Some(message.sequence),
        _ => None,
    };
    let mut confirmed_request_keys: Vec<String> = Vec::new();
    ui.chats.threads.update(|map| {
        if let Some(entry) = map.get_mut(&qualified_tid) {
            let prev_highwater = entry.highwater_sequence;
            let prev_settled = settled_highwater_sequence(&entry.messages);
            let mut has_sequence_gap = false;
            let mut gap_anchor_highwater = prev_highwater;
            let applied = if let ChatDeltaPatch::FullMessage { ref message } = delta_patch {
                if let Some(key) = message.client_request_key.as_deref() {
                    confirmed_request_keys.push(key.to_owned());
                    entry.messages.retain(|m| {
                        !(is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key))
                    });
                }
                if message.sender_kind != ChatSenderKind::User {
                    clear_pending_turn = true;
                    if message.status != ChatMessageStatus::Streaming {
                        clear_stop_intent = true;
                    }
                }
                if (prev_highwater > 0 && message.sequence > prev_highwater.saturating_add(1))
                    || (prev_highwater == 0 && entry.initialized && message.sequence > 1)
                {
                    has_sequence_gap = true;
                    needs_fallback = true;
                }
                // If an earlier message is still stuck in `Streaming` when a newer sequence arrives
                // (e.g., it completed while the client was asleep), trigger an incremental catch-up
                // anchored at that earlier sequence so its final content is backfilled.
                if let Some(stale_streaming_seq) = entry
                    .messages
                    .iter()
                    .filter(|m| {
                        !is_placeholder_message(m)
                            && m.status == ChatMessageStatus::Streaming
                            && m.sequence < message.sequence
                            && m.id != message.id
                    })
                    .map(|m| m.sequence)
                    .min()
                {
                    has_sequence_gap = true;
                    needs_fallback = true;
                    gap_anchor_highwater = gap_anchor_highwater.min(stale_streaming_seq);
                }
                if let Some(existing) = entry.messages.iter_mut().find(|m| m.id == message.id) {
                    *existing = canban_sync::merge_chat_message_monotonic(existing, message);
                } else {
                    entry.messages.push(message.clone());
                }
                sort_chat_messages_preserving_order(&mut entry.messages);
                true
            } else {
                // Incremental delta (`AppendText` / `AppendThinking` / `UpsertPart`) applies to
                // an active streaming assistant message; skip non-streaming terminal messages so
                // late buffered chunks never duplicate text.
                clear_pending_turn = true;
                let (ok, seq) =
                    apply_incremental_delta_to_messages(&mut entry.messages, &delta_patch);
                if target_sequence.is_none() {
                    target_sequence = seq;
                }
                ok
            };
            if applied {
                if has_sequence_gap {
                    // Preserve `gap_anchor_highwater` so incremental reload fetches
                    // `after_sequence = gap_anchor_highwater.saturating_sub(1)` and recovers
                    // all missed messages and any stale streaming completions.
                    entry.highwater_sequence = gap_anchor_highwater;
                    if !is_selected {
                        // Drop the partial tail past the gap and mark uninitialized so
                        // opening this cached thread later fetches the missing gap cleanly.
                        entry.messages.retain(|m| {
                            is_placeholder_message(m) || m.sequence <= gap_anchor_highwater
                        });
                        entry.initialized = false;
                    }
                } else {
                    entry.highwater_sequence = entry
                        .messages
                        .iter()
                        .filter(|m| !is_placeholder_message(m))
                        .map(|m| m.sequence)
                        .max()
                        .unwrap_or(entry.highwater_sequence);
                    let new_settled = settled_highwater_sequence(&entry.messages);
                    if on_chats && is_selected && new_settled > prev_settled {
                        mark_read_seq = Some(new_settled);
                    }
                }
                trim_thread_messages(entry);
            } else {
                needs_fallback = true;
                if !is_selected {
                    entry.initialized = false;
                }
            }
            has_streaming_after_apply = entry
                .messages
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
        }
    });
    if clear_pending_turn {
        let acp_active_now = ui
            .snapshot
            .with_untracked(|snap| thread_active_acp_state(snap, &qualified_tid).is_some());
        let terminal_completed_or_failed = matches!(
            &delta_patch,
            ChatDeltaPatch::FullMessage { message }
                if message.sender_kind != ChatSenderKind::User
                    && matches!(
                        message.status,
                        ChatMessageStatus::Completed | ChatMessageStatus::Failed
                    )
        );
        ui.chats.pending_turns.update(|m| {
            let should_remove = m.get(&qualified_tid).is_some_and(|p| {
                if delta_matches_pending_turn(p, &delta_patch, target_sequence) {
                    return true;
                }
                // If a native steer kept `pending_turns` armed (`assistant_message_id == None`)
                // and the turn settled Completed/Failed with zero rotated post-steer message,
                // clear once ACP is no longer active and no streaming message remains.
                p.assistant_message_id.is_none()
                    && terminal_completed_or_failed
                    && !has_streaming_after_apply
                    && !acp_active_now
                    && ui.chats.threads.with_untracked(|map| {
                        map.get(&qualified_tid).is_some_and(|st| {
                            st.messages.iter().any(|msg| {
                                msg.client_request_key.as_deref() == Some(p.request_key.as_str())
                            })
                        })
                    })
            });
            if should_remove {
                m.remove(&qualified_tid);
            }
        });
    }
    turn_engine::apply_delta_turn_settlement(
        ui,
        DeltaTurnSettlement {
            thread_id: &qualified_tid,
            delta_patch: &delta_patch,
            has_streaming_now: has_streaming_after_apply,
            terminal_settlement,
            streaming_resumes_id: streaming_resumes_id.as_deref(),
            clear_stop_intent,
            confirmed_request_keys: &confirmed_request_keys,
        },
    );
    touch_thread_lru(ui, &qualified_tid);
    evict_chat_thread_cache_lru(ui);
    record_chat_delta_for_observers(ui, &qualified_tid, delta_patch);

    if let Some(seq) = mark_read_seq {
        mark_thread_read(ui, qualified_tid.clone(), seq);
    }
    if needs_fallback && is_selected {
        load_thread_messages_inner(ui, qualified_tid, true, true);
    }
}

/// Synchronously hydrate `ui.chats.threads[thread_id]` from `ui.cached_read("chat.messages.list", ...)`
/// when the in-memory thread entry is cold/uninitialized. Returns `true` if the thread is now initialized.
pub fn hydrate_thread_from_cache(ui: Ui, thread_id: &str) -> bool {
    if thread_id.is_empty() {
        return false;
    }
    let already_initialized = ui
        .chats
        .threads
        .with_untracked(|map| map.get(thread_id).is_some_and(|st| st.initialized));
    if already_initialized {
        return true;
    }
    let mut params = json!({
        "thread_id": thread_id,
        "limit": 100,
    });
    if let Some(host_id) = remote_host_for_thread(ui, thread_id) {
        params["host_id"] = json!(host_id);
    }
    let Some(val) = ui.cached_read("chat.messages.list", &params) else {
        return false;
    };
    let Ok(cached_messages) = serde_json::from_value::<Vec<ChatMessage>>(val["messages"].clone())
    else {
        return false;
    };
    let cached_session_usage: Option<canban_types::SessionTokenUsage> = val
        .get("session_usage")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let cached_has_more_before = val
        .get("has_more_before")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_cached_usage = val.get("session_usage").is_some();
    let tid = thread_id.to_owned();
    if has_cached_usage {
        ui.chats.turn_sync.session_usage.update(|map| {
            if let Some(su) = cached_session_usage {
                map.insert(tid.clone(), su);
            } else {
                map.remove(&tid);
            }
        });
    }
    ui.chats.threads.update(|map| {
        let entry = map.entry(tid.clone()).or_default();
        if entry.initialized {
            return;
        }
        let pending_optimistic: Vec<ChatMessage> = entry
            .messages
            .iter()
            .filter(|m| is_placeholder_message(m))
            .cloned()
            .collect();
        entry.messages = cached_messages;
        entry.has_more_before = cached_has_more_before;
        sort_chat_messages_preserving_order(&mut entry.messages);
        for opt in pending_optimistic {
            let matched_real = opt.client_request_key.as_deref().is_some_and(|key| {
                entry.messages.iter().any(|m| {
                    !is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key)
                })
            });
            if matched_real {
                continue;
            }
            let opt_key = placeholder_request_key(&opt);
            if let Some(existing) = entry.messages.iter_mut().find(|m| {
                m.id == opt.id
                    || (opt_key.is_some()
                        && is_placeholder_message(m)
                        && m.client_request_key.as_deref() == opt_key)
            }) {
                *existing = canban_sync::merge_chat_message_monotonic(existing, &opt);
            } else {
                entry.messages.push(opt);
            }
        }
        sort_chat_messages_preserving_order(&mut entry.messages);
        entry.highwater_sequence = entry
            .messages
            .iter()
            .filter(|m| !is_placeholder_message(m))
            .map(|m| m.sequence)
            .max()
            .unwrap_or(entry.highwater_sequence);
        entry.loading = false;
        entry.initialized = true;
        entry.error.clear();
        trim_thread_messages(entry);
    });
    notify_thread_messages_synced(ui, thread_id);
    touch_thread_lru(ui, thread_id);
    evict_chat_thread_cache_lru(ui);
    true
}

pub fn load_thread_messages(ui: Ui, thread_id: String, incremental: bool) {
    load_thread_messages_inner(ui, thread_id, incremental, !incremental);
}

/// Fetches an earlier page of messages (`sequence < oldest_loaded`) for `thread_id` and prepends
/// it into the thread's message history without dropping loaded older pages on subsequent deltas.
pub fn load_older_thread_messages(ui: Ui, thread_id: String) {
    if !ui.has_rpc_dispatcher() || ui.chats.epoch.try_get().is_none() {
        return;
    }
    let before_seq = ui.chats.threads.with_untracked(|map| {
        let entry = map.get(&thread_id)?;
        if !entry.has_more_before || entry.loading_older {
            return None;
        }
        entry
            .messages
            .iter()
            .filter(|m| !is_placeholder_message(m))
            .map(|m| m.sequence)
            .min()
    });
    let Some(before_seq) = before_seq else {
        return;
    };

    ui.chats.threads.update(|map| {
        let entry = map.entry(thread_id.clone()).or_default();
        entry.loading_older = true;
        entry.error.clear();
    });

    const DESKTOP_OLDER_MESSAGES_PAGE_LIMIT: u64 = 100;
    let remote_host = remote_host_for_thread(ui, &thread_id);
    let tid_cb = thread_id.clone();
    ui.spawn(async move {
        let mut req_limit = DESKTOP_OLDER_MESSAGES_PAGE_LIMIT;
        let mut req_max_bytes: u64 = 1024 * 1024;
        let res = loop {
            let mut params = json!({
                "thread_id": tid_cb,
                "before_sequence": before_seq,
                "limit": req_limit,
                "max_bytes": req_max_bytes,
            });
            if let Some(ref host_id) = remote_host {
                params["host_id"] = json!(host_id);
            }
            match ui.call_pane_rpc("chat.messages.list", params).await {
                Ok(val) => break Ok(val),
                Err(err) => {
                    if crate::web_sync::is_timeout_error_text(&err.to_string())
                        && let Some((next_limit, next_bytes)) =
                            crate::web_sync::next_shrunk_chat_page_budget(req_limit, req_max_bytes)
                    {
                        req_limit = next_limit;
                        req_max_bytes = next_bytes;
                        continue;
                    }
                    break Err(err);
                }
            }
        };
        if ui.chats.epoch.try_get().is_none() {
            return;
        }
        match res {
            Ok(val) => {
                let older: Vec<ChatMessage> =
                    serde_json::from_value(val["messages"].clone()).unwrap_or_default();
                let more = val
                    .get("has_more_before")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let _ = turn_engine::merge_older_messages(ui, &tid_cb, older, more);
                ui.chats.threads.update(|map| {
                    if let Some(entry) = map.get_mut(&tid_cb) {
                        entry.loading_older = false;
                        entry.error.clear();
                    }
                });
                touch_thread_lru(ui, &tid_cb);
            }
            Err(err) => {
                ui.chats.threads.update(|map| {
                    if let Some(entry) = map.get_mut(&tid_cb) {
                        entry.loading_older = false;
                        entry.error = err.to_string();
                    }
                });
            }
        }
    });
}

fn load_thread_messages_inner(ui: Ui, thread_id: String, incremental: bool, force_reload: bool) {
    if !ui.has_rpc_dispatcher() {
        return;
    }
    // Hydrate from synchronous client read cache first so cold/evicted threads render at 0ms.
    hydrate_thread_from_cache(ui, &thread_id);

    let already_fetching = ui
        .chats
        .threads
        .with_untracked(|map| map.get(&thread_id).is_some_and(|st| st.loading))
        || ui
            .chats
            .syncing_threads
            .with_untracked(|s| s.contains(&thread_id));
    if already_fetching {
        ui.chats.turn_sync.pending_thread_reloads.with(|set| {
            set.insert(thread_id);
        });
        return;
    }

    let skip_fetch = ui.chats.threads.with_untracked(|map| {
        map.get(&thread_id).is_some_and(|entry| {
            should_skip_thread_fetch_in_ui(ui, &thread_id, entry, force_reload)
        })
    });
    if skip_fetch {
        let highwater = ui.chats.threads.with_untracked(|map| {
            map.get(&thread_id)
                .map(|st| settled_highwater_sequence(&st.messages))
                .unwrap_or(0)
        });
        let still_viewing = is_thread_viewed_on_chats(ui, &thread_id);
        if highwater > 0 && still_viewing {
            mark_thread_read(ui, thread_id, highwater);
        }
        return;
    }

    ui.chats.turn_sync.pending_thread_reloads.with(|set| {
        set.remove(&thread_id);
    });
    const DESKTOP_MESSAGES_PAGE_LIMIT: u64 = 100;
    let was_initialized = ui
        .chats
        .threads
        .with_untracked(|map| map.get(&thread_id).is_some_and(|s| s.initialized));
    let after_seq = if incremental {
        turn_engine::compute_incremental_after_seq(
            ui,
            &thread_id,
            None,
            None,
            DESKTOP_MESSAGES_PAGE_LIMIT,
        )
    } else {
        None
    };

    if was_initialized {
        ui.chats.syncing_threads.update(|s| {
            s.insert(thread_id.clone());
        });
    }
    ui.chats.threads.update(|map| {
        let entry = map.entry(thread_id.clone()).or_default();
        entry.loading = !was_initialized;
        entry.error.clear();
    });

    let remote_host = remote_host_for_thread(ui, &thread_id);
    let tid_cb = thread_id.clone();
    ui.spawn(async move {
        let mut req_limit = DESKTOP_MESSAGES_PAGE_LIMIT;
        let mut req_max_bytes: u64 = 1024 * 1024;
        let res = loop {
            let mut params = json!({
                "thread_id": tid_cb,
                "limit": req_limit,
                "max_bytes": req_max_bytes,
            });
            if let Some(ref host_id) = remote_host {
                params["host_id"] = json!(host_id);
            }
            if let Some(after) = after_seq {
                // Re-fetch from the last known sequence - 1 so in-place streaming updates on the latest
                // message are picked up cleanly without missing chunks.
                params["after_sequence"] = json!(after.saturating_sub(1));
            }
            match ui.call_pane_rpc("chat.messages.list", params).await {
                Ok(val) => break Ok(val),
                Err(err) => {
                    if crate::web_sync::is_timeout_error_text(&err.to_string())
                        && let Some((next_limit, next_bytes)) =
                            crate::web_sync::next_shrunk_chat_page_budget(req_limit, req_max_bytes)
                    {
                        req_limit = next_limit;
                        req_max_bytes = next_bytes;
                        continue;
                    }
                    break Err(err);
                }
            }
        };
        let scope_alive = match res {
            Ok(val) => {
                let incoming: Vec<ChatMessage> =
                    serde_json::from_value(val["messages"].clone()).unwrap_or_default();
                let incoming_has_more = val.get("has_more_before").and_then(Value::as_bool);
                let truncated_by_bytes = val
                    .get("truncated_by_bytes")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let response_last_seq = val
                    .get("thread")
                    .and_then(|t| t.get("last_sequence"))
                    .and_then(Value::as_u64);
                let session_usage = val.get("session_usage").map(|v| {
                    serde_json::from_value::<canban_types::SessionTokenUsage>(v.clone()).ok()
                });
                if ui.chats.epoch.try_get().is_some() {
                    ui.chats.syncing_threads.update(|s| {
                        s.remove(&tid_cb);
                    });
                }
                let page_mode = if after_seq.is_none() {
                    FetchPageMode::Full {
                        has_more_before: incoming_has_more,
                    }
                } else {
                    FetchPageMode::Incremental
                };
                let outcome = turn_engine::reconcile_fetched_messages(
                    ui,
                    FetchedMessagesReconcileInput {
                        thread_id: tid_cb.clone(),
                        incoming,
                        page_mode,
                        fallback_highwater_hint: None,
                        session_usage,
                        local_messages: None,
                    },
                );
                if let Some(outcome) = outcome {
                    // If an incremental catch-up (e.g. after long sleep) returned a partial page
                    // (`>100` messages or `>1 MiB` `truncated_by_bytes`) and made monotonic progress,
                    // queue a follow-up incremental fetch so the newest messages are never stranded.
                    if after_seq.is_some() && outcome.new_highwater > outcome.prev_highwater {
                        let target_last_seq = response_last_seq.unwrap_or_else(|| {
                            ui.snapshot.with_untracked(|snap| {
                                snap.chat_threads
                                    .iter()
                                    .find(|t| t.id == tid_cb)
                                    .map_or(0, |t| t.last_sequence)
                            })
                        });
                        if truncated_by_bytes || target_last_seq > outcome.new_highwater {
                            ui.chats.turn_sync.pending_thread_reloads.with(|set| {
                                set.insert(tid_cb.clone());
                            });
                        }
                    }
                    if outcome.settled_highwater > 0 && is_thread_viewed_on_chats(ui, &tid_cb) {
                        mark_thread_read(ui, tid_cb.clone(), outcome.settled_highwater);
                    }
                    true
                } else {
                    false
                }
            }
            Err(err) => {
                if ui.chats.epoch.try_get().is_some() {
                    ui.chats.syncing_threads.update(|s| {
                        s.remove(&tid_cb);
                    });
                    ui.chats.threads.update(|map| {
                        let entry = map.entry(tid_cb.clone()).or_default();
                        entry.loading = false;
                        // Keep showing cached messages cleanly when offline or refresh fails.
                        if !entry.initialized || entry.messages.is_empty() {
                            entry.error = err.to_string();
                        }
                    });
                    true
                } else {
                    false
                }
            }
        };
        if scope_alive {
            let needs_reload = ui
                .chats
                .turn_sync
                .pending_thread_reloads
                .with(|set| set.remove(&tid_cb));
            if needs_reload {
                let offline_and_initialized = ui
                    .snapshot
                    .with_untracked(|s| s.is_host_offline(s.host_of(&tid_cb)))
                    && ui
                        .chats
                        .threads
                        .with_untracked(|m| m.get(&tid_cb).is_some_and(|st| st.initialized));
                if !offline_and_initialized {
                    load_thread_messages_inner(ui, tid_cb, true, false);
                }
            }
        }
    });
}

fn mark_thread_read(ui: Ui, thread_id: String, sequence: u64) {
    if sequence == 0 || sequence > i64::MAX as u64 {
        return;
    }
    let needs_mark = ui.snapshot.with_untracked(|s| {
        s.chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .is_some_and(|t| {
                t.unread_count > 0
                    || t.has_unread_error
                    || (sequence > 0 && t.last_read_sequence < sequence)
            })
    });
    if !needs_mark || ui.is_entity_pending_untracked(&thread_id) {
        return;
    }
    let guard = ui.begin_in_flight_guard(thread_id.clone(), InFlightMutationKind::ThreadMarkRead);
    let mut params = json!({ "thread_id": thread_id, "sequence": sequence });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    dispatch_complete_concurrent(ui, "chat.mark_read", params, move |res| {
        guard.finish(res.is_ok(), None);
    });
}

fn current_thread_images(ui: Ui, thread_id: &str) -> Vec<ChatImageAttachment> {
    ui.chats
        .composer
        .images_by_thread
        .with_untracked(|map| map.get(thread_id).cloned().unwrap_or_default())
}

fn clear_thread_composer(ui: Ui, thread_id: &str) {
    let tid = thread_id.to_owned();
    batch(move || {
        let is_selected = ui.chats.selected_thread.try_get().as_deref() == Some(tid.as_str());
        if is_selected {
            let _ = ui.chats.draft.try_set(String::new());
        }
        turn_engine::clear_pending_send_key(ui, &tid);
        if let Some(mut m) = ui.chats.composer.drafts_by_thread.try_get() {
            m.remove(&tid);
            let _ = ui.chats.composer.drafts_by_thread.try_set(m);
        }
        if let Some(mut m) = ui.chats.composer.images_by_thread.try_get() {
            m.remove(&tid);
            let _ = ui.chats.composer.images_by_thread.try_set(m);
        }
    });
}

pub fn selected_bot_is_enabled(ui: Ui) -> bool {
    let Some(tid) = ui.chats.selected_thread.try_get() else {
        return false;
    };
    ui.snapshot
        .try_get()
        .map(|s| bot_for_thread(&s, &tid).is_none_or(|b| b.enabled))
        .unwrap_or(true)
}

pub fn is_selected_thread_streaming(ui: Ui) -> bool {
    let tid = ui.chats.selected_thread.get_untracked();
    thread_is_streaming_in_ui(ui, &tid)
}

pub fn caret_on_first_line(text: &str, line: u32) -> bool {
    line == 0 || !text.contains('\n')
}

pub fn caret_on_last_line(text: &str, line: u32) -> bool {
    let last_line = text.bytes().filter(|&b| b == b'\n').count() as u32;
    line >= last_line
}

fn sync_input_history_browsing(ui: Ui) {
    let browsing = is_browsing_input_history(ui);
    if untracked(|| ui.chats.input_history_browsing.try_get()) != Some(browsing) {
        let _ = ui.chats.input_history_browsing.try_set(browsing);
    }
}

pub fn clear_input_history(ui: Ui) {
    let _ = ui
        .chats
        .input_history
        .try_with(|h| *h = InputHistory::new());
    sync_input_history_browsing(ui);
}

pub fn set_slash_commands(ui: Ui, commands: Vec<canban_types::BotCommandInfo>) {
    ui.chats.catalog.commands.update(|st| {
        st.commands = commands;
        st.loading = false;
        st.generation = st.generation.wrapping_add(1);
    });
}

pub fn push_input_history(ui: Ui, text: &str) {
    let _ = ui.chats.input_history.try_with(|h| h.push(text));
    sync_input_history_browsing(ui);
}

pub fn reset_input_history_cursor(ui: Ui) {
    let _ = ui.chats.input_history.try_with(InputHistory::reset_cursor);
    sync_input_history_browsing(ui);
}

pub fn is_browsing_input_history(ui: Ui) -> bool {
    ui.chats
        .input_history
        .try_with(|h| h.is_browsing())
        .unwrap_or(false)
}

/// Handle composer `Up` navigation:
/// 1. When not browsing history and the composer has unsent text, returns `None` so `Up`
///    belongs to completion popups (`/`, `#`, `@`) or normal caret movement.
/// 2. When not browsing history and the composer is empty while a FIFO queue exists,
///    pops the queued head back into the composer (preserving existing queued-edit UX).
/// 3. Otherwise (empty composer or already browsing history) navigates to the previous
///    submitted prompt in `InputHistory`.
pub fn composer_history_up(ui: Ui) -> Option<String> {
    let tid = ui.chats.selected_thread.get_untracked();
    let current_draft = ui.chats.draft.get_untracked();
    let browsing = is_browsing_input_history(ui);
    if !browsing && !current_draft.is_empty() {
        return None;
    }
    if !browsing && current_draft.is_empty() && !tid.is_empty() {
        let has_queue = ui
            .chats
            .queued_messages
            .with_untracked(|q| q.get(&tid).is_some_and(|items| !items.is_empty()));
        if has_queue {
            edit_queued_head(ui, tid);
            return Some(ui.chats.draft.get_untracked());
        }
    }
    let next = ui
        .chats
        .input_history
        .try_with(|h| h.navigate_up(&current_draft))
        .flatten()?;
    let next_for_draft = next.clone();
    batch(move || {
        sync_input_history_browsing(ui);
        ui.chats.draft.set(next_for_draft);
    });
    Some(next)
}

/// Handle composer `Down` navigation through `InputHistory`, restoring the empty composer
/// when stepping past the newest entry.
pub fn composer_history_down(ui: Ui) -> Option<String> {
    let current_draft = ui.chats.draft.get_untracked();
    let next = ui
        .chats
        .input_history
        .try_with(|h| h.navigate_down(&current_draft))
        .flatten()?;
    let next_for_draft = next.clone();
    batch(move || {
        sync_input_history_browsing(ui);
        ui.chats.draft.set(next_for_draft);
    });
    Some(next)
}

/// Exact `Cmd+Enter` shortcut semantics:
/// - Not streaming: send immediately (`chat.send`).
/// - Streaming + composer non-empty: push into FIFO queue and clear composer.
/// - Streaming + composer empty + queue non-empty: immediately steer by popping/combining queue (`chat.steer`).
pub fn handle_submit_shortcut(ui: Ui) {
    if !selected_bot_is_enabled(ui) {
        return;
    }
    let tid = ui.chats.selected_thread.get_untracked();
    if tid.is_empty() {
        return;
    }
    let tid_host = ui.snapshot.with_untracked(|s| s.host_of(&tid).to_owned());
    let host_rt = acp_runtimes_for_host_untracked(ui, &tid_host);
    let available = ui
        .runtimes
        .with_untracked(|p| has_available_acp_runtime(&host_rt, p));
    if !available {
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
    if !selected_bot_is_enabled(ui) {
        return;
    }
    let tid = ui.chats.selected_thread.get_untracked();
    let tid_host = ui.snapshot.with_untracked(|s| s.host_of(&tid).to_owned());
    let host_rt = acp_runtimes_for_host_untracked(ui, &tid_host);
    let available = ui
        .runtimes
        .with_untracked(|p| has_available_acp_runtime(&host_rt, p));
    if !available {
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
    push_input_history(ui, &trimmed);
    turn_engine::enqueue_queued_message(ui, &tid, trimmed, images, now_ms);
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
    let Some((combined_text, combined_images, restore_items)) =
        turn_engine::take_all_queued_for_steer(ui, &thread_id)
    else {
        return;
    };
    send_payload_with_recovery(
        ui,
        thread_id,
        combined_text,
        combined_images,
        "chat.steer",
        SendRecovery::RestoreQueue(restore_items),
    );
}

pub fn edit_queued_head(ui: Ui, thread_id: String) {
    if thread_id.is_empty() {
        return;
    }
    let Some(item) = turn_engine::pop_queued_head(ui, &thread_id) else {
        return;
    };
    batch(move || {
        if ui.chats.selected_thread.get_untracked() == thread_id {
            ui.chats.draft.set(item.text.clone());
        }
        ui.chats.composer.drafts_by_thread.update(|m| {
            if item.text.is_empty() {
                m.remove(&thread_id);
            } else {
                m.insert(thread_id.clone(), item.text);
            }
        });
        if !item.images.is_empty() {
            ui.chats.composer.images_by_thread.update(|m| {
                m.entry(thread_id.clone()).or_default().extend(item.images);
            });
        }
        ui.chats.composer_focus.update(|n| *n = n.wrapping_add(1));
    });
}

pub fn remove_queued_head(ui: Ui, thread_id: String) {
    let _ = turn_engine::pop_queued_head(ui, &thread_id);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectSendOutcome {
    Sent,
    Queued,
    Blocked(String),
}

/// Directly sends or queues a text prompt to any target conversation, enforcing offline-host,
/// disabled-bot, and archived-thread guards, and respecting active streaming turns by queueing
/// identically to manual chat send without mutating the active chat composer draft.
pub fn send_or_queue_text(ui: Ui, thread_id: String, text: String) -> DirectSendOutcome {
    send_or_queue_text_with_rollback(ui, thread_id, text, None)
}

/// Same as [`send_or_queue_text`], invoking `on_error` if the async `chat.send` RPC fails so
/// callers (e.g. Workbench annotations) can roll back optimistic clears without data loss.
pub fn send_or_queue_text_with_rollback(
    ui: Ui,
    thread_id: String,
    text: String,
    on_error: Option<Box<dyn FnOnce(String) + 'static>>,
) -> DirectSendOutcome {
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() {
        return DirectSendOutcome::Blocked("Nothing to send".into());
    }
    let guard_err = ui.snapshot.with_untracked(|snap| {
        ui.hosts.with_untracked(|hosts| {
            crate::review::model::thread_send_guard_error(snap, hosts, &thread_id)
        })
    });
    if let Some(reason) = guard_err {
        return DirectSendOutcome::Blocked(reason);
    }
    if thread_is_streaming_in_ui(ui, &thread_id) {
        let now_ms = ui.now_ms();
        let qid = ui.chats.next_request_key("queue", now_ms);
        let item = QueuedChatMessage {
            id: qid,
            text: trimmed,
            images: Vec::new(),
        };
        ui.chats.cancelled_threads.update(|s| {
            s.remove(&thread_id);
        });
        ui.chats.queued_messages.update(|q| {
            q.entry(thread_id).or_default().push(item);
        });
        return DirectSendOutcome::Queued;
    }
    send_payload_with_recovery(
        ui,
        thread_id,
        trimmed,
        Vec::new(),
        "chat.send",
        match on_error {
            Some(cb) => SendRecovery::OnError(cb),
            None => SendRecovery::None,
        },
    );
    DirectSendOutcome::Sent
}

pub fn send_text_prompt(ui: Ui, text: String) {
    if !selected_bot_is_enabled(ui) {
        return;
    }
    let tid = ui.chats.selected_thread.get_untracked();
    let trimmed = text.trim().to_owned();
    if tid.is_empty() || trimmed.is_empty() {
        return;
    }
    send_payload(ui, tid, trimmed, Vec::new(), "chat.send", false);
}

pub fn send_message(ui: Ui) {
    if !selected_bot_is_enabled(ui) {
        return;
    }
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

type SendErrorCallback = Box<dyn FnOnce(String) + 'static>;

enum SendRecovery {
    None,
    ClearComposer,
    RestoreQueue(Vec<QueuedChatMessage>),
    OnError(SendErrorCallback),
}

impl SendRecovery {
    fn clears_composer(&self) -> bool {
        matches!(self, Self::ClearComposer)
    }

    fn records_history(&self) -> bool {
        !matches!(self, Self::RestoreQueue(items) if !items.is_empty())
    }

    fn restore_queue_slice(&self) -> &[QueuedChatMessage] {
        match self {
            Self::RestoreQueue(items) => items.as_slice(),
            _ => &[],
        }
    }

    fn into_parts(self) -> (bool, Vec<QueuedChatMessage>, Option<SendErrorCallback>) {
        match self {
            Self::None => (false, Vec::new(), None),
            Self::ClearComposer => (true, Vec::new(), None),
            Self::RestoreQueue(items) => (false, items, None),
            Self::OnError(cb) => (false, Vec::new(), Some(cb)),
        }
    }
}

pub fn send_payload(
    ui: Ui,
    thread_id: String,
    text: String,
    images: Vec<ChatImageAttachment>,
    method: &'static str,
    clear_composer: bool,
) {
    send_payload_with_recovery(
        ui,
        thread_id,
        text,
        images,
        method,
        if clear_composer {
            SendRecovery::ClearComposer
        } else {
            SendRecovery::None
        },
    );
}

fn send_payload_with_recovery(
    ui: Ui,
    thread_id: String,
    text: String,
    images: Vec<ChatImageAttachment>,
    method: &'static str,
    recovery: SendRecovery,
) {
    if thread_id.is_empty() || (text.trim().is_empty() && images.is_empty()) {
        return;
    }
    if recovery.records_history() {
        push_input_history(ui, &text);
    }
    let now_ms = ui.now_ms();
    let mode = TurnDispatchMode::from_method(method);
    let key_prefix = match mode {
        TurnDispatchMode::Steer => "chat-steer",
        TurnDispatchMode::Send => "chat-send",
    };
    let payload_fp = send_payload_fingerprint_attachments(&text, &images);
    let req_key = turn_engine::resolve_send_request_key(
        ui,
        &thread_id,
        key_prefix,
        &payload_fp,
        recovery.clears_composer(),
        recovery.restore_queue_slice(),
        now_ms,
    );
    let (clear_composer, restore_queue, on_error) = recovery.into_parts();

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
            external_sender: None,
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
            trim_thread_messages(entry);
        });
        notify_thread_messages_synced(ui, &thread_id);
        touch_thread_lru(ui, &thread_id);
        evict_chat_thread_cache_lru(ui);
        if clear_composer {
            clear_thread_composer(ui, &thread_id);
        }
        return;
    }

    let saved_text = text.clone();
    let saved_images = images.clone();
    let saved_pending_send_key = if clear_composer && matches!(method, "chat.send" | "chat.steer") {
        Some((req_key.clone(), payload_fp))
    } else {
        None
    };
    let host_id = remote_host_for_thread(ui, &thread_id);
    let assistant_placeholder_sender = ui.snapshot.with_untracked(|s| {
        if let Some(bot) = bot_for_thread(s, &thread_id) {
            (ChatSenderKind::Bot, bot.id)
        } else if s
            .chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .is_some_and(|t| t.owner.is_conversation())
        {
            (ChatSenderKind::Agent, "agent".to_owned())
        } else {
            (ChatSenderKind::Agent, "task_agent".to_owned())
        }
    });
    let tid_clear = thread_id.clone();
    let tid_err = thread_id.clone();
    turn_engine::dispatch_turn_rpc(
        ui,
        TurnDispatchRequest {
            thread_id,
            host_id,
            mode,
            text,
            images,
            request_key: req_key,
            saved_pending_send_key,
            now_ms,
            restore_queue,
            assistant_placeholder_sender: Some(assistant_placeholder_sender),
            local_messages: None,
            on_optimistic_armed: clear_composer.then(|| {
                Box::new(move || clear_thread_composer(ui, &tid_clear)) as Box<dyn FnOnce()>
            }),
            on_needs_fallback_reload: Some(Box::new(move |tid| {
                load_thread_messages_inner(ui, tid, true, true);
            })),
            on_error_rollback: Some(Box::new(move |err, saved_key| {
                if let Some(cb) = on_error {
                    cb(err);
                }
                if !clear_composer {
                    return;
                }
                let is_selected =
                    ui.chats.selected_thread.try_get().as_deref() == Some(tid_err.as_str());
                let active_draft_empty = ui
                    .chats
                    .draft
                    .try_get()
                    .is_some_and(|d| d.trim().is_empty());
                let mut restored_selected_composer = false;
                let mut restored_thread_draft = false;
                if is_selected && active_draft_empty {
                    let _ = ui.chats.draft.try_set(saved_text.clone());
                    restored_selected_composer = true;
                    restored_thread_draft = true;
                }
                if (!is_selected || active_draft_empty)
                    && let Some(mut m) = ui.chats.composer.drafts_by_thread.try_get()
                {
                    let was_empty = m.get(&tid_err).is_none_or(|d| d.trim().is_empty());
                    if was_empty {
                        m.insert(tid_err.clone(), saved_text);
                        restored_thread_draft = true;
                    }
                    let _ = ui.chats.composer.drafts_by_thread.try_set(m);
                }
                if !saved_images.is_empty()
                    && (!is_selected || active_draft_empty)
                    && let Some(mut m) = ui.chats.composer.images_by_thread.try_get()
                {
                    let imgs = m.entry(tid_err.clone()).or_default();
                    if imgs.is_empty() {
                        *imgs = saved_images;
                        restored_thread_draft = true;
                        if is_selected {
                            restored_selected_composer = true;
                        }
                    }
                    let _ = ui.chats.composer.images_by_thread.try_set(m);
                }
                turn_engine::restore_pending_send_key_if_empty(
                    ui,
                    &tid_err,
                    saved_key,
                    restored_thread_draft,
                    restored_selected_composer,
                );
            })),
        },
    );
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
        ui.chats.composer.images_by_thread.update(|map| {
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
            && let Some(mut map) = ui.chats.composer.images_by_thread.try_get()
        {
            map.entry(tid_async).or_default().extend(ready);
            let _ = ui.chats.composer.images_by_thread.try_set(map);
        }
    });
}

pub fn remove_image_attachment(ui: Ui, thread_id: String, attachment_id: String) {
    ui.chats.composer.images_by_thread.update(|map| {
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
    if ui
        .chats
        .turn_sync
        .stopping_threads
        .with_untracked(|s| s.contains(&thread_id))
    {
        return;
    }
    ui.chats.cancelled_threads.update(|s| {
        s.insert(thread_id.clone());
    });
    ui.chats.turn_sync.stopping_threads.update(|s| {
        s.insert(thread_id.clone());
    });
    ui.chats.pending_turns.update(|m| {
        m.remove(&thread_id);
    });
    ui.chats.threads.update(|map| {
        if let Some(entry) = map.get_mut(&thread_id) {
            entry.messages.retain(|m| {
                !(m.sequence == u64::MAX
                    && m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Streaming)
            });
        }
    });
    notify_thread_messages_synced(ui, &thread_id);
    let mut params = json!({ "thread_id": thread_id });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    let tid_cb = thread_id.clone();
    dispatch_complete_concurrent(ui, "chat.cancel", params, move |res| match res {
        Ok(val) => {
            let offline_queued = crate::presenter::is_true_offline_queued(&val);
            if ui.chats.epoch.try_get().is_some() {
                ui.chats.turn_sync.stopping_threads.update(|s| {
                    s.remove(&tid_cb);
                });
                if offline_queued {
                    ui.chats.queued_stop_threads.update(|s| {
                        s.insert(tid_cb.clone());
                    });
                } else {
                    ui.chats.queued_stop_threads.update(|s| {
                        s.remove(&tid_cb);
                    });
                    if let Some(e) = ui.chats.epoch.try_get() {
                        let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
                    }
                }
            }
        }
        Err(err) => {
            if ui.chats.epoch.try_get().is_some() {
                ui.chats.cancelled_threads.update(|s| {
                    s.remove(&tid_cb);
                });
                ui.chats.turn_sync.stopping_threads.update(|s| {
                    s.remove(&tid_cb);
                });
                ui.chats.queued_stop_threads.update(|s| {
                    s.remove(&tid_cb);
                });
            }
            ui.notify_error(format!("Stop failed: {err}"));
        }
    });
}

/// Updates the `status` field of all cached `ChatContentPart::ActionCard` parts matching `action_id`.
pub fn set_action_card_status(ui: Ui, action_id: &str, status: &str) {
    let Some(mut threads) = ui.chats.threads.try_get() else {
        return;
    };
    let mut changed_threads: Vec<String> = Vec::new();
    for (tid, state) in threads.iter_mut() {
        let mut thread_changed = false;
        for msg in &mut state.messages {
            for part in &mut msg.parts {
                if let ChatContentPart::ActionCard(card) = part
                    && card.action_id == action_id
                    && card.status != status
                {
                    card.status = status.to_owned();
                    thread_changed = true;
                }
            }
        }
        if thread_changed {
            changed_threads.push(tid.clone());
        }
    }
    if !changed_threads.is_empty() {
        let _ = ui.chats.threads.try_set(threads);
        for tid in changed_threads {
            notify_thread_messages_synced(ui, &tid);
        }
    }
}

pub fn resolve_action(ui: Ui, action_id: String, option_id: String, decision_label: String) {
    if action_id.is_empty() {
        return;
    }
    let already_busy = ui
        .chats
        .actions_and_folds
        .resolving_actions
        .with_untracked(|s| s.contains(&action_id));
    if already_busy {
        return;
    }

    if !ui.has_rpc_dispatcher() {
        set_action_card_status(ui, &action_id, "resolved");
        let aid = action_id.clone();
        ui.snapshot.update(|s| {
            if let Some(a) = s.pending_actions.iter_mut().find(|a| a.id == aid) {
                a.status = PendingActionStatus::Resolved;
            }
        });
        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
        return;
    }
    let now_ms = ui.now_ms();
    let key_pair = (action_id.clone(), option_id.clone());
    let resolution_request_key = ui
        .chats
        .actions_and_folds
        .resolution_keys
        .with(|map| map.get(&key_pair).cloned())
        .unwrap_or_else(|| {
            let k = ui.chats.next_request_key("action-res", now_ms);
            ui.chats.actions_and_folds.resolution_keys.with(|map| {
                map.insert(key_pair.clone(), k.clone());
            });
            k
        });

    ui.chats.actions_and_folds.resolving_actions.update(|s| {
        s.insert(action_id.clone());
    });
    set_action_card_status(ui, &action_id, "resolved");
    let op_id = ui.begin_in_flight(action_id.clone(), InFlightMutationKind::ActionResolve);

    let approved = matches!(
        option_id.as_str(),
        "approve" | "allow" | "allow_once" | "allow_always" | "dispatch"
    );
    let target_host = ui.snapshot.with_untracked(|s| {
        s.pending_actions
            .iter()
            .find(|a| a.id == action_id)
            .map(|a| pending_action_host(s, a).to_owned())
            .unwrap_or_else(|| s.host_of(&action_id).to_owned())
    });
    let aid_cb = action_id.clone();
    let mut params = json!({
        "action_id": action_id,
        "resolution_request_key": resolution_request_key,
        "option_id": option_id,
        "decision": option_id,
        "choice": decision_label,
        "approved": approved,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    ui.spawn(async move {
        let host_opt = (!target_host.is_empty()).then_some(target_host.as_str());
        let res = ui
            .call_routed_async("action.resolve", params, host_opt)
            .await;
        if let Some(mut s) = ui.chats.actions_and_folds.resolving_actions.try_get() {
            s.remove(&aid_cb);
            let _ = ui.chats.actions_and_folds.resolving_actions.try_set(s);
        }
        match res {
            Ok(val) => {
                if val["offline_queued"] != true {
                    ui.record_committed_write("action.resolve", &val, &target_host);
                }
                ui.finish_in_flight(op_id, true, None);
                let _ = ui.chats.actions_and_folds.resolution_keys.try_with(|map| {
                    map.remove(&key_pair);
                });
                if let Some(e) = ui.chats.epoch.try_get() {
                    let _ = ui.chats.epoch.try_set(e.wrapping_add(1));
                }
            }
            Err(err) => {
                set_action_card_status(ui, &aid_cb, "open");
                ui.finish_in_flight(
                    op_id,
                    false,
                    Some(format!("Failed to resolve action: {err:#}")),
                );
            }
        }
    });
}

pub fn toggle_tool_expanded(ui: Ui, key: String) {
    ui.chats.expanded_tools.update(|set| {
        if set.remove(&key) {
            let _ = ui
                .chats
                .actions_and_folds
                .expanded_tools_lru
                .try_with(|lru| {
                    lru.retain(|k| k != &key);
                });
        } else {
            set.insert(key.clone());
            let _ = ui
                .chats
                .actions_and_folds
                .expanded_tools_lru
                .try_with(|lru| {
                    lru.retain(|k| k != &key);
                    lru.push_back(key);
                    while set.len() > DESKTOP_CHAT_EXPANDED_UI_MAX_ENTRIES {
                        if let Some(oldest) = lru.pop_front() {
                            set.remove(&oldest);
                        } else if let Some(first) = set.iter().next().cloned() {
                            set.remove(&first);
                        } else {
                            break;
                        }
                    }
                });
        }
    });
}

pub fn set_tool_pin_expanded(
    ui: Ui,
    open_key: String,
    closed_key: String,
    legacy_key: String,
    currently_expanded: bool,
) {
    let inserted = if currently_expanded {
        closed_key.clone()
    } else {
        open_key.clone()
    };
    let removed = if currently_expanded {
        open_key
    } else {
        closed_key
    };
    ui.chats.expanded_tools.update(|set| {
        set.remove(&legacy_key);
        set.remove(&removed);
        set.insert(inserted.clone());
        let _ = ui
            .chats
            .actions_and_folds
            .expanded_tools_lru
            .try_with(|lru| {
                lru.retain(|k| k != &legacy_key && k != &removed && k != &inserted);
                lru.push_back(inserted);
                while set.len() > DESKTOP_CHAT_EXPANDED_UI_MAX_ENTRIES {
                    if let Some(oldest) = lru.pop_front() {
                        set.remove(&oldest);
                    } else if let Some(first) = set.iter().next().cloned() {
                        set.remove(&first);
                    } else {
                        break;
                    }
                }
            });
    });
}

pub fn toggle_thinking_expanded(ui: Ui, key: String) {
    ui.chats.actions_and_folds.expanded_thinking.update(|set| {
        if set.remove(&key) {
            let _ = ui
                .chats
                .actions_and_folds
                .expanded_thinking_lru
                .try_with(|lru| {
                    lru.retain(|k| k != &key);
                });
        } else {
            set.insert(key.clone());
            let _ = ui
                .chats
                .actions_and_folds
                .expanded_thinking_lru
                .try_with(|lru| {
                    lru.retain(|k| k != &key);
                    lru.push_back(key);
                    while set.len() > DESKTOP_CHAT_EXPANDED_UI_MAX_ENTRIES {
                        if let Some(oldest) = lru.pop_front() {
                            set.remove(&oldest);
                        } else if let Some(first) = set.iter().next().cloned() {
                            set.remove(&first);
                        } else {
                            break;
                        }
                    }
                });
        }
    });
}

pub fn open_resource_ref(ui: Ui, resource: &ResourceRef) {
    match resource.kind.as_str() {
        "card" => {
            if let Some(scope) = resource.scope_id.as_deref()
                && !scope.is_empty()
                && !is_global_project(scope)
            {
                ui.project.set(scope.to_owned());
            }
            ui.open_card(resource.id.clone());
        }
        "project" if !is_global_project(&resource.id) => {
            ui.project.set(resource.id.clone());
            ui.open_board();
        }
        _ => {}
    }
}
