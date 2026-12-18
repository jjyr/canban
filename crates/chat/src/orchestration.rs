//! Canonical orchestration domain models for subagents (`AgentRun`) and multi-agent
//! coordination overlays (`SwarmGroup`, `SwarmBoard`), shared across chat projections,
//! ACP normalization, SQLite persistence, RPC responses, and Desktop/Mobile UI.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of recent steps embedded inline in `ChatContentPart::Subagent`.
pub const MAX_INLINE_SUBAGENT_STEPS: usize = 8;

/// Maximum number of workers embedded inline in `ChatContentPart::SwarmAnchor.roster`.
pub const MAX_INLINE_SWARM_ROSTER: usize = 32;

/// Maximum allowed nesting depth for subagent DAGs (`depth <= 8`).
pub const MAX_AGENT_RUN_DEPTH: u8 = 8;

/// Maximum character length for inline `SwarmAnchor.title`.
pub const MAX_SWARM_TITLE_CHARS: usize = 120;

/// Maximum character length for inline `SwarmWorkerSummary.latest_activity`.
pub const MAX_SWARM_ACTIVITY_CHARS: usize = 96;

/// Maximum character length for inline `SwarmBoardPreview.text`.
pub const MAX_SWARM_PREVIEW_CHARS: usize = 120;

/// Truncates `raw` to at most `max_chars` Unicode scalar values, appending `…` when trimmed.
pub fn truncate_bounded_chars(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if max_chars == 0 {
        return String::new();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        while out.ends_with(char::is_whitespace) {
            out.pop();
        }
        out.push('…');
        out
    }
}

/// Unified execution lifecycle state for an [`AgentRunRecord`].
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunStatus {
    PendingInit,
    #[default]
    Running,
    Waiting,
    WaitingPermission,
    Delegated,
    Stopped,
    Completed,
    Failed,
    Cancelled,
}

impl AgentRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingInit => "pending_init",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::WaitingPermission => "waiting_permission",
            Self::Delegated => "delegated",
            Self::Stopped => "stopped",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending_init" | "pendinginit" | "pending" | "starting" | "queued" => Self::PendingInit,
            "running" | "in_progress" | "inprogress" | "working" | "started" | "active" => {
                Self::Running
            }
            "waiting" | "idle" | "asleep" | "parked" => Self::Waiting,
            "waiting_permission" | "waitingpermission" | "approval" | "needs_approval" => {
                Self::WaitingPermission
            }
            "delegated" => Self::Delegated,
            "stopped" | "paused" | "evicted" => Self::Stopped,
            "completed" | "done" | "succeeded" | "success" => Self::Completed,
            "failed" | "error" | "errored" | "notfound" | "not_found" => Self::Failed,
            "cancelled" | "canceled" | "killed" | "shutdown" | "interrupted" => Self::Cancelled,
            _ => Self::Running,
        }
    }

    /// True when the run has reached a terminal state and will not accept stale
    /// non-terminal updates within the same `generation`.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// True when the run is actively executing, parked/waiting, delegated, or awaiting approval.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::PendingInit
                | Self::Running
                | Self::Waiting
                | Self::WaitingPermission
                | Self::Delegated
        )
    }

    /// True when the run is inactive/evicted but can be revived on a future generation bump.
    pub fn is_revivable(self) -> bool {
        matches!(self, Self::Stopped | Self::Waiting)
    }

    /// True when this run contributes to `attention_count` on a thread or swarm.
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::WaitingPermission | Self::Failed)
    }
}

/// Visibility tier telling UI whether inline steps or on-demand child transcripts are available.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SubagentVisibilityTier {
    Opaque,
    #[default]
    Coarse,
    StreamingSteps,
    FullTranscript,
}

impl SubagentVisibilityTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opaque => "opaque",
            Self::Coarse => "coarse",
            Self::StreamingSteps => "streaming_steps",
            Self::FullTranscript => "full_transcript",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "opaque" => Self::Opaque,
            "streaming_steps" => Self::StreamingSteps,
            "full_transcript" => Self::FullTranscript,
            _ => Self::Coarse,
        }
    }
}

/// Origin classification of an [`AgentRunRecord`].
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunOrigin {
    #[default]
    SubagentTool,
    ChildSession,
    SwarmWorker,
    BotDelegation,
    AcpV2Subagent,
}

impl AgentRunOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SubagentTool => "subagent_tool",
            Self::ChildSession => "child_session",
            Self::SwarmWorker => "swarm_worker",
            Self::BotDelegation => "bot_delegation",
            Self::AcpV2Subagent => "acp_v2_subagent",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "child_session" => Self::ChildSession,
            "swarm_worker" => Self::SwarmWorker,
            "bot_delegation" => Self::BotDelegation,
            "acp_v2_subagent" => Self::AcpV2Subagent,
            _ => Self::SubagentTool,
        }
    }
}

