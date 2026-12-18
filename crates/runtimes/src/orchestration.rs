//! Runtime orchestration capabilities (`RuntimeOrchestrationCaps`) and the read-only,
//! deterministic [`SwarmObservationSource`] seam for observing file-backed or simulated
//! multi-agent swarms without touching provider files or using wall-clock sleeps.

use anyhow::Result;
use canban_types::{AgentRunStatus, ChildTranscriptItem, SwarmPlanStep, SwarmStatus};
use serde::{Deserialize, Serialize};

/// Level of native subagent support exposed by a runtime backend.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SubagentSupport {
    #[default]
    None,
    ToolHeuristic,
    StructuredWire,
    ChildSession,
}

/// Level of multi-agent swarm coordination support exposed by a runtime backend.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SwarmSupport {
    #[default]
    None,
    ToolInferred,
    NativeBoard,
}

/// Interactive child run control capabilities supported by a runtime backend.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct InteractiveControlCaps {
    #[serde(default)]
    pub steer: bool,
    #[serde(default)]
    pub interrupt: bool,
    #[serde(default)]
    pub kill: bool,
    #[serde(default)]
    pub resume: bool,
}

impl InteractiveControlCaps {
    pub const fn all() -> Self {
        Self {
            steer: true,
            interrupt: true,
            kill: true,
            resume: true,
        }
    }

    pub const fn none() -> Self {
        Self {
            steer: false,
            interrupt: false,
            kill: false,
            resume: false,
        }
    }

    pub const fn any(&self) -> bool {
        self.steer || self.interrupt || self.kill || self.resume
    }
}

/// Static capability metadata describing subagent & swarm support for a runtime catalog entry.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct RuntimeOrchestrationCaps {
    #[serde(default)]
    pub subagent_support: SubagentSupport,
    #[serde(default)]
    pub swarm_support: SwarmSupport,
    #[serde(default)]
    pub streaming_child_steps: bool,
    #[serde(default)]
    pub on_demand_transcript: bool,
    #[serde(default)]
    pub interactive_control: InteractiveControlCaps,
}

impl RuntimeOrchestrationCaps {
    /// Returns the verified orchestration capabilities for a built-in runtime catalog ID.
    pub fn for_catalog_id(id: &str) -> Self {
        let key = id.trim();
        let key = key.strip_prefix("herdr:").unwrap_or(key);
        match key.to_ascii_lowercase().as_str() {
            "codex" | "codex-acp" => Self {
                subagent_support: SubagentSupport::ChildSession,
                swarm_support: SwarmSupport::None,
                streaming_child_steps: true,
                on_demand_transcript: true,
                interactive_control: InteractiveControlCaps::all(),
            },
            "agy" | "antigravity" => Self {
                subagent_support: SubagentSupport::ToolHeuristic,
                swarm_support: SwarmSupport::NativeBoard,
                streaming_child_steps: false,
                on_demand_transcript: true,
                interactive_control: InteractiveControlCaps::none(),
            },
            "claude" | "claude-code" => Self {
                subagent_support: SubagentSupport::StructuredWire,
                swarm_support: SwarmSupport::NativeBoard,
                streaming_child_steps: true,
                on_demand_transcript: true,
                interactive_control: InteractiveControlCaps::none(),
            },
            "opencode" => Self {
                subagent_support: SubagentSupport::ToolHeuristic,
                swarm_support: SwarmSupport::None,
                streaming_child_steps: false,
                on_demand_transcript: true,
                interactive_control: InteractiveControlCaps::none(),
            },
            "gemini" | "gemini-cli" => Self {
                subagent_support: SubagentSupport::ToolHeuristic,
                swarm_support: SwarmSupport::None,
                streaming_child_steps: false,
                on_demand_transcript: false,
                interactive_control: InteractiveControlCaps::none(),
            },
            "pi" | "pi-acp" => Self::default(),
            _ => Self::default(),
        }
    }

    /// True when tool-name heuristics (`invoke_subagent`, `task`, `agent`, etc.) should be
    /// applied for this runtime. Explicitly `false` for `pi` (`SubagentSupport::None`).
    pub const fn allows_tool_name_heuristics(&self) -> bool {
        !matches!(self.subagent_support, SubagentSupport::None)
    }
}

/// Read-only observed worker roster entry returned by [`SwarmObservationSource`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObservedSwarmMember {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub status: AgentRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<String>,
    #[serde(default)]
    pub has_transcript: bool,
}

/// Read-only observed board message returned by [`SwarmObservationSource`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObservedSwarmBoardMessage {
    pub seq: u64,
    pub sender: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    pub text: String,
    pub created_at: u64,
}

/// Read-only observed swarm state snapshot for a provider session.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObservedSwarmSnapshot {
    pub swarm_ref: String,
    pub title: String,
    #[serde(default)]
    pub status: SwarmStatus,
    #[serde(default)]
    pub members: Vec<ObservedSwarmMember>,
    #[serde(default)]
    pub board_messages: Vec<ObservedSwarmBoardMessage>,
    #[serde(default)]
    pub plan_steps: Vec<SwarmPlanStep>,
    #[serde(default)]
    pub board_head_seq: u64,
}

/// Read-only paginated worker transcript returned by [`SwarmObservationSource`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ObservedWorkerTranscriptPage {
    pub child_session_id: String,
    #[serde(default)]
    pub items: Vec<ChildTranscriptItem>,
    #[serde(default)]
    pub has_more: bool,
}

/// Deterministic, strictly read-only seam for observing external swarm metadata and worker
/// transcripts (e.g., `agy` sidecar swarm directory or `crates/sim` `SimSwarmSource`).
///
/// Implementations MUST NEVER mutate provider files and MUST use the explicit `now_ms` parameter
/// rather than reading wall-clock time.
pub trait SwarmObservationSource: Send + Sync {
    /// Reads the current swarm state and incremental board messages with `seq > after_board_seq`
    /// for a given `(backend_kind, provider_session_id)` at deterministic timestamp `now_ms`.
    fn observe_swarm(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        after_board_seq: u64,
        now_ms: u64,
    ) -> Result<Option<ObservedSwarmSnapshot>>;

    /// Reads a paginated slice of a worker's transcript (`child_session_id`) on demand at `now_ms`.
    #[allow(clippy::too_many_arguments)]
    fn read_worker_transcript(
        &self,
        backend_kind: &str,
        provider_session_id: &str,
        child_session_id: &str,
        after_sequence: Option<u64>,
        before_sequence: Option<u64>,
        limit: usize,
        now_ms: u64,
    ) -> Result<Option<ObservedWorkerTranscriptPage>>;
}

/// Default no-op [`SwarmObservationSource`] used when no external swarm adapter is configured.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopSwarmObservationSource;

impl SwarmObservationSource for NoopSwarmObservationSource {
    fn observe_swarm(
        &self,
        _backend_kind: &str,
        _provider_session_id: &str,
        _after_board_seq: u64,
        _now_ms: u64,
    ) -> Result<Option<ObservedSwarmSnapshot>> {
        Ok(None)
    }

    fn read_worker_transcript(
        &self,
        _backend_kind: &str,
        _provider_session_id: &str,
        _child_session_id: &str,
        _after_sequence: Option<u64>,
        _before_sequence: Option<u64>,
        _limit: usize,
        _now_ms: u64,
    ) -> Result<Option<ObservedWorkerTranscriptPage>> {
        Ok(None)
    }
}
