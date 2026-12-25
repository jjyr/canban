pub use canban_chat::*;

mod channel_dto;
mod routing;
mod session_config;
mod slug;

pub use channel_dto::*;
pub use routing::*;
pub use session_config::*;
pub use slug::*;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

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

fn default_auto_approve() -> PermissionMode {
    PermissionMode::AutoApprove
}

fn default_local_host() -> String {
    "local".to_owned()
}

fn default_acp_agent() -> String {
    DEFAULT_ACP_AGENT.to_owned()
}

/// Trust classification of the event or caller initiating a bot turn, tool call, or workflow run.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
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
    pub const ALL: [Self; 5] = [
        Self::Read,
        Self::Memory,
        Self::Dispatch,
        Self::Decision,
        Self::Config,
    ];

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
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    AutoApprove,
    #[default]
    RequireApproval,
}

/// Three-tier permission classification derived from [`PermissionPolicy`].
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTier {
    Strict,
    Balanced,
    #[default]
    Auto,
}

impl PermissionTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Balanced => "balanced",
            Self::Auto => "auto",
        }
    }
}

/// Simplified user-facing permission preset for a Bot.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    Strict,
    #[default]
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
        Self::parse(raw).unwrap_or_default()
    }
}

/// Per-Bot permission policy across the 5 capability domains.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionPolicy {
    #[serde(default = "default_auto_approve")]
    pub read: PermissionMode,
    #[serde(default = "default_auto_approve")]
    pub memory: PermissionMode,
    #[serde(default = "default_auto_approve")]
    pub dispatch: PermissionMode,
    #[serde(default = "default_auto_approve")]
    pub decision: PermissionMode,
    #[serde(default = "default_auto_approve")]
    pub config: PermissionMode,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self::auto()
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

    /// Balanced tier: read, memory, and dispatch auto-approved; decision & config require approval.
    pub fn balanced() -> Self {
        Self {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::AutoApprove,
            dispatch: PermissionMode::AutoApprove,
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

    /// Safe default policy: `Read` is auto-approved; all mutating/decision domains require approval.
    pub fn conservative_default() -> Self {
        Self {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::RequireApproval,
            dispatch: PermissionMode::RequireApproval,
            decision: PermissionMode::RequireApproval,
            config: PermissionMode::RequireApproval,
        }
    }

    /// Balanced default policy: `Read`, `Memory`, and `Dispatch` are auto-approved;
    /// `Decision` and `Config` require approval.
    pub fn balanced_default() -> Self {
        Self::balanced()
    }

    /// Fully autonomous policy (still subject to the `UntrustedExternal` hard wall).
    pub fn all_auto_approve() -> Self {
        Self::auto()
    }

    /// Strict policy requiring approval for every domain, including `Read`.
    pub fn all_require_approval() -> Self {
        Self {
            read: PermissionMode::RequireApproval,
            memory: PermissionMode::RequireApproval,
            dispatch: PermissionMode::RequireApproval,
            decision: PermissionMode::RequireApproval,
            config: PermissionMode::RequireApproval,
        }
    }

    pub fn from_tier(tier: PermissionTier) -> Self {
        match tier {
            PermissionTier::Strict => Self::strict(),
            PermissionTier::Balanced => Self::balanced(),
            PermissionTier::Auto => Self::auto(),
        }
    }

    pub fn tier(&self) -> PermissionTier {
        if self.dispatch == PermissionMode::AutoApprove
            && self.decision == PermissionMode::AutoApprove
            && self.config == PermissionMode::AutoApprove
        {
            PermissionTier::Auto
        } else if self.dispatch == PermissionMode::AutoApprove {
            PermissionTier::Balanced
        } else {
            PermissionTier::Strict
        }
    }

    pub fn from_preset(preset: PermissionPreset) -> Self {
        match preset {
            PermissionPreset::Strict => Self::strict(),
            PermissionPreset::Auto => Self::auto(),
        }
    }

    pub fn preset(&self) -> PermissionPreset {
        match self.tier() {
            PermissionTier::Auto => PermissionPreset::Auto,
            PermissionTier::Strict | PermissionTier::Balanced => PermissionPreset::Strict,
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

    pub fn set_mode(&mut self, domain: CapabilityDomain, mode: PermissionMode) {
        match domain {
            CapabilityDomain::Read => self.read = mode,
            CapabilityDomain::Memory => self.memory = mode,
            CapabilityDomain::Dispatch => self.dispatch = mode,
            CapabilityDomain::Decision => self.decision = mode,
            CapabilityDomain::Config => self.config = mode,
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
    /// Optional reasoning effort selected for this Bot (`low` / `medium` / `high` / `xhigh`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Optional dual-model orchestrator configuration (used by `agy` when model is `"orchestrator"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<OrchestratorConfig>,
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
    #[serde(default)]
    pub builtin: bool,
    pub created_at: u64,
    pub updated_at: u64,
}

impl Bot {
    pub fn is_main(&self) -> bool {
        self.id == MAIN_BOT_ID || self.builtin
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
            reasoning_effort: None,
            orchestrator: None,
            role_instruction: "You are Bot, the user's global engineering assistant across all Canban projects and connected hosts. Synthesize status, manage work across projects, surface decisions cleanly, and respect approval gates. Refer to tracked work items as tasks when communicating with the user.".to_owned(),
            enabled_toolsets: DEFAULT_MAIN_TOOLSETS.iter().map(|s| (*s).to_owned()).collect(),
            permission_policy: PermissionPolicy::auto(),
            external_bindings: BTreeMap::new(),
            enabled: true,
            builtin: true,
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

impl From<&BotMemory> for CompactionMemory {
    fn from(mem: &BotMemory) -> Self {
        Self {
            content: mem.content.clone(),
            revision: mem.revision,
        }
    }
}

impl From<BotMemory> for CompactionMemory {
    fn from(mem: BotMemory) -> Self {
        Self {
            content: mem.content,
            revision: mem.revision,
        }
    }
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
    /// Optional origin scope (`"project"` when discovered from the active project/worktree).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}
