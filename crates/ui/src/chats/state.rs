use crate::InFlightMutationKind;
use crate::presenter::{Ui, dispatch_complete, dispatch_complete_concurrent};
use base64::{Engine, engine::general_purpose::STANDARD};
use canban_types::{
    AcpSessionState, AppEvent, Bot, BotCommandInfo, BotScope, ChatContentPart, ChatDeltaPatch,
    ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThread, ChatThreadSummary,
    GLOBAL_PROJECT_ID, HandshakeFallback, HostConnectionState, HostSummary, MAIN_BOT_ID,
    MAIN_THREAD_ID, ORCHESTRATOR_MODEL_ID, OrchestratorConfig, PendingAction, PendingActionStatus,
    PermissionPreset, Project, ResolvedSessionConfig, ResourceRef, RuntimeConfig,
    SessionConfigLayer, Snapshot, ThreadOwner, bot_thread_id, is_global_project_id,
    is_orchestrator_model_id, resolve_session_agent, resolve_session_config,
};
use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

pub const LEGACY_CHIEF_BOT_ID: &str = "chief";
pub const LEGACY_CHIEF_THREAD_ID: &str = "thread:bot:chief";

pub const DESKTOP_CHAT_CACHE_MAX_THREADS: usize = 24;
pub const DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD: usize = 300;
const DESKTOP_CHAT_EXPANDED_UI_MAX_ENTRIES: usize = 256;

