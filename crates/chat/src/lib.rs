mod chat_cache;
mod client_queue;
mod compaction;
mod orchestration;
mod token_usage;

pub use chat_cache::*;
pub use client_queue::*;
pub use compaction::*;
pub use orchestration::*;
pub use token_usage::*;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default thread identifier for the built-in global Main bot.
pub const MAIN_THREAD_ID: &str = "thread:bot:main";

/// Legacy alias for [`MAIN_THREAD_ID`].
pub const CHIEF_THREAD_ID: &str = MAIN_THREAD_ID;

/// Historical pre-rename thread identifier for the global Chief bot.
pub const LEGACY_CHIEF_THREAD_ID: &str = "thread:bot:chief";

fn default_one_u64() -> u64 {
    1
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Normalize whitespace and truncate a single-line summary to at most `max_chars` Unicode scalars.
pub fn truncate_single_line(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    if normalized.chars().count() <= max_chars {
        Some(normalized)
    } else {
        let truncated: String = normalized
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        Some(format!("{}…", truncated.trim_end()))
    }
}

/// Deterministic thread ID helper for a bot-owned conversation.
pub fn bot_thread_id(bot_id: &str) -> String {
    format!("thread:bot:{bot_id}")
}

/// Deterministic thread ID helper for a generic resource-owned sub-conversation.
pub fn resource_thread_id(kind: &str, id: &str) -> String {
    format!("thread:{kind}:{id}")
}

/// Generic reference to an external domain resource without coupling `canban-chat` to Kanban types.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ResourceRef {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
}

impl ResourceRef {
    pub fn new(kind: impl Into<String>, id: impl Into<String>, scope_id: Option<String>) -> Self {
        Self {
            kind: kind.into(),
            id: id.into(),
            scope_id,
        }
    }
}

/// Ownership of a chat thread: either a Bot's primary channel or a generic resource sub-conversation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThreadOwner {
    Bot { bot_id: String },
    Resource(ResourceRef),
}

impl ThreadOwner {
    pub fn conversation(id: impl Into<String>, project_id: impl Into<String>) -> Self {
        Self::Resource(ResourceRef::new(
            "conversation",
            id,
            Some(project_id.into()),
        ))
    }

    pub fn is_conversation(&self) -> bool {
        matches!(self, Self::Resource(r) if r.kind == "conversation")
    }

    pub fn owner_kind(&self) -> &str {
        match self {
            Self::Bot { .. } => "bot",
            Self::Resource(r) => r.kind.as_str(),
        }
    }

    pub fn owner_id(&self) -> &str {
        match self {
            Self::Bot { bot_id } => bot_id.as_str(),
            Self::Resource(r) => r.id.as_str(),
        }
    }

    pub fn scope_id(&self) -> Option<&str> {
        match self {
            Self::Bot { .. } => None,
            Self::Resource(r) => r.scope_id.as_deref(),
        }
    }

    pub fn from_parts(owner_kind: &str, owner_id: &str, scope_id: Option<String>) -> Self {
        if owner_kind == "bot" {
            Self::Bot {
                bot_id: owner_id.to_owned(),
            }
        } else {
            Self::Resource(ResourceRef {
                kind: owner_kind.to_owned(),
                id: owner_id.to_owned(),
                scope_id,
            })
        }
    }
}

/// Optional metadata describing an external messaging sender (e.g. a Telegram peer).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ExternalSenderMeta {
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub platform: String,
}

/// Optional metadata describing an external channel thread binding (e.g. a Telegram group/DM).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ExternalChannelMeta {
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_title: Option<String>,
    pub trigger_mode: String,
    pub bound_bot_id: String,
}

pub const ORCHESTRATOR_MODEL_ID: &str = "orchestrator";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrchestratorConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_effort: Option<String>,
}

fn clean_option_str(val: &Option<String>) -> Option<String> {
    val.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "inherit")
        .map(str::to_owned)
}

impl OrchestratorConfig {
    pub fn normalized(&self) -> Self {
        Self {
            planner_model: clean_option_str(&self.planner_model),
            planner_effort: clean_option_str(&self.planner_effort),
            worker_model: clean_option_str(&self.worker_model),
            worker_effort: clean_option_str(&self.worker_effort),
        }
    }

    pub fn is_empty(&self) -> bool {
        let n = self.normalized();
        n.planner_model.is_none()
            && n.planner_effort.is_none()
            && n.worker_model.is_none()
            && n.worker_effort.is_none()
    }

