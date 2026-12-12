mod chat_cache;
mod client_queue;
mod compaction;
mod routing;
mod slug;

pub use chat_cache::*;
pub use client_queue::*;
pub use compaction::*;
pub use routing::*;
pub use slug::*;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Default thread identifier for the built-in global Main bot.
pub const MAIN_THREAD_ID: &str = "thread:bot:main";

/// Legacy alias for [`MAIN_THREAD_ID`].
pub const CHIEF_THREAD_ID: &str = MAIN_THREAD_ID;

/// Default ACP agent runtime identifier used when none is configured.
pub const DEFAULT_ACP_AGENT: &str = "agy";

/// Default toolsets enabled for the built-in global Main bot.
pub const DEFAULT_MAIN_TOOLSETS: &[&str] = &[
    "core",
    "bot_routing",
    "schedule",
    "workflow",
    "kanban",
    "git",
    "cross_host",
    "permission",
];

/// Legacy alias for [`DEFAULT_MAIN_TOOLSETS`].
pub const DEFAULT_CHIEF_TOOLSETS: &[&str] = DEFAULT_MAIN_TOOLSETS;

/// Default toolsets enabled for auto-seeded project bots.
pub const DEFAULT_PROJECT_TOOLSETS: &[&str] = &[
    "core",
    "bot_routing",
    "schedule",
    "workflow",
    "kanban",
    "git",
    "permission",
];

fn default_true() -> bool {
    true
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn default_one_u64() -> u64 {
    1
}

fn default_one_u32() -> u32 {
    1
}

fn default_auto_approve() -> PermissionMode {
    PermissionMode::AutoApprove
}

fn default_local_host() -> String {
    "local".to_owned()
}

fn default_acp_agent() -> String {
    DEFAULT_ACP_AGENT.to_owned()
}

/// Deterministic thread ID helper for a bot-owned conversation.
pub fn bot_thread_id(bot_id: &str) -> String {
    format!("thread:bot:{bot_id}")
}

/// Deterministic thread ID helper for a generic resource-owned sub-conversation.
pub fn resource_thread_id(kind: &str, id: &str) -> String {
    format!("thread:{kind}:{id}")
}

/// Generic reference to an external domain resource without coupling `canban-bots` to Kanban types.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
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

/// Trust classification of the event or caller initiating a bot turn, tool call, or workflow run.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SourceTrust {
    #[default]
    TrustedOwner,
    UntrustedExternal,
}

impl SourceTrust {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TrustedOwner => "trusted_owner",
            Self::UntrustedExternal => "untrusted_external",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "trusted_owner" | "local" | "collaborator" => Self::TrustedOwner,
            _ => Self::UntrustedExternal,
        }
    }

    pub fn is_untrusted(self) -> bool {
        matches!(self, Self::UntrustedExternal)
    }

    /// Taint-propagating join: if either input is untrusted, the result is untrusted.
    pub fn combine(a: Self, b: Self) -> Self {
        if a.is_untrusted() || b.is_untrusted() {
            Self::UntrustedExternal
        } else {
            Self::TrustedOwner
        }
    }
}

/// Scope of a Bot instance.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum BotScope {
    Global,
    #[default]
    Project,
    Specialist,
}

impl BotScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Specialist => "specialist",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim() {
            "global" => Self::Global,
            "specialist" => Self::Specialist,
            _ => Self::Project,
        }
    }
}

/// Coarse capability domains governed by `PermissionPolicy`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityDomain {
    Read,
    Memory,
    Dispatch,
    Decision,
    Config,
}

impl CapabilityDomain {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Memory => "memory",
            Self::Dispatch => "dispatch",
            Self::Decision => "decision",
            Self::Config => "config",
        }
    }
}

/// Approval policy for a capability domain.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    AutoApprove,
    #[default]
    RequireApproval,
}

/// Simplified user-facing permission preset for a Bot.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    #[default]
    Strict,
    Auto,
}

impl PermissionPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "strict" => Some(Self::Strict),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        Self::parse(raw).unwrap_or(Self::Strict)
    }
}