const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpChoiceOption {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, alias = "supportedEfforts")]
    pub supported_efforts: Vec<String>,
    #[serde(default, alias = "defaultEffort")]
    pub default_effort: Option<String>,
    #[serde(default, alias = "effortLabels")]
    pub effort_labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpRuntimeCapabilities {
    #[serde(default)]
    pub models: Vec<AcpChoiceOption>,
    #[serde(default, alias = "currentModelId")]
    pub current_model_id: Option<String>,
    #[serde(default, alias = "currentEffort")]
    pub current_effort: Option<String>,
    #[serde(default)]
    pub modes: Vec<AcpChoiceOption>,
    #[serde(default, alias = "currentModeId")]
    pub current_mode_id: Option<String>,
    #[serde(default, alias = "supportsImage")]
    pub supports_image: bool,
    #[serde(default, alias = "supportsLoad")]
    pub supports_load: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpRuntimeEntry {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub binary: String,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub supports_orchestrator: bool,
    #[serde(default)]
    pub orchestration_caps: Option<canban_runtimes::RuntimeOrchestrationCaps>,
    #[serde(default)]
    pub capabilities: Option<AcpRuntimeCapabilities>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub default_orchestrator: Option<OrchestratorConfig>,
    #[serde(default)]
    pub probe_error: Option<String>,
}

impl AcpRuntimeEntry {
    pub fn effective_orchestration_caps(&self) -> canban_runtimes::RuntimeOrchestrationCaps {
        self.orchestration_caps
            .unwrap_or_else(|| canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id(&self.id))
    }

    /// Runtime-configured default model (`config.runtimes` / CLI adapter), falling back to
    /// handshake `capabilities.current_model_id`.
    pub fn effective_default_model(&self) -> Option<&str> {
        self.default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.capabilities
                    .as_ref()
                    .and_then(|c| c.current_model_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
    }

    /// Runtime-configured default Orchestrator config when this runtime supports orchestrator
    /// and its effective default model is an orchestrator model.
    pub fn effective_default_orchestrator(&self) -> Option<OrchestratorConfig> {
        if !self.supports_orchestrator
            || !self
                .effective_default_model()
                .is_some_and(is_any_orchestrator_model_id)
        {
            return None;
        }
        self.default_orchestrator
            .as_ref()
            .and_then(|o| o.clone().into_non_empty())
    }

    pub fn as_default_layer(&self) -> SessionConfigLayer<'_> {
        SessionConfigLayer {
            agent: Some(self.id.as_str()),
            model: self
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            effort: self
                .default_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            orchestrator: self.default_orchestrator.as_ref(),
        }
    }

    pub fn handshake_fallback(&self) -> HandshakeFallback<'_> {
        HandshakeFallback {
            current_model_id: self
                .capabilities
                .as_ref()
                .and_then(|c| c.current_model_id.as_deref()),
            current_effort: self
                .capabilities
                .as_ref()
                .and_then(|c| c.current_effort.as_deref()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcpRuntimesState {
    pub default_acp_agent: String,
    pub runtimes: Vec<AcpRuntimeEntry>,
    #[serde(skip)]
    pub loading: bool,
    pub loaded: bool,
    #[serde(skip)]
    pub error: String,
}

impl AcpRuntimesState {
    pub fn fallback_preview() -> Self {
        fn preview_choice(id: &str, name: &str, efforts: &[&str]) -> AcpChoiceOption {
            let mut effort_labels = BTreeMap::new();
            for &eff in efforts {
                let tier = match eff {
                    "low" => "Low",
                    "medium" => "Medium",
                    "high" => "High",
                    "xhigh" => "XHigh",
                    "max" => "Max",
                    other => other,
                };
                effort_labels.insert(eff.to_owned(), format!("{name} ({tier})"));
            }
            AcpChoiceOption {
                id: id.to_owned(),
                name: name.to_owned(),
                supported_efforts: efforts.iter().map(|s| (*s).to_owned()).collect(),
                default_effort: None,
                effort_labels,
            }
        }
        Self {
            default_acp_agent: "agy".to_owned(),
            runtimes: vec![
                AcpRuntimeEntry {
                    id: "agy".to_owned(),
                    name: "Antigravity (agy)".to_owned(),
                    binary: "agy".to_owned(),
                    installed: true,
                    path: Some("/usr/local/bin/agy".to_owned()),
                    is_default: true,
                    supports_orchestrator: true,
                    orchestration_caps: Some(
                        canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id("agy"),
                    ),
                    capabilities: Some(AcpRuntimeCapabilities {
                        models: vec![
                            AcpChoiceOption {
                                id: ORCHESTRATOR_MODEL_ID.to_owned(),
                                name: "Orchestrator".to_owned(),
                                supported_efforts: vec![],
                                default_effort: None,
                                effort_labels: BTreeMap::new(),
                            },
                            preview_choice(
                                "gemini-4-neon",
                                "Gemini Neon",
                                &["low", "medium", "high", "xhigh"],
                            ),
                            preview_choice(
                                "gemini-4-carbon",
                                "Gemini Carbon",
                                &["low", "medium", "high"],
                            ),
                            preview_choice(
                                "gemini-helium",
                                "Gemini Helium",
                                &["low", "medium", "high", "xhigh"],
                            ),
                            preview_choice(
                                "gemini-4-hydrogen",
                                "Gemini Hydrogen",
                                &["low", "medium", "high", "xhigh"],
                            ),
                            preview_choice(
                                "claude-opus-5-5",
                                "Claude Opus 5.5",
                                &["low", "medium", "high"],
                            ),
                            preview_choice(
                                "claude-sonnet-5-5",
                                "Claude Sonnet 5.5",
                                &["low", "medium", "high"],
                            ),
                        ],
                        current_model_id: Some("gemini-4-neon".to_owned()),
                        current_effort: Some("high".to_owned()),
                        modes: vec![
                            AcpChoiceOption {
                                id: "code".to_owned(),
                                name: "Code".to_owned(),
                                supported_efforts: vec![],
                                default_effort: None,
                                effort_labels: BTreeMap::new(),
                            },
                            AcpChoiceOption {
                                id: "plan".to_owned(),
                                name: "Plan".to_owned(),
                                supported_efforts: vec![],
                                default_effort: None,
                                effort_labels: BTreeMap::new(),
                            },
                        ],
                        current_mode_id: Some("code".to_owned()),
                        supports_image: true,
                        supports_load: true,
                    }),
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
                AcpRuntimeEntry {
                    id: "codex".to_owned(),
                    name: "Codex (codex)".to_owned(),
                    binary: "codex".to_owned(),
                    installed: true,
                    path: Some("/usr/local/bin/codex".to_owned()),
                    is_default: false,
                    supports_orchestrator: false,
                    orchestration_caps: Some(
                        canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id("codex"),
                    ),
                    capabilities: Some(AcpRuntimeCapabilities {
                        models: vec![AcpChoiceOption {
                            id: "gpt-5.4".to_owned(),
                            name: "GPT-5.4".to_owned(),
                            supported_efforts: vec![
                                "low".to_owned(),
                                "medium".to_owned(),
                                "high".to_owned(),
                                "xhigh".to_owned(),
                            ],
                            default_effort: Some("medium".to_owned()),
                            effort_labels: BTreeMap::new(),
                        }],
                        current_model_id: Some("gpt-5.4".to_owned()),
                        current_effort: Some("medium".to_owned()),
                        modes: vec![],
                        current_mode_id: None,
                        supports_image: true,
                        supports_load: true,
                    }),
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
                AcpRuntimeEntry {
                    id: "pi".to_owned(),
                    name: "Pi (pi)".to_owned(),
                    binary: "pi".to_owned(),
                    installed: false,
                    path: None,
                    is_default: false,
                    supports_orchestrator: false,
                    orchestration_caps: Some(
                        canban_runtimes::RuntimeOrchestrationCaps::for_catalog_id("pi"),
                    ),
                    capabilities: None,
                    default_model: None,
                    default_effort: None,
                    default_orchestrator: None,
                    probe_error: None,
                },
            ],
            loading: false,
            loaded: true,
            error: String::new(),
        }
    }

    pub fn runtime(&self, id: &str) -> Option<&AcpRuntimeEntry> {
        let needle = id.trim().to_ascii_lowercase();
        self.runtimes
            .iter()
            .find(|r| r.id.eq_ignore_ascii_case(&needle))
    }

    pub fn installed_count(&self) -> usize {
        self.runtimes.iter().filter(|r| r.installed).count()
    }
}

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

/// Optimistic local state for a turn whose `chat.send`/`chat.steer` is in flight
/// or whose server receipt returned `assistant_message_id` (or `native_steer: true`)
/// before `chat.delta` arrived.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingTurnState {
    pub started_at_ms: u64,
    pub request_key: String,
    pub assistant_message_id: Option<String>,
    pub baseline_sequence: u64,
    pub is_native_steer: bool,
}

/// Terminal settlement marker recorded immediately on receiving a non-user terminal
/// `ChatDelta` (`Completed` / `Interrupted` / `Failed`) so UI streaming state flips `false`
/// at `t = one_way_ms + 0ms` without waiting for stale `snapshot.active_acp_state` to refresh.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettledTurnMarker {
    pub message_id: String,
    pub sequence: u64,
}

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
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BotSettingsDraft {
    pub create_mode: bool,
    pub target_host_id: String,
    pub bot_id: String,
    pub slug: String,
    pub is_main: bool,
    pub builtin: bool,
    pub enabled: bool,
    pub name: String,
    pub acp_agent: String,
    pub acp_agent_dirty: bool,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub reasoning_effort: Option<String>,
    pub orchestrator: Option<OrchestratorConfig>,
    pub role_instruction: String,
    pub permission_preset: PermissionPreset,
    pub permission_tier: super::channel_state::BotPermissionTier,
    pub saving: bool,
    pub dirty: bool,
    pub error: String,
    pub new_schedule_open: bool,
    pub new_schedule_name: String,
    pub new_schedule_cron: String,
    pub new_schedule_prompt: String,
    pub schedule_busy: bool,
    pub schedule_error: String,
    pub confirm_delete: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotCommandsState {
    pub host_id: String,
    pub acp_agent: String,
    pub scope_key: String,
    pub commands: Vec<BotCommandInfo>,
    pub loading: bool,
    pub generation: u64,
}

struct PendingThreadConfigRpc {
    thread_id: String,
    params: Value,
    guard: crate::presenter::InFlightGuard,
    on_complete: Box<dyn FnOnce(Result<Value, String>) + 'static>,
}

#[derive(Clone, Copy)]
pub struct State {
    pub selected_thread: Signal<String>,
    pub sidebar_collapsed: Signal<bool>,
    pub needs_you_collapsed: Signal<bool>,
    pub draft: Signal<String>,
    pub drafts_by_thread: Signal<BTreeMap<String, String>>,
    pub images_by_thread: Signal<BTreeMap<String, Vec<ChatImageAttachment>>>,
    pub queued_messages: Signal<BTreeMap<String, Vec<QueuedChatMessage>>>,
    pub cancelled_threads: Signal<BTreeSet<String>>,
    pub pending_turns: Signal<BTreeMap<String, PendingTurnState>>,
    pub settled_turns: Signal<BTreeMap<String, SettledTurnMarker>>,
    pub stopping_threads: Signal<BTreeSet<String>>,
    pub queued_stop_threads: Signal<BTreeSet<String>>,
    pub syncing_threads: Signal<BTreeSet<String>>,
    pub offline_queued_messages: Signal<BTreeMap<String, BTreeSet<String>>>,
    pub input_history: Stored<InputHistory>,
    pub creating_conversations: Signal<BTreeSet<String>>,
    pub pending_send_key: Signal<Option<(String, String)>>,
    pub pending_send_keys_by_thread: Signal<BTreeMap<String, (String, String)>>,
    pub resolution_keys: Stored<BTreeMap<(String, String), String>>,
    pub resolving_actions: Signal<BTreeSet<String>>,
    pub expanded_tools: Signal<BTreeSet<String>>,
    pub expanded_thinking: Signal<BTreeSet<String>>,
    pub threads: Signal<BTreeMap<String, ThreadMessagesState>>,
    pub session_usage: Signal<BTreeMap<String, canban_types::SessionTokenUsage>>,
    pub acp_runtimes: Signal<AcpRuntimesState>,
    pub acp_runtimes_owner_host: Signal<Option<String>>,
    pub acp_runtimes_by_host: Signal<BTreeMap<String, AcpRuntimesState>>,
    pub last_created_bot_host: Signal<Option<String>>,
    pub acp_picker_open: Signal<bool>,
    pub conv_menu_open: Signal<bool>,
    pub rename_conv_open: Signal<bool>,
    pub rename_conv_thread_id: Signal<String>,
    pub rename_conv_title: Signal<String>,
    pub bot_commands: Signal<BotCommandsState>,
    pub bot_commands_event: Signal<(u64, Option<String>)>,
    pub drawer_open: Signal<bool>,
    pub drawer_tab: Signal<DrawerTab>,
    pub bot_settings: Signal<BotSettingsDraft>,
    pub epoch: Signal<u64>,
    pub resync_epochs: Signal<BTreeMap<String, u64>>,
    pub pending_resync_hosts: Stored<BTreeSet<String>>,
    pub delta_seq: Signal<u64>,
    pub delta_log: Stored<VecDeque<(u64, String, ChatDeltaPatch)>>,
    /// Monotonic `(seq, thread_id)` notification bumped exclusively by non-`ChatDelta`
    /// mutations to `threads[thread_id].messages` so Mobile's local `messages` signal stays
    /// synchronized without reacting to `ChatDelta` writes (which stay on `delta_seq`).
    pub thread_messages_sync: Signal<(u64, String)>,
    pub composer_focus: Signal<u64>,
    pub bot_search: Signal<String>,
    pub channel: super::channel_state::ChannelState,
    pub orchestration: super::orchestration::OrchestrationInspectorState,
    pending_thread_reloads: Stored<BTreeSet<String>>,
    suppress_next_drain: Stored<BTreeSet<String>>,
    thread_lru: Stored<VecDeque<String>>,
    expanded_tools_lru: Stored<VecDeque<String>>,
    expanded_thinking_lru: Stored<VecDeque<String>>,
    request_seq: Stored<u64>,
    acp_runtimes_epoch: Stored<BTreeMap<String, u64>>,
    acp_runtimes_force_loading: Stored<BTreeSet<String>>,
    active_thread_config_updates: Stored<BTreeSet<String>>,
    pending_thread_config_updates: Stored<BTreeMap<String, VecDeque<PendingThreadConfigRpc>>>,
}

impl State {
    pub fn new() -> Self {
        Self {
            selected_thread: signal(MAIN_THREAD_ID.to_owned()),
            sidebar_collapsed: signal(false),
            needs_you_collapsed: signal(false),
            draft: signal(String::new()),
            drafts_by_thread: signal(BTreeMap::new()),
            images_by_thread: signal(BTreeMap::new()),
            queued_messages: signal(BTreeMap::new()),
            cancelled_threads: signal(BTreeSet::new()),
            pending_turns: signal(BTreeMap::new()),
            settled_turns: signal(BTreeMap::new()),
            stopping_threads: signal(BTreeSet::new()),
            queued_stop_threads: signal(BTreeSet::new()),
            syncing_threads: signal(BTreeSet::new()),
            offline_queued_messages: signal(BTreeMap::new()),
            input_history: stored(InputHistory::new()),
            creating_conversations: signal(BTreeSet::new()),
            pending_send_key: signal(None),
            pending_send_keys_by_thread: signal(BTreeMap::new()),
            resolution_keys: stored(BTreeMap::new()),
            resolving_actions: signal(BTreeSet::new()),
            expanded_tools: signal(BTreeSet::new()),
            expanded_thinking: signal(BTreeSet::new()),
            threads: signal(BTreeMap::new()),
            session_usage: signal(BTreeMap::new()),
            acp_runtimes: signal(AcpRuntimesState::default()),
            acp_runtimes_owner_host: signal(None),
            acp_runtimes_by_host: signal(BTreeMap::new()),
            last_created_bot_host: signal(None),
            acp_picker_open: signal(false),
            conv_menu_open: signal(false),
            rename_conv_open: signal(false),
            rename_conv_thread_id: signal(String::new()),
            rename_conv_title: signal(String::new()),
            bot_commands: signal(BotCommandsState::default()),
            bot_commands_event: signal((0, None)),
            drawer_open: signal(false),
            drawer_tab: signal(DrawerTab::General),
            bot_settings: signal(BotSettingsDraft::default()),
            epoch: signal(0),
            resync_epochs: signal(BTreeMap::new()),
            pending_resync_hosts: stored(BTreeSet::new()),
            delta_seq: signal(0),
            delta_log: stored(VecDeque::new()),
            thread_messages_sync: signal((0, String::new())),
            composer_focus: signal(0),
            bot_search: signal(String::new()),
            channel: super::channel_state::ChannelState::new(),
            orchestration: super::orchestration::OrchestrationInspectorState::new(),
            pending_thread_reloads: stored(BTreeSet::new()),
            suppress_next_drain: stored(BTreeSet::new()),
            thread_lru: stored(VecDeque::new()),
            expanded_tools_lru: stored(VecDeque::new()),
            expanded_thinking_lru: stored(VecDeque::new()),
            request_seq: stored(0),
            acp_runtimes_epoch: stored(BTreeMap::new()),
            acp_runtimes_force_loading: stored(BTreeSet::new()),
            active_thread_config_updates: stored(BTreeSet::new()),
            pending_thread_config_updates: stored(BTreeMap::new()),
        }
    }

    pub(crate) fn for_pane(self) -> Self {
        Self {
            selected_thread: signal(self.selected_thread.get_untracked()),
            sidebar_collapsed: signal(false),
            needs_you_collapsed: signal(false),
            draft: signal(String::new()),
            pending_send_key: signal(None),
            acp_picker_open: signal(false),
            conv_menu_open: signal(false),
            rename_conv_open: signal(false),
            rename_conv_thread_id: signal(String::new()),
            rename_conv_title: signal(String::new()),
            bot_commands: signal(BotCommandsState::default()),
            drawer_open: signal(false),
            drawer_tab: signal(DrawerTab::General),
            composer_focus: signal(0),
            bot_search: signal(String::new()),
            channel: self.channel.for_pane(),
            orchestration: self.orchestration.for_pane(),
            ..self
        }
    }

    pub(crate) fn next_request_key(self, prefix: &str, now_ms: u64) -> String {
        let seq = self.request_seq.with(|n| *n).wrapping_add(1);
        self.request_seq.replace(seq);
        format!("{prefix}-{now_ms}-{seq}")
    }

    pub(crate) fn mark_suppress_next_drain(self, thread_id: &str) {
        let tid = thread_id.to_owned();
        let _ = self.suppress_next_drain.try_with(|s| {
            s.insert(tid);
        });
    }

    pub(crate) fn take_suppress_next_drain(self, thread_id: &str) -> bool {
        self.suppress_next_drain
            .try_with(|s| s.remove(thread_id))
            .unwrap_or(false)
    }

    pub(crate) fn clear_suppress_next_drain(self, thread_id: &str) {
        let _ = self.suppress_next_drain.try_with(|s| {
            s.remove(thread_id);
        });
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a chat thread is visible in the `Chats` surface (excludes archived threads
/// and card threads; includes Bots, external channel threads, and conversations).
pub fn is_visible_chat_thread(thread: &ChatThreadSummary) -> bool {
    !thread.archived
        && (is_main_thread_id(&thread.id)
            || thread.owner.is_conversation()
            || matches!(thread.owner, ThreadOwner::Bot { .. })
            || thread.external_channel.is_some())
}

/// Exact set of `ChatThreadSummary::id` values rendered in the `Chats` surface across ALL hosts
/// (operating-host main bot, all existing bots in `snapshot.bots` including active remote main bots
/// and custom bots, host-scoped non-archived external channel threads bound to an existing bot on
/// the same host, and non-archived conversation threads).
pub fn rendered_chat_thread_ids_all_hosts(
    snapshot: &Snapshot,
    operating_host: &str,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();

    // 1. Primary threads for all bots present in `snapshot.bots` (local + remote, main + custom).
    let mut existing_bots_by_host: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut has_operating_main = false;
    for bot in &snapshot.bots {
        let bot_host = snapshot.host_of(&bot.id);
        let bare_bot_id = strip_host_prefix(&bot.id);
        let is_main = is_main_bot(bot);
        if is_main && bot_host == operating_host {
            has_operating_main = true;
        }
        existing_bots_by_host.insert((bot_host, if is_main { MAIN_BOT_ID } else { bare_bot_id }));
        if let Some(t) = find_bot_primary_thread(snapshot, bot) {
            ids.insert(t.id.clone());
        }
    }

    // Fallback: if `snapshot.bots` does not yet contain the operating host's main bot,
    // still include the operating host's deduplicated main thread (if present).
    if !has_operating_main {
        let main_primary = snapshot
            .chat_threads
            .iter()
            .find(|t| {
                !t.archived
                    && t.external_channel.is_none()
                    && snapshot.host_of(&t.id) == operating_host
                    && (is_main_thread_id(&t.id)
                        || (matches!(t.owner, ThreadOwner::Bot { .. })
                            && t.bot_id.as_deref().is_some_and(is_main_bot_id)))
            })
            .or_else(|| {
                snapshot.chat_threads.iter().find(|t| {
                    !t.archived
                        && t.external_channel.is_none()
                        && snapshot.host_of(&t.id) == operating_host
                        && is_main_thread_id(&t.id)
                })
            });
        if let Some(t) = main_primary {
            ids.insert(t.id.clone());
            existing_bots_by_host.insert((snapshot.host_of(&t.id), MAIN_BOT_ID));
        }
    }

    // 2. Non-archived external channel threads bound to an existing bot on the same host, and
    // 3. Non-archived conversation threads across all hosts.
    for thread in &snapshot.chat_threads {
        if thread.archived {
            continue;
        }
        if thread.owner.is_conversation() {
            ids.insert(thread.id.clone());
        } else if let Some(ext) = thread.external_channel.as_ref() {
            let thread_host = entity_host_with_fallback(snapshot, &thread.id, &[&ext.bound_bot_id]);
            let bare_bound = strip_host_prefix(ext.bound_bot_id.trim());
            let canonical_bound = if is_main_bot_id(bare_bound) {
                MAIN_BOT_ID
            } else {
                bare_bound
            };
            if !canonical_bound.is_empty()
                && existing_bots_by_host.contains(&(thread_host, canonical_bound))
            {
                ids.insert(thread.id.clone());
            }
        }
    }

    ids
}

/// Exact set of `ChatThreadSummary::id` values rendered in the `Chats` surface.
pub fn rendered_chat_thread_ids(snapshot: &Snapshot, operating_host: &str) -> BTreeSet<String> {
    rendered_chat_thread_ids_all_hosts(snapshot, operating_host)
}

fn is_visible_pending_action_in_rendered(
    rendered: &BTreeSet<String>,
    action: &PendingAction,
) -> bool {
    if action.status != PendingActionStatus::Open {
        return false;
    }
    if action.kind == "channel_pairing" {
        return true;
    }
    let tid = action.thread_id.trim();
    if tid.is_empty() || is_main_thread_id(tid) {
        return true;
    }
    rendered.contains(tid)
}

/// Total unread message count across threads rendered in `Chats` across all hosts.
pub fn visible_chats_unread_count_all_hosts(snapshot: &Snapshot) -> usize {
    let op_host = operating_host_id_from_snapshot(snapshot);
    visible_chats_unread_count_for_host(snapshot, &op_host)
}

/// Total unread message count across threads actually rendered in `Chats` (with `operating_host` fallback).
pub fn visible_chats_unread_count_for_host(snapshot: &Snapshot, operating_host: &str) -> usize {
    let rendered = rendered_chat_thread_ids(snapshot, operating_host);
    snapshot
        .chat_threads
        .iter()
        .filter(|t| rendered.contains(&t.id))
        .map(|t| t.unread_count as usize)
        .sum()
}

/// Total unread message count across threads actually visible in `Chats`.
pub fn visible_chats_unread_count(snapshot: &Snapshot) -> usize {
    visible_chats_unread_count_all_hosts(snapshot)
}

/// Whether a `PendingAction` is open and belongs to a rendered `Chats` thread (or main/global).
pub fn is_visible_pending_action_for_host(
    snapshot: &Snapshot,
    operating_host: &str,
    action: &PendingAction,
) -> bool {
    let rendered = rendered_chat_thread_ids(snapshot, operating_host);
    is_visible_pending_action_in_rendered(&rendered, action)
}

/// Whether a `PendingAction` is open and belongs to a visible `Chats` thread (or main/global).
pub fn is_visible_pending_action(snapshot: &Snapshot, action: &PendingAction) -> bool {
    let op_host = operating_host_id_from_snapshot(snapshot);
    is_visible_pending_action_for_host(snapshot, &op_host, action)
}

/// Count of open `PendingAction` records requiring human attention across all hosts in rendered `Chats` threads.
pub fn needs_you_count_all_hosts(snapshot: &Snapshot) -> usize {
    let op_host = operating_host_id_from_snapshot(snapshot);
    needs_you_count_for_host(snapshot, &op_host)
}

/// Count of open `PendingAction` records requiring human attention in rendered `Chats` threads.
pub fn needs_you_count_for_host(snapshot: &Snapshot, operating_host: &str) -> usize {
    let rendered = rendered_chat_thread_ids(snapshot, operating_host);
    snapshot
        .pending_actions
        .iter()
        .filter(|a| is_visible_pending_action_in_rendered(&rendered, a))
        .count()
}

/// Count of open `PendingAction` records requiring human attention in visible `Chats` threads.
pub fn needs_you_count(snapshot: &Snapshot) -> usize {
    needs_you_count_all_hosts(snapshot)
}

/// 2-level `Machine -> Projects` section shared by Desktop, Mobile, and DST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineProjectGroup<P> {
    pub host_id: String,
    pub machine_name: String,
    pub offline: bool,
    pub offline_connection: Option<HostConnectionState>,
    pub next_retry_at: Option<u64>,
    pub projects: Vec<P>,
}

/// 2-level `Machine -> General + Projects` section shared by Desktop sidebar, Mobile Chats, and DST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineChatGroup<G, P> {
    pub host_id: String,
    pub machine_name: String,
    pub offline: bool,
    pub offline_connection: Option<HostConnectionState>,
    pub next_retry_at: Option<u64>,
    pub general: Option<G>,
    pub projects: Vec<P>,
}

struct MachineMeta {
    is_local: bool,
    machine_name: String,
    offline: bool,
    offline_connection: Option<HostConnectionState>,
    next_retry_at: Option<u64>,
}

fn resolve_machine_meta(snapshot: &Snapshot, hosts: &[HostSummary], host_id: &str) -> MachineMeta {
    let summary = hosts
        .iter()
        .find(|h| h.id == host_id)
        .or_else(|| snapshot.host_summaries.get(host_id));
    let is_local = host_id == "local" || summary.is_some_and(|h| h.is_local);
    let machine_name = summary
        .map(|h| h.name.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if is_local {
                "Local".to_owned()
            } else {
                host_id.to_owned()
            }
        });
    let offline = summary.is_some_and(|h| h.is_offline());
    let (offline_connection, next_retry_at) = if offline {
        (
            summary.map(|h| h.connection.clone()),
            summary.and_then(|h| h.next_retry_at),
        )
    } else {
        (None, None)
    };
    MachineMeta {
        is_local,
        machine_name,
        offline,
        offline_connection,
        next_retry_at,
    }
}

/// Groups `snapshot.projects` by machine/host ID, resolving display name and offline state from
/// `hosts` (falling back to `snapshot.host_summaries`). Local/primary machine is ordered first,
/// followed by remote machines sorted alphabetically by display name. Machines whose `build_project`
/// returns `None` for every project are omitted.
pub fn group_projects_by_machine<P, F>(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    mut build_project: F,
) -> Vec<MachineProjectGroup<P>>
where
    F: FnMut(&Project, &str) -> Option<P>,
{
    struct Bucket<P> {
        is_local: bool,
        section: MachineProjectGroup<P>,
    }

    let mut buckets: BTreeMap<String, Bucket<P>> = BTreeMap::new();
    for project in &snapshot.projects {
        let host_id = snapshot.host_of(&project.id);
        let meta = resolve_machine_meta(snapshot, hosts, host_id);

        let Some(item) = build_project(project, &meta.machine_name) else {
            continue;
        };
        buckets
            .entry(host_id.to_owned())
            .or_insert_with(|| Bucket {
                is_local: meta.is_local,
                section: MachineProjectGroup {
                    host_id: host_id.to_owned(),
                    machine_name: meta.machine_name,
                    offline: meta.offline,
                    offline_connection: meta.offline_connection,
                    next_retry_at: meta.next_retry_at,
                    projects: Vec::new(),
                },
            })
            .section
            .projects
            .push(item);
    }

    let mut ordered: Vec<Bucket<P>> = buckets.into_values().collect();
    ordered.sort_by(|a, b| {
        (!a.is_local)
            .cmp(&!b.is_local)
            .then_with(|| {
                a.section
                    .machine_name
                    .to_ascii_lowercase()
                    .cmp(&b.section.machine_name.to_ascii_lowercase())
            })
            .then_with(|| a.section.host_id.cmp(&b.section.host_id))
    });
    ordered.into_iter().map(|b| b.section).collect()
}

/// Returns `true` when `conn` represents a host explicitly disabled in Settings.
pub fn is_disabled_host_connection(conn: &HostConnectionState) -> bool {
    matches!(
        conn,
        HostConnectionState::Offline { error, .. } if error.trim().eq_ignore_ascii_case("disabled")
    )
}

/// Groups all known machines (`hosts`, `snapshot.host_summaries`, hosts referenced by
/// `snapshot.projects`, and any `extra_host_ids` such as General threads or in-flight creates,
/// falling back to `"local"` when no hosts exist) along with each machine's optional `General`
/// section and filtered `projects`. Disabled hosts from `hosts` are omitted unless already
/// present in `snapshot.host_summaries` (e.g. offline-cached) or referenced by projects/threads.
///
/// Local/primary machine is ordered first, followed by remote machines sorted alphabetically
/// (case-insensitive) by `machine_name`, tie-breaking by `host_id`. Machines whose `build_general`
/// returns `None` and whose filtered `projects` list is empty are omitted.
pub fn group_chat_machines<G, P, FG, FP>(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    extra_host_ids: impl IntoIterator<Item = String>,
    mut build_general: FG,
    mut build_project: FP,
) -> Vec<MachineChatGroup<G, P>>
where
    FG: FnMut(&str, &str) -> Option<G>,
    FP: FnMut(&Project, &str) -> Option<P>,
{
    struct Bucket<G, P> {
        is_local: bool,
        section: MachineChatGroup<G, P>,
    }

    let mut known_hosts: BTreeSet<String> = BTreeSet::new();
    for h in hosts {
        let id = h.id.trim();
        if !id.is_empty() && !is_disabled_host_connection(&h.connection) {
            known_hosts.insert(id.to_owned());
        }
    }
    for k in snapshot.host_summaries.keys() {
        let id = k.trim();
        if !id.is_empty() {
            known_hosts.insert(id.to_owned());
        }
    }
    let mut projects_by_host: BTreeMap<String, Vec<&Project>> = BTreeMap::new();
    for project in &snapshot.projects {
        let host_id = snapshot.host_of(&project.id).trim();
        if !host_id.is_empty() {
            known_hosts.insert(host_id.to_owned());
            projects_by_host
                .entry(host_id.to_owned())
                .or_default()
                .push(project);
        }
    }
    for raw in extra_host_ids {
        let id = raw.trim();
        if !id.is_empty() {
            known_hosts.insert(id.to_owned());
        }
    }
    if known_hosts.is_empty() {
        known_hosts.insert("local".to_owned());
    }

    let mut ordered: Vec<Bucket<G, P>> = Vec::with_capacity(known_hosts.len());
    for host_id in known_hosts {
        let meta = resolve_machine_meta(snapshot, hosts, &host_id);
        let general = build_general(&host_id, &meta.machine_name);
        let mut projects = Vec::new();
        if let Some(host_projects) = projects_by_host.remove(&host_id) {
            for project in host_projects {
                if let Some(item) = build_project(project, &meta.machine_name) {
                    projects.push(item);
                }
            }
        }
        if general.is_none() && projects.is_empty() {
            continue;
        }
        ordered.push(Bucket {
            is_local: meta.is_local,
            section: MachineChatGroup {
                host_id,
                machine_name: meta.machine_name,
                offline: meta.offline,
                offline_connection: meta.offline_connection,
                next_retry_at: meta.next_retry_at,
                general,
                projects,
            },
        });
    }

    ordered.sort_by(|a, b| {
        (!a.is_local)
            .cmp(&!b.is_local)
            .then_with(|| {
                a.section
                    .machine_name
                    .to_ascii_lowercase()
                    .cmp(&b.section.machine_name.to_ascii_lowercase())
            })
            .then_with(|| a.section.host_id.cmp(&b.section.host_id))
    });
    ordered.into_iter().map(|b| b.section).collect()
}

pub fn is_main_thread_id(thread_id: &str) -> bool {
    let bare = strip_host_prefix(thread_id);
    bare == MAIN_THREAD_ID || bare == LEGACY_CHIEF_THREAD_ID
}

pub fn is_main_bot_id(bot_id: &str) -> bool {
    let bare = strip_host_prefix(bot_id);
    bare == MAIN_BOT_ID || bare == LEGACY_CHIEF_BOT_ID
}

pub fn is_main_bot(bot: &Bot) -> bool {
    is_main_bot_id(&bot.id)
}

pub fn is_global_project(project_id: &str) -> bool {
    let bare = strip_host_prefix(project_id.trim());
    is_global_project_id(bare) || bare == "__global__"
}

pub fn conversation_project_id(thread: &ChatThreadSummary) -> Option<String> {
    if !thread.owner.is_conversation() {
        return None;
    }
    let raw = thread
        .owner
        .scope_id()
        .or(thread.scope_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match raw {
        None => Some(GLOBAL_PROJECT_ID.to_owned()),
        Some(id) if is_global_project(id) => Some(GLOBAL_PROJECT_ID.to_owned()),
        Some(id) => Some(id.to_owned()),
    }
}

pub fn bot_display_name(bot: &Bot) -> String {
    let raw = bot.name.trim();
    let name = raw.strip_prefix("* ").map(str::trim).unwrap_or(raw);
    if is_main_bot(bot) {
        if name.is_empty()
            || name.eq_ignore_ascii_case("chief")
            || name.eq_ignore_ascii_case("mentat")
        {
            "Bot".to_owned()
        } else {
            name.to_owned()
        }
    } else if name.is_empty() {
        format!("@{}", bot.slug)
    } else {
        name.to_owned()
    }
}

/// Returns the host ID of the current operating machine:
/// `"local"` when a local host is present (desktop), otherwise the first
/// connected remote host (or first host in the list) on remote-only/mobile clients.
pub fn operating_host_id(hosts: &[HostSummary], snapshot: &Snapshot) -> String {
    if hosts.iter().any(|h| h.is_local || h.id == "local") {
        return "local".to_owned();
    }
    if let Some(h) = hosts.iter().find(|h| !h.is_offline()) {
        return h.id.clone();
    }
    if let Some(h) = hosts.first() {
        return h.id.clone();
    }
    operating_host_id_from_snapshot(snapshot)
}

pub fn operating_host_id_from_snapshot(snapshot: &Snapshot) -> String {
    if snapshot.host_summaries.is_empty()
        || snapshot.host_summaries.contains_key("local")
        || snapshot.host_summaries.values().any(|h| h.is_local)
    {
        return "local".to_owned();
    }
    if let Some(h) = snapshot.host_summaries.values().find(|h| !h.is_offline()) {
        return h.id.clone();
    }
    snapshot
        .host_summaries
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "local".to_owned())
}

pub fn is_operating_host_main_bot(snapshot: &Snapshot, operating_host: &str, bot: &Bot) -> bool {
    is_main_bot(bot) && snapshot.host_of(&bot.id) == operating_host
}

/// Resolves human-readable machine display name for `host_id` from `hosts` / `snapshot.host_summaries`.
pub fn resolve_host_display_name(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    host_id: &str,
) -> String {
    resolve_machine_meta(snapshot, hosts, host_id).machine_name
}

/// Returns `true` when `host_id` is known offline in `hosts` or `snapshot.host_summaries`.
pub fn is_host_offline(snapshot: &Snapshot, hosts: &[HostSummary], host_id: &str) -> bool {
    resolve_machine_meta(snapshot, hosts, host_id).offline
}

/// Returns `true` when more than one distinct non-disabled host exists across `hosts`,
/// `snapshot.host_summaries`, or `snapshot.bots`.
pub fn is_multi_host_workspace(snapshot: &Snapshot, hosts: &[HostSummary]) -> bool {
    let mut distinct: BTreeSet<&str> = BTreeSet::new();
    for h in hosts {
        let id = h.id.trim();
        if !id.is_empty() && !is_disabled_host_connection(&h.connection) {
            distinct.insert(id);
        }
    }
    for id in snapshot.host_summaries.keys() {
        let id = id.trim();
        if !id.is_empty() {
            distinct.insert(id);
        }
    }
    for bot in &snapshot.bots {
        let id = snapshot.host_of(&bot.id).trim();
        if !id.is_empty() {
            distinct.insert(id);
        }
    }
    distinct.len() > 1
}

/// Returns all non-disabled candidate target hosts ordered consistently with `group_chat_machines`
/// (local first, then remote hosts sorted alphabetically by display name, tie-breaking by host ID).
pub fn ordered_target_hosts(snapshot: &Snapshot, hosts: &[HostSummary]) -> Vec<HostSummary> {
    let mut by_id: BTreeMap<String, HostSummary> = BTreeMap::new();
    for (id, summary) in &snapshot.host_summaries {
        let id = id.trim();
        if !id.is_empty() {
            by_id.insert(id.to_owned(), summary.clone());
        }
    }
    for h in hosts {
        let id = h.id.trim();
        if id.is_empty() {
            continue;
        }
        if is_disabled_host_connection(&h.connection) && !snapshot.host_summaries.contains_key(id) {
            continue;
        }
        by_id.insert(id.to_owned(), h.clone());
    }
    for bot in &snapshot.bots {
        let hid = snapshot.host_of(&bot.id).trim();
        if !hid.is_empty() && !by_id.contains_key(hid) {
            let meta = resolve_machine_meta(snapshot, hosts, hid);
            by_id.insert(
                hid.to_owned(),
                HostSummary {
                    id: hid.to_owned(),
                    name: meta.machine_name,
                    is_local: meta.is_local,
                    transport_label: if meta.is_local {
                        "local".to_owned()
                    } else {
                        "remote".to_owned()
                    },
                    endpoint_label: String::new(),
                    ssh_target: None,
                    server_id: None,
                    server_pubkey_fingerprint: None,
                    connection: meta
                        .offline_connection
                        .unwrap_or(HostConnectionState::Connected {
                            rtt_ms: 0,
                            api_version: 0,
                            version: String::new(),
                            platform: String::new(),
                        }),
                    active_agents: 0,
                    max_agents: 0,
                    project_count: 0,
                    reconnect_count: 0,
                    last_synced_at: None,
                    pending_mutations: 0,
                    sync_conflicts: 0,
                    next_retry_at: meta.next_retry_at,
                },
            );
        }
    }
    if by_id.is_empty() {
        let meta = resolve_machine_meta(snapshot, hosts, "local");
        by_id.insert(
            "local".to_owned(),
            HostSummary {
                id: "local".to_owned(),
                name: meta.machine_name,
                is_local: true,
                transport_label: "local".to_owned(),
                endpoint_label: String::new(),
                ssh_target: None,
                server_id: None,
                server_pubkey_fingerprint: None,
                connection: HostConnectionState::Connected {
                    rtt_ms: 0,
                    api_version: 0,
                    version: String::new(),
                    platform: String::new(),
                },
                active_agents: 0,
                max_agents: 0,
                project_count: 0,
                reconnect_count: 0,
                last_synced_at: None,
                pending_mutations: 0,
                sync_conflicts: 0,
                next_retry_at: None,
            },
        );
    }
    let mut ordered: Vec<HostSummary> = by_id.into_values().collect();
    ordered.sort_by(|a, b| {
        let a_local = a.is_local || a.id == "local";
        let b_local = b.is_local || b.id == "local";
        (!a_local)
            .cmp(&!b_local)
            .then_with(|| {
                a.name
                    .trim()
                    .to_ascii_lowercase()
                    .cmp(&b.name.trim().to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    ordered
}

/// Returns `true` when `bot.name` has been customized beyond default names (`""`, `"Bot"`, `"Main"`,
/// `"Mentat"`, `"Chief"`, case-insensitive, ignoring optional leading `"* "`).
pub fn bot_has_custom_name(bot: &Bot) -> bool {
    let raw = bot.name.trim();
    let name = raw.strip_prefix("* ").map(str::trim).unwrap_or(raw);
    !name.is_empty()
        && !name.eq_ignore_ascii_case("bot")
        && !name.eq_ignore_ascii_case("main")
        && !name.eq_ignore_ascii_case("mentat")
        && !name.eq_ignore_ascii_case("chief")
}

fn bot_id_matches_bare(candidate_bot_id: &str, bare_bot_id: &str) -> bool {
    let cand_bare = strip_host_prefix(candidate_bot_id.trim());
    let target_bare = strip_host_prefix(bare_bot_id.trim());
    if cand_bare.is_empty() || target_bare.is_empty() {
        return false;
    }
    cand_bare == target_bare || (is_main_bot_id(cand_bare) && is_main_bot_id(target_bare))
}

fn entity_host_with_fallback<'a>(
    snapshot: &'a Snapshot,
    entity_id: &str,
    fallback_refs: &[&str],
) -> &'a str {
    let primary = snapshot.host_of(entity_id);
    if primary != "local" || snapshot.entity_hosts.contains_key(entity_id) {
        return primary;
    }
    for reference in fallback_refs {
        let trimmed = reference.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ref_host = snapshot.host_of(trimmed);
        if ref_host != "local" {
            return ref_host;
        }
    }
    primary
}

/// Resolves the owning host ID of a `PendingAction` (preferring explicit non-local `action.host_id`,
/// then `entity_hosts` / qualified prefix on `action.id`, `action.thread_id`, or `action.bot_id`).
pub fn pending_action_host<'a>(snapshot: &'a Snapshot, action: &'a PendingAction) -> &'a str {
    let explicit = action.host_id.trim();
    if !explicit.is_empty() && explicit != "local" {
        return explicit;
    }
    let by_id = snapshot.host_of(&action.id);
    if by_id != "local" {
        return by_id;
    }
    let tid = action.thread_id.trim();
    if !tid.is_empty() {
        let by_thread = snapshot.host_of(tid);
        if by_thread != "local" {
            return by_thread;
        }
    }
    if let Some(bid) = action
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let by_bot = snapshot.host_of(bid);
        if by_bot != "local" {
            return by_bot;
        }
    }
    if !explicit.is_empty() {
        explicit
    } else {
        "local"
    }
}

/// Host-scoped check: whether `account` belongs to `host_id`.
pub fn channel_account_belongs_to_host(
    snapshot: &Snapshot,
    account: &canban_types::ChannelAccountSummary,
    host_id: &str,
) -> bool {
    entity_host_with_fallback(snapshot, &account.id, &[&account.default_bot_id]) == host_id
}

/// Host-scoped check: whether `binding` belongs to `host_id`.
pub fn channel_binding_belongs_to_host(
    snapshot: &Snapshot,
    binding: &canban_types::ChannelBinding,
    host_id: &str,
) -> bool {
    entity_host_with_fallback(
        snapshot,
        &binding.id,
        &[&binding.bot_id, &binding.account_id],
    ) == host_id
}

/// Host-scoped check: whether `pairing` belongs to `host_id`.
pub fn channel_pairing_belongs_to_host(
    snapshot: &Snapshot,
    pairing: &canban_types::PairingRequest,
    host_id: &str,
) -> bool {
    entity_host_with_fallback(snapshot, &pairing.id, &[&pairing.account_id]) == host_id
}

/// Host-scoped check: whether `binding` targets `(host_id, bare_bot_id)` on that same host.
pub fn channel_binding_matches_bot(
    snapshot: &Snapshot,
    binding: &canban_types::ChannelBinding,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    channel_binding_belongs_to_host(snapshot, binding, host_id)
        && bot_id_matches_bare(&binding.bot_id, bare_bot_id)
}

/// Host-scoped check: whether `account`'s `default_bot_id` targets `(host_id, bare_bot_id)` on that same host.
pub fn channel_account_matches_bot(
    snapshot: &Snapshot,
    account: &canban_types::ChannelAccountSummary,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    channel_account_belongs_to_host(snapshot, account, host_id)
        && bot_id_matches_bare(&account.default_bot_id, bare_bot_id)
}

/// Host-scoped check: whether non-archived external channel `thread` is bound to `(host_id, bare_bot_id)` on that same host.
pub fn external_thread_matches_bot(
    snapshot: &Snapshot,
    thread: &ChatThreadSummary,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    if thread.archived {
        return false;
    }
    let Some(ext) = thread.external_channel.as_ref() else {
        return false;
    };
    let thread_host = entity_host_with_fallback(snapshot, &thread.id, &[&ext.bound_bot_id]);
    thread_host == host_id && bot_id_matches_bare(&ext.bound_bot_id, bare_bot_id)
}

/// Host-scoped check: whether `schedule` belongs to `(host_id, bare_bot_id)` on that same host.
pub fn bot_schedule_matches_bot(
    snapshot: &Snapshot,
    schedule: &canban_types::BotSchedule,
    host_id: &str,
    bare_bot_id: &str,
) -> bool {
    let sched_host = entity_host_with_fallback(snapshot, &schedule.id, &[&schedule.bot_id]);
    sched_host == host_id && bot_id_matches_bare(&schedule.bot_id, bare_bot_id)
}

/// Host-scoped check: whether an open `PendingAction` belongs to the given bot on `host_id`.
/// Prevents remote `"main"` approvals / `channel_pairing` actions from leaking onto `"local"`'s main bot (and vice versa).
pub fn pending_action_matches_bot(
    snapshot: &Snapshot,
    action: &PendingAction,
    host_id: &str,
    bare_bot_id: &str,
    bot_tid: &str,
    is_main: bool,
) -> bool {
    if !action.status.is_open() {
        return false;
    }
    if pending_action_host(snapshot, action) != host_id {
        return false;
    }
    let tid = action.thread_id.trim();
    if !tid.is_empty() && tid == bot_tid {
        return true;
    }
    let targets_other_bot = action
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|bid| !bot_id_matches_bare(bid, bare_bot_id));
    if targets_other_bot {
        return false;
    }
    if is_main {
        action.kind == "channel_pairing" || tid.is_empty() || is_main_thread_id(tid)
    } else {
        action
            .bot_id
            .as_deref()
            .is_some_and(|bid| bot_id_matches_bare(bid, bare_bot_id))
            && (tid.is_empty()
                || strip_host_prefix(tid) == bot_thread_id(strip_host_prefix(bare_bot_id))
                || action.kind == "channel_pairing")
    }
}

/// Host-scoped check: whether `selected_thread` corresponds to the bot row `(bot_thread_id, bot_host, is_main)`.
/// Selecting `"local"`'s main bot NEVER highlights a remote host's main bot (and vice versa).
pub fn thread_matches_bot(
    snapshot: &Snapshot,
    selected_thread: &str,
    bot_tid: &str,
    bot_host: &str,
    is_main: bool,
) -> bool {
    let selected = selected_thread.trim();
    if selected.is_empty() {
        return false;
    }
    if selected == bot_tid {
        return true;
    }
    let selected_host = if let Some((h, _)) = canban_types::split_qualified_host_id(selected) {
        h.to_owned()
    } else if snapshot.entity_hosts.contains_key(selected)
        || snapshot.chat_threads.iter().any(|t| t.id == selected)
    {
        snapshot.host_of(selected).to_owned()
    } else {
        operating_host_id_from_snapshot(snapshot)
    };
    if selected_host != bot_host {
        return false;
    }
    if is_main {
        is_main_thread_id(selected)
    } else {
        strip_host_prefix(selected) == strip_host_prefix(bot_tid)
    }
}

/// Pure visibility & noise-reduction classifier for Option A (Top-level aggregated BOTS).
///
/// Always primary (`true`):
/// 1. Operating host's `Main` bot.
/// 2. Any non-builtin / custom bot on ANY host.
/// 3. Any non-operating-host `Main` bot that is active/meaningful on that same host:
///    - customized name,
///    - enabled `ChannelBinding` or enabled `ChannelAccountSummary` (`default_bot_id`),
///    - non-archived external channel thread bound to it,
///    - enabled `BotSchedule`,
///    - main thread has `last_message_at > 0`, `unread_count > 0`, `has_unread_error`, active `AcpSession` / orchestration, or an open `PendingAction`,
///    - currently `selected_thread`.
pub fn bot_is_primary_visible(
    snapshot: &Snapshot,
    operating_host: &str,
    bot: &Bot,
    selected_thread: &str,
) -> bool {
    let is_main = is_main_bot(bot);
    let bot_host = snapshot.host_of(&bot.id);
    if is_main && bot_host == operating_host {
        return true;
    }
    if !bot.builtin && !is_main {
        return true;
    }
    if bot_has_custom_name(bot) {
        return true;
    }
    let bare_bot_id = strip_host_prefix(&bot.id);
    let main_tid = find_bot_primary_thread_id(snapshot, bot);
    if thread_matches_bot(snapshot, selected_thread, &main_tid, bot_host, is_main) {
        return true;
    }
    if snapshot
        .channel_bindings
        .iter()
        .any(|b| b.enabled && channel_binding_matches_bot(snapshot, b, bot_host, bare_bot_id))
    {
        return true;
    }
    if snapshot
        .channel_accounts
        .iter()
        .any(|a| a.enabled && channel_account_matches_bot(snapshot, a, bot_host, bare_bot_id))
    {
        return true;
    }
    if snapshot
        .chat_threads
        .iter()
        .any(|t| external_thread_matches_bot(snapshot, t, bot_host, bare_bot_id))
    {
        return true;
    }
    if snapshot
        .bot_schedules
        .iter()
        .any(|sc| sc.enabled && bot_schedule_matches_bot(snapshot, sc, bot_host, bare_bot_id))
    {
        return true;
    }
    if let Some(t) = find_bot_primary_thread(snapshot, bot) {
        let has_active_orch = t.active_orchestration.as_ref().is_some_and(|o| {
            o.active_subagents > 0 || o.swarm_working > 0 || o.waiting_permission_count > 0
        });
        if t.last_message_at > 0
            || t.unread_count > 0
            || t.has_unread_error
            || t.active_acp_state.is_some_and(AcpSessionState::is_active)
            || has_active_orch
        {
            return true;
        }
    }
    if snapshot
        .acp_sessions
        .iter()
        .any(|s| s.thread_id == main_tid && s.state.is_active())
    {
        return true;
    }
    if snapshot
        .pending_actions
        .iter()
        .any(|a| pending_action_matches_bot(snapshot, a, bot_host, bare_bot_id, &main_tid, is_main))
    {
        return true;
    }
    false
}

/// Shared multi-host projected Bot row consumed by Desktop sidebar, Mobile `BOTS` list, and DST.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedBot {
    pub bot: Bot,
    pub bot_id: String,
    pub bare_bot_id: String,
    pub thread_id: String,
    pub display_name: String,
    pub is_main: bool,
    pub is_operating_host: bool,
    pub host_id: String,
    pub host_name: String,
    pub host_offline: bool,
    pub primary: bool,
}

/// Aggregated multi-host Bot projection split into directly visible (`primary`) bots
/// and collapsed idle remote default `Main` bots (`other_host_bots`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MultihostBotsProjection {
    pub operating_host: String,
    pub is_multi_host: bool,
    pub primary: Vec<ProjectedBot>,
    pub other_host_bots: Vec<ProjectedBot>,
}

/// Pure, deterministic collector projecting ALL bots across all hosts in `snapshot` + `hosts`
/// into Option A (`primary` vs `other_host_bots`).
pub fn collect_multihost_bots(
    snapshot: &Snapshot,
    hosts: &[HostSummary],
    selected_thread: &str,
) -> MultihostBotsProjection {
    let operating_host = operating_host_id(hosts, snapshot);
    let is_multi_host = is_multi_host_workspace(snapshot, hosts);

    let mut primary: Vec<(bool, ProjectedBot)> = Vec::new();
    let mut other_host_bots: Vec<(bool, ProjectedBot)> = Vec::new();

    for bot in &snapshot.bots {
        let host_id = snapshot.host_of(&bot.id).to_owned();
        let meta = resolve_machine_meta(snapshot, hosts, &host_id);
        let is_main = is_main_bot(bot);
        let is_operating_host = host_id == operating_host;
        let is_primary = bot_is_primary_visible(snapshot, &operating_host, bot, selected_thread);
        let projected = ProjectedBot {
            bot: bot.clone(),
            bot_id: bot.id.clone(),
            bare_bot_id: strip_host_prefix(&bot.id).to_owned(),
            thread_id: find_bot_primary_thread_id(snapshot, bot),
            display_name: bot_display_name(bot),
            is_main,
            is_operating_host,
            host_id,
            host_name: meta.machine_name,
            host_offline: meta.offline,
            primary: is_primary,
        };
        if is_primary {
            primary.push((meta.is_local, projected));
        } else {
            other_host_bots.push((meta.is_local, projected));
        }
    }

    primary.sort_by(|(a_local, a), (b_local, b)| {
        let a_tier: u8 = if a.is_main && a.is_operating_host {
            0
        } else if a.is_main {
            1
        } else {
            2
        };
        let b_tier: u8 = if b.is_main && b.is_operating_host {
            0
        } else if b.is_main {
            1
        } else {
            2
        };
        a_tier
            .cmp(&b_tier)
            .then_with(|| {
                if a_tier == 1 {
                    // Promoted remote Main bots ordered deterministically by machine order.
                    (!*a_local)
                        .cmp(&!*b_local)
                        .then_with(|| {
                            a.host_name
                                .to_ascii_lowercase()
                                .cmp(&b.host_name.to_ascii_lowercase())
                        })
                        .then_with(|| a.host_id.cmp(&b.host_id))
                } else {
                    a.display_name
                        .to_ascii_lowercase()
                        .cmp(&b.display_name.to_ascii_lowercase())
                        .then_with(|| a.bot.created_at.cmp(&b.bot.created_at))
                        .then_with(|| (!*a_local).cmp(&!*b_local))
                        .then_with(|| {
                            a.host_name
                                .to_ascii_lowercase()
                                .cmp(&b.host_name.to_ascii_lowercase())
                        })
                        .then_with(|| a.host_id.cmp(&b.host_id))
                }
            })
            .then_with(|| a.bot_id.cmp(&b.bot_id))
    });

    other_host_bots.sort_by(|(a_local, a), (b_local, b)| {
        (!*a_local)
            .cmp(&!*b_local)
            .then_with(|| {
                a.host_name
                    .to_ascii_lowercase()
                    .cmp(&b.host_name.to_ascii_lowercase())
            })
            .then_with(|| a.host_id.cmp(&b.host_id))
            .then_with(|| a.bot_id.cmp(&b.bot_id))
    });

    MultihostBotsProjection {
        operating_host,
        is_multi_host,
        primary: primary.into_iter().map(|(_, p)| p).collect(),
        other_host_bots: other_host_bots.into_iter().map(|(_, p)| p).collect(),
    }
}

pub fn main_display_name(snapshot: &Snapshot) -> String {
    let op_host = operating_host_id_from_snapshot(snapshot);
    snapshot
        .bots
        .iter()
        .find(|b| is_operating_host_main_bot(snapshot, &op_host, b))
        .map(bot_display_name)
        .unwrap_or_else(|| "Bot".to_owned())
}

pub fn bot_effective_acp_agent(bot: &Bot, runtimes: &AcpRuntimesState) -> String {
    let agent = bot.acp_agent.trim();
    if !agent.is_empty() {
        return agent.to_owned();
    }
    if !runtimes.default_acp_agent.trim().is_empty() {
        return runtimes.default_acp_agent.clone();
    }
    "agy".to_owned()
}

pub(crate) fn channel_platform_icon(
    platform: canban_types::ChannelPlatform,
) -> canban_ui_kit::Icon {
    match platform {
        canban_types::ChannelPlatform::Telegram => canban_ui_kit::Icon::Telegram,
        canban_types::ChannelPlatform::Discord => canban_ui_kit::Icon::Discord,
        canban_types::ChannelPlatform::Slack => canban_ui_kit::Icon::Slack,
        canban_types::ChannelPlatform::Feishu => canban_ui_kit::Icon::Feishu,
    }
}

pub(crate) const AGY_PLANNER_PREFERRED_MODELS: &[&str] = &[
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-helium",
    "gemini-4-argon",
    "claude-opus-5-5",
];

pub(crate) const AGY_WORKER_PREFERRED_MODELS: &[&str] =
    &["gemini-4-hydrogen", "gemini-helium", "claude-sonnet-5-5"];

const EFFORT_TIER_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];

pub(crate) fn is_any_orchestrator_model_id(model_id: &str) -> bool {
    let trimmed = model_id.trim();
    !trimmed.is_empty()
        && (is_orchestrator_model_id(trimmed)
            || trimmed.to_ascii_lowercase().contains("orchestrator"))
}

/// Normalizes an ACP effort tier for display/collapsing while excluding backend-rejected
/// values like `"minimal"` and preserving `"max"` for `-max`-only model labels.
pub(crate) fn normalize_effort_tier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "x-high" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

/// Canonical ACP wire/storage reasoning effort matching `canban_acp::normalize_reasoning_effort`
/// (`"low" | "medium" | "high" | "xhigh"`, mapping `"max"` -> `"xhigh"` and rejecting `"minimal"`).
pub(crate) fn canonical_acp_effort_value(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "x-high" | "max" => Some("xhigh"),
        _ => None,
    }
}

/// Whether `selected` effort matches `level` under backend `"max"` ↔ `"xhigh"` equivalence.
pub(crate) fn effort_matches_level(selected: Option<&str>, level: &str) -> bool {
    let Some(sel) = selected.and_then(canonical_acp_effort_value) else {
        return false;
    };
    canonical_acp_effort_value(level) == Some(sel)
}

fn sort_and_dedup_efforts(efforts: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(efforts.len());
    for raw in efforts {
        let Some(canon) = normalize_effort_tier(&raw) else {
            continue;
        };
        if !out.iter().any(|e| e.eq_ignore_ascii_case(canon)) {
            out.push(canon.to_owned());
        }
    }
    out.sort_by_key(|eff| {
        EFFORT_TIER_ORDER
            .iter()
            .position(|candidate| candidate.eq_ignore_ascii_case(eff))
            .unwrap_or(usize::MAX)
    });
    out
}

pub(crate) fn split_model_effort_suffix(model_id: &str) -> Option<(&str, &'static str)> {
    let trimmed = model_id.trim();
    let lower = trimmed.to_ascii_lowercase();
    for (suffix, eff) in [
        ("-xhigh", "xhigh"),
        ("/xhigh", "xhigh"),
        ("-medium", "medium"),
        ("/medium", "medium"),
        ("-high", "high"),
        ("/high", "high"),
        ("-low", "low"),
        ("/low", "low"),
        ("-max", "max"),
        ("/max", "max"),
    ] {
        if lower.ends_with(suffix) && trimmed.len() > suffix.len() {
            return Some((&trimmed[..trimmed.len() - suffix.len()], eff));
        }
    }
    None
}

fn strip_model_effort_display_suffix(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [
        "(xhigh)", "(x-high)", "(medium)", "(med)", "(high)", "(low)", "(max)", " xhigh",
        " medium", " high", " low", " max",
    ] {
        if lower.ends_with(suffix) {
            let stripped = trimmed[..trimmed.len() - suffix.len()].trim_end();
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
    }
    trimmed.to_owned()
}

pub(crate) fn collapse_acp_model_options(models: &[AcpChoiceOption]) -> Vec<AcpChoiceOption> {
    let mut effort_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut family_efforts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut family_effort_labels: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut family_default_efforts: BTreeMap<String, String> = BTreeMap::new();
    let mut unsuffixed_names: BTreeMap<String, String> = BTreeMap::new();
    let mut unsuffixed_ids: BTreeMap<String, String> = BTreeMap::new();

    for m in models {
        let id = m.id.trim();
        if id.is_empty() || is_any_orchestrator_model_id(id) {
            continue;
        }
        let def_eff = m
            .default_effort
            .as_deref()
            .and_then(normalize_effort_tier)
            .map(str::to_owned);
        if let Some((base, eff)) = split_model_effort_suffix(id) {
            let key = base.to_ascii_lowercase();
            *effort_counts.entry(key.clone()).or_insert(0) += 1;
            let effs = family_efforts.entry(key.clone()).or_default();
            effs.push(eff.to_owned());
            effs.extend(m.supported_efforts.iter().cloned());
            if let Some(de) = def_eff {
                family_default_efforts.entry(key.clone()).or_insert(de);
            }
            let labels = family_effort_labels.entry(key).or_default();
            if !m.name.trim().is_empty() {
                labels.insert(eff.to_owned(), m.name.trim().to_owned());
            }
            for (k, v) in &m.effort_labels {
                if !v.trim().is_empty() {
                    let ck = normalize_effort_tier(k)
                        .map(str::to_owned)
                        .unwrap_or_else(|| k.trim().to_ascii_lowercase());
                    labels.entry(ck).or_insert_with(|| v.trim().to_owned());
                }
            }
        } else {
            let key = id.to_ascii_lowercase();
            unsuffixed_ids
                .entry(key.clone())
                .or_insert_with(|| id.to_owned());
            if !m.name.trim().is_empty() {
                unsuffixed_names
                    .entry(key.clone())
                    .or_insert_with(|| m.name.trim().to_owned());
            }
            if let Some(de) = def_eff {
                family_default_efforts.insert(key.clone(), de);
            }
            if !m.supported_efforts.is_empty() {
                family_efforts
                    .entry(key.clone())
                    .or_default()
                    .extend(m.supported_efforts.iter().cloned());
            }
            if !m.effort_labels.is_empty() {
                let labels = family_effort_labels.entry(key).or_default();
                for (k, v) in &m.effort_labels {
                    if !v.trim().is_empty() {
                        let ck = normalize_effort_tier(k)
                            .map(str::to_owned)
                            .unwrap_or_else(|| k.trim().to_ascii_lowercase());
                        labels.entry(ck).or_insert_with(|| v.trim().to_owned());
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(models.len());
    let mut emitted: BTreeSet<String> = BTreeSet::new();
    let mut emitted_orch = false;

    for m in models {
        let id = m.id.trim();
        if id.is_empty() {
            continue;
        }
        if is_any_orchestrator_model_id(id) {
            if !emitted_orch {
                emitted_orch = true;
                out.push(AcpChoiceOption {
                    id: ORCHESTRATOR_MODEL_ID.to_owned(),
                    name: "Orchestrator".to_owned(),
                    supported_efforts: Vec::new(),
                    default_effort: None,
                    effort_labels: BTreeMap::new(),
                });
            }
            continue;
        }
        let base = split_model_effort_suffix(id).map(|(b, _)| b).unwrap_or(id);
        let base_key = base.to_ascii_lowercase();
        let eff_count = effort_counts.get(&base_key).copied().unwrap_or(0);
        let has_unsuffixed = unsuffixed_ids.contains_key(&base_key);
        let should_collapse = eff_count >= 2 || (eff_count >= 1 && has_unsuffixed);

        if should_collapse {
            if !emitted.insert(base_key.clone()) {
                continue;
            }
            let canonical_id = unsuffixed_ids
                .get(&base_key)
                .cloned()
                .unwrap_or_else(|| base.to_owned());
            let clean_name = unsuffixed_names
                .get(&base_key)
                .filter(|n| !n.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    if m.name.trim().is_empty() {
                        String::new()
                    } else {
                        strip_model_effort_display_suffix(&m.name)
                    }
                });
            let merged_efforts =
                sort_and_dedup_efforts(family_efforts.remove(&base_key).unwrap_or_default());
            let merged_labels = family_effort_labels.remove(&base_key).unwrap_or_default();
            let default_effort = family_default_efforts
                .remove(&base_key)
                .filter(|de| is_effort_supported(&merged_efforts, Some(de)));
            out.push(AcpChoiceOption {
                id: canonical_id,
                name: clean_name,
                supported_efforts: merged_efforts,
                default_effort,
                effort_labels: merged_labels,
            });
        } else {
            let id_key = id.to_ascii_lowercase();
            if !emitted.insert(id_key.clone()) {
                continue;
            }
            let merged_efforts = sort_and_dedup_efforts(
                family_efforts
                    .remove(&id_key)
                    .unwrap_or_else(|| m.supported_efforts.clone()),
            );
            let merged_labels = family_effort_labels
                .remove(&id_key)
                .unwrap_or_else(|| m.effort_labels.clone());
            let default_effort = if merged_efforts.is_empty() {
                None
            } else {
                family_default_efforts
                    .remove(&id_key)
                    .or_else(|| {
                        m.default_effort
                            .as_deref()
                            .and_then(normalize_effort_tier)
                            .map(str::to_owned)
                    })
                    .filter(|de| is_effort_supported(&merged_efforts, Some(de)))
            };
            out.push(AcpChoiceOption {
                id: id.to_owned(),
                name: m.name.trim().to_owned(),
                supported_efforts: merged_efforts,
                default_effort,
                effort_labels: merged_labels,
            });
        }
    }
    out
}

/// Unified model list for an ACP runtime: collapsed single models plus a single
/// `orchestrator` entry placed first whenever `rt.supports_orchestrator` is true
/// (matching Settings' `Default -> Orchestrator -> single models` ordering).
pub(crate) fn acp_model_options_for_runtime(rt: &AcpRuntimeEntry) -> Vec<AcpChoiceOption> {
    let raw_models = rt
        .capabilities
        .as_ref()
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    let collapsed = collapse_acp_model_options(raw_models);
    let mut single_models: Vec<AcpChoiceOption> = collapsed
        .into_iter()
        .filter(|m| !is_any_orchestrator_model_id(&m.id))
        .collect();
    if rt.supports_orchestrator {
        let mut out = Vec::with_capacity(single_models.len() + 1);
        out.push(AcpChoiceOption {
            id: ORCHESTRATOR_MODEL_ID.to_owned(),
            name: "Orchestrator".to_owned(),
            supported_efforts: Vec::new(),
            default_effort: None,
            effort_labels: BTreeMap::new(),
        });
        out.append(&mut single_models);
        out
    } else {
        single_models
    }
}

/// Candidate models for an AGY Orchestrator role (Planner or Worker):
/// puts preferred models first and appends ALL remaining non-orchestrator
/// discovered models in original order — never filtering out new models like `gemini-helium`.
pub(crate) fn acp_orchestrator_role_models(
    rt: &AcpRuntimeEntry,
    is_planner: bool,
) -> Vec<AcpChoiceOption> {
    let raw_models = rt
        .capabilities
        .as_ref()
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    let all_non_orch: Vec<AcpChoiceOption> = collapse_acp_model_options(raw_models)
        .into_iter()
        .filter(|m| !is_any_orchestrator_model_id(&m.id))
        .collect();
    let preferred = if is_planner {
        AGY_PLANNER_PREFERRED_MODELS
    } else {
        AGY_WORKER_PREFERRED_MODELS
    };
    let mut out = Vec::with_capacity(all_non_orch.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for &pref_id in preferred {
        if let Some(opt) = all_non_orch
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(pref_id))
            && seen.insert(opt.id.to_ascii_lowercase())
        {
            out.push(opt.clone());
        }
    }
    for opt in all_non_orch {
        if seen.insert(opt.id.to_ascii_lowercase()) {
            out.push(opt);
        }
    }
    out
}

pub(crate) fn default_orchestrator_role_model(is_planner: bool) -> &'static str {
    if is_planner {
        canban_runtimes::AGY_DEFAULT_PLANNER_MODEL
    } else {
        canban_runtimes::AGY_DEFAULT_WORKER_MODEL
    }
}

pub(crate) fn supported_efforts_for_orchestrator_role(
    rt: &AcpRuntimeEntry,
    is_planner: bool,
    selected_model: Option<&str>,
) -> Vec<String> {
    let active_model = selected_model
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_any_orchestrator_model_id(s))
        .unwrap_or_else(|| default_orchestrator_role_model(is_planner));
    supported_efforts_for_acp_model(rt, Some(active_model))
}

pub(crate) fn default_effort_for_acp_model(rt: &AcpRuntimeEntry, model_id: &str) -> Option<String> {
    let levels = supported_efforts_for_acp_model(rt, Some(model_id));
    for preferred in ["xhigh", "high", "medium", "low", "max"] {
        if levels.iter().any(|l| l.eq_ignore_ascii_case(preferred)) {
            return Some(preferred.to_owned());
        }
    }
    levels.into_iter().next()
}

pub(crate) fn acp_model_display_name(rt: Option<&AcpRuntimeEntry>, model_id: &str) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if is_any_orchestrator_model_id(trimmed) {
        return "Orchestrator".to_owned();
    }
    if let Some(caps) = rt.and_then(|r| r.capabilities.as_ref()) {
        let collapsed = collapse_acp_model_options(&caps.models);
        let norm = normalize_selected_model_id(trimmed, &collapsed);
        if let Some(opt) = collapsed.iter().find(|m| m.id.eq_ignore_ascii_case(norm)) {
            return if opt.name.trim().is_empty() {
                opt.id.clone()
            } else {
                opt.name.clone()
            };
        }
        if let Some(opt) = caps
            .models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(trimmed))
            && !opt.name.trim().is_empty()
        {
            return opt.name.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

pub(crate) fn acp_orchestrator_pill_summary(
    orch: Option<&OrchestratorConfig>,
    rt: Option<&AcpRuntimeEntry>,
) -> String {
    fn short_model_name(id: &str, rt: Option<&AcpRuntimeEntry>) -> String {
        let trimmed = id.trim();
        let lower = trimmed.to_ascii_lowercase();
        let base_lower = split_model_effort_suffix(&lower)
            .map(|(b, _)| b)
            .unwrap_or(lower.as_str());
        match base_lower {
            "gemini-4-neon" => return "Neon".to_owned(),
            "gemini-4-carbon" => return "Carbon".to_owned(),
            "gemini-4-argon" => return "Argon".to_owned(),
            "gemini-4-hydrogen" => return "Hydrogen".to_owned(),
            "gemini-helium" => return "Helium".to_owned(),
            "gemini-3.8-flash" => return "Flash".to_owned(),
            "claude-opus-5-5" => return "Opus 5.5".to_owned(),
            "claude-sonnet-5-5" => return "Sonnet 5.5".to_owned(),
            _ => {}
        }
        let disp = acp_model_display_name(rt, trimmed);
        if let Some(rest) = disp
            .strip_prefix("Gemini ")
            .or_else(|| disp.strip_prefix("Claude "))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return rest.to_owned();
        }
        disp
    }
    fn fmt_role(
        model: Option<&str>,
        effort: Option<&str>,
        rt: Option<&AcpRuntimeEntry>,
    ) -> Option<String> {
        let eff_lbl = reasoning_effort_short_label(effort);
        match (model, eff_lbl) {
            (Some(m), Some(e)) => Some(format!("{} {e}", short_model_name(m, rt))),
            (Some(m), None) => Some(short_model_name(m, rt)),
            (None, Some(e)) => Some(format!("Default {e}")),
            (None, None) => None,
        }
    }
    let Some(n) = orch.map(OrchestratorConfig::normalized) else {
        return "Orchestrator".to_owned();
    };
    let planner = fmt_role(n.planner_model.as_deref(), n.planner_effort.as_deref(), rt);
    let worker = fmt_role(n.worker_model.as_deref(), n.worker_effort.as_deref(), rt);
    match (planner, worker) {
        (Some(p), Some(w)) => format!("Orchestrator ({p} / {w})"),
        (Some(p), None) => format!("Orchestrator ({p})"),
        (None, Some(w)) => format!("Orchestrator (Default / {w})"),
        (None, None) => "Orchestrator".to_owned(),
    }
}

pub(crate) fn extract_collapsed_model_effort<'a>(
    model_id: &'a str,
    raw_models: &[AcpChoiceOption],
) -> Option<(&'a str, &'static str)> {
    let (base, eff) = split_model_effort_suffix(model_id)?;
    let mut effort_count = 0usize;
    let mut has_unsuffixed = false;
    let mut unsuffixed_supports_efforts = false;
    for m in raw_models {
        let id = m.id.trim();
        if id.eq_ignore_ascii_case(base) {
            has_unsuffixed = true;
            if !m.supported_efforts.is_empty() {
                unsuffixed_supports_efforts = true;
            }
        } else if let Some((b, _)) = split_model_effort_suffix(id)
            && b.eq_ignore_ascii_case(base)
        {
            effort_count += 1;
        }
    }
    if effort_count >= 2 || (effort_count >= 1 && has_unsuffixed) || unsuffixed_supports_efforts {
        Some((base, eff))
    } else {
        None
    }
}

pub(crate) fn normalize_selected_model_id<'a>(
    model_id: &'a str,
    collapsed_models: &[AcpChoiceOption],
) -> &'a str {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return trimmed;
    }
    if is_any_orchestrator_model_id(trimmed) {
        return ORCHESTRATOR_MODEL_ID;
    }
    if collapsed_models
        .iter()
        .any(|m| m.id.eq_ignore_ascii_case(trimmed))
    {
        return trimmed;
    }
    if let Some((base, _)) = split_model_effort_suffix(trimmed)
        && collapsed_models
            .iter()
            .any(|m| m.id.eq_ignore_ascii_case(base))
    {
        return base;
    }
    trimmed
}

pub fn reasoning_effort_short_label(effort: Option<&str>) -> Option<&'static str> {
    match effort
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("low") => Some("Low"),
        Some("medium") | Some("med") => Some("Med"),
        Some("high") => Some("High"),
        Some("xhigh") | Some("x-high") => Some("XHigh"),
        Some("max") => Some("Max"),
        Some("minimal") => Some("Minimal"),
        _ => None,
    }
}