/// Lifecycle state of a multi-agent [`SwarmGroupRecord`].
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SwarmStatus {
    #[default]
    Active,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

impl SwarmStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "waiting" | "idle" => Self::Waiting,
            "completed" | "done" => Self::Completed,
            "failed" | "error" => Self::Failed,
            "cancelled" | "canceled" | "interrupted" | "stopped" => Self::Cancelled,
            _ => Self::Active,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Active | Self::Waiting)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Shared plan/task step inside a [`SwarmGroupRecord`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmPlanStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// Compact inline progress counter for a [`SwarmAnchor`](crate::ChatContentPart::SwarmAnchor).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmPlanProgress {
    pub done: u16,
    pub total: u16,
}

/// Bounded inline roster entry inside [`ChatContentPart::SwarmAnchor`](crate::ChatContentPart::SwarmAnchor).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmWorkerSummary {
    pub run_id: String,
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_activity: Option<String>,
    #[serde(default)]
    pub attention_count: u16,
    #[serde(default)]
    pub has_transcript: bool,
}

/// Bounded inline latest board message preview inside [`ChatContentPart::SwarmAnchor`](crate::ChatContentPart::SwarmAnchor).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmBoardPreview {
    pub seq: u64,
    pub sender: String,
    pub text: String,
    pub at: u64,
}

/// Tiny bounded (~40 bytes) thread orchestration badge included in `Snapshot.chat_threads`
/// and preserved by `Snapshot::strip_for_mobile()`. Never embeds rosters, steps, or transcripts.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThreadOrchestrationBadge {
    #[serde(default)]
    pub active_subagents: u16,
    #[serde(default)]
    pub waiting_permission_count: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_swarm_id: Option<String>,
    #[serde(default)]
    pub swarm_working: u16,
    #[serde(default)]
    pub swarm_total: u16,
}

impl ThreadOrchestrationBadge {
    pub fn is_empty(&self) -> bool {
        self.active_subagents == 0
            && self.waiting_permission_count == 0
            && self.active_swarm_id.is_none()
            && self.swarm_working == 0
            && self.swarm_total == 0
    }
}

/// Interactive control action issued against a live child [`AgentRunRecord`] via `agent.run.control`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentRunControlAction {
    Steer {
        text: String,
    },
    Interrupt,
    Cancel,
    Resume {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

impl AgentRunControlAction {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Steer { .. } => "steer",
            Self::Interrupt => "interrupt",
            Self::Cancel => "cancel",
            Self::Resume { .. } => "resume",
        }
    }
}

/// Single paginated transcript/step entry returned by a live provider or local storage.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ChildTranscriptItem {
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_item_id: Option<String>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
    #[serde(default)]
    pub created_at: u64,
}

/// Paginated child transcript page returned by `StructuredSession::fetch_child_transcript`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ChildTranscriptPage {
    pub child_session_id: String,
    #[serde(default)]
    pub items: Vec<ChildTranscriptItem>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Canonical persistent `agent_runs` record.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRunRecord {
    pub id: String,
    pub thread_id: String,
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm_id: Option<String>,
    pub provider_run_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    #[serde(default)]
    pub origin: AgentRunOrigin,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roster_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub status: AgentRunStatus,
    #[serde(default)]
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<String>,
    #[serde(default)]
    pub depth: u8,
    #[serde(default = "default_generation")]
    pub generation: u64,
    #[serde(default)]
    pub provisional: bool,
    #[serde(default)]
    pub step_count: u32,
    #[serde(default)]
    pub has_transcript: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_action_id: Option<String>,
    #[serde(default)]
    pub visibility_tier: SubagentVisibilityTier,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub updated_at: u64,
}

fn default_generation() -> u64 {
    1
}

/// Persistent `agent_run_items` record for paginated child transcripts and step logs.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AgentRunItemRecord {
    pub run_id: String,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_item_id: Option<String>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
    #[serde(default)]
    pub created_at: u64,
}

impl From<AgentRunItemRecord> for ChildTranscriptItem {
    fn from(item: AgentRunItemRecord) -> Self {
        Self {
            sequence: item.sequence,
            provider_item_id: item.provider_item_id,
            kind: item.kind,
            role: item.role,
            name: item.name,
            status: item.status,
            text: item.text,
            detail: item.detail,
            payload: item.payload,
            created_at: item.created_at,
        }
    }
}

/// Persistent `swarm_groups` record.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmGroupRecord {
    pub id: String,
    pub thread_id: String,
    pub message_id: String,
    pub provider_swarm_ref: String,
    pub title: String,
    #[serde(default)]
    pub status: SwarmStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan_steps: Vec<SwarmPlanStep>,
    #[serde(default)]
    pub board_head_seq: u64,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub updated_at: u64,
}

/// Persistent `swarm_board_messages` record, idempotently keyed by `(swarm_id, seq)`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SwarmBoardMessageRecord {
    pub swarm_id: String,
    pub seq: u64,
    pub sender: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
    pub text: String,
    #[serde(default)]
    pub created_at: u64,
}