/// Per-Bot permission policy across the 5 capability domains.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionPolicy {
    #[serde(default = "default_auto_approve")]
    pub read: PermissionMode,
    #[serde(default = "default_auto_approve")]
    pub memory: PermissionMode,
    #[serde(default)]
    pub dispatch: PermissionMode,
    #[serde(default)]
    pub decision: PermissionMode,
    #[serde(default)]
    pub config: PermissionMode,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self::strict()
    }
}

impl PermissionPolicy {
    /// Strict preset: read & memory auto-approved; dispatch, decision, and config require approval.
    pub fn strict() -> Self {
        Self {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::AutoApprove,
            dispatch: PermissionMode::RequireApproval,
            decision: PermissionMode::RequireApproval,
            config: PermissionMode::RequireApproval,
        }
    }

    /// Auto preset: auto-approve all domains for `TrustedOwner`.
    /// Note: `SourceTrust::UntrustedExternal` still enforces the hard wall in [`Self::effective_mode`].
    pub fn auto() -> Self {
        Self {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::AutoApprove,
            dispatch: PermissionMode::AutoApprove,
            decision: PermissionMode::AutoApprove,
            config: PermissionMode::AutoApprove,
        }
    }

    pub fn from_preset(preset: PermissionPreset) -> Self {
        match preset {
            PermissionPreset::Strict => Self::strict(),
            PermissionPreset::Auto => Self::auto(),
        }
    }

    pub fn preset(&self) -> PermissionPreset {
        if self.dispatch == PermissionMode::AutoApprove
            && self.decision == PermissionMode::AutoApprove
            && self.config == PermissionMode::AutoApprove
        {
            PermissionPreset::Auto
        } else {
            PermissionPreset::Strict
        }
    }

    pub fn mode_for(&self, domain: CapabilityDomain) -> PermissionMode {
        match domain {
            CapabilityDomain::Read => self.read,
            CapabilityDomain::Memory => self.memory,
            CapabilityDomain::Dispatch => self.dispatch,
            CapabilityDomain::Decision => self.decision,
            CapabilityDomain::Config => self.config,
        }
    }

    /// Evaluate the effective permission mode enforcing the Untrusted Source Hard Wall:
    /// whenever `source_trust == SourceTrust::UntrustedExternal`, `Memory`, `Decision`, `Config`,
    /// and any `high_risk_write` tool can NEVER be auto-approved regardless of Bot settings.
    pub fn effective_mode(
        &self,
        domain: CapabilityDomain,
        source_trust: SourceTrust,
        high_risk_write: bool,
    ) -> PermissionMode {
        if source_trust.is_untrusted()
            && (high_risk_write
                || matches!(
                    domain,
                    CapabilityDomain::Memory
                        | CapabilityDomain::Decision
                        | CapabilityDomain::Config
                ))
        {
            return PermissionMode::RequireApproval;
        }
        self.mode_for(domain)
    }
}

/// First-class recurring schedule owned by a Bot (`1:N` per Bot).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BotSchedule {
    pub id: String,
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    pub name: String,
    pub cron: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub prompt: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Persistent Bot definition (global `Main`, project Bot, or custom Bot).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Bot {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub scope: BotScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    /// Legacy profile identifier retained for transitional compatibility; mirrors `acp_agent`.
    #[serde(default)]
    pub profile_id: String,
    /// ACP agent runtime backing this Bot (`agy` / `codex` / `pi`).
    #[serde(default = "default_acp_agent")]
    pub acp_agent: String,
    /// Optional model identifier selected for this Bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional ACP session mode selected for this Bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default)]
    pub role_instruction: String,
    #[serde(default)]
    pub enabled_toolsets: Vec<String>,
    #[serde(default)]
    pub permission_policy: PermissionPolicy,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub external_bindings: BTreeMap<String, Value>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub created_at: u64,
    pub updated_at: u64,
}

impl Bot {
    pub fn is_main(&self) -> bool {
        self.id == MAIN_BOT_ID
    }

    pub fn is_chief(&self) -> bool {
        self.is_main()
    }