pub(crate) fn format_effort_label(level: &str) -> String {
    if let Some(short) = reasoning_effort_short_label(Some(level)) {
        return short.to_owned();
    }
    let trimmed = level.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub fn supported_efforts_for_acp_model(
    rt: &AcpRuntimeEntry,
    selected_model: Option<&str>,
) -> Vec<String> {
    let Some(caps) = rt.capabilities.as_ref() else {
        return Vec::new();
    };
    let effective = selected_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| rt.effective_default_model());
    let Some(mid) = effective else {
        return Vec::new();
    };
    if is_any_orchestrator_model_id(mid) {
        return Vec::new();
    }
    let collapsed = collapse_acp_model_options(&caps.models);
    let normalized = normalize_selected_model_id(mid, &collapsed);
    if is_any_orchestrator_model_id(normalized) {
        return Vec::new();
    }
    let matched = collapsed
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(normalized))
        .or_else(|| caps.models.iter().find(|m| m.id.eq_ignore_ascii_case(mid)));
    let Some(opt) = matched else {
        return Vec::new();
    };
    sort_and_dedup_efforts(opt.supported_efforts.clone())
}

pub(crate) fn is_effort_supported(supported: &[String], effort: Option<&str>) -> bool {
    let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    supported
        .iter()
        .any(|level| effort_matches_level(Some(eff), level))
}

/// Resolves the concrete reasoning effort to display for `(rt, effective_model, explicit_effort)`.
///
/// Precedence:
/// 1. Explicit / inherited effort parameter
/// 2. Legacy suffixed effort extracted from `effective_model`
/// 3. Runtime-configured `rt.default_effort` (only when effective model matches `rt.default_model`,
///    or `rt.default_model` is unset and effective model matches `caps.current_model_id`)
/// 4. Runtime `caps.current_effort` (only when effective model matches `caps.current_model_id`)
/// 5. Matched model's `default_effort`
/// 6. Fallback when the effective model supports efforts: `"medium"` if supported, else first supported tier
///
/// Returns `None` for Orchestrator mode and for models that do not support reasoning effort
/// when no explicit/inferred effort is supplied.
pub fn resolve_effective_display_effort(
    rt: Option<&AcpRuntimeEntry>,
    effective_model: Option<&str>,
    explicit_effort: Option<&str>,
) -> Option<String> {
    let caps = rt.and_then(|r| r.capabilities.as_ref());
    let raw_model = effective_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| rt.and_then(AcpRuntimeEntry::effective_default_model));
    if rt.is_some_and(|r| r.supports_orchestrator)
        && raw_model.is_some_and(is_any_orchestrator_model_id)
    {
        return None;
    }

    if let Some(eff) = explicit_effort.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(eff.to_owned());
    }

    let raw_models = caps.map(|c| c.models.as_slice()).unwrap_or(&[]);
    if let Some(m) = raw_model
        && let Some((_, eff)) = extract_collapsed_model_effort(m, raw_models)
    {
        return Some(eff.to_owned());
    }

    let rt = rt?;
    let supported = supported_efforts_for_acp_model(rt, raw_model);
    if supported.is_empty() {
        return None;
    }
    let caps = rt.capabilities.as_ref()?;
    let collapsed = collapse_acp_model_options(&caps.models);
    let norm_effective = raw_model.map(|m| normalize_selected_model_id(m, &collapsed));

    // Layer 3 / 3.5: runtime-configured `default_effort` (only when model matches runtime default).
    if let (Some(eff_id), Some(rt_eff)) = (
        norm_effective,
        rt.default_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        let model_matches_rt_default = match rt
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(def_m) => {
                eff_id.eq_ignore_ascii_case(normalize_selected_model_id(def_m, &collapsed))
            }
            None => caps
                .current_model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|cur| {
                    eff_id.eq_ignore_ascii_case(normalize_selected_model_id(cur, &collapsed))
                }),
        };
        if model_matches_rt_default && is_effort_supported(&supported, Some(rt_eff)) {
            return Some(rt_eff.to_owned());
        }
    }

    if let (Some(eff_id), Some(cur_raw)) = (
        norm_effective,
        caps.current_model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        let norm_cur = normalize_selected_model_id(cur_raw, &collapsed);
        if eff_id.eq_ignore_ascii_case(norm_cur) {
            let runtime_eff = caps
                .current_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    extract_collapsed_model_effort(cur_raw, raw_models).map(|(_, eff)| eff)
                });
            if let Some(ce) = runtime_eff
                && is_effort_supported(&supported, Some(ce))
            {
                return Some(ce.to_owned());
            }
        }
    }

    if let Some(eff_id) = norm_effective {
        let matched_default = collapsed
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(eff_id))
            .and_then(|m| m.default_effort.as_deref())
            .or_else(|| {
                raw_model.and_then(|rm| {
                    caps.models
                        .iter()
                        .find(|m| m.id.eq_ignore_ascii_case(rm))
                        .and_then(|m| m.default_effort.as_deref())
                })
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(de) = matched_default
            && is_effort_supported(&supported, Some(de))
        {
            return Some(de.to_owned());
        }
    }

    if let Some(med) = supported.iter().find(|e| e.eq_ignore_ascii_case("medium")) {
        return Some(med.clone());
    }
    supported.into_iter().next()
}

/// Unified UI session configuration resolver backed by `canban_types::resolve_session_config`.
/// Used across Desktop Chats, Desktop Bot Drawer, Mobile Chats, Mobile Task Cards, and Mobile Bots.
pub fn resolve_ui_session_config_from_layers(
    thread: SessionConfigLayer<'_>,
    bot: Option<SessionConfigLayer<'_>>,
    runtimes: &AcpRuntimesState,
) -> ResolvedSessionConfig {
    let default_agent = if runtimes.default_acp_agent.trim().is_empty() {
        "agy"
    } else {
        runtimes.default_acp_agent.trim()
    };
    let (agent, _, _) = resolve_session_agent(
        thread.agent,
        bot.is_some(),
        bot.as_ref().and_then(|b| b.agent),
        default_agent,
    );
    let rt = runtimes.runtime(&agent);
    let supports_orch = rt.is_some_and(|r| r.supports_orchestrator);
    let rt_layer = rt
        .map(AcpRuntimeEntry::as_default_layer)
        .unwrap_or_default();
    let handshake = rt
        .map(AcpRuntimeEntry::handshake_fallback)
        .unwrap_or_default();
    let raw_models = rt
        .and_then(|r| r.capabilities.as_ref())
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    resolve_session_config(
        thread,
        bot,
        rt_layer,
        default_agent,
        supports_orch,
        handshake,
        |model_id| {
            extract_collapsed_model_effort(model_id, raw_models).map(|(_, eff)| eff.to_owned())
        },
    )
}