    pub fn into_non_empty(self) -> Option<Self> {
        let n = self.normalized();
        (!n.is_empty()).then_some(n)
    }

    /// Merge `self` (child override) over `base` (inherited parent).
    /// When `self` explicitly changes a role's model away from `base`'s model, do not
    /// inherit `base`'s effort for that role because effort tiers may differ across models.
    pub fn merge_fallback(&self, base: &Self) -> Self {
        let child = self.normalized();
        let base = base.normalized();
        let planner_changed = child.planner_model.is_some()
            && base.planner_model.is_some()
            && child.planner_model != base.planner_model;
        let worker_changed = child.worker_model.is_some()
            && base.worker_model.is_some()
            && child.worker_model != base.worker_model;
        Self {
            planner_model: child.planner_model.or(base.planner_model),
            planner_effort: if planner_changed {
                child.planner_effort
            } else {
                child.planner_effort.or(base.planner_effort)
            },
            worker_model: child.worker_model.or(base.worker_model),
            worker_effort: if worker_changed {
                child.worker_effort
            } else {
                child.worker_effort.or(base.worker_effort)
            },
        }
    }

    pub fn format_summary(orch: Option<&Self>) -> String {
        fn short_name(id: &str) -> &str {
            match id {
                "gemini-4-neon" => "Neon",
                "gemini-4-carbon" => "Carbon",
                "gemini-4-argon" => "Argon",
                "gemini-4-hydrogen" => "Hydrogen",
                "gemini-3.8-flash" => "Flash",
                "claude-opus-5-5" => "Opus 5.5",
                "claude-sonnet-5-5" => "Sonnet 5.5",
                other => other,
            }
        }
        fn fmt_role(model: Option<&str>, effort: Option<&str>) -> Option<String> {
            match (model, effort) {
                (Some(m), Some(e)) => Some(format!("{} ({e})", short_name(m))),
                (Some(m), None) => Some(short_name(m).to_owned()),
                (None, Some(e)) => Some(format!("Default ({e})")),
                (None, None) => None,
            }
        }
        let Some(n) = orch.map(Self::normalized) else {
            return "Orchestrator".to_owned();
        };
        let planner = fmt_role(n.planner_model.as_deref(), n.planner_effort.as_deref());
        let worker = fmt_role(n.worker_model.as_deref(), n.worker_effort.as_deref());
        match (planner, worker) {
            (Some(p), Some(w)) => format!("Orchestrator · {p} + {w}"),
            (Some(p), None) => format!("Orchestrator · {p}"),
            (None, Some(w)) => format!("Orchestrator · Default + {w}"),
            (None, None) => "Orchestrator".to_owned(),
        }
    }
}

pub fn legacy_agy_orchestrator_preset(model_id: &str) -> Option<OrchestratorConfig> {
    match model_id.trim().to_ascii_lowercase().as_str() {
        "gemini-pro-orchestrator-neon" => Some(OrchestratorConfig {
            planner_model: Some("gemini-4-neon".into()),
            planner_effort: Some("xhigh".into()),
            worker_model: Some("gemini-4-hydrogen".into()),
            worker_effort: Some("xhigh".into()),
        }),
        "gemini-pro-orchestrator" => Some(OrchestratorConfig {
            planner_model: Some("gemini-4-carbon".into()),
            planner_effort: Some("high".into()),
            worker_model: Some("gemini-4-hydrogen".into()),
            worker_effort: Some("high".into()),
        }),
        "gemini-pro-orchestrator-argon" => Some(OrchestratorConfig {
            planner_model: Some("gemini-4-argon".into()),
            planner_effort: Some("high".into()),
            worker_model: Some("gemini-4-hydrogen".into()),
            worker_effort: Some("high".into()),
        }),
        _ => None,
    }
}

pub fn is_orchestrator_model_id(model_id: &str) -> bool {
    let trimmed = model_id.trim();
    trimmed.eq_ignore_ascii_case(ORCHESTRATOR_MODEL_ID)
        || legacy_agy_orchestrator_preset(trimmed).is_some()
}

/// Persistent Chat thread record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatThread {
    pub id: String,
    pub owner: ThreadOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<OrchestratorConfig>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub last_message_at: u64,
    #[serde(default)]
    pub last_sequence: u64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_channel: Option<ExternalChannelMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_worktree_path: Option<String>,
    pub created_at: u64,
}