    pub fn default_main(now_ms: u64, acp_agent: impl Into<String>) -> Self {
        let agent = acp_agent.into();
        let agent = if agent.trim().is_empty() {
            DEFAULT_ACP_AGENT.to_owned()
        } else {
            agent
        };
        Self {
            id: MAIN_BOT_ID.to_owned(),
            slug: MAIN_BOT_SLUG.to_owned(),
            name: "Bot".to_owned(),
            scope: BotScope::Global,
            scope_id: None,
            profile_id: agent.clone(),
            acp_agent: agent,
            model: None,
            mode: None,
            role_instruction: "You are Bot, the user's global engineering assistant across all Canban projects and connected hosts. Synthesize status, manage work across projects, surface decisions cleanly, and respect approval gates.".to_owned(),
            enabled_toolsets: DEFAULT_MAIN_TOOLSETS.iter().map(|s| (*s).to_owned()).collect(),
            permission_policy: PermissionPolicy::strict(),
            external_bindings: BTreeMap::new(),
            enabled: true,
            created_at: now_ms,
            updated_at: now_ms,
        }
    }

    pub fn default_chief(now_ms: u64) -> Self {
        Self::default_main(now_ms, DEFAULT_ACP_AGENT)
    }
}

/// Persistent long-term memory document owned by a Bot.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BotMemory {
    pub bot_id: String,
    #[serde(default)]
    pub content: String,
    #[serde(default = "default_one_u64")]
    pub revision: u64,
    #[serde(default)]
    pub updated_at: u64,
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
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub last_message_at: u64,
    #[serde(default)]
    pub last_sequence: u64,
    #[serde(default)]
    pub archived: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_acp_state: Option<AcpSessionState>,
    #[serde(default)]
    pub archived: bool,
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
}

impl ChatSenderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Bot => "bot",
            Self::Agent => "agent",
            Self::System => "system",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim() {
            "bot" => Self::Bot,
            "agent" => Self::Agent,
            "system" => Self::System,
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

/// Generic structured embed rendered inside chat streams without coupling `canban-bots` to Kanban.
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
}

impl ChatDeltaPatch {
    /// Returns the target `ChatMessage` identifier affected by this patch.
    pub fn message_id(&self) -> &str {
        match self {
            Self::AppendText { message_id, .. }
            | Self::AppendThinking { message_id, .. }
            | Self::UpsertPart { message_id, .. } => message_id.as_str(),
            Self::FullMessage { message } => message.id.as_str(),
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

/// Lifecycle status of a `PendingAction`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PendingActionStatus {
    #[default]
    Open,
    Resolved,
    Expired,
    Superseded,
    Cancelled,
}

impl PendingActionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::Expired => "expired",
            Self::Superseded => "superseded",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim() {
            "resolved" => Self::Resolved,
            "expired" => Self::Expired,
            "superseded" => Self::Superseded,
            "cancelled" => Self::Cancelled,
            _ => Self::Open,
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, Self::Open)
    }
}

/// Actionable decision, permission prompt, proposal, or review gate awaiting resolution.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PendingAction {
    pub id: String,
    #[serde(default = "default_local_host")]
    pub host_id: String,
    pub kind: String,
    pub status: PendingActionStatus,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<ResourceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    #[serde(default)]
    pub source_trust: SourceTrust,
    pub title: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_request_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Value>,
    /// Client-side transient indicator set when the owning remote host is offline.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_offline: bool,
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

/// Slash command or skill advertised by an ACP agent runtime (`available_commands_update`
/// for `agy`/`pi-acp`/standard ACP agents, or `skills/list` + built-ins for `codex`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BotCommandInfo {
    /// Command or skill name without a leading `/` (e.g. `"plan"`, `"compact"`, `"dst"`).
    pub name: String,
    /// Short human-readable description.
    #[serde(default)]
    pub description: String,
    /// Optional argument placeholder hint (from ACP `input.hint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
    /// Optional category (`"command"` or `"skill"`) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Portable `* Chief` state bundle for live Primary Host machine migration (`chief.export` / `chief.import`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ChiefExportBundle {
    #[serde(default = "default_one_u32")]
    pub format_version: u32,
    pub exported_at: u64,
    pub bot: Bot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<BotMemory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ChatThread>,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_cursor: Option<ChatReadCursor>,
}