/// Resolves the canonical session configuration for any `(thread?, bot?, runtimes)` triple
/// (Conversations, Bot chats, pre-message/active Task threads).
pub fn resolve_ui_session_config(
    thread: Option<&ChatThreadSummary>,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> ResolvedSessionConfig {
    let thread_layer = thread
        .map(SessionConfigLayer::from_thread_summary)
        .unwrap_or_default();
    let bot_layer = bot.map(|b| {
        let mut layer = SessionConfigLayer::from_bot(b);
        if layer.agent.is_none() {
            let pid = b.profile_id.trim();
            if !pid.is_empty() && runtimes.runtime(pid).is_some() {
                layer.agent = Some(pid);
            }
        }
        layer
    });
    resolve_ui_session_config_from_layers(thread_layer, bot_layer, runtimes)
}

/// Formats the bottom-left session pill label directly from a [`ResolvedSessionConfig`].
pub fn format_session_pill_label(
    resolved: &ResolvedSessionConfig,
    runtimes: &AcpRuntimesState,
) -> String {
    let rt = runtimes.runtime(&resolved.agent);
    if resolved.is_orchestrator {
        return format!(
            "{} · {}",
            resolved.agent,
            acp_orchestrator_pill_summary(resolved.effective_orchestrator.as_ref(), rt)
        );
    }
    let raw_models = rt
        .and_then(|r| r.capabilities.as_ref())
        .map(|c| c.models.as_slice())
        .unwrap_or(&[]);
    let model_label =
        resolved.display_model.as_deref().map(|m| {
            match extract_collapsed_model_effort(m, raw_models) {
                Some((base, _)) => base.to_owned(),
                None => m.to_owned(),
            }
        });
    let resolved_effort = resolve_effective_display_effort(
        rt,
        resolved.display_model.as_deref(),
        resolved.configured_effort.as_deref(),
    );
    let mut parts = vec![resolved.agent.clone()];
    if let Some(m) = model_label {
        parts.push(m);
    }
    if let Some(eff) = reasoning_effort_short_label(resolved_effort.as_deref()) {
        parts.push(eff.to_owned());
    }
    parts.join(" · ")
}

/// Formats the `Default (...)` model row label directly from a [`ResolvedSessionConfig`].
pub fn format_session_default_model_label(
    resolved: &ResolvedSessionConfig,
    runtimes: &AcpRuntimesState,
) -> String {
    let rt = runtimes.runtime(&resolved.agent);
    if let Some(raw_model) = resolved.bot_model.as_deref() {
        let short_name = acp_model_display_name(rt, raw_model);
        return format!("Default (Bot: {short_name})");
    }
    if let Some(default_model) = rt.and_then(AcpRuntimeEntry::effective_default_model) {
        let display = acp_model_display_name(rt, default_model);
        if !display.is_empty() {
            return format!("Default ({display})");
        }
    }
    "Default".to_owned()
}

pub fn bot_acp_pill_label(bot: &Bot, runtimes: &AcpRuntimesState) -> String {
    let resolved = resolve_ui_session_config(None, Some(bot), runtimes);
    format_session_pill_label(&resolved, runtimes)
}

/// Returns `false` only when the Bot's ACP runtime explicitly reports `supports_image == false`.
pub fn bot_supports_image(runtimes: &AcpRuntimesState, bot: Option<&Bot>) -> bool {
    let Some(bot) = bot else {
        return true;
    };
    let agent = bot_effective_acp_agent(bot, runtimes);
    match runtimes
        .runtime(&agent)
        .and_then(|r| r.capabilities.as_ref())
    {
        Some(caps) => caps.supports_image,
        None => true,
    }
}

pub fn thread_effective_acp_agent(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> String {
    resolve_ui_session_config(Some(thread), bot, runtimes).agent
}

pub fn thread_effective_acp_model(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<String> {
    resolve_ui_session_config(Some(thread), bot, runtimes).explicit_or_bot_model
}

pub fn thread_effective_reasoning_effort(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<String> {
    resolve_ui_session_config(Some(thread), bot, runtimes).configured_effort
}

pub fn thread_effective_orchestrator(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<OrchestratorConfig> {
    resolve_ui_session_config(Some(thread), bot, runtimes).effective_orchestrator
}

/// Inherited Bot reasoning effort for `thread` (present only when `thread` has not overridden
/// the Bot's engine or model). Falls back to any legacy effort suffix embedded in `bot.model`
/// (e.g. `gemini-4-neon-xhigh`) so the Effort picker's `Default (...)` matches the composer pill.
pub fn thread_inherited_bot_effort(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> Option<String> {
    resolve_ui_session_config(Some(thread), bot, runtimes).inherited_bot_effort
}

/// Label for the `Default` effort segment in the desktop composer Effort picker:
/// resolves inherited Bot effort first, otherwise falls back to the runtime/model default effort.
pub fn thread_default_effort_button_label(
    rt: Option<&AcpRuntimeEntry>,
    effective_model: Option<&str>,
    inherited_bot_effort: Option<&str>,
    supported_efforts: &[String],
) -> String {
    let norm_effective_model = effective_model.map(|m| {
        let collapsed = rt
            .and_then(|r| r.capabilities.as_ref())
            .map(|c| collapse_acp_model_options(&c.models))
            .unwrap_or_default();
        normalize_selected_model_id(m, &collapsed).to_owned()
    });
    let resolved_lbl = inherited_bot_effort
        .filter(|e| is_effort_supported(supported_efforts, Some(e)))
        .map(format_effort_label)
        .or_else(|| {
            resolve_effective_display_effort(rt, norm_effective_model.as_deref(), None)
                .filter(|e| is_effort_supported(supported_efforts, Some(e)))
                .map(|e| format_effort_label(&e))
        });
    match resolved_lbl.as_deref() {
        Some(lbl) => format!("Default ({lbl})"),
        None => "Default".to_owned(),
    }
}

/// Label for the `Default` model option in the per-thread quick model switcher:
/// returns `"Default (Bot: <model>)"` when the Bot defines an explicit default model on
/// the same engine, `"Default (<model>)"` when the active runtime exposes a default/current model,
/// otherwise `"Default"`.
pub fn thread_bot_default_model_label(
    active_agent: &str,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> String {
    let thread_layer = SessionConfigLayer {
        agent: Some(active_agent),
        ..Default::default()
    };
    let bot_layer = bot.map(SessionConfigLayer::from_bot);
    let resolved = resolve_ui_session_config_from_layers(thread_layer, bot_layer, runtimes);
    format_session_default_model_label(&resolved, runtimes)
}

pub fn format_acp_pill_label(
    agent: String,
    explicit_model: Option<String>,
    effort: Option<String>,
    orchestrator: Option<OrchestratorConfig>,
    runtimes: &AcpRuntimesState,
) -> String {
    let thread_layer = SessionConfigLayer {
        agent: Some(agent.as_str()),
        model: explicit_model.as_deref(),
        effort: effort.as_deref(),
        orchestrator: orchestrator.as_ref(),
    };
    let resolved = resolve_ui_session_config_from_layers(thread_layer, None, runtimes);
    format_session_pill_label(&resolved, runtimes)
}

pub fn effective_acp_agent_for_thread(
    snapshot: &Snapshot,
    thread_id: &str,
    runtimes: &AcpRuntimesState,
) -> String {
    let thread = snapshot.chat_threads.iter().find(|t| t.id == thread_id);
    let bot = bot_for_thread(snapshot, thread_id);
    resolve_ui_session_config(thread, bot.as_ref(), runtimes).agent
}

pub fn thread_acp_pill_label(
    thread: &ChatThreadSummary,
    bot: Option<&Bot>,
    runtimes: &AcpRuntimesState,
) -> String {
    let resolved = resolve_ui_session_config(Some(thread), bot, runtimes);
    format_session_pill_label(&resolved, runtimes)
}

pub fn thread_supports_image(
    runtimes: &AcpRuntimesState,
    thread: Option<&ChatThreadSummary>,
    bot: Option<&Bot>,
) -> bool {
    let Some(thread) = thread else {
        return bot_supports_image(runtimes, bot);
    };
    let agent = thread_effective_acp_agent(thread, bot, runtimes);
    match runtimes
        .runtime(&agent)
        .and_then(|r| r.capabilities.as_ref())
    {
        Some(caps) => caps.supports_image,
        None => true,
    }
}

pub fn has_available_acp_runtime(runtimes: &AcpRuntimesState, profiles: &[RuntimeConfig]) -> bool {
    if runtimes.loaded {
        runtimes.installed_count() > 0
    } else {
        profiles.iter().any(|p| p.enabled)
    }
}

/// Resolves the primary `Main` bot thread ID for a specific `host_id`.
/// Returns `"thread:bot:main"` for `"local"` or `<host_id>::thread:bot:main` / matching thread on that host.
pub fn find_main_thread_id_for_host(snapshot: &Snapshot, host_id: &str) -> String {
    let target_host = {
        let h = host_id.trim();
        if h.is_empty() { "local" } else { h }
    };
    snapshot
        .chat_threads
        .iter()
        .find(|t| {
            !t.archived
                && t.external_channel.is_none()
                && snapshot.host_of(&t.id) == target_host
                && (is_main_thread_id(&t.id)
                    || (matches!(t.owner, ThreadOwner::Bot { .. })
                        && t.bot_id.as_deref().is_some_and(is_main_bot_id)))
        })
        .or_else(|| {
            snapshot.chat_threads.iter().find(|t| {
                t.external_channel.is_none()
                    && snapshot.host_of(&t.id) == target_host
                    && (t.bot_id.as_deref().is_some_and(is_main_bot_id) || is_main_thread_id(&t.id))
            })
        })
        .map(|t| t.id.clone())
        .unwrap_or_else(|| {
            if target_host == "local" {
                MAIN_THREAD_ID.to_owned()
            } else {
                canban_types::qualify_host_id(target_host, MAIN_THREAD_ID)
            }
        })
}

pub fn find_main_thread_id(snapshot: &Snapshot) -> String {
    let op_host = operating_host_id_from_snapshot(snapshot);
    find_main_thread_id_for_host(snapshot, &op_host)
}

/// Finds the primary non-external `ChatThreadSummary` owned by `bot` strictly on `bot`'s host.
pub fn find_bot_primary_thread<'a>(
    snapshot: &'a Snapshot,
    bot: &Bot,
) -> Option<&'a ChatThreadSummary> {
    let bot_host = snapshot.host_of(&bot.id);
    if is_main_bot(bot) {
        return snapshot.chat_threads.iter().find(|t| {
            !t.archived
                && t.external_channel.is_none()
                && snapshot.host_of(&t.id) == bot_host
                && (is_main_thread_id(&t.id)
                    || (matches!(t.owner, ThreadOwner::Bot { .. })
                        && t.bot_id.as_deref().is_some_and(is_main_bot_id)))
        });
    }
    let bare_bot_id = strip_host_prefix(&bot.id);
    let expected_tid = fallback_bot_thread_id(&bot.id);
    let expected_bare_tid = bot_thread_id(bare_bot_id);
    snapshot.chat_threads.iter().find(|t| {
        !t.archived
            && t.external_channel.is_none()
            && snapshot.host_of(&t.id) == bot_host
            && (t.id == expected_tid
                || strip_host_prefix(&t.id) == expected_bare_tid
                || t.bot_id
                    .as_deref()
                    .is_some_and(|bid| bid == bot.id || bot_id_matches_bare(bid, bare_bot_id))
                || matches!(
                    &t.owner,
                    ThreadOwner::Bot { bot_id: bid }
                        if bid == &bot.id || bot_id_matches_bare(bid, bare_bot_id)
                ))
    })
}

/// Resolves the primary thread ID for `bot` strictly on `bot`'s host, with deterministic fallback.
pub fn find_bot_primary_thread_id(snapshot: &Snapshot, bot: &Bot) -> String {
    if let Some(t) = find_bot_primary_thread(snapshot, bot) {
        return t.id.clone();
    }
    let bot_host = snapshot.host_of(&bot.id);
    if is_main_bot(bot) {
        find_main_thread_id_for_host(snapshot, bot_host)
    } else {
        fallback_bot_thread_id(&bot.id)
    }
}

pub fn strip_host_prefix(id: &str) -> &str {
    canban_types::unqualified_entity_id(id)
}

/// Builds a fallback primary thread ID for a Bot, preserving any host prefix (`<host>::`).
pub fn fallback_bot_thread_id(bot_id: &str) -> String {
    match canban_types::split_qualified_host_id(bot_id) {
        Some((host, raw)) => canban_types::qualify_host_id(host, &bot_thread_id(raw)),
        None => bot_thread_id(bot_id),
    }
}

pub fn bot_for_thread(snapshot: &Snapshot, thread_id: &str) -> Option<Bot> {
    if let Some(summary) = snapshot.chat_threads.iter().find(|t| t.id == thread_id) {
        let thread_host = snapshot.host_of(&summary.id);
        if let Some(bot_id) = summary.bot_id.as_deref()
            && let Some(bot) = snapshot
                .bots
                .iter()
                .find(|b| {
                    snapshot.host_of(&b.id) == thread_host
                        && (b.id == bot_id || bot_id_matches_bare(&b.id, bot_id))
                })
                .or_else(|| snapshot.bots.iter().find(|b| b.id == bot_id))
        {
            return Some(bot.clone());
        }
        if let Some(ext) = summary.external_channel.as_ref()
            && !ext.bound_bot_id.is_empty()
            && let Some(bot) = snapshot
                .bots
                .iter()
                .find(|b| {
                    snapshot.host_of(&b.id) == thread_host
                        && (b.id == ext.bound_bot_id
                            || bot_id_matches_bare(&b.id, &ext.bound_bot_id))
                })
                .or_else(|| {
                    snapshot.bots.iter().find(|b| {
                        b.id == ext.bound_bot_id
                            || strip_host_prefix(&b.id) == strip_host_prefix(&ext.bound_bot_id)
                    })
                })
        {
            return Some(bot.clone());
        }
    }
    if is_main_thread_id(thread_id) {
        let target_host = canban_types::split_qualified_host_id(thread_id)
            .map(|(h, _)| h.to_owned())
            .unwrap_or_else(|| {
                let by_entity = snapshot.host_of(thread_id);
                if by_entity != "local" || snapshot.entity_hosts.contains_key(thread_id) {
                    by_entity.to_owned()
                } else {
                    operating_host_id_from_snapshot(snapshot)
                }
            });
        return snapshot
            .bots
            .iter()
            .find(|b| is_main_bot(b) && snapshot.host_of(&b.id) == target_host)
            .cloned();
    }
    let thread_host = canban_types::split_qualified_host_id(thread_id)
        .map(|(h, _)| h)
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| snapshot.host_of(thread_id));
    snapshot
        .bots
        .iter()
        .find(|b| {
            let bot_host = canban_types::split_qualified_host_id(&b.id)
                .map(|(h, _)| h)
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| snapshot.host_of(&b.id));
            !is_main_bot(b)
                && bot_host == thread_host
                && strip_host_prefix(thread_id) == bot_thread_id(strip_host_prefix(&b.id))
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
            | "stopped"
            | "delegated"
    )
}

/// Active ACP session state for `thread_id`, preferring live `acp_sessions` over thread summary
/// and prioritizing `WaitingPermission` when any active session awaits approval.
pub fn thread_active_acp_state(snapshot: &Snapshot, thread_id: &str) -> Option<AcpSessionState> {
    let mut from_sessions: Option<AcpSessionState> = None;
    for session in &snapshot.acp_sessions {
        if session.thread_id == thread_id && session.state.is_active() {
            if session.state == AcpSessionState::WaitingPermission {
                return Some(AcpSessionState::WaitingPermission);
            }
            if from_sessions.is_none() {
                from_sessions = Some(session.state);
            }
        }
    }
    let from_thread = snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .and_then(|t| t.active_acp_state)
        .filter(|s| s.is_active());
    if from_thread == Some(AcpSessionState::WaitingPermission) {
        return Some(AcpSessionState::WaitingPermission);
    }
    from_sessions.or(from_thread)
}

/// Whether a `ChatContentPart::ToolCall` status represents a finished tool invocation.
pub fn is_tool_call_done(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "done"
            | "ok"
            | "succeeded"
            | "failed"
            | "error"
            | "canceled"
            | "cancelled"
            | "interrupted"
            | "stopped"
    )
}

/// Resolve the effective status of a tool call given whether its parent message is still streaming.
///
/// Terminal messages (`Completed` / `Failed` / `Interrupted`) may retain an orphaned in-progress
/// tool status when a stream ends early; normalize those to `"interrupted"` so UI never renders
/// forever-pulsing active indicators.
pub fn effective_tool_call_status(status: &str, msg_is_streaming: bool) -> &str {
    if !msg_is_streaming && !is_tool_call_done(status) {
        "interrupted"
    } else {
        status
    }
}

/// Whether a `ChatContentPart::ToolCall` status represents a failed or cancelled tool invocation.
pub fn is_tool_call_failed(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "failed" | "error" | "canceled" | "cancelled"
    )
}

/// Whether a tool name is an outcome-report card tool rendered outside activity groups.
pub fn is_outcome_report_tool(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case("canban_report_outcome")
        || trimmed.to_ascii_lowercase().ends_with("report_outcome")
}

/// Whether a content part belongs to a collapsible tool/thinking activity slice.
pub fn is_tool_activity_part(part: &ChatContentPart) -> bool {
    match part {
        ChatContentPart::ToolCall { name, .. } => !is_outcome_report_tool(name),
        ChatContentPart::Thinking { .. } => true,
        ChatContentPart::Text { text } => text.trim().is_empty(),
        _ => false,
    }
}

/// Pure collapsed summary projection for a contiguous tool-call activity group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGroupSummary {
    pub tool_count: usize,
    pub failed_count: usize,
    /// True when the final tool call in this group failed (governs error vs success visual style).
    pub last_tool_failed: bool,
    pub has_in_progress_tool: bool,
    pub is_active: bool,
    pub label: String,
}

/// Summarize a contiguous tool-call activity slice for Desktop & Mobile collapsed headers.
///
/// Always uses stable count-based copy (`Running 1 tool`, `Running N tools`, `Ran 1 tool`,
/// `Ran N tools`, `Ran 1 tool (1 failed)`, `Ran N tools (K failed)`) and never flashes
/// individual tool/command names in the collapsed summary. When `msg_is_streaming` is `false`,
/// orphaned in-progress tools never keep the group stuck in an active `Running` state.
/// Visual failure styling is governed by `last_tool_failed`, while `label` still reports
/// `({failed_count} failed)` whenever any earlier tool failed.
pub fn summarize_tool_call_group(
    parts: &[ChatContentPart],
    msg_is_streaming: bool,
    trailing_in_streaming_msg: bool,
) -> ToolGroupSummary {
    let mut tool_count = 0usize;
    let mut failed_count = 0usize;
    let mut last_tool_failed = false;
    let mut has_in_progress_tool = false;
    for part in parts {
        if let ChatContentPart::ToolCall { name, status, .. } = part
            && !is_outcome_report_tool(name)
        {
            tool_count += 1;
            let effective = effective_tool_call_status(status, msg_is_streaming);
            if !is_tool_call_done(effective) {
                has_in_progress_tool = true;
            }
            let failed = is_tool_call_failed(effective);
            if failed {
                failed_count += 1;
            }
            last_tool_failed = failed;
        }
    }
    let is_active =
        msg_is_streaming && tool_count > 0 && (has_in_progress_tool || trailing_in_streaming_msg);
    let noun = if tool_count == 1 { "tool" } else { "tools" };
    let label = if is_active {
        format!("Running {tool_count} {noun}")
    } else if failed_count > 0 {
        format!("Ran {tool_count} {noun} ({failed_count} failed)")
    } else {
        format!("Ran {tool_count} {noun}")
    };
    ToolGroupSummary {
        tool_count,
        failed_count,
        last_tool_failed,
        has_in_progress_tool,
        is_active,
        label,
    }
}

/// Whether `msg` is still streaming and its trailing activity slice is a tool-call group.
///
/// While true, the trailing tool group holds its active `Running N tools` state across brief
/// inter-tool gaps and suppresses redundant bottom streaming indicators (`Thinking…`).
pub fn is_trailing_tool_group_active(msg: &ChatMessage) -> bool {
    if msg.status != ChatMessageStatus::Streaming || msg.parts.is_empty() {
        return false;
    }
    let mut start = msg.parts.len();
    while start > 0 && is_tool_activity_part(&msg.parts[start - 1]) {
        start -= 1;
    }
    msg.parts[start..].iter().any(
        |p| matches!(p, ChatContentPart::ToolCall { name, .. } if !is_outcome_report_tool(name)),
    )
}

/// Derive the live streaming phase label for an in-flight assistant message.
pub fn streaming_phase_for_message(msg: &ChatMessage) -> String {
    let msg_is_streaming = msg.status == ChatMessageStatus::Streaming;
    let active_subagent = msg.parts.iter().rev().find_map(|part| match part {
        ChatContentPart::Subagent { role, status, .. } if !is_subagent_terminal(status) => {
            let name = role.split_whitespace().collect::<Vec<_>>().join(" ");
            Some(if name.is_empty() {
                "Running subagent…".to_owned()
            } else {
                format!("Running {name}…")
            })
        }
        ChatContentPart::SwarmAnchor { status, .. }
            if canban_types::SwarmStatus::from_str_lossy(status).is_active() =>
        {
            Some("Waiting for swarm…".to_owned())
        }
        _ => None,
    });
    if is_trailing_tool_group_active(msg) {
        return "Running tools…".to_owned();
    }
    match msg.parts.last() {
        Some(ChatContentPart::ActionCard(card))
            if matches!(
                card.status.trim().to_ascii_lowercase().as_str(),
                "" | "open" | "pending"
            ) =>
        {
            "Awaiting approval".to_owned()
        }
        Some(ChatContentPart::Subagent { role, status, .. }) if !is_subagent_terminal(status) => {
            let name = role.split_whitespace().collect::<Vec<_>>().join(" ");
            if name.is_empty() {
                "Running subagent…".to_owned()
            } else {
                format!("Running {name}…")
            }
        }
        Some(ChatContentPart::ToolCall { status, .. })
            if !is_tool_call_done(effective_tool_call_status(status, msg_is_streaming)) =>
        {
            "Running tools…".to_owned()
        }
        Some(ChatContentPart::Thinking { .. }) => {
            active_subagent.unwrap_or_else(|| "Thinking…".to_owned())
        }
        Some(ChatContentPart::Text { text }) if !text.trim().is_empty() => "Writing…".to_owned(),
        _ => active_subagent.unwrap_or_else(|| "Thinking…".to_owned()),
    }
}

/// Derive the live streaming phase (`Thinking…`, `Awaiting approval`, `Running tools…`, `Running <role>…`, `Waiting for swarm…`, `Writing…`) and start timestamp.
pub fn streaming_phase_and_start(
    snapshot: &Snapshot,
    thread_id: &str,
    messages: &[ChatMessage],
) -> Option<(String, u64)> {
    if !thread_is_streaming(snapshot, thread_id, messages) {
        return None;
    }
    let active_acp_state = thread_active_acp_state(snapshot, thread_id);
    let streaming_msg = messages
        .iter()
        .rev()
        .find(|m| m.status == ChatMessageStatus::Streaming);
    let phase = match active_acp_state {
        Some(AcpSessionState::WaitingPermission) => "Awaiting approval".to_owned(),
        Some(AcpSessionState::Starting) if streaming_msg.is_none() => "Starting…".to_owned(),
        _ => streaming_msg
            .map(streaming_phase_for_message)
            .unwrap_or_else(|| "Thinking…".to_owned()),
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

fn resolve_runtime_host_key(ui: Ui, host_id: &str) -> String {
    let trimmed = host_id.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let hosts = ui.hosts.get_untracked();
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

/// Reactively reads the cached `AcpRuntimesState` for `host_id` from `ui.chats.acp_runtimes_by_host`,
/// falling back to `ui.chats.acp_runtimes` only when `host_id` is empty or matches `acp_runtimes`'s
/// recorded owning host (or the current operating host when `acp_runtimes_owner_host` is unset).
pub fn acp_runtimes_for_host(ui: Ui, host_id: &str) -> AcpRuntimesState {
    let key = host_id.trim();
    if !key.is_empty()
        && let Some(st) = ui
            .chats
            .acp_runtimes_by_host
            .with(|map| map.get(key).cloned())
    {
        return st;
    }
    if key.is_empty() {
        return ui.chats.acp_runtimes.get();
    }
    let owner = ui.chats.acp_runtimes_owner_host.get();
    match owner.as_deref() {
        Some(owner_host) if owner_host == key => ui.chats.acp_runtimes.get(),
        Some(_) => AcpRuntimesState::default(),
        None => {
            let op_host = ui
                .hosts
                .with(|hosts| ui.snapshot.with(|snap| operating_host_id(hosts, snap)));
            if key == op_host {
                ui.chats.acp_runtimes.get()
            } else {
                AcpRuntimesState::default()
            }
        }
    }
}

/// Non-reactively reads the cached `AcpRuntimesState` for `host_id`.
pub fn acp_runtimes_for_host_untracked(ui: Ui, host_id: &str) -> AcpRuntimesState {
    let key = host_id.trim();
    if !key.is_empty()
        && let Some(st) = ui
            .chats
            .acp_runtimes_by_host
            .with_untracked(|map| map.get(key).cloned())
    {
        return st;
    }
    if key.is_empty() {
        return ui.chats.acp_runtimes.get_untracked();
    }
    let owner = ui.chats.acp_runtimes_owner_host.get_untracked();
    match owner.as_deref() {
        Some(owner_host) if owner_host == key => ui.chats.acp_runtimes.get_untracked(),
        Some(_) => AcpRuntimesState::default(),
        None => {
            let hosts = ui.hosts.get_untracked();
            let op_host = ui
                .snapshot
                .with_untracked(|snap| operating_host_id(&hosts, snap));
            if key == op_host {
                ui.chats.acp_runtimes.get_untracked()
            } else {
                AcpRuntimesState::default()
            }
        }
    }
}

fn default_agent_from_runtimes(r: &AcpRuntimesState) -> String {
    let def = r.default_acp_agent.trim();
    if !def.is_empty() && r.runtime(def).is_none_or(|rt| rt.installed) {
        return def.to_owned();
    }
    if let Some(rt) = r.runtimes.iter().find(|rt| rt.installed) {
        return rt.id.clone();
    }
    if !def.is_empty() {
        return def.to_owned();
    }
    r.runtimes
        .first()
        .map(|rt| rt.id.clone())
        .unwrap_or_else(|| "agy".to_owned())
}

/// Pure reconciler adjusting a `BotSettingsDraft`'s `acp_agent`, `model`, `reasoning_effort`,
/// and `orchestrator` against `rt` when switching target machines (or when a remote host's
/// runtimes finish loading).
pub fn reconcile_bot_settings_for_runtimes(draft: &mut BotSettingsDraft, rt: &AcpRuntimesState) {
    if !rt.loaded {
        return;
    }
    if draft.create_mode && !draft.acp_agent_dirty {
        let host_default = default_agent_from_runtimes(rt);
        if !draft.acp_agent.eq_ignore_ascii_case(&host_default) {
            draft.acp_agent = host_default;
            draft.model = None;
            draft.reasoning_effort = None;
            draft.orchestrator = None;
            return;
        }
    }
    let current_agent = draft.acp_agent.trim();
    let agent_ok = !current_agent.is_empty()
        && rt
            .runtime(current_agent)
            .is_some_and(|entry| entry.installed);
    if !agent_ok {
        draft.acp_agent = default_agent_from_runtimes(rt);
        draft.model = None;
        draft.reasoning_effort = None;
        draft.orchestrator = None;
        return;
    }
    let Some(entry) = rt.runtime(current_agent) else {
        return;
    };
    if let Some(ref model_id) = draft.model {
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            draft.model = None;
        } else if is_any_orchestrator_model_id(trimmed) {
            if !entry.supports_orchestrator {
                draft.model = None;
                draft.orchestrator = None;
            }
        } else if let Some(caps) = entry.capabilities.as_ref()
            && !caps.models.is_empty()
        {
            let collapsed = collapse_acp_model_options(&caps.models);
            let norm = normalize_selected_model_id(trimmed, &collapsed);
            let model_supported = collapsed.iter().any(|m| m.id.eq_ignore_ascii_case(norm))
                || caps
                    .models
                    .iter()
                    .any(|m| m.id.eq_ignore_ascii_case(trimmed));
            if !model_supported {
                draft.model = None;
            }
        }
    }
    if let Some(ref eff) = draft.reasoning_effort {
        let supported = supported_efforts_for_acp_model(entry, draft.model.as_deref());
        if !is_effort_supported(&supported, Some(eff)) {
            draft.reasoning_effort = None;
        }
    }
}

/// Ensures ACP runtimes for `host_id` have been requested if neither loaded nor already loading.
/// Uses `acp_runtimes_by_host` as the sole authority so operating-host failover never skips
/// fetching the newly active host's runtimes.
pub fn ensure_acp_runtimes_for_host(ui: Ui, host_id: &str) {
    let target_host = resolve_runtime_host_key(ui, host_id);
    let already = ui
        .chats
        .acp_runtimes_by_host
        .with_untracked(|m| m.get(&target_host).is_some_and(|s| s.loaded || s.loading));
    if !already {
        refresh_acp_runtimes_for_host(ui, &target_host);
    }
}

fn format_models_refreshed_toast(runtimes: &[AcpRuntimeEntry]) -> (String, bool) {
    let mut ok_counts = Vec::new();
    let mut failed_entries: Vec<(&str, &str)> = Vec::new();
    let mut installed_ok_count = 0usize;

    for rt in runtimes.iter().filter(|r| r.installed) {
        if let Some(err) = rt
            .probe_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            failed_entries.push((rt.id.as_str(), err));
        } else {
            installed_ok_count += 1;
            let count = rt
                .capabilities
                .as_ref()
                .map(|c| collapse_acp_model_options(&c.models).len())
                .unwrap_or(0);
            if count > 0 {
                ok_counts.push(format!("{} ({count})", rt.id));
            }
        }
    }

    if !failed_entries.is_empty() && installed_ok_count == 0 {
        let msg = if failed_entries.len() == 1 {
            let (id, err) = failed_entries[0];
            format!("Failed to refresh {id} models: {err}")
        } else {
            let failed_list: Vec<String> = failed_entries
                .iter()
                .map(|(id, _)| format!("{id} failed"))
                .collect();
            format!("Failed to refresh models · {}", failed_list.join(", "))
        };
        return (msg, true);
    }

    let mut sections = Vec::new();
    if !ok_counts.is_empty() {
        sections.push(ok_counts.join(", "));
    }
    if !failed_entries.is_empty() {
        let failed_list: Vec<String> = failed_entries
            .iter()
            .map(|(id, _)| format!("{id} failed"))
            .collect();
        sections.push(failed_list.join(", "));
    }

    if sections.is_empty() {
        ("Models refreshed".to_owned(), false)
    } else {
        (
            format!("Models refreshed · {}", sections.join(" · ")),
            false,
        )
    }
}

/// Fetches `acp.runtimes.list` for a specific `host_id`, caching into `acp_runtimes_by_host`
/// (and mirroring into `ui.chats.acp_runtimes` when `host_id` is the current operating host).
/// Guards against duplicate in-flight requests and offline hosts gracefully.
pub fn refresh_acp_runtimes_for_host(ui: Ui, host_id: &str) {
    refresh_acp_runtimes_for_host_inner(ui, host_id, false);
}

/// Forces an immediate server-side re-probe of all installed ACP runtimes on `host_id`
/// (`force_refresh: true`), bypassing cached TTLs and showing a summary toast on completion.
pub fn force_refresh_acp_runtimes_for_host(ui: Ui, host_id: &str) {
    refresh_acp_runtimes_for_host_inner(ui, host_id, true);
}

fn refresh_acp_runtimes_for_host_inner(ui: Ui, host_id: &str, force_refresh: bool) {
    let target_host = resolve_runtime_host_key(ui, host_id);
    let is_current_operating_host = |ui: Ui, host: &str| -> bool {
        let hosts = ui.hosts.get_untracked();
        let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
        host == op_host
    };
    let mirror_default = is_current_operating_host(ui, &target_host);

    if !ui.has_rpc_dispatcher() {
        let already_loaded = ui
            .chats
            .acp_runtimes_by_host
            .with_untracked(|m| m.get(&target_host).is_some_and(|s| s.loaded));
        if force_refresh || !already_loaded {
            let preview = AcpRuntimesState::fallback_preview();
            let (toast, is_err) = format_models_refreshed_toast(&preview.runtimes);
            let target_key = target_host.clone();
            ui.chats.acp_runtimes_by_host.update(|map| {
                map.insert(target_key, preview.clone());
            });
            if mirror_default {
                ui.chats.acp_runtimes_owner_host.set(Some(target_host));
                ui.chats.acp_runtimes.set(preview);
            }
            if force_refresh {
                if is_err {
                    ui.notify_error(toast);
                } else {
                    ui.notify(toast);
                }
            }
        }
        return;
    }

    if let Some(offline_err) = offline_remote_host_error(ui, &target_host) {
        let _ = ui.chats.acp_runtimes_force_loading.try_with(|set| {
            set.remove(&target_host);
        });
        let _ = ui.chats.acp_runtimes_epoch.try_with(|epochs| {
            let entry = epochs.entry(target_host.clone()).or_insert(0);
            *entry = entry.wrapping_add(1).max(1);
        });
        let key = target_host.clone();
        ui.chats.acp_runtimes_by_host.update(|map| {
            let entry = map.entry(key).or_default();
            entry.loading = false;
            entry.error = offline_err.clone();
        });
        if mirror_default {
            ui.chats.acp_runtimes_owner_host.set(Some(target_host));
            ui.chats.acp_runtimes.update(|s| {
                s.loading = false;
                s.error = offline_err.clone();
            });
        }
        if force_refresh {
            ui.notify_error(offline_err);
        }
        return;
    }

    let force_in_flight = ui
        .chats
        .acp_runtimes_force_loading
        .try_with(|set| set.contains(&target_host))
        .unwrap_or(false);
    if force_in_flight {
        return;
    }

    let loading = ui
        .chats
        .acp_runtimes_by_host
        .with_untracked(|m| m.get(&target_host).is_some_and(|s| s.loading));
    if loading && !force_refresh {
        return;
    }

    if force_refresh {
        let _ = ui.chats.acp_runtimes_force_loading.try_with(|set| {
            set.insert(target_host.clone());
        });
    }
    let req_epoch = ui
        .chats
        .acp_runtimes_epoch
        .try_with(|epochs| {
            let entry = epochs.entry(target_host.clone()).or_insert(0);
            *entry = entry.wrapping_add(1).max(1);
            *entry
        })
        .unwrap_or(1);

    let key = target_host.clone();
    ui.chats.acp_runtimes_by_host.update(|map| {
        let entry = map.entry(key).or_default();
        entry.loading = true;
        entry.error.clear();
    });
    if mirror_default {
        ui.chats
            .acp_runtimes_owner_host
            .set(Some(target_host.clone()));
        ui.chats.acp_runtimes.update(|s| {
            s.loading = true;
            s.error.clear();
        });
    }

    ui.spawn(async move {
        let params = if force_refresh {
            json!({ "host_id": target_host, "force_refresh": true })
        } else {
            json!({ "host_id": target_host })
        };
        let res = ui
            .call_routed_async("acp.runtimes.list", params, Some(&target_host))
            .await;
        let current_epoch = ui
            .chats
            .acp_runtimes_epoch
            .try_with(|epochs| epochs.get(&target_host).copied().unwrap_or(0))
            .unwrap_or(0);
        if current_epoch != req_epoch {
            return;
        }
        if force_refresh {
            let _ = ui.chats.acp_runtimes_force_loading.try_with(|set| {
                set.remove(&target_host);
            });
        }
        let still_operating = ui
            .hosts
            .try_get()
            .zip(ui.snapshot.try_get())
            .is_some_and(|(hosts, snap)| operating_host_id(&hosts, &snap) == target_host);
        match res {
            Ok(val) => {
                let default_acp_agent = val["default_acp_agent"]
                    .as_str()
                    .unwrap_or("agy")
                    .to_owned();
                let runtimes: Vec<AcpRuntimeEntry> =
                    serde_json::from_value(val["runtimes"].clone()).unwrap_or_default();
                let toast = force_refresh.then(|| format_models_refreshed_toast(&runtimes));
                let next_state = AcpRuntimesState {
                    default_acp_agent,
                    runtimes,
                    loading: false,
                    loaded: true,
                    error: String::new(),
                };
                if let Some(mut map) = ui.chats.acp_runtimes_by_host.try_get() {
                    map.insert(target_host.clone(), next_state.clone());
                    let _ = ui.chats.acp_runtimes_by_host.try_set(map);
                }
                if still_operating {
                    let _ = ui
                        .chats
                        .acp_runtimes_owner_host
                        .try_set(Some(target_host.clone()));
                    let _ = ui.chats.acp_runtimes.try_set(next_state.clone());
                }
                if let Some(mut draft) = ui.chats.bot_settings.try_get()
                    && draft.create_mode
                    && draft.target_host_id == target_host
                {
                    let before = (
                        draft.acp_agent.clone(),
                        draft.model.clone(),
                        draft.reasoning_effort.clone(),
                        draft.orchestrator.clone(),
                    );
                    reconcile_bot_settings_for_runtimes(&mut draft, &next_state);
                    let after = (
                        draft.acp_agent.clone(),
                        draft.model.clone(),
                        draft.reasoning_effort.clone(),
                        draft.orchestrator.clone(),
                    );
                    if before != after {
                        let _ = ui.chats.bot_settings.try_set(draft);
                    }
                }
                if let Some((msg, is_err)) = toast {
                    if is_err {
                        ui.notify_error(msg);
                    } else {
                        ui.notify(msg);
                    }
                }
            }
            Err(err) => {
                let msg = err.to_string();
                if let Some(mut map) = ui.chats.acp_runtimes_by_host.try_get() {
                    let entry = map.entry(target_host.clone()).or_default();
                    entry.loading = false;
                    entry.error = msg.clone();
                    let _ = ui.chats.acp_runtimes_by_host.try_set(map);
                }
                if still_operating && let Some(mut st) = ui.chats.acp_runtimes.try_get() {
                    st.loading = false;
                    st.error = msg.clone();
                    let _ = ui.chats.acp_runtimes.try_set(st);
                }
                if force_refresh {
                    ui.notify_error(format!("Failed to refresh models: {msg}"));
                }
            }
        }
    });
}

pub fn refresh_acp_runtimes(ui: Ui) {
    let hosts = ui.hosts.get_untracked();
    let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    refresh_acp_runtimes_for_host(ui, &op_host);
}

pub fn force_refresh_acp_runtimes(ui: Ui) {
    let hosts = ui.hosts.get_untracked();
    let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    force_refresh_acp_runtimes_for_host(ui, &op_host);
}

pub fn set_default_acp_runtime(ui: Ui, agent: String) {
    let hosts = ui.hosts.get_untracked();
    let op_host = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    set_default_acp_runtime_for_host(ui, &op_host, agent);
}

pub fn set_default_acp_runtime_for_host(ui: Ui, host_id: &str, agent: String) {
    let agent = agent.trim().to_owned();
    if agent.is_empty() {
        return;
    }
    let target_host = resolve_runtime_host_key(ui, host_id);
    if !ui.has_rpc_dispatcher() {
        let is_operating = {
            let hosts = ui.hosts.get_untracked();
            ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s)) == target_host
        };
        let target_key = target_host.clone();
        let agent_for_map = agent.clone();
        ui.chats.acp_runtimes_by_host.update(|map| {
            let st = map
                .entry(target_key)
                .or_insert_with(AcpRuntimesState::fallback_preview);
            st.default_acp_agent = agent_for_map.clone();
            for r in &mut st.runtimes {
                r.is_default = r.id == agent_for_map;
            }
        });
        if is_operating {
            ui.chats.acp_runtimes.update(|st| {
                st.default_acp_agent = agent.clone();
                for r in &mut st.runtimes {
                    r.is_default = r.id == agent;
                }
            });
        }
        ui.notify("Default agent runtime updated");
        return;
    }
    let mut params = json!({ "agent": agent });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    let refresh_host = target_host.clone();
    dispatch_complete(
        ui,
        "acp.runtimes.set_default",
        params,
        move |res| match res {
            Ok(_) => {
                ui.notify("Default agent runtime updated");
                refresh_acp_runtimes_for_host(ui, &refresh_host);
            }
            Err(err) => {
                let _ = ui.operation_error.try_set(err);
            }
        },
    );
}