/// Bounded projection of a `ChatThread` included in `Snapshot` (never embeds full messages).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatThreadSummary {
    pub id: String,
    pub owner: ThreadOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<OrchestratorConfig>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub last_message_at: u64,
    #[serde(default)]
    pub last_sequence: u64,
    #[serde(default)]
    pub last_read_sequence: u64,
    #[serde(default)]
    pub unread_count: u64,
    /// `true` when at least one unread message (`sequence > last_read_sequence`) ended with
    /// [`ChatMessageStatus::Failed`]. Clears automatically once `last_read_sequence` advances
    /// past the failed message (or when the user sends a new message).
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_unread_error: bool,
    /// Concise single-line error summary for an unread failure (bounded to 140 chars), `None` once read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_acp_state: Option<AcpSessionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_orchestration: Option<ThreadOrchestrationBadge>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_channel: Option<ExternalChannelMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_worktree_path: Option<String>,
    pub created_at: u64,
}

/// Sender classification for a `ChatMessage`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChatSenderKind {
    #[default]
    User,
    Bot,
    Agent,
    System,
    #[serde(rename = "external")]
    External,
}

impl ChatSenderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Bot => "bot",
            Self::Agent => "agent",
            Self::System => "system",
            Self::External => "external",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim() {
            "bot" => Self::Bot,
            "agent" => Self::Agent,
            "system" => Self::System,
            "external" => Self::External,
            _ => Self::User,
        }
    }
}

/// Lifecycle state of a `ChatMessage`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChatMessageStatus {
    Streaming,
    #[default]
    Completed,
    Interrupted,
    Failed,
}