pub fn update_bot_acp_config(
    ui: Ui,
    bot_id: String,
    acp_agent: Option<String>,
    model: Option<Option<String>>,
    reasoning_effort: Option<Option<String>>,
) {
    if bot_id.is_empty() {
        return;
    }
    let (existing_bot, target_host) = ui.snapshot.with_untracked(|s| {
        let bot = s.bots.iter().find(|b| b.id == bot_id).cloned();
        let host = s.host_of(&bot_id).to_owned();
        (bot, host)
    });
    let host_runtimes = acp_runtimes_for_host_untracked(ui, &target_host);
    let next_agent = acp_agent.clone().unwrap_or_else(|| {
        existing_bot
            .as_ref()
            .map(|b| bot_effective_acp_agent(b, &host_runtimes))
            .unwrap_or_else(|| {
                if host_runtimes.default_acp_agent.trim().is_empty() {
                    "agy".to_owned()
                } else {
                    host_runtimes.default_acp_agent.clone()
                }
            })
    });
    let next_model: Option<String> = if let Some(ref m) = model {
        m.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else if acp_agent.is_some() {
        None
    } else {
        existing_bot.as_ref().and_then(|b| b.model.clone())
    };
    let mut effective_effort_update = reasoning_effort.clone();
    if effective_effort_update.is_none() && (acp_agent.is_some() || model.is_some()) {
        let current_eff = existing_bot
            .as_ref()
            .and_then(|b| b.reasoning_effort.as_deref());
        let supported = host_runtimes
            .runtime(&next_agent)
            .map(|r| supported_efforts_for_acp_model(r, next_model.as_deref()))
            .unwrap_or_default();
        if !is_effort_supported(&supported, current_eff) {
            effective_effort_update = Some(None);
        }
    }
    let clear_orchestrator = acp_agent.is_some()
        || (model.is_some()
            && !next_model
                .as_deref()
                .is_some_and(is_any_orchestrator_model_id));

    let mut params = json!({ "bot_id": bot_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    if let Some(ref agent) = acp_agent {
        params["acp_agent"] = json!(agent);
        if model.is_none() {
            params["model"] = Value::Null;
        }
    }
    if let Some(ref m) = model {
        params["model"] = match m {
            Some(v) if !v.trim().is_empty() => json!(v.trim()),
            _ => Value::Null,
        };
    }
    if let Some(ref eff) = effective_effort_update {
        params["reasoning_effort"] = match eff {
            Some(v) if !v.trim().is_empty() => json!(v.trim()),
            _ => Value::Null,
        };
    }
    if clear_orchestrator {
        params["orchestrator"] = Value::Null;
    }

    if ui.has_rpc_dispatcher() && ui.is_entity_pending_untracked(&bot_id) {
        return;
    }

    let normalized_model = model.map(|m| {
        m.as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    });
    let normalized_effort = effective_effort_update.map(|eff| {
        eff.as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    });

    let apply_bot_settings = |bid: &str,
                              agent: Option<&str>,
                              model_upd: Option<&Option<String>>,
                              eff_upd: Option<&Option<String>>,
                              clear_orch: bool| {
        if let Some(mut s) = ui.chats.bot_settings.try_get()
            && !s.create_mode
            && s.bot_id == bid
        {
            if let Some(agent) = agent {
                s.acp_agent = agent.to_owned();
                if model_upd.is_none() {
                    s.model = None;
                }
            }
            if let Some(m) = model_upd {
                s.model = m.clone();
            }
            if let Some(eff) = eff_upd {
                s.reasoning_effort = eff.clone();
            }
            if clear_orch {
                s.orchestrator = None;
            }
            let _ = ui.chats.bot_settings.try_set(s);
        }
    };

    if !ui.has_rpc_dispatcher() {
        if let Some(mut snap) = ui.snapshot.try_get() {
            if let Some(b) = snap.bots.iter_mut().find(|b| b.id == bot_id) {
                if let Some(ref agent) = acp_agent {
                    b.acp_agent = agent.clone();
                    b.profile_id = agent.clone();
                    if normalized_model.is_none() {
                        b.model = None;
                    }
                }
                if let Some(ref m) = normalized_model {
                    b.model = m.clone();
                }
                if let Some(ref eff) = normalized_effort {
                    b.reasoning_effort = eff.clone();
                }
                if clear_orchestrator {
                    b.orchestrator = None;
                }
            }
            let _ = ui.snapshot.try_set(snap);
        }
        apply_bot_settings(
            &bot_id,
            acp_agent.as_deref(),
            normalized_model.as_ref(),
            normalized_effort.as_ref(),
            clear_orchestrator,
        );
        ui.notify("Runtime updated");
        return;
    }

    let prev_settings = ui.chats.bot_settings.try_get().and_then(|s| {
        (!s.create_mode && s.bot_id == bot_id).then_some((
            s.acp_agent,
            s.model,
            s.reasoning_effort,
            s.orchestrator,
        ))
    });
    apply_bot_settings(
        &bot_id,
        acp_agent.as_deref(),
        normalized_model.as_ref(),
        normalized_effort.as_ref(),
        clear_orchestrator,
    );
    let op_id = ui.begin_in_flight(
        bot_id.clone(),
        InFlightMutationKind::BotAcpConfig {
            acp_agent,
            model: normalized_model,
            reasoning_effort: normalized_effort,
            clear_orchestrator,
        },
    );
    let bid_err = bot_id;
    let host_cb = target_host;
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Runtime updated");
            refresh_acp_runtimes_for_host(ui, &host_cb);
        }
        Err(err) => {
            if let Some((prev_agent, prev_model, prev_eff, prev_orch)) = prev_settings
                && let Some(mut s) = ui.chats.bot_settings.try_get()
                && !s.create_mode
                && s.bot_id == bid_err
            {
                s.acp_agent = prev_agent;
                s.model = prev_model;
                s.reasoning_effort = prev_eff;
                s.orchestrator = prev_orch;
                let _ = ui.chats.bot_settings.try_set(s);
            }
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to update runtime: {err}")),
            );
        }
    });
}

pub fn update_bot_orchestrator(ui: Ui, bot_id: String, orchestrator: Option<OrchestratorConfig>) {
    if bot_id.is_empty() {
        return;
    }
    if ui.has_rpc_dispatcher() && ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let normalized = orchestrator.and_then(OrchestratorConfig::into_non_empty);
    let target_host = ui
        .snapshot
        .with_untracked(|s| s.host_of(&bot_id).to_owned());
    let mut params = json!({
        "bot_id": bot_id,
        "orchestrator": match normalized.as_ref() {
            Some(cfg) => json!(cfg),
            None => Value::Null,
        },
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    if !ui.has_rpc_dispatcher() {
        if let Some(mut snap) = ui.snapshot.try_get() {
            if let Some(b) = snap.bots.iter_mut().find(|b| b.id == bot_id) {
                b.orchestrator = normalized.clone();
            }
            let _ = ui.snapshot.try_set(snap);
        }
        if let Some(mut s) = ui.chats.bot_settings.try_get()
            && !s.create_mode
            && s.bot_id == bot_id
        {
            s.orchestrator = normalized;
            let _ = ui.chats.bot_settings.try_set(s);
        }
        ui.notify("Orchestrator updated");
        return;
    }
    let prev_settings_orch = ui
        .chats
        .bot_settings
        .try_get()
        .and_then(|s| (!s.create_mode && s.bot_id == bot_id).then_some(s.orchestrator));
    if let Some(mut s) = ui.chats.bot_settings.try_get()
        && !s.create_mode
        && s.bot_id == bot_id
    {
        s.orchestrator = normalized.clone();
        let _ = ui.chats.bot_settings.try_set(s);
    }
    let op_id = ui.begin_in_flight(
        bot_id.clone(),
        InFlightMutationKind::BotOrchestrator {
            orchestrator: normalized,
        },
    );
    let bid_err = bot_id;
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Orchestrator updated");
        }
        Err(err) => {
            if let Some(prev_orch) = prev_settings_orch
                && let Some(mut s) = ui.chats.bot_settings.try_get()
                && !s.create_mode
                && s.bot_id == bid_err
            {
                s.orchestrator = prev_orch;
                let _ = ui.chats.bot_settings.try_set(s);
            }
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to update orchestrator: {err}")),
            );
        }
    });
}

fn ensure_local_thread_summary_mut<'a>(
    snap: &'a mut Snapshot,
    tid: &str,
) -> Option<&'a mut ChatThreadSummary> {
    if let Some(pos) = snap.chat_threads.iter().position(|t| t.id == tid) {
        return snap.chat_threads.get_mut(pos);
    }
    if let Some(card) = card_for_thread(snap, tid).cloned() {
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.to_owned(),
            owner: ThreadOwner::Resource(ResourceRef::new(
                "card",
                card.id,
                Some(card.project_id.clone()),
            )),
            scope_id: Some(card.project_id),
            bot_id: None,
            title: card.title,
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: card.created_at,
            last_sequence: 0,
            last_read_sequence: 0,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            archived: false,
            active_acp_state: None,
            active_orchestration: None,
            external_channel: None,
            created_at: card.created_at,
        });
        return snap.chat_threads.last_mut();
    }
    if let Some(bot) = bot_for_thread(snap, tid) {
        let title = bot_display_name(&bot);
        snap.chat_threads.push(ChatThreadSummary {
            id: tid.to_owned(),
            owner: ThreadOwner::Bot {
                bot_id: bot.id.clone(),
            },
            scope_id: None,
            bot_id: Some(bot.id),
            title,
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: bot.created_at,
            last_sequence: 0,
            last_read_sequence: 0,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            archived: false,
            active_acp_state: None,
            active_orchestration: None,
            external_channel: None,
            created_at: bot.created_at,
        });
        return snap.chat_threads.last_mut();
    }
    None
}

/// Enqueues a per-thread `chat.thread.update` config mutation (`acp_agent`, `acp_model`,
/// `reasoning_effort`, `orchestrator`) with immediate optimistic projection (`InFlightGuard`)
/// and strict per-thread FIFO serialization so consecutive clicks never drop or reorder on WAN.
pub fn dispatch_thread_config_update(
    ui: Ui,
    thread_id: String,
    params: Value,
    in_flight_kind: InFlightMutationKind,
    on_complete: impl FnOnce(Result<Value, String>) + 'static,
) {
    if thread_id.is_empty() {
        return;
    }
    let guard = ui.begin_in_flight_guard(thread_id.clone(), in_flight_kind);
    let item = PendingThreadConfigRpc {
        thread_id: thread_id.clone(),
        params,
        guard,
        on_complete: Box::new(on_complete),
    };
    let should_dispatch_now = ui
        .chats
        .active_thread_config_updates
        .try_with(|active| {
            if active.contains(&thread_id) {
                false
            } else {
                active.insert(thread_id.clone());
                true
            }
        })
        .unwrap_or(true);
    if should_dispatch_now {
        run_thread_config_rpc(ui, item);
    } else {
        let _ = ui.chats.pending_thread_config_updates.try_with(|map| {
            map.entry(thread_id).or_default().push_back(item);
        });
    }
}

fn run_thread_config_rpc(ui: Ui, item: PendingThreadConfigRpc) {
    let PendingThreadConfigRpc {
        thread_id,
        params,
        guard,
        on_complete,
    } = item;
    dispatch_complete_concurrent(ui, "chat.thread.update", params, move |res| {
        guard.finish(res.is_ok(), None);
        if res.is_err() {
            let dropped: Vec<PendingThreadConfigRpc> = ui
                .chats
                .pending_thread_config_updates
                .try_with(|map| {
                    map.remove(&thread_id)
                        .map(|q| q.into_iter().collect())
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            for pending in dropped {
                pending.guard.finish(false, None);
            }
            let _ = ui.chats.active_thread_config_updates.try_with(|active| {
                active.remove(&thread_id);
            });
            crate::presenter::refresh(ui);
        } else {
            let next = ui
                .chats
                .pending_thread_config_updates
                .try_with(|map| {
                    let popped = map.get_mut(&thread_id).and_then(VecDeque::pop_front);
                    if map.get(&thread_id).is_some_and(VecDeque::is_empty) {
                        map.remove(&thread_id);
                    }
                    popped
                })
                .flatten();
            if let Some(next_item) = next {
                run_thread_config_rpc(ui, next_item);
            } else {
                let _ = ui.chats.active_thread_config_updates.try_with(|active| {
                    active.remove(&thread_id);
                });
            }
        }
        on_complete(res);
    });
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
            if let Some(th) = ensure_local_thread_summary_mut(&mut snap, &thread_id) {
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
            if let Some(th) = ensure_local_thread_summary_mut(&mut snap, &thread_id) {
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
            if let Some(mut map) = ui.chats.drafts_by_thread.try_get() {
                if prev_draft.is_empty() {
                    map.remove(&prev_tid);
                } else {
                    map.insert(prev_tid.clone(), prev_draft.clone());
                }
                next_draft = map.get(&selected).cloned().unwrap_or_default();
                let _ = ui.chats.drafts_by_thread.try_set(map);
            }
            let prev_key = ui.chats.pending_send_key.try_get().flatten();
            let mut next_key = None;
            if let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get() {
                if let Some(k) = prev_key
                    && !prev_draft.trim().is_empty()
                {
                    key_map.insert(prev_tid.clone(), k);
                } else if prev_draft.trim().is_empty() {
                    // Only remove when composer was cleared without a background failure restoring a key.
                    key_map.remove(&prev_tid);
                }
                next_key = key_map.get(&selected).cloned();
                let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
            }
            let _ = ui.chats.draft.try_set(next_draft);
            let _ = ui.chats.pending_send_key.try_set(next_key);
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
        let _ = ui.chats.acp_picker_open.try_set(false);
        let _ = ui.chats.conv_menu_open.try_set(false);
        let _ = ui.chats.rename_conv_open.try_set(false);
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
        .creating_conversations
        .with(|set| set.contains(&scope))
}

/// Non-reactively returns whether a `chat.thread.create` request is currently in flight for `project_id`.
pub fn is_creating_conversation_untracked(ui: Ui, project_id: &str) -> bool {
    let scope = resolve_conversation_scope(ui, project_id);
    ui.chats
        .creating_conversations
        .with_untracked(|set| set.contains(&scope))
}

/// Reactively returns the set of normalized project scopes currently creating a conversation.
pub fn creating_conversation_scopes(ui: Ui) -> BTreeSet<String> {
    ui.chats.creating_conversations.get()
}

pub(crate) fn start_creating_conversation(ui: Ui, scope: &str) -> bool {
    if ui
        .chats
        .creating_conversations
        .with_untracked(|set| set.contains(scope))
    {
        return false;
    }
    let scope = scope.to_owned();
    ui.chats.creating_conversations.update(|set| {
        set.insert(scope);
    });
    true
}

pub(crate) fn finish_creating_conversation(ui: Ui, scope: &str) {
    if let Some(mut set) = ui.chats.creating_conversations.try_get()
        && set.remove(scope)
    {
        let _ = ui.chats.creating_conversations.try_set(set);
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
                .with_untracked(|s| s.host_summaries.get(host_id).cloned())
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
            bot_id: Some(MAIN_BOT_ID.to_owned()),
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
            created_at: now_ms,
        };
        if let Some(mut snap) = ui.snapshot.try_get() {
            if !target_host.is_empty() {
                snap.entity_hosts
                    .insert(thread_id.clone(), target_host.clone());
            }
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
                    snap.entity_hosts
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
                if let Some(th) = ensure_local_thread_summary_mut(&mut snap, &tid) {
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
        let _ = ui.chats.rename_conv_open.try_set(false);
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
        let _ = ui.chats.rename_conv_open.try_set(false);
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
    let _ = ui.chats.rename_conv_open.try_set(false);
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
    let _ = ui.chats.pending_thread_config_updates.try_with(|map| {
        map.remove(tid);
    });
    let _ = ui.chats.active_thread_config_updates.try_with(|active| {
        active.remove(tid);
    });
    if let Some(mut map) = ui.chats.threads.try_get() {
        map.remove(tid);
        let _ = ui.chats.threads.try_set(map);
    }
    if let Some(mut map) = ui.chats.pending_turns.try_get() {
        map.remove(tid);
        let _ = ui.chats.pending_turns.try_set(map);
    }
    if let Some(mut map) = ui.chats.settled_turns.try_get() {
        map.remove(tid);
        let _ = ui.chats.settled_turns.try_set(map);
    }
    if let Some(mut set) = ui.chats.stopping_threads.try_get() {
        set.remove(tid);
        let _ = ui.chats.stopping_threads.try_set(set);
    }
    if let Some(mut set) = ui.chats.queued_stop_threads.try_get() {
        set.remove(tid);
        let _ = ui.chats.queued_stop_threads.try_set(set);
    }
    if let Some(mut set) = ui.chats.cancelled_threads.try_get() {
        set.remove(tid);
        let _ = ui.chats.cancelled_threads.try_set(set);
    }
    if let Some(mut set) = ui.chats.syncing_threads.try_get() {
        set.remove(tid);
        let _ = ui.chats.syncing_threads.try_set(set);
    }
    if let Some(mut map) = ui.chats.offline_queued_messages.try_get() {
        map.remove(tid);
        let _ = ui.chats.offline_queued_messages.try_set(map);
    }
    if let Some(mut map) = ui.chats.queued_messages.try_get() {
        map.remove(tid);
        let _ = ui.chats.queued_messages.try_set(map);
    }
    if let Some(mut map) = ui.chats.drafts_by_thread.try_get() {
        map.remove(tid);
        let _ = ui.chats.drafts_by_thread.try_set(map);
    }
    if let Some(mut map) = ui.chats.pending_send_keys_by_thread.try_get() {
        map.remove(tid);
        let _ = ui.chats.pending_send_keys_by_thread.try_set(map);
    }
    if let Some(mut map) = ui.chats.images_by_thread.try_get() {
        map.remove(tid);
        let _ = ui.chats.images_by_thread.try_set(map);
    }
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
        let _ = ui.chats.conv_menu_open.try_set(false);
        ui.notify("Conversation deleted");
        return;
    }

    if ui.is_entity_mutating_untracked(&thread_id) {
        return;
    }

    let was_selected = ui.chats.selected_thread.try_get().as_deref() == Some(thread_id.as_str());
    let guard = ui.begin_in_flight_guard(thread_id.clone(), InFlightMutationKind::ThreadDelete);
    let _ = ui.chats.conv_menu_open.try_set(false);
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
        let _ = ui.chats.conv_menu_open.try_set(false);
        let _ = ui.chats.rename_conv_thread_id.try_set(thread_id);
        let _ = ui.chats.rename_conv_title.try_set(current_title);
        let _ = ui.chats.rename_conv_open.try_set(true);
    });
}

pub fn close_rename_conversation(ui: Ui) {
    let _ = ui.chats.rename_conv_open.try_set(false);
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
                    map.insert(tid.clone(), text.clone());
                }
            }
        });
        let imgs = ui
            .chats
            .images_by_thread
            .with(|m| m.get(&tid).cloned().unwrap_or_default());
        let cur_fp = send_payload_fingerprint_attachments(&text, &imgs);
        if let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get()
            && key_map.get(&tid).is_some_and(|(_, fp)| fp != &cur_fp)
        {
            key_map.remove(&tid);
            let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
        }
        if ui
            .chats
            .pending_send_key
            .try_get()
            .flatten()
            .is_some_and(|(_, fp)| fp != cur_fp)
        {
            let _ = ui.chats.pending_send_key.try_set(None);
        }
    });

    // Reconcile `queued_stop_threads` once a host reconnects or the thread is no longer streaming.
    effect(move || {
        let _ = ui.host_connect_epochs.get();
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
        ui.chats.stopping_threads.with(|s| {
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
                let stopping = ui.chats.stopping_threads.with(|s| s.contains(&tid))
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
            if prev && !now_streaming {
                if ui.chats.take_suppress_next_drain(&tid) {
                    continue;
                }
                let was_cancelled = ui
                    .chats
                    .cancelled_threads
                    .with_untracked(|s| s.contains(&tid));
                if was_cancelled {
                    // Keep `cancelled_threads` armed until the user starts a new turn
                    // (`send_payload_with_queue_restore`) or `chat.cancel` fails, so any
                    // delayed `app.state` / `ChatDelta` flap never fires auto-drain.
                    continue;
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
                    let restore = vec![item.clone()];
                    send_payload_with_queue_restore(
                        ui,
                        tid,
                        item.text,
                        item.images,
                        "chat.send",
                        false,
                        restore,
                    );
                }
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
            ui.chats.resync_epochs.with(|map| {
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
                ui.chats.resync_epochs.with(|map| {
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
                    let Some((seq, _)) = ui.chats.bot_commands_event.try_get() else {
                        break;
                    };
                    let target = if saw_wildcard { None } else { last_bot_id };
                    let _ = ui
                        .chats
                        .bot_commands_event
                        .try_set((seq.wrapping_add(1), target));
                }
            }
        });
    }
}

/// Fetch slash commands & skills for the active ACP runtime + workspace scope via
/// `acp.commands.list`, fenced by `(generation, host_id, acp_agent, scope_key)` so
/// stale async responses never overwrite a newly selected project, thread, host, or runtime.
pub fn load_acp_commands(
    ui: Ui,
    host_id: String,
    acp_agent: String,
    scope_key: String,
    thread_id: String,
    project_id: Option<String>,
) {
    if acp_agent.trim().is_empty() {
        ui.chats.bot_commands.update(|s| {
            s.generation = s.generation.wrapping_add(1);
            s.host_id.clear();
            s.acp_agent.clear();
            s.scope_key.clear();
            s.commands.clear();
            s.loading = false;
        });
        return;
    }
    if !ui.has_rpc_dispatcher() {
        return;
    }
    let next_gen = ui
        .chats
        .bot_commands
        .with_untracked(|s| s.generation.wrapping_add(1));
    let switching = ui.chats.bot_commands.with_untracked(|s| {
        s.host_id != host_id || s.acp_agent != acp_agent || s.scope_key != scope_key
    });
    ui.chats.bot_commands.update(|s| {
        s.host_id = host_id.clone();
        s.acp_agent = acp_agent.clone();
        s.scope_key = scope_key.clone();
        s.loading = true;
        s.generation = next_gen;
        if switching {
            s.commands.clear();
        }
    });
    let expected_host = host_id.clone();
    let expected_agent = acp_agent.clone();
    let expected_scope = scope_key.clone();
    let mut params = json!({ "acp_agent": acp_agent });
    if !thread_id.is_empty() {
        params["thread_id"] = json!(thread_id);
    }
    if let Some(pid) = project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_global_project(s))
    {
        params["project_id"] = json!(pid);
    }
    if let Some(remote_host) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(remote_host);
    }
    ui.spawn(async move {
        let res = ui.call_pane_rpc("acp.commands.list", params).await;
        let Some(mut current) = ui.chats.bot_commands.try_get() else {
            return;
        };
        if current.generation != next_gen
            || current.host_id != expected_host
            || current.acp_agent != expected_agent
            || current.scope_key != expected_scope
        {
            return;
        }
        current.loading = false;
        if let Ok(val) = res {
            current.commands = super::commands::parse_bot_commands_response(&val);
        }
        let _ = ui.chats.bot_commands.try_set(current);
    });
}

fn touch_thread_lru(ui: Ui, thread_id: &str) {
    if thread_id.is_empty() {
        return;
    }
    let _ = ui.chats.thread_lru.try_with(|lru| {
        if lru.back().map(String::as_str) == Some(thread_id) {
            return;
        }
        lru.retain(|id| id != thread_id);
        lru.push_back(thread_id.to_owned());
    });
}

pub(crate) fn is_placeholder_message(msg: &ChatMessage) -> bool {
    msg.id.starts_with("optimistic:") || msg.id.starts_with("offline:") || msg.sequence == u64::MAX
}

fn placeholder_request_key(msg: &ChatMessage) -> Option<&str> {
    is_placeholder_message(msg)
        .then_some(msg.client_request_key.as_deref())
        .flatten()
        .filter(|k| !k.is_empty())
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
        .thread_messages_sync
        .with_untracked(|(seq, _)| seq.wrapping_add(1));
    let _ = ui
        .chats
        .thread_messages_sync
        .try_set((next, thread_id.to_owned()));
}

/// Computes the incremental `chat.messages.list` cursor (`after_sequence = cursor.saturating_sub(1)`).
/// Always rewinds to the lowest still-`Streaming` non-placeholder message sequence so newer messages
/// (`RichEmbed`, `ActionCard`, system/workflow notices, `chat.steer`, external channel messages) at
/// `seq > N` never advance `after_sequence` past an in-place-updated streaming message at `seq == N`.
pub(crate) fn incremental_fetch_cursor(messages: &[ChatMessage], highwater: u64) -> u64 {
    let min_streaming_seq = messages
        .iter()
        .filter(|m| !is_placeholder_message(m) && m.status == ChatMessageStatus::Streaming)
        .map(|m| m.sequence)
        .min();
    min_streaming_seq.map_or(highwater, |s| s.min(highwater))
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

fn trim_thread_messages(entry: &mut ThreadMessagesState) {
    if entry.messages.len() <= DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD {
        return;
    }
    let mut excess = entry.messages.len() - DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD;
    entry.messages.retain(|m| {
        if excess > 0 && !is_placeholder_message(m) {
            excess -= 1;
            false
        } else {
            true
        }
    });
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
                .any(|st| st.messages.len() > DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD)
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
            let _ = ui.chats.thread_lru.try_with(|lru| {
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
            let _ = ui.chats.thread_lru.try_with(|lru| {
                lru.retain(|id| id != &evict_id);
            });
        }
        let _ = ui.chats.thread_lru.try_with(|lru| {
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
        || snapshot.entity_hosts.contains_key(&qualified);
    if has_qualified {
        return qualified;
    }
    let unqualified_in_snapshot = snapshot.chat_threads.iter().any(|t| t.id == tid);
    let has_unqualified_for_host = if unqualified_in_snapshot {
        snapshot.host_of(tid) == host_id
    } else {
        snapshot.entity_hosts.get(tid).map(String::as_str) == Some(host_id)
            || ((selected_thread == tid || cached_threads.contains_key(tid))
                && !snapshot.entity_hosts.contains_key(tid)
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
    let Some(prev) = ui.chats.delta_seq.try_get() else {
        return;
    };
    let next = prev.wrapping_add(1);
    let _ = ui.chats.delta_log.try_with(|log| {
        log.push_back((next, thread_id.to_owned(), patch));
        while log.len() > 256 {
            log.pop_front();
        }
    });
    let _ = ui.chats.delta_seq.try_set(next);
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
        ui.chats.session_usage.update(|map| {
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
        let has_active_pending_turn = ui
            .chats
            .pending_turns
            .with_untracked(|m| m.contains_key(&qualified_tid));
        if let Some(mut marker) = terminal_settlement {
            let has_streaming_now = ui.chats.threads.with_untracked(|map| {
                map.get(&qualified_tid).is_some_and(|st| {
                    st.messages
                        .iter()
                        .any(|m| m.status == ChatMessageStatus::Streaming)
                })
            });
            if !has_streaming_now && !has_active_pending_turn {
                if let ChatDeltaPatch::FullMessage { ref message } = delta_patch {
                    let computed_seq = ui.snapshot.with_untracked(|snap| {
                        ui.chats.threads.with_untracked(|map| {
                            let msgs = map
                                .get(&qualified_tid)
                                .map(|st| st.messages.as_slice())
                                .unwrap_or(&[]);
                            compute_settled_turn_sequence(snap, &qualified_tid, msgs, message)
                        })
                    });
                    marker.sequence = marker.sequence.max(computed_seq);
                }
                ui.chats.settled_turns.update(|m| {
                    if let Some(prev) = m.get(&qualified_tid) {
                        marker.sequence = marker.sequence.max(prev.sequence);
                    }
                    m.insert(qualified_tid.clone(), marker);
                });
            }
        } else if let Some(ref resume_id) = streaming_resumes_id {
            ui.chats.settled_turns.update(|m| {
                if m.get(&qualified_tid)
                    .is_some_and(|s| s.message_id != *resume_id)
                {
                    m.remove(&qualified_tid);
                }
            });
        }
        if delta_clears_stop {
            ui.chats.stopping_threads.update(|s| {
                s.remove(&qualified_tid);
            });
            ui.chats.queued_stop_threads.update(|s| {
                s.remove(&qualified_tid);
            });
        }
        if !confirmed_request_keys.is_empty() {
            ui.chats.offline_queued_messages.update(|m| {
                if let Some(set) = m.get_mut(&qualified_tid) {
                    for key in &confirmed_request_keys {
                        set.remove(key);
                        set.remove(&format!("optimistic:{key}"));
                    }
                    if set.is_empty() {
                        m.remove(&qualified_tid);
                    }
                }
            });
        }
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
    let has_active_pending_turn = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.contains_key(&qualified_tid));
    if let Some(mut marker) = terminal_settlement {
        if !has_streaming_after_apply && !has_active_pending_turn {
            if let ChatDeltaPatch::FullMessage { ref message } = delta_patch {
                let computed_seq = ui.snapshot.with_untracked(|snap| {
                    ui.chats.threads.with_untracked(|map| {
                        let msgs = map
                            .get(&qualified_tid)
                            .map(|st| st.messages.as_slice())
                            .unwrap_or(&[]);
                        compute_settled_turn_sequence(snap, &qualified_tid, msgs, message)
                    })
                });
                marker.sequence = marker.sequence.max(computed_seq);
            }
            ui.chats.settled_turns.update(|m| {
                if let Some(prev) = m.get(&qualified_tid) {
                    marker.sequence = marker.sequence.max(prev.sequence);
                }
                m.insert(qualified_tid.clone(), marker);
            });
        }
    } else if let Some(ref resume_id) = streaming_resumes_id {
        ui.chats.settled_turns.update(|m| {
            if m.get(&qualified_tid)
                .is_some_and(|s| s.message_id != *resume_id)
            {
                m.remove(&qualified_tid);
            }
        });
    }
    if clear_stop_intent {
        ui.chats.stopping_threads.update(|s| {
            s.remove(&qualified_tid);
        });
        ui.chats.queued_stop_threads.update(|s| {
            s.remove(&qualified_tid);
        });
    }
    if !confirmed_request_keys.is_empty() {
        ui.chats.offline_queued_messages.update(|m| {
            if let Some(set) = m.get_mut(&qualified_tid) {
                for key in &confirmed_request_keys {
                    set.remove(key);
                    set.remove(&format!("optimistic:{key}"));
                }
                if set.is_empty() {
                    m.remove(&qualified_tid);
                }
            }
        });
    }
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
        ui.chats.session_usage.update(|map| {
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

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Deterministic payload fingerprint from trimmed text and image `(name, mime_type, data_base64)`
/// tuples so `client_request_key` is only reused on retries of the exact same message payload.
pub(crate) fn send_payload_fingerprint(text: &str, images: &[(&str, &str, &str)]) -> String {
    let trimmed = text.trim();
    let mut fp = format!("t:{}:{trimmed}", trimmed.len());
    for (name, mime, b64) in images {
        let h = fnv1a_64(b64.as_bytes());
        fp.push_str(&format!("\0i:{name}:{mime}:{}:{h:016x}", b64.len()));
    }
    fp
}

fn send_payload_fingerprint_attachments(text: &str, images: &[ChatImageAttachment]) -> String {
    let refs: Vec<(&str, &str, &str)> = images
        .iter()
        .map(|i| {
            (
                i.name.as_str(),
                i.mime_type.as_str(),
                i.data_base64.as_str(),
            )
        })
        .collect();
    send_payload_fingerprint(text, &refs)
}

fn delta_matches_pending_turn(
    pending: &PendingTurnState,
    delta_patch: &ChatDeltaPatch,
    target_sequence: Option<u64>,
) -> bool {
    match delta_patch {
        ChatDeltaPatch::FullMessage { message } => {
            if message.sender_kind == ChatSenderKind::User {
                return false;
            }
            pending.assistant_message_id.as_deref() == Some(message.id.as_str())
                || (message.sequence != u64::MAX && message.sequence > pending.baseline_sequence)
        }
        other => {
            let msg_id = other.message_id();
            pending.assistant_message_id.as_deref() == Some(msg_id)
                || target_sequence
                    .is_some_and(|seq| seq != u64::MAX && seq > pending.baseline_sequence)
        }
    }
}

/// Applies an incremental `ChatDeltaPatch` (`AppendText` / `AppendThinking` / `UpsertPart`)
/// only if the target message is still `Streaming` (matching `ReadCache`'s guard so late
/// buffered chunks never duplicate text on an already-terminal message).
///
/// Returns `(applied_or_terminal_ignored, target_sequence)`.
pub(crate) fn apply_incremental_delta_to_messages(
    messages: &mut Vec<ChatMessage>,
    delta_patch: &ChatDeltaPatch,
) -> (bool, Option<u64>) {
    let target_id = delta_patch.message_id();
    if let Some(target) = messages.iter().find(|m| m.id == target_id) {
        let seq = Some(target.sequence);
        if target.status != ChatMessageStatus::Streaming {
            return (true, seq);
        }
        return (delta_patch.apply_to(messages), seq);
    }
    (false, None)
}

/// Stable sort for thread messages that keeps sequenced messages (`sequence != u64::MAX`)
/// ordered strictly by `sequence` and unsequenced pending placeholders (`sequence == u64::MAX`)
/// trailing in chronological `created_at` order (mapping zero timestamps to `u64::MAX` so
/// untimestamped synthetics never sort ahead of timestamped placeholders, and relying on Rust's
/// stable sort to preserve insertion order for same-millisecond sends such as steer+send or
/// unpadded `-9` vs `-10` counters).
pub(crate) fn sort_chat_messages_preserving_order(messages: &mut [ChatMessage]) {
    messages.sort_by_key(|m| {
        if m.sequence == u64::MAX {
            let ts = if m.created_at == 0 {
                u64::MAX
            } else {
                m.created_at
            };
            (u64::MAX, ts)
        } else {
            (m.sequence, 0)
        }
    });
}

/// Monotonically merge incoming `chat.messages.list` messages into `messages` (used by both
/// Desktop and Mobile/WebUI). Preserves terminal statuses, longer in-flight `ChatDelta` chunks,
/// newer real messages (`sequence > max_incoming_seq`), and unmatched optimistic/offline
/// placeholders deduplicated by `id` or `client_request_key` in original insertion order.
pub(crate) fn merge_chat_messages_monotonic(
    messages: &mut Vec<ChatMessage>,
    incoming: Vec<ChatMessage>,
    is_full_page: bool,
) {
    let prev = std::mem::take(messages);
    if is_full_page {
        let max_incoming_seq = incoming
            .iter()
            .filter(|m| !is_placeholder_message(m))
            .map(|m| m.sequence)
            .max()
            .unwrap_or(0);
        // Preserve `prev` insertion order in `prev_slots` with ID and placeholder-key lookups
        // instead of iterating a `BTreeMap` by `id` (which would sort pending placeholders
        // alphabetically, scrambling e.g. `chat-steer` vs `chat-send`, `-9` vs `-10`, or
        // `offline:` vs `optimistic:`).
        let mut prev_slots: Vec<Option<ChatMessage>> = Vec::with_capacity(prev.len());
        let mut prev_idx_by_id: BTreeMap<String, usize> = BTreeMap::new();
        let mut prev_placeholder_idx_by_key: BTreeMap<String, usize> = BTreeMap::new();
        for msg in prev {
            let matched_idx = prev_idx_by_id.get(&msg.id).copied().or_else(|| {
                placeholder_request_key(&msg)
                    .and_then(|k| prev_placeholder_idx_by_key.get(k).copied())
            });
            if let Some(idx) = matched_idx {
                if let Some(existing) = prev_slots[idx].as_mut() {
                    let merged_msg = canban_sync::merge_chat_message_monotonic(existing, &msg);
                    prev_idx_by_id.insert(merged_msg.id.clone(), idx);
                    if let Some(k) = placeholder_request_key(&merged_msg) {
                        prev_placeholder_idx_by_key.insert(k.to_owned(), idx);
                    }
                    *existing = merged_msg;
                }
            } else {
                let idx = prev_slots.len();
                prev_idx_by_id.insert(msg.id.clone(), idx);
                if let Some(k) = placeholder_request_key(&msg) {
                    prev_placeholder_idx_by_key.insert(k.to_owned(), idx);
                }
                prev_slots.push(Some(msg));
            }
        }
        let mut merged: Vec<ChatMessage> = Vec::with_capacity(incoming.len().max(prev_slots.len()));
        let mut incoming_placeholders: Vec<ChatMessage> = Vec::new();
        for inc in incoming {
            let inc_is_placeholder = is_placeholder_message(&inc);
            if !inc_is_placeholder {
                if let Some(key) = inc.client_request_key.as_deref() {
                    merged.retain(|m| {
                        !(is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key))
                    });
                    incoming_placeholders.retain(|m| m.client_request_key.as_deref() != Some(key));
                }
                let chosen = if let Some(idx) = prev_idx_by_id.remove(&inc.id) {
                    if let Some(existing) = prev_slots[idx].take() {
                        canban_sync::merge_chat_message_monotonic(&existing, &inc)
                    } else {
                        inc
                    }
                } else {
                    inc
                };
                if let Some(slot) = merged.iter_mut().find(|m| m.id == chosen.id) {
                    *slot = canban_sync::merge_chat_message_monotonic(slot, &chosen);
                } else {
                    merged.push(chosen);
                }
            } else {
                if let Some(key) = inc.client_request_key.as_deref()
                    && (merged.iter().any(|m| {
                        !is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key)
                    }) || prev_slots.iter().flatten().any(|m| {
                        !is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key)
                    }))
                {
                    continue;
                }
                let inc_key = placeholder_request_key(&inc).map(str::to_owned);
                let matched_idx = prev_idx_by_id.get(&inc.id).copied().or_else(|| {
                    inc_key
                        .as_deref()
                        .and_then(|k| prev_placeholder_idx_by_key.get(k).copied())
                });
                if let Some(idx) = matched_idx {
                    if prev_slots[idx].as_ref().is_some_and(is_placeholder_message) {
                        // Merge in place (matching by `id` or `client_request_key`) so `prev`
                        // placeholders never duplicate or jump ahead of earlier placeholders.
                        if let Some(existing) = prev_slots[idx].as_mut() {
                            let merged_msg =
                                canban_sync::merge_chat_message_monotonic(existing, &inc);
                            prev_idx_by_id.insert(merged_msg.id.clone(), idx);
                            if let Some(k) = placeholder_request_key(&merged_msg) {
                                prev_placeholder_idx_by_key.insert(k.to_owned(), idx);
                            }
                            *existing = merged_msg;
                        }
                    } else {
                        prev_idx_by_id.remove(&inc.id);
                        let chosen = if let Some(existing) = prev_slots[idx].take() {
                            canban_sync::merge_chat_message_monotonic(&existing, &inc)
                        } else {
                            inc
                        };
                        if let Some(slot) = merged.iter_mut().find(|m| m.id == chosen.id) {
                            *slot = canban_sync::merge_chat_message_monotonic(slot, &chosen);
                        } else {
                            merged.push(chosen);
                        }
                    }
                } else if let Some(slot) = incoming_placeholders.iter_mut().find(|m| {
                    m.id == inc.id
                        || (inc_key.is_some()
                            && m.client_request_key.as_deref() == inc_key.as_deref())
                }) {
                    *slot = canban_sync::merge_chat_message_monotonic(slot, &inc);
                } else {
                    incoming_placeholders.push(inc);
                }
            }
        }
        // Preserve strictly newer `ChatDelta` messages (arrived while slow full-page RPC was in flight)
        // and any unmatched optimistic/offline/streaming placeholders in original insertion order.
        let push_placeholder = |merged: &mut Vec<ChatMessage>, ph: ChatMessage| {
            let matched_real_by_id = merged
                .iter()
                .any(|m| !is_placeholder_message(m) && m.id == ph.id);
            let matched_real_by_key = ph.client_request_key.as_deref().is_some_and(|key| {
                merged.iter().any(|m| {
                    !is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key)
                })
            });
            if matched_real_by_id || matched_real_by_key {
                return;
            }
            let ph_key = placeholder_request_key(&ph);
            if let Some(existing) = merged.iter_mut().find(|m| {
                m.id == ph.id
                    || (ph_key.is_some()
                        && is_placeholder_message(m)
                        && m.client_request_key.as_deref() == ph_key)
            }) {
                *existing = canban_sync::merge_chat_message_monotonic(existing, &ph);
            } else {
                merged.push(ph);
            }
        };
        for leftover in prev_slots.into_iter().flatten() {
            if is_placeholder_message(&leftover) {
                push_placeholder(&mut merged, leftover);
            } else if leftover.sequence > max_incoming_seq
                && !merged.iter().any(|m| m.id == leftover.id)
            {
                merged.push(leftover);
            }
        }
        for ph in incoming_placeholders {
            push_placeholder(&mut merged, ph);
        }
        sort_chat_messages_preserving_order(&mut merged);
        *messages = merged;
    } else {
        let mut merged = prev;
        for inc in incoming {
            let inc_is_placeholder = is_placeholder_message(&inc);
            if !inc_is_placeholder && let Some(key) = inc.client_request_key.as_deref() {
                merged.retain(|m| {
                    !(is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key))
                });
            } else if inc_is_placeholder
                && let Some(key) = inc.client_request_key.as_deref()
                && merged.iter().any(|m| {
                    !is_placeholder_message(m) && m.client_request_key.as_deref() == Some(key)
                })
            {
                continue;
            }
            let inc_key = placeholder_request_key(&inc);
            if let Some(existing) = merged.iter_mut().find(|m| {
                m.id == inc.id
                    || (inc_key.is_some()
                        && is_placeholder_message(m)
                        && m.client_request_key.as_deref() == inc_key)
            }) {
                *existing = canban_sync::merge_chat_message_monotonic(existing, &inc);
            } else {
                merged.push(inc);
            }
        }
        sort_chat_messages_preserving_order(&mut merged);
        *messages = merged;
    }
}

/// Deterministic `client_request_key` derived from one or more queued items' stable IDs.
pub(crate) fn queue_items_request_key(items: &[QueuedChatMessage]) -> Option<String> {
    match items {
        [] => None,
        [single] => Some(single.id.clone()),
        many => Some(
            many.iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>()
                .join("+"),
        ),
    }
}

/// Computes the effective settled sequence for `settled_msg`, accounting for concurrent mid-turn
/// `N+1` messages (`RichEmbed`, `ActionCard`, system/workflow notices, or pre-finalization
/// `chat.steer`) without absorbing genuinely newer user/external turns started at or after
/// `settled_msg.updated_at`.
pub(crate) fn compute_settled_turn_sequence(
    snapshot: &Snapshot,
    thread_id: &str,
    messages: &[ChatMessage],
    settled_msg: &ChatMessage,
) -> u64 {
    let is_post_settlement_trigger = |m: &ChatMessage| -> bool {
        let is_user_like = matches!(
            m.sender_kind,
            ChatSenderKind::User | ChatSenderKind::External
        );
        if is_user_like {
            !(m.created_at > 0
                && settled_msg.updated_at > 0
                && m.created_at < settled_msg.updated_at)
        } else if m.sender_id.starts_with("schedule:") {
            true
        } else {
            !(m.created_at > 0
                && settled_msg.updated_at > 0
                && m.created_at <= settled_msg.updated_at)
        }
    };

    let post_settlement_bound = messages
        .iter()
        .filter(|m| {
            !is_placeholder_message(m)
                && m.sequence > settled_msg.sequence
                && is_post_settlement_trigger(m)
        })
        .map(|m| m.sequence)
        .min();

    let mut seq = settled_msg.sequence;
    for msg in messages {
        if is_placeholder_message(msg) || msg.sequence <= seq {
            continue;
        }
        if post_settlement_bound.is_some_and(|bound| msg.sequence >= bound) {
            continue;
        }
        if !is_post_settlement_trigger(msg) {
            seq = seq.max(msg.sequence);
        }
    }
    if post_settlement_bound.is_none()
        && let Some(summary) = snapshot.chat_threads.iter().find(|t| t.id == thread_id)
        && summary.last_sequence > seq
        && summary.last_message_at > 0
        && settled_msg.updated_at > 0
        && summary.last_message_at < settled_msg.updated_at
    {
        seq = seq.max(summary.last_sequence);
    }
    seq
}

/// Whether `marker` from a terminal `ChatDelta` supersedes stale `active_acp_state` in `snapshot`.
pub fn snapshot_active_suppressed_by_settled(
    snapshot: &Snapshot,
    thread_id: &str,
    marker: &SettledTurnMarker,
) -> bool {
    let snap_last_seq = snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .map_or(0, |t| t.last_sequence);
    marker.sequence == 0 || snap_last_seq <= marker.sequence
}

/// Clears `ui.chats.settled_turns` entries once `snapshot` has caught up (either no longer active
/// or advanced past the settled turn's sequence into a newer turn), or when the thread has been
/// deleted from `snapshot.chat_threads` and is no longer active.
pub(crate) fn reconcile_settled_turns_with_snapshot(ui: Ui, snapshot: &Snapshot) {
    let Some(mut map) = ui.chats.settled_turns.try_get() else {
        return;
    };
    if map.is_empty() {
        return;
    }
    let before = map.len();
    map.retain(|tid, marker| {
        let snap_active = thread_is_streaming(snapshot, tid, &[]);
        let Some(thread) = snapshot.chat_threads.iter().find(|t| t.id == *tid) else {
            return snap_active;
        };
        let snap_last_seq = thread.last_sequence;
        if marker.sequence == 0 {
            snap_active
        } else if snap_last_seq < marker.sequence {
            true
        } else {
            snap_active && snap_last_seq <= marker.sequence
        }
    });
    if map.len() != before {
        let _ = ui.chats.settled_turns.try_set(map);
    }
}

/// Pure predicate deciding whether a background `chat.messages.list` fetch can be skipped
/// because the cached thread state is already caught up with `snapshot.chat_threads`.
pub fn should_skip_thread_fetch(
    snapshot: &Snapshot,
    thread_id: &str,
    entry: &ThreadMessagesState,
    pending_turn: bool,
    force_reload: bool,
) -> bool {
    if force_reload || !entry.initialized || pending_turn {
        return false;
    }
    if thread_is_streaming(snapshot, thread_id, &entry.messages) {
        return false;
    }
    snapshot
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .is_some_and(|summary| entry.highwater_sequence >= summary.last_sequence)
}

/// UI-aware skip check that also respects `ui.chats.settled_turns` so a stale `active_acp_state`
/// after a terminal `ChatDelta` never forces a redundant `chat.messages.list` fetch.
pub(crate) fn should_skip_thread_fetch_in_ui(
    ui: Ui,
    thread_id: &str,
    entry: &ThreadMessagesState,
    force_reload: bool,
) -> bool {
    let pending_turn = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.contains_key(thread_id));
    if force_reload || !entry.initialized || pending_turn {
        return false;
    }
    if entry
        .messages
        .iter()
        .any(|m| m.status == ChatMessageStatus::Streaming)
    {
        return false;
    }
    let settled = ui
        .chats
        .settled_turns
        .with_untracked(|m| m.get(thread_id).cloned());
    ui.snapshot.with_untracked(|snapshot| {
        let suppressed = settled.as_ref().is_some_and(|marker| {
            snapshot_active_suppressed_by_settled(snapshot, thread_id, marker)
        });
        if !suppressed && thread_is_streaming(snapshot, thread_id, &[]) {
            return false;
        }
        snapshot
            .chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .is_some_and(|summary| entry.highwater_sequence >= summary.last_sequence)
    })
}

pub fn load_thread_messages(ui: Ui, thread_id: String, incremental: bool) {
    load_thread_messages_inner(ui, thread_id, incremental, !incremental);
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
        ui.chats.pending_thread_reloads.with(|set| {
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

    ui.chats.pending_thread_reloads.with(|set| {
        set.remove(&thread_id);
    });
    const DESKTOP_MESSAGES_PAGE_LIMIT: u64 = 100;
    let (after_seq, was_initialized) = ui.chats.threads.with_untracked(|map| {
        let st = map.get(&thread_id);
        let init = st.is_some_and(|s| s.initialized);
        let after = if incremental {
            st.filter(|s| s.initialized && s.highwater_sequence > 0)
                .and_then(|s| {
                    let cursor = incremental_fetch_cursor(&s.messages, s.highwater_sequence);
                    (cursor > 0
                        && s.highwater_sequence
                            .saturating_sub(cursor.saturating_sub(1))
                            < DESKTOP_MESSAGES_PAGE_LIMIT)
                        .then_some(cursor)
                })
        } else {
            None
        };
        (after, init)
    });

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
                let incoming_session_usage: Option<canban_types::SessionTokenUsage> = val
                    .get("session_usage")
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                let has_session_usage_field = val.get("session_usage").is_some();
                let mut latest_seq = 0u64;
                let mut prev_hw_before_merge = 0u64;
                let mut new_hw_after_merge = 0u64;
                let mut confirmed_keys: Vec<String> = Vec::new();
                let mut saw_real_assistant = false;
                let mut newly_settled: Option<(ChatMessage, Vec<ChatMessage>)> = None;
                let alive = if ui.chats.epoch.try_get().is_some() {
                    let pending_turn = ui
                        .chats
                        .pending_turns
                        .with_untracked(|m| m.get(&tid_cb).cloned());
                    ui.chats.syncing_threads.update(|s| {
                        s.remove(&tid_cb);
                    });
                    let mut idle_after_turn_start = false;
                    if has_session_usage_field {
                        ui.chats.session_usage.update(|map| {
                            if let Some(su) = incoming_session_usage {
                                map.insert(tid_cb.clone(), su);
                            } else {
                                map.remove(&tid_cb);
                            }
                        });
                    }
                    ui.chats.threads.update(|map| {
                        let entry = map.entry(tid_cb.clone()).or_default();
                        let prev_highwater = entry.highwater_sequence;
                        prev_hw_before_merge = prev_highwater;
                        let prev_streaming_ids: Vec<String> = entry
                            .messages
                            .iter()
                            .filter(|m| {
                                !is_placeholder_message(m)
                                    && m.sender_kind != ChatSenderKind::User
                                    && m.status == ChatMessageStatus::Streaming
                            })
                            .map(|m| m.id.clone())
                            .collect();
                        entry.loading = false;
                        entry.initialized = true;
                        entry.error.clear();
                        for msg in &incoming {
                            if let Some(key) = msg.client_request_key.as_deref() {
                                confirmed_keys.push(key.to_owned());
                            }
                            if msg.sender_kind != ChatSenderKind::User
                                && let Some(ref pending) = pending_turn
                            {
                                let matches_assistant_id = pending
                                    .assistant_message_id
                                    .as_deref()
                                    .is_some_and(|aid| msg.id == aid);
                                let strictly_newer = !is_placeholder_message(msg)
                                    && msg.sequence > prev_highwater.max(pending.baseline_sequence);
                                if matches_assistant_id || strictly_newer {
                                    saw_real_assistant = true;
                                }
                            }
                        }
                        merge_chat_messages_monotonic(
                            &mut entry.messages,
                            incoming,
                            after_seq.is_none(),
                        );
                        if after_seq.is_none()
                            && let Some(more) = incoming_has_more
                        {
                            entry.has_more_before = more;
                        }
                        entry.highwater_sequence = entry
                            .messages
                            .iter()
                            .filter(|m| !is_placeholder_message(m))
                            .map(|m| m.sequence)
                            .max()
                            .unwrap_or(entry.highwater_sequence);
                        new_hw_after_merge = entry.highwater_sequence;
                        trim_thread_messages(entry);
                        latest_seq = settled_highwater_sequence(&entry.messages);
                        let has_streaming_after = entry
                            .messages
                            .iter()
                            .any(|m| m.status == ChatMessageStatus::Streaming);
                        if !has_streaming_after && let Some(ref pending) = pending_turn {
                            let saw_turn_user_msg = entry.messages.iter().any(|m| {
                                m.client_request_key.as_deref()
                                    == Some(pending.request_key.as_str())
                            });
                            let acp_active = ui.snapshot.with_untracked(|snap| {
                                thread_active_acp_state(snap, &tid_cb).is_some()
                            });
                            if !acp_active && saw_turn_user_msg {
                                idle_after_turn_start = true;
                            }
                        }
                        if !prev_streaming_ids.is_empty()
                            && !has_streaming_after
                            && let Some(settled_msg) = entry
                                .messages
                                .iter()
                                .filter(|m| {
                                    prev_streaming_ids.iter().any(|id| id == &m.id)
                                        && m.status != ChatMessageStatus::Streaming
                                })
                                .max_by_key(|m| m.sequence)
                                .cloned()
                        {
                            newly_settled = Some((settled_msg, entry.messages.clone()));
                        }
                    });
                    if saw_real_assistant || idle_after_turn_start {
                        ui.chats.pending_turns.update(|m| {
                            m.remove(&tid_cb);
                        });
                    }
                    if let Some((settled_msg, msgs)) = newly_settled {
                        let has_active_pending_turn = ui
                            .chats
                            .pending_turns
                            .with_untracked(|m| m.contains_key(&tid_cb));
                        if !has_active_pending_turn {
                            let settled_seq = ui.snapshot.with_untracked(|snap| {
                                compute_settled_turn_sequence(snap, &tid_cb, &msgs, &settled_msg)
                            });
                            ui.chats.settled_turns.update(|m| {
                                let seq = m
                                    .get(&tid_cb)
                                    .map_or(settled_seq, |prev| settled_seq.max(prev.sequence));
                                m.insert(
                                    tid_cb.clone(),
                                    SettledTurnMarker {
                                        message_id: settled_msg.id,
                                        sequence: seq,
                                    },
                                );
                            });
                            ui.chats.stopping_threads.update(|s| {
                                s.remove(&tid_cb);
                            });
                            ui.chats.queued_stop_threads.update(|s| {
                                s.remove(&tid_cb);
                            });
                        }
                    }
                    if !confirmed_keys.is_empty() {
                        ui.chats.offline_queued_messages.update(|m| {
                            if let Some(set) = m.get_mut(&tid_cb) {
                                for key in &confirmed_keys {
                                    set.remove(key);
                                    set.remove(&format!("optimistic:{key}"));
                                }
                                if set.is_empty() {
                                    m.remove(&tid_cb);
                                }
                            }
                        });
                    }
                    notify_thread_messages_synced(ui, &tid_cb);
                    touch_thread_lru(ui, &tid_cb);
                    evict_chat_thread_cache_lru(ui);
                    // If an incremental catch-up (e.g. after long sleep) returned a partial page
                    // (`>100` messages or `>1 MiB` `truncated_by_bytes`) and made monotonic progress,
                    // queue a follow-up incremental fetch so the newest messages are never stranded.
                    if after_seq.is_some() && new_hw_after_merge > prev_hw_before_merge {
                        let target_last_seq = response_last_seq.unwrap_or_else(|| {
                            ui.snapshot.with_untracked(|snap| {
                                snap.chat_threads
                                    .iter()
                                    .find(|t| t.id == tid_cb)
                                    .map_or(0, |t| t.last_sequence)
                            })
                        });
                        if truncated_by_bytes || target_last_seq > new_hw_after_merge {
                            ui.chats.pending_thread_reloads.with(|set| {
                                set.insert(tid_cb.clone());
                            });
                        }
                    }
                    true
                } else {
                    false
                };
                if alive && latest_seq > 0 && is_thread_viewed_on_chats(ui, &tid_cb) {
                    mark_thread_read(ui, tid_cb.clone(), latest_seq);
                }
                alive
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

/// Highest message sequence that has settled (not a placeholder, valid server sequence, and not still `Streaming`).
/// Ensures thinking/offline placeholders never advance `last_read_sequence` prematurely or leak `u64::MAX`.
fn settled_highwater_sequence(messages: &[ChatMessage]) -> u64 {
    messages
        .iter()
        .filter(|m| {
            !is_placeholder_message(m)
                && m.sequence <= i64::MAX as u64
                && m.status != ChatMessageStatus::Streaming
        })
        .map(|m| m.sequence)
        .max()
        .unwrap_or(0)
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
        .images_by_thread
        .with_untracked(|map| map.get(thread_id).cloned().unwrap_or_default())
}

fn clear_thread_composer(ui: Ui, thread_id: &str) {
    let tid = thread_id.to_owned();
    batch(move || {
        let is_selected = ui.chats.selected_thread.try_get().as_deref() == Some(tid.as_str());
        if is_selected {
            let _ = ui.chats.draft.try_set(String::new());
            let _ = ui.chats.pending_send_key.try_set(None);
        }
        if let Some(mut m) = ui.chats.drafts_by_thread.try_get() {
            m.remove(&tid);
            let _ = ui.chats.drafts_by_thread.try_set(m);
        }
        if let Some(mut m) = ui.chats.pending_send_keys_by_thread.try_get() {
            m.remove(&tid);
            let _ = ui.chats.pending_send_keys_by_thread.try_set(m);
        }
        if let Some(mut m) = ui.chats.images_by_thread.try_get() {
            m.remove(&tid);
            let _ = ui.chats.images_by_thread.try_set(m);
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

/// Reactive streaming check (subscribes to `pending_turns`, `threads`, `settled_turns`, `snapshot`).
/// Immediately returns `false` once a terminal `ChatDelta` records a `settled_turns` marker,
/// without waiting for stale `snapshot.active_acp_state` to refresh.
pub fn thread_is_streaming_reactive(ui: Ui, thread_id: &str) -> bool {
    if thread_id.is_empty() {
        return false;
    }
    let pending_turn = ui.chats.pending_turns.with(|m| m.contains_key(thread_id));
    if pending_turn {
        return true;
    }
    let msg_streaming = ui.chats.threads.with(|m| {
        m.get(thread_id).is_some_and(|st| {
            st.messages
                .iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        })
    });
    if msg_streaming {
        return true;
    }
    let settled = ui.chats.settled_turns.with(|m| m.get(thread_id).cloned());
    ui.snapshot.with(|snap| {
        if let Some(ref marker) = settled
            && snapshot_active_suppressed_by_settled(snap, thread_id, marker)
        {
            return false;
        }
        thread_is_streaming(snap, thread_id, &[])
    })
}

pub fn thread_is_streaming_in_ui(ui: Ui, thread_id: &str) -> bool {
    if thread_id.is_empty() {
        return false;
    }
    let pending_turn = ui
        .chats
        .pending_turns
        .with_untracked(|m| m.contains_key(thread_id));
    if pending_turn {
        return true;
    }
    let msg_streaming = ui.chats.threads.with_untracked(|m| {
        m.get(thread_id).is_some_and(|st| {
            st.messages
                .iter()
                .any(|msg| msg.status == ChatMessageStatus::Streaming)
        })
    });
    if msg_streaming {
        return true;
    }
    let settled = ui
        .chats
        .settled_turns
        .with_untracked(|m| m.get(thread_id).cloned());
    ui.snapshot.with_untracked(|snap| {
        if let Some(ref marker) = settled
            && snapshot_active_suppressed_by_settled(snap, thread_id, marker)
        {
            return false;
        }
        thread_is_streaming(snap, thread_id, &[])
    })
}

pub fn is_selected_thread_streaming(ui: Ui) -> bool {
    let tid = ui.chats.selected_thread.get_untracked();
    thread_is_streaming_in_ui(ui, &tid)
}

pub fn is_message_offline_queued(ui: Ui, thread_id: &str, msg: &ChatMessage) -> bool {
    ui.chats.offline_queued_messages.with(|m| {
        m.get(thread_id).is_some_and(|set| {
            set.contains(&msg.id)
                || msg
                    .client_request_key
                    .as_deref()
                    .is_some_and(|k| set.contains(k))
        })
    })
}

pub fn caret_on_first_line(text: &str, line: u32) -> bool {
    line == 0 || !text.contains('\n')
}

pub fn caret_on_last_line(text: &str, line: u32) -> bool {
    let last_line = text.bytes().filter(|&b| b == b'\n').count() as u32;
    line >= last_line
}

pub fn push_input_history(ui: Ui, text: &str) {
    let _ = ui.chats.input_history.try_with(|h| h.push(text));
}

pub fn reset_input_history_cursor(ui: Ui) {
    let _ = ui.chats.input_history.try_with(InputHistory::reset_cursor);
}

pub fn is_browsing_input_history(ui: Ui) -> bool {
    ui.chats
        .input_history
        .try_with(|h| h.is_browsing())
        .unwrap_or(false)
}

/// Handle composer `Up` navigation:
/// 1. When not browsing history and the composer is empty while a FIFO queue exists,
///    pops the queued head back into the composer (preserving existing queued-edit UX).
/// 2. Otherwise navigates to the previous submitted prompt in `InputHistory`, stashing
///    the user's live draft on first entry.
pub fn composer_history_up(ui: Ui) -> Option<String> {
    let tid = ui.chats.selected_thread.get_untracked();
    let current_draft = ui.chats.draft.get_untracked();
    let browsing = is_browsing_input_history(ui);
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
    ui.chats.draft.set(next.clone());
    Some(next)
}

/// Handle composer `Down` navigation through `InputHistory`, restoring the stashed live draft
/// when stepping past the newest entry.
pub fn composer_history_down(ui: Ui) -> Option<String> {
    let current_draft = ui.chats.draft.get_untracked();
    let next = ui
        .chats
        .input_history
        .try_with(|h| h.navigate_down(&current_draft))
        .flatten()?;
    ui.chats.draft.set(next.clone());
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
    let restore_items = items.clone();
    let combined_text = items
        .iter()
        .map(|i| i.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let combined_images: Vec<ChatImageAttachment> =
        items.into_iter().flat_map(|i| i.images).collect();
    send_payload_with_queue_restore(
        ui,
        thread_id,
        combined_text,
        combined_images,
        "chat.steer",
        false,
        restore_items,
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
    send_payload_with_queue_restore_and_error(
        ui,
        thread_id,
        trimmed,
        Vec::new(),
        "chat.send",
        false,
        Vec::new(),
        on_error,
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

pub fn send_payload(
    ui: Ui,
    thread_id: String,
    text: String,
    images: Vec<ChatImageAttachment>,
    method: &'static str,
    clear_composer: bool,
) {
    send_payload_with_queue_restore(
        ui,
        thread_id,
        text,
        images,
        method,
        clear_composer,
        Vec::new(),
    );
}

fn send_payload_with_queue_restore(
    ui: Ui,
    thread_id: String,
    text: String,
    images: Vec<ChatImageAttachment>,
    method: &'static str,
    clear_composer: bool,
    restore_queue: Vec<QueuedChatMessage>,
) {
    send_payload_with_queue_restore_and_error(
        ui,
        thread_id,
        text,
        images,
        method,
        clear_composer,
        restore_queue,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn send_payload_with_queue_restore_and_error(
    ui: Ui,
    thread_id: String,
    text: String,
    images: Vec<ChatImageAttachment>,
    method: &'static str,
    clear_composer: bool,
    restore_queue: Vec<QueuedChatMessage>,
    on_error: Option<Box<dyn FnOnce(String) + 'static>>,
) {
    if thread_id.is_empty() || (text.trim().is_empty() && images.is_empty()) {
        return;
    }
    if clear_composer || restore_queue.is_empty() {
        push_input_history(ui, &text);
    }
    let now_ms = ui.now_ms();
    let payload_fp = send_payload_fingerprint_attachments(&text, &images);
    let req_key = if !clear_composer && !restore_queue.is_empty() {
        queue_items_request_key(&restore_queue).unwrap_or_else(|| {
            ui.chats.next_request_key(
                if method == "chat.steer" {
                    "chat-steer"
                } else {
                    "chat-send"
                },
                now_ms,
            )
        })
    } else if clear_composer && matches!(method, "chat.send" | "chat.steer") {
        let is_selected = ui.chats.selected_thread.try_get().as_deref() == Some(thread_id.as_str());
        let existing = ui
            .chats
            .pending_send_keys_by_thread
            .with_untracked(|m| m.get(&thread_id).cloned())
            .or_else(|| {
                is_selected
                    .then(|| ui.chats.pending_send_key.get_untracked())
                    .flatten()
            })
            .filter(|(_, fp)| fp == &payload_fp)
            .map(|(k, _)| k);
        existing.unwrap_or_else(|| {
            let prefix = if method == "chat.steer" {
                "chat-steer"
            } else {
                "chat-send"
            };
            let k = ui.chats.next_request_key(prefix, now_ms);
            let entry = (k.clone(), payload_fp.clone());
            ui.chats.pending_send_keys_by_thread.update(|m| {
                m.insert(thread_id.clone(), entry.clone());
            });
            if is_selected {
                ui.chats.pending_send_key.set(Some(entry));
            }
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

    let mut params = json!({
        "thread_id": thread_id,
        "text": text,
        "client_request_key": req_key,
    });
    if let Some(host_id) = remote_host_for_thread(ui, &thread_id) {
        params["host_id"] = json!(host_id);
    }
    if !images.is_empty() {
        let encoded: Vec<Value> = images
            .iter()
            .map(ChatImageAttachment::to_rpc_json)
            .collect();
        params["images"] = Value::Array(encoded);
    }

    let trigger_turn = params
        .get("trigger_turn")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    ui.chats.cancelled_threads.update(|s| {
        s.remove(&thread_id);
    });
    ui.chats.settled_turns.update(|m| {
        m.remove(&thread_id);
    });
    ui.chats.stopping_threads.update(|s| {
        s.remove(&thread_id);
    });
    ui.chats.queued_stop_threads.update(|s| {
        s.remove(&thread_id);
    });
    ui.chats.clear_suppress_next_drain(&thread_id);

    // 0ms optimistic pending user message bubble + immediate pending-turn streaming state
    // so Composer switches to Stop + Queue immediately and rapid Enter routes to queue.
    let opt_id = format!("optimistic:{req_key}");
    let mut opt_parts = Vec::new();
    if !text.trim().is_empty() {
        opt_parts.push(ChatContentPart::Text {
            text: text.trim().to_owned(),
        });
    }
    for img in &images {
        opt_parts.push(ChatContentPart::Image {
            name: img.name.clone(),
            mime_type: img.mime_type.clone(),
            data_base64: img.data_base64.clone(),
            width: None,
            height: None,
        });
    }
    let opt_msg = ChatMessage {
        id: opt_id.clone(),
        thread_id: thread_id.clone(),
        sequence: u64::MAX,
        client_request_key: Some(req_key.clone()),
        sender_kind: ChatSenderKind::User,
        sender_id: "user".into(),
        profile_id: None,
        external_sender: None,
        parts: opt_parts,
        status: ChatMessageStatus::Completed,
        created_at: now_ms,
        updated_at: now_ms,
    };
    if trigger_turn {
        let cached_highwater = ui
            .chats
            .threads
            .with_untracked(|map| map.get(&thread_id).map_or(0, |st| st.highwater_sequence));
        let snap_seq = ui.snapshot.with_untracked(|s| {
            s.chat_threads
                .iter()
                .find(|t| t.id == thread_id)
                .map_or(0, |t| t.last_sequence)
        });
        ui.chats.pending_turns.update(|m| {
            m.insert(
                thread_id.clone(),
                PendingTurnState {
                    started_at_ms: now_ms,
                    request_key: req_key.clone(),
                    assistant_message_id: None,
                    baseline_sequence: cached_highwater.max(snap_seq),
                    is_native_steer: false,
                },
            );
        });
    }
    ui.chats.threads.update(|map| {
        let entry = map.entry(thread_id.clone()).or_default();
        if !entry.messages.iter().any(|m| m.id == opt_msg.id) {
            entry.messages.push(opt_msg);
        }
        entry.initialized = true;
        trim_thread_messages(entry);
    });
    notify_thread_messages_synced(ui, &thread_id);
    touch_thread_lru(ui, &thread_id);
    evict_chat_thread_cache_lru(ui);
    let saved_text = text.clone();
    let saved_images = images.clone();
    let saved_pending_send_key = if clear_composer && matches!(method, "chat.send" | "chat.steer") {
        Some((req_key.clone(), payload_fp))
    } else {
        None
    };
    if clear_composer {
        clear_thread_composer(ui, &thread_id);
    }

    let tid_cb = thread_id.clone();
    let opt_id_cb = opt_id;
    let req_key_cb = req_key;
    let bot_sender_id = ui
        .snapshot
        .with_untracked(|s| bot_for_thread(s, &thread_id).map(|b| b.id))
        .unwrap_or_else(|| MAIN_BOT_ID.to_owned());
    dispatch_complete_concurrent(ui, method, params, move |res| match res {
        Ok(val) => {
            let optimistic_online = val["optimistic_online"] == true;
            let offline_queued = crate::presenter::is_true_offline_queued(&val);
            if offline_queued {
                // Offline-queued send: do not show fake streaming and never delete the user bubble.
                let _ = ui.chats.suppress_next_drain.try_with(|s| {
                    s.insert(tid_cb.clone());
                });
                if ui.chats.epoch.try_get().is_some() {
                    ui.chats.pending_turns.update(|m| {
                        if m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb) {
                            m.remove(&tid_cb);
                        }
                    });
                    if let Ok(msg) = serde_json::from_value::<ChatMessage>(val["message"].clone()) {
                        let msg_id = msg.id.clone();
                        ui.chats.threads.update(|map| {
                            let entry = map.entry(tid_cb.clone()).or_default();
                            if let Some(existing) =
                                entry.messages.iter_mut().find(|m| m.id == msg.id)
                            {
                                *existing =
                                    canban_sync::merge_chat_message_monotonic(existing, &msg);
                                entry.messages.retain(|m| {
                                    m.id == msg.id
                                        || !(m.id == opt_id_cb
                                            || (is_placeholder_message(m)
                                                && m.client_request_key.as_deref()
                                                    == Some(req_key_cb.as_str())))
                                });
                            } else if let Some(slot) = entry.messages.iter_mut().find(|m| {
                                m.id == opt_id_cb
                                    || (is_placeholder_message(m)
                                        && m.client_request_key.as_deref()
                                            == Some(req_key_cb.as_str()))
                            }) {
                                // Replace optimistic placeholder in place to preserve chronological order.
                                *slot = msg;
                            } else {
                                entry.messages.push(msg);
                            }
                            sort_chat_messages_preserving_order(&mut entry.messages);
                            entry.initialized = true;
                            trim_thread_messages(entry);
                        });
                        notify_thread_messages_synced(ui, &tid_cb);
                        ui.chats.offline_queued_messages.update(|m| {
                            let set = m.entry(tid_cb.clone()).or_default();
                            set.insert(msg_id);
                            set.insert(req_key_cb.clone());
                        });
                    } else {
                        ui.chats.offline_queued_messages.update(|m| {
                            let set = m.entry(tid_cb.clone()).or_default();
                            set.insert(opt_id_cb.clone());
                            set.insert(req_key_cb.clone());
                        });
                    }
                    touch_thread_lru(ui, &tid_cb);
                    evict_chat_thread_cache_lru(ui);
                }
                return;
            }
            if optimistic_online {
                // Online optimistic-first enqueue: keep `pending_turns` ("Thinking…") active
                // across slow WAN RTT until real WS deltas/completion arrive, and never mark as
                // offline-queued or suppress auto-drain.
                return;
            }

            let assistant_message_id = val["assistant_message_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let is_native_steer = val["native_steer"].as_bool() == Some(true);
            let mut hydrated = false;
            let mut hydrated_user_seq: Option<u64> = None;
            let mut already_has_post_steer_assistant = false;
            if ui.chats.epoch.try_get().is_some() {
                let should_push_assistant_placeholder = assistant_message_id.is_some()
                    && ui.chats.pending_turns.with_untracked(|m| {
                        m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb)
                    })
                    && !ui
                        .chats
                        .cancelled_threads
                        .with_untracked(|s| s.contains(&tid_cb));
                ui.chats.threads.update(|map| {
                    let entry = map.entry(tid_cb.clone()).or_default();
                    if let Ok(msg) = serde_json::from_value::<ChatMessage>(val["message"].clone()) {
                        if msg.sequence != u64::MAX {
                            hydrated_user_seq = Some(msg.sequence);
                        }
                        entry.messages.retain(|m| {
                            m.id != opt_id_cb
                                && m.client_request_key.as_deref() != Some(req_key_cb.as_str())
                        });
                        if let Some(existing) = entry.messages.iter_mut().find(|m| m.id == msg.id) {
                            *existing = canban_sync::merge_chat_message_monotonic(existing, &msg);
                        } else {
                            entry.messages.push(msg);
                        }
                        sort_chat_messages_preserving_order(&mut entry.messages);
                        entry.highwater_sequence = entry
                            .messages
                            .iter()
                            .filter(|m| !is_placeholder_message(m))
                            .map(|m| m.sequence)
                            .max()
                            .unwrap_or(entry.highwater_sequence);
                        entry.initialized = true;
                        hydrated = true;
                    }
                    if let Some(seq) = hydrated_user_seq {
                        already_has_post_steer_assistant = entry.messages.iter().any(|m| {
                            m.sender_kind != ChatSenderKind::User
                                && !is_placeholder_message(m)
                                && m.sequence > seq
                        });
                    }
                    if should_push_assistant_placeholder
                        && let Some(ref aid) = assistant_message_id
                        && !entry.messages.iter().any(|m| m.id == *aid)
                    {
                        let now_reply = ui.now_ms();
                        entry.messages.push(ChatMessage {
                            id: aid.clone(),
                            thread_id: tid_cb.clone(),
                            sequence: u64::MAX,
                            client_request_key: None,
                            sender_kind: ChatSenderKind::Bot,
                            sender_id: bot_sender_id.clone(),
                            profile_id: None,
                            external_sender: None,
                            parts: Vec::new(),
                            status: ChatMessageStatus::Streaming,
                            created_at: now_reply,
                            updated_at: now_reply,
                        });
                        entry.initialized = true;
                    }
                    trim_thread_messages(entry);
                });
                ui.chats.offline_queued_messages.update(|m| {
                    if let Some(set) = m.get_mut(&tid_cb) {
                        set.remove(&opt_id_cb);
                        set.remove(&req_key_cb);
                        if set.is_empty() {
                            m.remove(&tid_cb);
                        }
                    }
                });
                if let Some(aid) = assistant_message_id {
                    ui.chats.pending_turns.update(|m| {
                        if let Some(pending) = m.get_mut(&tid_cb)
                            && pending.request_key == req_key_cb
                        {
                            pending.assistant_message_id = Some(aid);
                        }
                    });
                } else if is_native_steer && !already_has_post_steer_assistant {
                    // Keep `pending_turns` armed across lazy post-steer rotation (and across
                    // native-steer rejection fallback `msg_A: Interrupted -> msg_B: Streaming`)
                    // so Stop never flashes to Send and queued messages never auto-drain early.
                    ui.chats.pending_turns.update(|m| {
                        if let Some(pending) = m.get_mut(&tid_cb)
                            && pending.request_key == req_key_cb
                        {
                            if let Some(seq) = hydrated_user_seq {
                                pending.baseline_sequence = pending.baseline_sequence.max(seq);
                            }
                            pending.assistant_message_id = None;
                            pending.is_native_steer = true;
                        }
                    });
                } else {
                    ui.chats.pending_turns.update(|m| {
                        if m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb) {
                            m.remove(&tid_cb);
                        }
                    });
                }
                notify_thread_messages_synced(ui, &tid_cb);
                touch_thread_lru(ui, &tid_cb);
                evict_chat_thread_cache_lru(ui);
                if let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get()
                    && key_map.get(&tid_cb).map(|(k, _)| k.as_str()) == Some(req_key_cb.as_str())
                {
                    key_map.remove(&tid_cb);
                    let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
                }
            }
            if !hydrated {
                load_thread_messages_inner(ui, tid_cb, true, true);
            }
        }
        Err(err) => {
            ui.chats.mark_suppress_next_drain(&tid_cb);
            if let Some(cb) = on_error {
                cb(err.clone());
            }
            if ui.chats.epoch.try_get().is_some() {
                ui.chats.pending_turns.update(|m| {
                    if m.get(&tid_cb).is_some_and(|p| p.request_key == req_key_cb) {
                        m.remove(&tid_cb);
                    }
                });
                ui.chats.threads.update(|map| {
                    if let Some(entry) = map.get_mut(&tid_cb) {
                        entry.messages.retain(|m| m.id != opt_id_cb);
                    }
                });
                notify_thread_messages_synced(ui, &tid_cb);
            }
            if !restore_queue.is_empty()
                && let Some(mut q) = ui.chats.queued_messages.try_get()
            {
                let entry = q.entry(tid_cb.clone()).or_default();
                let mut restored = restore_queue;
                restored.append(entry);
                *entry = restored;
                let _ = ui.chats.queued_messages.try_set(q);
            }
            if clear_composer {
                let is_selected =
                    ui.chats.selected_thread.try_get().as_deref() == Some(tid_cb.as_str());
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
                // Only update `drafts_by_thread` when this thread is not actively being typed
                // into with a new unrelated draft, preventing stale text or idempotency keys
                // from overwriting/colliding with new user input.
                if (!is_selected || active_draft_empty)
                    && let Some(mut m) = ui.chats.drafts_by_thread.try_get()
                {
                    let was_empty = m.get(&tid_cb).is_none_or(|d| d.trim().is_empty());
                    if was_empty {
                        m.insert(tid_cb.clone(), saved_text);
                        restored_thread_draft = true;
                    }
                    let _ = ui.chats.drafts_by_thread.try_set(m);
                }
                if !saved_images.is_empty()
                    && (!is_selected || active_draft_empty)
                    && let Some(mut m) = ui.chats.images_by_thread.try_get()
                {
                    let imgs = m.entry(tid_cb.clone()).or_default();
                    if imgs.is_empty() {
                        *imgs = saved_images;
                        restored_thread_draft = true;
                        if is_selected {
                            restored_selected_composer = true;
                        }
                    }
                    let _ = ui.chats.images_by_thread.try_set(m);
                }
                if let Some(key) = saved_pending_send_key {
                    if restored_thread_draft
                        && let Some(mut key_map) = ui.chats.pending_send_keys_by_thread.try_get()
                    {
                        key_map.entry(tid_cb.clone()).or_insert_with(|| key.clone());
                        let _ = ui.chats.pending_send_keys_by_thread.try_set(key_map);
                    }
                    if restored_selected_composer
                        && ui.chats.pending_send_key.try_get().flatten().is_none()
                    {
                        let _ = ui.chats.pending_send_key.try_set(Some(key));
                    }
                }
            }
            ui.notify_error(format!("Failed to send message: {err}"));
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
    if ui
        .chats
        .stopping_threads
        .with_untracked(|s| s.contains(&thread_id))
    {
        return;
    }
    ui.chats.cancelled_threads.update(|s| {
        s.insert(thread_id.clone());
    });
    ui.chats.stopping_threads.update(|s| {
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
                ui.chats.stopping_threads.update(|s| {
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
                ui.chats.stopping_threads.update(|s| {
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
        if let Some(mut s) = ui.chats.resolving_actions.try_get() {
            s.remove(&aid_cb);
            let _ = ui.chats.resolving_actions.try_set(s);
        }
        match res {
            Ok(val) => {
                if val["offline_queued"] != true {
                    ui.record_committed_write("action.resolve", &val, &target_host);
                }
                ui.finish_in_flight(op_id, true, None);
                let _ = ui.chats.resolution_keys.try_with(|map| {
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
            let _ = ui.chats.expanded_tools_lru.try_with(|lru| {
                lru.retain(|k| k != &key);
            });
        } else {
            set.insert(key.clone());
            let _ = ui.chats.expanded_tools_lru.try_with(|lru| {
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
        let _ = ui.chats.expanded_tools_lru.try_with(|lru| {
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
    ui.chats.expanded_thinking.update(|set| {
        if set.remove(&key) {
            let _ = ui.chats.expanded_thinking_lru.try_with(|lru| {
                lru.retain(|k| k != &key);
            });
        } else {
            set.insert(key.clone());
            let _ = ui.chats.expanded_thinking_lru.try_with(|lru| {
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

fn default_create_bot_host(ui: Ui, requested: Option<String>) -> String {
    if let Some(explicit) = requested
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return explicit.to_owned();
    }
    let hosts = ui.hosts.get_untracked();
    if let Some(last) = ui
        .chats
        .last_created_bot_host
        .get_untracked()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let still_online = ui.snapshot.with_untracked(|snap| {
            ordered_target_hosts(snap, &hosts)
                .into_iter()
                .any(|h| h.id == last && !h.is_offline())
        });
        if still_online {
            return last.to_owned();
        }
    }
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

/// Qualifies a newly created entity ID returned from `bot.create` on `target_host` so it matches
/// `MultiHostClient` / `Snapshot::merge_remote_snapshot` (qualifying only when already qualified
/// in the snapshot or colliding with a different host's entity).
pub(crate) fn resolve_created_remote_entity_id<'a>(
    snap: &Snapshot,
    target_host: &str,
    raw_id: &str,
    existing_ids: impl IntoIterator<Item = &'a str>,
) -> String {
    let trimmed = raw_id.trim();
    if trimmed.is_empty()
        || target_host.is_empty()
        || target_host == "local"
        || canban_types::split_qualified_host_id(trimmed).is_some()
    {
        return trimmed.to_owned();
    }
    let qualified = canban_types::qualify_host_id(target_host, trimmed);
    if snap.entity_hosts.get(&qualified).map(String::as_str) == Some(target_host) {
        return qualified;
    }
    let collides_other_host = snap
        .entity_hosts
        .get(trimmed)
        .is_some_and(|owner| owner != target_host)
        || existing_ids
            .into_iter()
            .any(|existing| existing == trimmed && snap.host_of(existing) != target_host);
    if collides_other_host {
        qualified
    } else {
        trimmed.to_owned()
    }
}

/// Qualifies any colliding `bot`/`thread` IDs in a `bot.create` RPC response against `ui.snapshot`
/// so both `CommittedWrites::record` and optimistic hydration match `MultiHostClient` / `merge_remote_snapshot`.
pub fn qualify_created_bot_value(
    ui: Ui,
    val: &Value,
    target_host: &str,
) -> (Value, String, String) {
    let mut qualified = val.clone();
    let raw_bot_id = val["bot"]["id"].as_str().unwrap_or_default().to_owned();
    let raw_thread_id = val["thread"]["id"].as_str().unwrap_or_default().to_owned();

    let (resolved_bot_id, resolved_thread_id) = ui.snapshot.with_untracked(|snap| {
        let bid = resolve_created_remote_entity_id(
            snap,
            target_host,
            &raw_bot_id,
            snap.bots.iter().map(|b| b.id.as_str()),
        );
        let tid = if !raw_thread_id.is_empty() {
            resolve_created_remote_entity_id(
                snap,
                target_host,
                &raw_thread_id,
                snap.chat_threads.iter().map(|t| t.id.as_str()),
            )
        } else if bid.is_empty() {
            find_main_thread_id_for_host(snap, target_host)
        } else {
            let expected = fallback_bot_thread_id(&bid);
            resolve_created_remote_entity_id(
                snap,
                target_host,
                &expected,
                snap.chat_threads.iter().map(|t| t.id.as_str()),
            )
        };
        (bid, tid)
    });

    if !resolved_bot_id.is_empty()
        && let Some(bot_obj) = qualified.get_mut("bot").and_then(Value::as_object_mut)
    {
        bot_obj.insert("id".to_owned(), json!(&resolved_bot_id));
    }
    if let Some(thread_obj) = qualified.get_mut("thread").and_then(Value::as_object_mut) {
        if !resolved_thread_id.is_empty() {
            thread_obj.insert("id".to_owned(), json!(&resolved_thread_id));
        }
        if !resolved_bot_id.is_empty() {
            thread_obj.insert("bot_id".to_owned(), json!(&resolved_bot_id));
            if let Some(owner_obj) = thread_obj.get_mut("owner").and_then(Value::as_object_mut)
                && owner_obj.contains_key("bot_id")
            {
                owner_obj.insert("bot_id".to_owned(), json!(&resolved_bot_id));
            }
        }
    }

    (qualified, resolved_bot_id, resolved_thread_id)
}

/// Qualifies any colliding IDs in a `bot.create` response, records the qualified payload into
/// `CommittedWrites` (preventing cross-host clobber on overlay), and optimistically hydrates
/// `ui.snapshot`, returning `(resolved_bot_id, resolved_thread_id)`.
pub fn hydrate_and_record_created_bot(ui: Ui, val: &Value, target_host: &str) -> (String, String) {
    let (qualified, resolved_bot_id, resolved_thread_id) =
        qualify_created_bot_value(ui, val, target_host);
    ui.record_committed_write("bot.create", &qualified, target_host);
    hydrate_qualified_bot_response(
        ui,
        &qualified,
        target_host,
        resolved_bot_id,
        resolved_thread_id,
    )
}

fn hydrate_qualified_bot_response(
    ui: Ui,
    qualified: &Value,
    target_host: &str,
    resolved_bot_id: String,
    resolved_thread_id: String,
) -> (String, String) {
    let mut created_bot = serde_json::from_value::<Bot>(qualified["bot"].clone()).ok();
    let mut created_thread = serde_json::from_value::<ChatThread>(qualified["thread"].clone()).ok();

    if let Some(ref mut bot) = created_bot
        && !resolved_bot_id.is_empty()
    {
        bot.id = resolved_bot_id.clone();
    }
    if let Some(ref mut th) = created_thread {
        if !resolved_thread_id.is_empty() {
            th.id = resolved_thread_id.clone();
        }
        if !resolved_bot_id.is_empty() {
            th.bot_id = Some(resolved_bot_id.clone());
            if matches!(th.owner, ThreadOwner::Bot { .. }) {
                th.owner = ThreadOwner::Bot {
                    bot_id: resolved_bot_id.clone(),
                };
            }
        }
    }

    if (created_bot.is_some() || created_thread.is_some())
        && let Some(mut snap) = ui.snapshot.try_get()
    {
        if let Some(bot) = created_bot {
            if !target_host.is_empty() {
                snap.entity_hosts
                    .entry(bot.id.clone())
                    .or_insert_with(|| target_host.to_owned());
            }
            if !snap.bots.iter().any(|b| b.id == bot.id) {
                snap.bots.push(bot);
            }
        }
        if let Some(th) = created_thread {
            if !target_host.is_empty() {
                snap.entity_hosts
                    .entry(th.id.clone())
                    .or_insert_with(|| target_host.to_owned());
            }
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
                    created_at: th.created_at,
                });
            }
        }
        let _ = ui.snapshot.try_set(snap);
    }

    (resolved_bot_id, resolved_thread_id)
}

pub fn open_create_bot_drawer(ui: Ui) {
    open_create_bot_drawer_for_host(ui, None);
}

pub fn open_create_bot_drawer_for_host(ui: Ui, host_id: Option<String>) {
    #[cfg(not(target_arch = "wasm32"))]
    let pane = ui.focused_pane();
    #[cfg(target_arch = "wasm32")]
    let pane = ui;
    let target_host_id = default_create_bot_host(pane, host_id);
    ensure_acp_runtimes_for_host(pane, &target_host_id);
    let host_rt = acp_runtimes_for_host_untracked(pane, &target_host_id);
    let default_agent = default_agent_from_runtimes(&host_rt);
    batch(move || {
        if pane.page.get_untracked() != "chats" {
            pane.navigate("chats");
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            pane.files.sidebar_open.set(false);
            pane.files.sidebar_focused.set(false);
        }
        pane.chats.acp_picker_open.set(false);
        pane.chats.orchestration.close();
        pane.chats.drawer_tab.set(DrawerTab::General);
        pane.chats.drawer_open.set(true);
        pane.chats
            .channel
            .bind_draft
            .set(super::channel_state::ChannelBindDraft::default());
        pane.chats.bot_settings.set(BotSettingsDraft {
            create_mode: true,
            target_host_id,
            bot_id: String::new(),
            slug: String::new(),
            is_main: false,
            builtin: false,
            enabled: true,
            name: String::new(),
            acp_agent: default_agent,
            acp_agent_dirty: false,
            model: None,
            mode: None,
            reasoning_effort: None,
            orchestrator: None,
            role_instruction: String::new(),
            permission_preset: PermissionPreset::Auto,
            permission_tier: super::channel_state::BotPermissionTier::Auto,
            saving: false,
            dirty: false,
            error: String::new(),
            new_schedule_open: false,
            new_schedule_name: String::new(),
            new_schedule_cron: "0 9 * * *".to_owned(),
            new_schedule_prompt: String::new(),
            schedule_busy: false,
            schedule_error: String::new(),
            confirm_delete: false,
        });
    });
}

/// Switches the target machine for a new Bot in Create mode, triggers per-host ACP runtime loading,
/// and reconciles `acp_agent` / `model` / `reasoning_effort` / `orchestrator` against that host's
/// installed runtimes.
pub fn set_create_bot_host(ui: Ui, host_id: String) {
    let target = host_id.trim().to_owned();
    if target.is_empty() {
        return;
    }
    ensure_acp_runtimes_for_host(ui, &target);
    let host_rt = acp_runtimes_for_host_untracked(ui, &target);
    ui.chats.bot_settings.update(|s| {
        if !s.create_mode {
            return;
        }
        s.target_host_id = target;
        s.acp_agent_dirty = false;
        s.error.clear();
        reconcile_bot_settings_for_runtimes(s, &host_rt);
    });
}

pub fn open_edit_bot_drawer(ui: Ui, bot_id: String) {
    let bot = ui
        .snapshot
        .with_untracked(|s| s.bots.iter().find(|b| b.id == bot_id).cloned());
    let Some(bot) = bot else {
        return;
    };
    open_drawer_for_bot(ui, bot, DrawerTab::General);
}

pub fn open_drawer(ui: Ui, tab: DrawerTab) {
    let tid = ui.chats.selected_thread.get_untracked();
    let bot = ui.snapshot.with_untracked(|s| bot_for_thread(s, &tid));
    let Some(bot) = bot else {
        return;
    };
    open_drawer_for_bot(ui, bot, tab);
}

fn open_drawer_for_bot(ui: Ui, bot: Bot, tab: DrawerTab) {
    let is_main = is_main_bot(&bot);
    let builtin = bot.builtin || is_main;
    let target_host_id = ui
        .snapshot
        .with_untracked(|s| s.host_of(&bot.id).to_owned());
    ensure_acp_runtimes_for_host(ui, &target_host_id);
    let host_rt = acp_runtimes_for_host_untracked(ui, &target_host_id);
    let (acp_agent, draft_model, draft_effort) = {
        let agent = bot_effective_acp_agent(&bot, &host_rt);
        let raw_models = host_rt
            .runtime(&agent)
            .and_then(|r| r.capabilities.as_ref())
            .map(|c| c.models.as_slice())
            .unwrap_or(&[]);
        let has_effort = bot
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !has_effort
            && let Some(raw_m) = bot.model.as_deref()
            && let Some((base, eff)) = extract_collapsed_model_effort(raw_m, raw_models)
        {
            (agent, Some(base.to_owned()), Some(eff.to_owned()))
        } else {
            (agent, bot.model.clone(), bot.reasoning_effort.clone())
        }
    };
    let permission_tier =
        super::channel_state::BotPermissionTier::from_policy(&bot.permission_policy);
    batch(move || {
        if ui.page.get_untracked() != "chats" {
            ui.navigate("chats");
        }
        // Mutual exclusion: opening Bot Drawer closes right Workbench.
        #[cfg(not(target_arch = "wasm32"))]
        {
            ui.files.sidebar_open.set(false);
            ui.files.sidebar_focused.set(false);
        }
        ui.chats.acp_picker_open.set(false);
        ui.chats.orchestration.close();
        ui.chats.drawer_tab.set(tab);
        ui.chats.drawer_open.set(true);
        ui.chats
            .channel
            .bind_draft
            .set(super::channel_state::ChannelBindDraft::default());
        ui.chats.bot_settings.set(BotSettingsDraft {
            create_mode: false,
            target_host_id,
            bot_id: bot.id.clone(),
            slug: bot.slug.clone(),
            is_main,
            builtin,
            enabled: bot.enabled,
            name: bot.name.clone(),
            acp_agent,
            acp_agent_dirty: false,
            model: draft_model,
            mode: bot.mode.clone(),
            reasoning_effort: draft_effort,
            orchestrator: bot.orchestrator.clone(),
            role_instruction: bot.role_instruction.clone(),
            permission_preset: bot.permission_policy.preset(),
            permission_tier,
            saving: false,
            dirty: false,
            error: String::new(),
            new_schedule_open: false,
            new_schedule_name: String::new(),
            new_schedule_cron: "0 9 * * *".to_owned(),
            new_schedule_prompt: String::new(),
            schedule_busy: false,
            schedule_error: String::new(),
            confirm_delete: false,
        });
    });
}

pub fn switch_drawer_tab(ui: Ui, tab: DrawerTab) {
    ui.chats.drawer_tab.set(tab);
}

fn resolve_bot_target_host(ui: Ui, bot_id: &str, draft_target_host: &str) -> String {
    let trimmed_bid = bot_id.trim();
    if !trimmed_bid.is_empty() {
        let from_snap = ui.snapshot.with_untracked(|s| {
            let h = s.host_of(trimmed_bid);
            if h != "local" || s.entity_hosts.contains_key(trimmed_bid) {
                Some(h.to_owned())
            } else {
                None
            }
        });
        if let Some(h) = from_snap {
            return h;
        }
    }
    let from_draft = draft_target_host.trim();
    if !from_draft.is_empty() {
        return from_draft.to_owned();
    }
    if !trimmed_bid.is_empty() {
        let h = ui
            .snapshot
            .with_untracked(|s| s.host_of(trimmed_bid).to_owned());
        if !h.is_empty() {
            return h;
        }
    }
    let hosts = ui.hosts.get_untracked();
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

fn resolve_schedule_target_host(ui: Ui, schedule_id: &str) -> String {
    let trimmed = schedule_id.trim();
    if !trimmed.is_empty() {
        let from_snap = ui.snapshot.with_untracked(|s| {
            if let Some(sc) = s.bot_schedules.iter().find(|sc| sc.id == trimmed) {
                return entity_host_with_fallback(s, &sc.id, &[&sc.bot_id]).to_owned();
            }
            s.host_of(trimmed).to_owned()
        });
        if !from_snap.is_empty() && from_snap != "local" {
            return from_snap;
        }
        if ui
            .snapshot
            .with_untracked(|s| s.entity_hosts.contains_key(trimmed))
        {
            return from_snap;
        }
    }
    let draft_host = ui
        .chats
        .bot_settings
        .with_untracked(|s| s.target_host_id.trim().to_owned());
    if !draft_host.is_empty() {
        return draft_host;
    }
    let hosts = ui.hosts.get_untracked();
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

fn create_bot_from_draft(ui: Ui, draft: BotSettingsDraft) {
    let trimmed_name = draft.name.trim().to_owned();
    if trimmed_name.is_empty() {
        ui.chats.bot_settings.update(|s| {
            s.error = "Bot name is required".to_owned();
        });
        return;
    }
    let target_host = {
        let explicit = draft.target_host_id.trim();
        if !explicit.is_empty() {
            explicit.to_owned()
        } else {
            default_create_bot_host(ui, None)
        }
    };
    if let Some(offline_err) = offline_remote_host_error(ui, &target_host) {
        ui.chats.bot_settings.update(|s| {
            s.saving = false;
            s.error = offline_err.clone();
        });
        ui.notify_error(offline_err);
        return;
    }
    ui.chats.bot_settings.update(|s| {
        s.saving = true;
        s.error.clear();
    });
    let policy = draft.permission_tier.to_policy();
    let mut params = json!({
        "name": trimmed_name,
        "scope": "global",
        "acp_agent": draft.acp_agent,
        "role_instruction": draft.role_instruction,
        "permission_policy": policy,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    let clean_model = draft
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref m) = clean_model {
        params["model"] = json!(m);
    }
    let is_orch = clean_model
        .as_deref()
        .is_some_and(is_any_orchestrator_model_id);
    if is_orch {
        if let Some(orch) = draft
            .orchestrator
            .and_then(OrchestratorConfig::into_non_empty)
        {
            params["orchestrator"] = json!(orch);
        }
    } else if let Some(e) = draft.reasoning_effort.filter(|s| !s.trim().is_empty()) {
        params["reasoning_effort"] = json!(e);
    }
    ui.spawn(async move {
        let res = ui
            .call_routed_async("bot.create", params, Some(&target_host))
            .await;
        match res {
            Ok(val) => {
                let _ = ui
                    .chats
                    .last_created_bot_host
                    .try_set(Some(target_host.clone()));
                let (bot_id, thread_id) = hydrate_and_record_created_bot(ui, &val, &target_host);
                crate::presenter::refresh(ui);
                if let Some(mut s) = ui.chats.bot_settings.try_get() {
                    s.saving = false;
                    s.dirty = false;
                    s.create_mode = false;
                    s.target_host_id = target_host.clone();
                    s.bot_id = bot_id.clone();
                    s.slug = val["bot"]["slug"].as_str().unwrap_or_default().to_owned();
                    s.builtin = false;
                    s.is_main = false;
                    s.error.clear();
                    let _ = ui.chats.bot_settings.try_set(s);
                }
                ui.chats.orchestration.close();
                let _ = ui.chats.drawer_tab.try_set(DrawerTab::Channels);
                let _ = ui.chats.drawer_open.try_set(true);
                if !thread_id.is_empty() {
                    let _ = ui.chats.selected_thread.try_set(thread_id.clone());
                    load_thread_messages(ui, thread_id, false);
                }
                ui.notify("Bot created");
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if let Some(mut s) = ui.chats.bot_settings.try_get() {
                    s.saving = false;
                    s.error = msg.clone();
                    let _ = ui.chats.bot_settings.try_set(s);
                }
                ui.notify_error(format!("Failed to create Bot: {msg}"));
            }
        }
    });
}

pub fn save_bot_settings(ui: Ui) {
    let draft = ui.chats.bot_settings.get_untracked();
    if draft.saving {
        return;
    }
    if draft.create_mode {
        create_bot_from_draft(ui, draft);
        return;
    }
    if draft.bot_id.is_empty() {
        return;
    }
    if ui.is_entity_pending_untracked(&draft.bot_id) {
        return;
    }
    let target_host = resolve_bot_target_host(ui, &draft.bot_id, &draft.target_host_id);
    let is_orch = draft
        .model
        .as_deref()
        .is_some_and(is_any_orchestrator_model_id);
    let effort_opt = if is_orch {
        None
    } else {
        match draft.reasoning_effort.as_deref().map(str::trim) {
            Some(v) if !v.is_empty() => Some(v.to_owned()),
            _ => None,
        }
    };
    let effort_val = match effort_opt.as_deref() {
        Some(v) => json!(v),
        None => Value::Null,
    };
    let orch_opt = if is_orch {
        draft
            .orchestrator
            .and_then(OrchestratorConfig::into_non_empty)
    } else {
        None
    };
    let orchestrator_val = match &orch_opt {
        Some(cfg) => json!(cfg),
        None => Value::Null,
    };
    let trimmed_name = draft.name.trim().to_owned();
    let op_id = ui.begin_in_flight(
        draft.bot_id.clone(),
        InFlightMutationKind::BotSettingsUpdate {
            name: trimmed_name.clone(),
            role_instruction: draft.role_instruction.clone(),
            acp_agent: None,
            model: None,
            reasoning_effort: Some(effort_opt),
            orchestrator: Some(orch_opt),
        },
    );
    ui.chats.bot_settings.update(|s| {
        s.saving = false;
        s.dirty = false;
        s.error.clear();
    });
    let mut params = json!({
        "bot_id": draft.bot_id,
        "name": trimmed_name,
        "role_instruction": draft.role_instruction,
        "permission_policy": draft.permission_tier.to_policy(),
        "reasoning_effort": effort_val,
        "orchestrator": orchestrator_val,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.saving = false;
                s.dirty = false;
                s.error.clear();
                let _ = ui.chats.bot_settings.try_set(s);
            }
            ui.notify("Bot settings saved");
        }
        Err(err) => {
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to save bot settings: {err}")),
            );
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.saving = false;
                s.dirty = true;
                s.error = err;
                let _ = ui.chats.bot_settings.try_set(s);
            }
        }
    });
}

pub fn enable_bot(ui: Ui, bot_id: String) {
    if bot_id.is_empty() || ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let target_host = resolve_bot_target_host(ui, &bot_id, "");
    let op_id = ui.begin_in_flight(
        bot_id.clone(),
        InFlightMutationKind::BotToggle { enabled: true },
    );
    let bid = bot_id.clone();
    let mut params = json!({ "bot_id": bot_id, "enabled": true });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            if let Some(mut s) = ui.chats.bot_settings.try_get()
                && s.bot_id == bid
            {
                s.enabled = true;
                let _ = ui.chats.bot_settings.try_set(s);
            }
            ui.notify("Bot enabled");
        }
        Err(err) => {
            ui.finish_in_flight(op_id, false, Some(format!("Failed to enable Bot: {err}")));
        }
    });
}

pub fn delete_bot(ui: Ui) {
    let draft = ui.chats.bot_settings.get_untracked();
    if draft.bot_id.is_empty()
        || draft.is_main
        || draft.saving
        || ui.is_entity_pending_untracked(&draft.bot_id)
    {
        return;
    }
    let target_host = resolve_bot_target_host(ui, &draft.bot_id, &draft.target_host_id);
    if let Some(offline_err) = offline_remote_host_error(ui, &target_host) {
        ui.chats.bot_settings.update(|s| {
            s.saving = false;
            s.confirm_delete = false;
            s.error = offline_err.clone();
        });
        ui.notify_error(offline_err);
        return;
    }
    let op_id = ui.begin_in_flight(draft.bot_id.clone(), InFlightMutationKind::BotDelete);
    ui.chats.bot_settings.update(|s| {
        s.saving = true;
        s.error.clear();
    });
    let _ = ui.chats.drawer_open.try_set(false);
    open_main(ui);
    let mut params = json!({ "bot_id": draft.bot_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.delete", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.saving = false;
                s.confirm_delete = false;
                let _ = ui.chats.bot_settings.try_set(s);
            }
            ui.notify("Bot deleted");
        }
        Err(err) => {
            ui.finish_in_flight(op_id, false, Some(format!("Failed to delete Bot: {err}")));
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.saving = false;
                s.confirm_delete = false;
                s.error = err;
                let _ = ui.chats.bot_settings.try_set(s);
            }
        }
    });
}

pub fn create_bot_schedule(ui: Ui) {
    let draft = ui.chats.bot_settings.get_untracked();
    if draft.bot_id.is_empty() || draft.schedule_busy {
        return;
    }
    let name = draft.new_schedule_name.trim().to_owned();
    let cron = draft.new_schedule_cron.trim().to_owned();
    let prompt = draft.new_schedule_prompt.trim().to_owned();
    if name.is_empty() || cron.is_empty() || prompt.is_empty() {
        ui.chats.bot_settings.update(|s| {
            s.schedule_error = "Name, cron, and prompt are required".into();
        });
        return;
    }
    let target_host = resolve_bot_target_host(ui, &draft.bot_id, &draft.target_host_id);
    ui.chats.bot_settings.update(|s| {
        s.schedule_busy = true;
        s.schedule_error.clear();
    });
    let mut params = json!({
        "bot_id": draft.bot_id,
        "name": name,
        "cron": cron,
        "prompt": prompt,
        "enabled": true,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.create", params, move |res| match res {
        Ok(_) => {
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.schedule_busy = false;
                s.new_schedule_open = false;
                s.new_schedule_name.clear();
                s.new_schedule_cron = "0 9 * * *".to_owned();
                s.new_schedule_prompt.clear();
                s.schedule_error.clear();
                let _ = ui.chats.bot_settings.try_set(s);
            }
            ui.notify("Schedule created");
        }
        Err(err) => {
            if let Some(mut s) = ui.chats.bot_settings.try_get() {
                s.schedule_busy = false;
                s.schedule_error = err;
                let _ = ui.chats.bot_settings.try_set(s);
            }
        }
    });
}

pub fn toggle_bot_schedule(ui: Ui, schedule_id: String, enabled: bool) {
    if schedule_id.is_empty() || ui.is_entity_pending_untracked(&schedule_id) {
        return;
    }
    let target_host = resolve_schedule_target_host(ui, &schedule_id);
    let op_id = ui.begin_in_flight(
        schedule_id.clone(),
        InFlightMutationKind::BotScheduleToggle { enabled },
    );
    let mut params = json!({ "id": schedule_id, "enabled": enabled });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.update", params, move |res| match res {
        Ok(_) => ui.finish_in_flight(op_id, true, None),
        Err(err) => ui.finish_in_flight(
            op_id,
            false,
            Some(format!("Failed to update schedule: {err}")),
        ),
    });
}

pub fn delete_bot_schedule(ui: Ui, schedule_id: String) {
    if schedule_id.is_empty() || ui.is_entity_pending_untracked(&schedule_id) {
        return;
    }
    let target_host = resolve_schedule_target_host(ui, &schedule_id);
    let op_id = ui.begin_in_flight(schedule_id.clone(), InFlightMutationKind::BotScheduleDelete);
    let mut params = json!({ "id": schedule_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.delete", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Schedule deleted");
        }
        Err(err) => ui.finish_in_flight(
            op_id,
            false,
            Some(format!("Failed to delete schedule: {err}")),
        ),
    });
}

pub fn run_bot_schedule(ui: Ui, schedule_id: String) {
    if schedule_id.is_empty() || ui.is_entity_pending_untracked(&schedule_id) {
        return;
    }
    let target_host = resolve_schedule_target_host(ui, &schedule_id);
    let mut params = json!({ "id": schedule_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.trigger", params, move |res| match res {
        Ok(_) => ui.notify("Schedule triggered"),
        Err(err) => ui.notify_error(format!("Failed to trigger schedule: {err}")),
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

pub fn resolve_card_thread_id(snapshot: &Snapshot, card_id: &str) -> String {
    let card_host = snapshot.card_host(card_id);
    let expected = match canban_types::split_qualified_host_id(card_id) {
        Some((host, raw)) => canban_types::qualify_host_id(host, &format!("thread:card:{raw}")),
        None => format!("thread:card:{card_id}"),
    };
    snapshot
        .chat_threads
        .iter()
        .find(|t| {
            let thread_host = snapshot.host_of(&t.id);
            if thread_host != card_host {
                return false;
            }
            t.id == expected
                || (t.owner.owner_kind() == "card"
                    && (t.owner.owner_id() == card_id
                        || canban_types::qualify_host_id(thread_host, t.owner.owner_id())
                            == card_id))
        })
        .map(|t| t.id.clone())
        .unwrap_or(expected)
}

pub fn card_id_for_thread(snapshot: &Snapshot, thread_id: &str) -> Option<String> {
    if let Some(t) = snapshot.chat_threads.iter().find(|t| t.id == thread_id)
        && let ThreadOwner::Resource(r) = &t.owner
        && r.kind == "card"
    {
        let thread_host = snapshot.host_of(&t.id);
        if let Some((host, _)) = canban_types::split_qualified_host_id(thread_id) {
            let qualified = canban_types::qualify_host_id(host, &r.id);
            if snapshot
                .cards
                .iter()
                .any(|c| c.id == qualified && snapshot.card_host(&c.id) == host)
            {
                return Some(qualified);
            }
            if snapshot
                .cards
                .iter()
                .any(|c| c.id == r.id && snapshot.card_host(&c.id) == host)
            {
                return Some(r.id.clone());
            }
            return Some(qualified);
        }
        if snapshot
            .cards
            .iter()
            .any(|c| c.id == r.id && snapshot.card_host(&c.id) == thread_host)
        {
            return Some(r.id.clone());
        }
        if !thread_host.is_empty() && thread_host != "local" {
            let qualified = canban_types::qualify_host_id(thread_host, &r.id);
            if snapshot
                .cards
                .iter()
                .any(|c| c.id == qualified && snapshot.card_host(&c.id) == thread_host)
            {
                return Some(qualified);
            }
            return Some(qualified);
        }
        return Some(r.id.clone());
    }
    let bare = strip_host_prefix(thread_id);
    let raw_id = bare.strip_prefix("thread:card:")?;
    if raw_id.is_empty() {
        return None;
    }
    if let Some((host, _)) = canban_types::split_qualified_host_id(thread_id) {
        let qualified = canban_types::qualify_host_id(host, raw_id);
        if snapshot
            .cards
            .iter()
            .any(|c| c.id == qualified && snapshot.card_host(&c.id) == host)
        {
            return Some(qualified);
        }
        if snapshot
            .cards
            .iter()
            .any(|c| c.id == raw_id && snapshot.card_host(&c.id) == host)
        {
            return Some(raw_id.to_owned());
        }
        return Some(qualified);
    }
    Some(raw_id.to_owned())
}

pub fn card_for_thread<'a>(
    snapshot: &'a Snapshot,
    thread_id: &str,
) -> Option<&'a canban_types::Card> {
    let card_id = card_id_for_thread(snapshot, thread_id)?;
    snapshot
        .cards
        .iter()
        .find(|c| c.id == card_id && c.removed_at.is_none())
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
        .filter(|id| !id.trim().is_empty() && !is_global_project(id))
        .or_else(|| {
            card_for_thread(snapshot, thread_id)
                .map(|c| c.project_id.clone())
                .filter(|id| !id.trim().is_empty() && !is_global_project(id))
        })
        .or_else(|| {
            bot_for_thread(snapshot, thread_id)
                .filter(|b| b.scope == BotScope::Project)
                .and_then(|b| b.scope_id)
                .filter(|id| !id.trim().is_empty() && !is_global_project(id))
        })
}

/// Stable workspace scope key for slash command & project skill caching.
///
/// Distinguishes card worktrees, project-scoped conversations, and global/bot threads
/// so switching projects or worktrees refreshes project skills without flashing when
/// moving between conversations inside the same project.
pub fn commands_scope_key_for_thread(snapshot: &Snapshot, thread_id: &str) -> String {
    if let Some(card) = card_for_thread(snapshot, thread_id) {
        if let Some(path) = card
            .workspace
            .as_ref()
            .map(|w| w.path.trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                card.worktree
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        {
            return format!("worktree:{path}");
        }
        if !card.project_id.trim().is_empty() && !is_global_project(&card.project_id) {
            return format!("project:{}", card.project_id);
        }
    }
    if let Some(pid) = thread_scope_project_id(snapshot, thread_id) {
        return format!("project:{pid}");
    }
    String::new()
}

pub fn format_json_compact(value: &Value) -> String {
    if value.is_null() {
        return String::new();
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}