impl ChatMessageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim() {
            "streaming" => Self::Streaming,
            "interrupted" => Self::Interrupted,
            "failed" => Self::Failed,
            _ => Self::Completed,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanStep {
    pub label: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubagentStep {
    pub id: String,
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffFileStat {
    pub path: String,
    #[serde(default)]
    pub insertions: u32,
    #[serde(default)]
    pub deletions: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmbedField {
    pub label: String,
    pub value: String,
}

/// Generic structured embed rendered inside chat streams without coupling `canban-chat` to Kanban.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct RichEmbed {
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<ResourceRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<EmbedField>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionCardOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

/// Generic interactive action card rendered inline inside a `ChatMessage`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ActionCard {
    pub action_id: String,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ActionCardOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<ResourceRef>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
}

/// Structured content part within a `ChatMessage`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatContentPart {
    Text {
        text: String,
    },
    Image {
        name: String,
        mime_type: String,
        data_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
    Thinking {
        text: String,
    },
    Plan {
        #[serde(default)]
        steps: Vec<PlanStep>,
    },
    ToolCall {
        id: String,
        name: String,
        #[serde(default)]
        arguments: Value,
        #[serde(default)]
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Subagent {
        id: String,
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        status: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latest_activity: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        steps: Vec<SubagentStep>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finished_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_run_id: Option<String>,
        #[serde(default)]
        depth: u8,
        #[serde(default)]
        nested_run_count: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        swarm_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_session_id: Option<String>,
        #[serde(default)]
        step_count: u32,
        #[serde(default)]
        has_transcript: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_action_id: Option<String>,
        #[serde(default)]
        visibility_tier: SubagentVisibilityTier,
    },
    SwarmAnchor {
        swarm_id: String,
        title: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finished_at: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        roster: Vec<SwarmWorkerSummary>,
        #[serde(default)]
        board_message_count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latest_board_preview: Option<SwarmBoardPreview>,
        #[serde(default)]
        attention_count: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_progress: Option<SwarmPlanProgress>,
    },
    DiffSummary {
        summary: String,
        #[serde(default)]
        files_changed: u32,
        #[serde(default)]
        insertions: u32,
        #[serde(default)]
        deletions: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<DiffFileStat>,
    },
    RichEmbed(RichEmbed),
    ActionCard(ActionCard),
}

/// Persistent message inside a `ChatThread`, strictly ordered by `sequence`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub id: String,
    pub thread_id: String,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_key: Option<String>,
    pub sender_kind: ChatSenderKind,
    pub sender_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_sender: Option<ExternalSenderMeta>,
    #[serde(default)]
    pub parts: Vec<ChatContentPart>,
    pub status: ChatMessageStatus,
    pub created_at: u64,
    pub updated_at: u64,
}

fn normalize_preview_text(raw: &str) -> String {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let mut s = line.trim();
        if s.is_empty() || s.starts_with("```") || s.starts_with("~~~") {
            continue;
        }
        loop {
            let trimmed = s.trim_start();
            if let Some(rest) = trimmed.strip_prefix('>') {
                s = rest.trim_start();
            } else if trimmed.starts_with('#') {
                let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
                let after = &trimmed[hashes..];
                if after.is_empty() || after.starts_with(char::is_whitespace) {
                    s = after.trim_start();
                } else {
                    s = trimmed;
                    break;
                }
            } else if let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| trimmed.strip_prefix("+ "))
            {
                s = rest.trim_start();
            } else {
                s = trimmed;
                break;
            }
        }
        if s.is_empty() {
            continue;
        }
        let cleaned = s.replace("**", "").replace("__", "").replace('`', "");
        for word in cleaned.split_whitespace() {
            parts.push(word.to_owned());
        }
    }
    parts.join(" ")
}

impl ChatMessage {
    /// Extract a bounded single-line text preview from message parts for thread summaries and compaction.
    pub fn preview_text(&self, max_chars: usize) -> Option<String> {
        if max_chars == 0 {
            return None;
        }
        let single_line = self
            .parts
            .iter()
            .find_map(|part| match part {
                ChatContentPart::Text { text } => {
                    let normalized = normalize_preview_text(text);
                    (!normalized.is_empty()).then_some(normalized)
                }
                _ => None,
            })
            .or_else(|| {
                let raw: std::borrow::Cow<'_, str> =
                    self.parts.iter().find_map(|part| match part {
                        ChatContentPart::Image { name, .. } => {
                            let trimmed = name.trim();
                            let preview = if trimmed.is_empty() {
                                "[Image]".to_owned()
                            } else {
                                format!("[Image: {trimmed}]")
                            };
                            Some(std::borrow::Cow::Owned(preview))
                        }
                        ChatContentPart::ActionCard(card) if !card.title.trim().is_empty() => {
                            Some(std::borrow::Cow::Borrowed(card.title.trim()))
                        }
                        ChatContentPart::RichEmbed(embed) if !embed.title.trim().is_empty() => {
                            Some(std::borrow::Cow::Borrowed(embed.title.trim()))
                        }
                        ChatContentPart::DiffSummary { summary, .. }
                            if !summary.trim().is_empty() =>
                        {
                            Some(std::borrow::Cow::Borrowed(summary.trim()))
                        }
                        ChatContentPart::ToolCall { name, .. } if !name.trim().is_empty() => {
                            Some(std::borrow::Cow::Borrowed(name.trim()))
                        }
                        ChatContentPart::Subagent {
                            role,
                            task,
                            summary,
                            ..
                        } => {
                            let role_trimmed = role.trim();
                            let detail = summary
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    let t = task.trim();
                                    (!t.is_empty()).then_some(t)
                                });
                            let preview = match (role_trimmed.is_empty(), detail) {
                                (false, Some(d)) => format!("[Subagent: {role_trimmed}] {d}"),
                                (false, None) => format!("[Subagent: {role_trimmed}]"),
                                (true, Some(d)) => format!("[Subagent] {d}"),
                                (true, None) => "[Subagent]".to_owned(),
                            };
                            Some(std::borrow::Cow::Owned(preview))
                        }
                        ChatContentPart::SwarmAnchor {
                            title,
                            roster,
                            latest_board_preview,
                            ..
                        } => {
                            let title_trimmed = title.trim();
                            let preview = if let Some(b) = latest_board_preview
                                && !b.text.trim().is_empty()
                            {
                                if title_trimmed.is_empty() {
                                    format!("[Swarm] {}: {}", b.sender, b.text.trim())
                                } else {
                                    format!("[Swarm: {title_trimmed}] {}", b.text.trim())
                                }
                            } else if !title_trimmed.is_empty() {
                                format!("[Swarm: {title_trimmed}] ({} workers)", roster.len())
                            } else {
                                format!("[Swarm] ({} workers)", roster.len())
                            };
                            Some(std::borrow::Cow::Owned(preview))
                        }
                        _ => None,
                    })?;
                let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                (!normalized.is_empty()).then_some(normalized)
            })?;
        let count = single_line.chars().count();
        if count <= max_chars {
            Some(single_line)
        } else {
            let truncated: String = single_line
                .chars()
                .take(max_chars.saturating_sub(1))
                .collect();
            Some(format!("{}…", truncated.trim_end()))
        }
    }
}

/// Incremental or full patch delivered over `chat.delta` push events.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ChatDeltaPatch {
    AppendText {
        message_id: String,
        part_index: usize,
        delta: String,
    },
    AppendThinking {
        message_id: String,
        part_index: usize,
        delta: String,
    },
    UpsertPart {
        message_id: String,
        part_index: usize,
        part: ChatContentPart,
    },
    FullMessage {
        message: ChatMessage,
    },
    SessionTokenUsage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_usage: Option<SessionTokenUsage>,
    },
}

impl ChatDeltaPatch {
    /// Returns the target `ChatMessage` identifier affected by this patch.
    pub fn message_id(&self) -> &str {
        match self {
            Self::AppendText { message_id, .. }
            | Self::AppendThinking { message_id, .. }
            | Self::UpsertPart { message_id, .. } => message_id.as_str(),
            Self::FullMessage { message } => message.id.as_str(),
            Self::SessionTokenUsage { .. } => "",
        }
    }

    /// Applies this patch deterministically in place to a thread's message list.
    /// Returns `false` if the target message or part index does not match (signaling the client
    /// to fall back to `chat.messages.list`).
    pub fn apply_to(&self, messages: &mut Vec<ChatMessage>) -> bool {
        match self {
            Self::FullMessage { message } => {
                if let Some(existing) = messages.iter_mut().find(|m| m.id == message.id) {
                    *existing = message.clone();
                } else {
                    messages.push(message.clone());
                }
                true
            }
            Self::AppendText {
                message_id,
                part_index,
                delta,
            } => {
                let Some(msg) = messages.iter_mut().find(|m| m.id == *message_id) else {
                    return false;
                };
                if *part_index < msg.parts.len() {
                    if let ChatContentPart::Text { text } = &mut msg.parts[*part_index] {
                        text.push_str(delta);
                        true
                    } else {
                        false
                    }
                } else if *part_index == msg.parts.len() {
                    msg.parts.push(ChatContentPart::Text {
                        text: delta.clone(),
                    });
                    true
                } else {
                    false
                }
            }
            Self::AppendThinking {
                message_id,
                part_index,
                delta,
            } => {
                let Some(msg) = messages.iter_mut().find(|m| m.id == *message_id) else {
                    return false;
                };
                if *part_index < msg.parts.len() {
                    if let ChatContentPart::Thinking { text } = &mut msg.parts[*part_index] {
                        text.push_str(delta);
                        true
                    } else {
                        false
                    }
                } else if *part_index == msg.parts.len() {
                    msg.parts.push(ChatContentPart::Thinking {
                        text: delta.clone(),
                    });
                    true
                } else {
                    false
                }
            }
            Self::UpsertPart {
                message_id,
                part_index,
                part,
            } => {
                let Some(msg) = messages.iter_mut().find(|m| m.id == *message_id) else {
                    return false;
                };
                if *part_index < msg.parts.len() {
                    msg.parts[*part_index] = part.clone();
                    true
                } else if *part_index == msg.parts.len() {
                    msg.parts.push(part.clone());
                    true
                } else {
                    false
                }
            }
            Self::SessionTokenUsage { .. } => true,
        }
    }
}

/// Per-thread read cursor tracking the highest read message sequence.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatReadCursor {
    pub thread_id: String,
    #[serde(default)]
    pub last_read_sequence: u64,
    #[serde(default)]
    pub updated_at: u64,
}

/// Lifecycle state of an ACP session record.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AcpSessionState {
    Starting,
    Running,
    WaitingPermission,
    #[default]
    Idle,
    Interrupted,
    Failed,
    Closed,
}

impl AcpSessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::WaitingPermission => "waiting_permission",
            Self::Idle => "idle",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim() {
            "starting" => Self::Starting,
            "running" => Self::Running,
            "waiting_permission" => Self::WaitingPermission,
            "interrupted" => Self::Interrupted,
            "failed" => Self::Failed,
            "closed" => Self::Closed,
            _ => Self::Idle,
        }
    }

    /// Returns `true` when the session occupies an active `max_agents` concurrency slot.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::WaitingPermission
        )
    }
}

/// Persistent ACP session metadata attached to a `ChatThread`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcpSessionRecord {
    pub id: String,
    pub thread_id: String,
    pub profile_id: String,
    pub backend_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    pub cwd: String,
    pub state: AcpSessionState,
    pub owner: ThreadOwner,
    #[serde(default = "default_one_u64")]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}
