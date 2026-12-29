//! Shared declarative workflow and durable subscription contracts.
use crate::{Card, Event, Snapshot, WorkspaceSettings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Reserved `project_id` used for host-level Global workflows and schedules.
pub const GLOBAL_PROJECT_ID: &str = "__global";

/// Returns `true` when `project_id` identifies host-level Global scope (`"__global"`).
pub fn is_global_project_id(project_id: &str) -> bool {
    project_id.trim() == GLOBAL_PROJECT_ID
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowScope {
    #[default]
    Project,
    Global,
}

impl WorkflowScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Global => "global",
        }
    }

    pub fn is_global(self) -> bool {
        self == Self::Global
    }
}

pub fn is_default_workflow_scope(v: &WorkflowScope) -> bool {
    *v == WorkflowScope::Project
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowColumn {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDefinition {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "is_default_workflow_scope")]
    pub scope: WorkflowScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<WorkflowColumn>,
    pub entries: BTreeMap<String, String>,
    pub steps: BTreeMap<String, WorkflowStep>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub workspace: WorkspaceSettings,
    #[serde(default = "default_limit")]
    pub max_steps: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_reworks: Option<u32>,
}
fn default_limit() -> u32 {
    100
}

pub const DEFAULT_PARALLEL_TIMEOUT_SECONDS: u64 = 300;
pub const MAX_REWORKS_LIMIT: u32 = 50;
pub const MAX_PARALLEL_BRANCHES: usize = 8;

fn default_parallel_timeout_seconds() -> u64 {
    DEFAULT_PARALLEL_TIMEOUT_SECONDS
}

fn is_default_parallel_timeout_seconds(v: &u64) -> bool {
    *v == DEFAULT_PARALLEL_TIMEOUT_SECONDS
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ParallelMode {
    #[default]
    ReadOnly,
}

pub fn is_default_parallel_mode(v: &ParallelMode) -> bool {
    *v == ParallelMode::ReadOnly
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ParallelFailurePolicy {
    #[default]
    AllowPartial,
    FailFast,
}

pub fn is_default_parallel_failure_policy(v: &ParallelFailurePolicy) -> bool {
    *v == ParallelFailurePolicy::AllowPartial
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ParallelBranch {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    pub instruction: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CircuitBreakerState {
    pub step: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forward_target: Option<String>,
    pub step_count: u32,
    pub step_limit: u32,
    pub total_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_limit: Option<u32>,
    pub tripped_at: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    #[default]
    Rebase,
    Squash,
    Merge,
}

impl MergeStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::Squash => "squash",
            Self::Merge => "merge",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Rebase => "Rebase",
            Self::Squash => "Squash",
            Self::Merge => "Merge commit",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "rebase" => Some(Self::Rebase),
            "squash" => Some(Self::Squash),
            "merge" => Some(Self::Merge),
            _ => None,
        }
    }
}

pub fn is_default_merge_strategy(v: &MergeStrategy) -> bool {
    *v == MergeStrategy::Rebase
}

/// One selectable choice presented by a `WorkflowStep::BotAsk` action card.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BotAskOption {
    #[serde(alias = "value")]
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

fn clean_target_opt(val: Option<String>) -> Option<String> {
    val.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn resolve_wire_targets(
    bot: Option<String>,
    runtime: Option<String>,
    legacy: &[Option<String>],
) -> (Option<String>, Option<String>) {
    let bot = clean_target_opt(bot);
    let runtime = clean_target_opt(runtime);
    if bot.is_some() || runtime.is_some() {
        return (bot, runtime);
    }
    for candidate in legacy {
        if let Some(raw) = candidate
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return crate::classify_legacy_target(raw);
        }
    }
    (None, None)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum WorkflowStepWire {
    Agent {
        #[serde(default)]
        bot: Option<String>,
        #[serde(default)]
        runtime: Option<String>,
        #[serde(default)]
        default_agent: Option<String>,
        #[serde(default, rename = "override")]
        override_agent: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        instruction: String,
        #[serde(default)]
        env: BTreeMap<String, String>,
        next: Option<String>,
    },
    Script {
        run: String,
        #[serde(default)]
        shell: Option<String>,
        #[serde(default)]
        working_directory: Option<String>,
        #[serde(default)]
        timeout_minutes: Option<u32>,
        #[serde(default)]
        timeout_seconds: Option<u64>,
        #[serde(default)]
        continue_on_error: bool,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        next: Option<String>,
        #[serde(default)]
        on_failure: Option<String>,
        #[serde(default)]
        max_reworks: Option<u32>,
    },
    Move {
        column: String,
        next: Option<String>,
    },
    Approval {
        title: String,
        next: Option<String>,
        rework: Option<String>,
    },
    Deliver {
        #[serde(default)]
        bot: Option<String>,
        #[serde(default)]
        runtime: Option<String>,
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        target_branch: Option<String>,
        #[serde(default)]
        strategy: MergeStrategy,
        #[serde(default = "default_sync_upstream")]
        sync_upstream: bool,
        #[serde(default = "default_merge_batch_size")]
        batch_size: u32,
        #[serde(default)]
        test_command: Option<String>,
        #[serde(default)]
        next: Option<String>,
        #[serde(default)]
        rework: Option<String>,
        #[serde(default = "default_max_conflict_attempts")]
        max_conflict_attempts: u32,
    },
    Condition {
        pointer: String,
        equals: Value,
        then: String,
        otherwise: String,
        #[serde(default)]
        max_reworks: Option<u32>,
        #[serde(default)]
        then_is_rework: bool,
        #[serde(default)]
        otherwise_is_rework: bool,
    },
    Parallel {
        #[serde(default)]
        mode: ParallelMode,
        #[serde(default)]
        failure_policy: ParallelFailurePolicy,
        #[serde(default)]
        min_quorum: Option<u32>,
        #[serde(default = "default_parallel_timeout_seconds")]
        timeout_seconds: u64,
        #[serde(default = "default_sync_upstream")]
        publish_draft: bool,
        branches: Vec<ParallelBranch>,
        #[serde(default)]
        next: Option<String>,
        #[serde(default)]
        on_failure: Option<String>,
    },
    Notify {
        message: String,
        next: Option<String>,
    },
    Admit {
        #[serde(default = "default_sync_upstream")]
        agent_slot: bool,
        #[serde(default)]
        max_ready: Option<u32>,
        #[serde(default)]
        next: Option<String>,
    },
    BotPost {
        #[serde(default)]
        bot: String,
        message: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        embed: Option<Value>,
        #[serde(default)]
        next: Option<String>,
    },
    BotAsk {
        #[serde(default)]
        bot: String,
        title: String,
        message: String,
        options: Vec<BotAskOption>,
        #[serde(default)]
        timeout_seconds: Option<u64>,
        #[serde(default)]
        on_timeout: Option<String>,
        #[serde(default)]
        default_choice: Option<String>,
        #[serde(default)]
        next: Option<String>,
    },
    Complete,
}

impl From<WorkflowStepWire> for WorkflowStep {
    fn from(wire: WorkflowStepWire) -> Self {
        match wire {
            WorkflowStepWire::Agent {
                bot,
                runtime,
                default_agent,
                override_agent,
                profile,
                instruction,
                env,
                next,
            } => {
                let (bot, runtime) =
                    resolve_wire_targets(bot, runtime, &[override_agent, default_agent, profile]);
                Self::Agent {
                    bot,
                    runtime,
                    instruction,
                    env,
                    next,
                }
            }
            WorkflowStepWire::Script {
                run,
                shell,
                working_directory,
                timeout_minutes,
                timeout_seconds,
                continue_on_error,
                env,
                next,
                on_failure,
                max_reworks,
            } => Self::Script {
                run,
                shell,
                working_directory,
                timeout_minutes,
                timeout_seconds,
                continue_on_error,
                env,
                next,
                on_failure,
                max_reworks,
            },
            WorkflowStepWire::Move { column, next } => Self::Move { column, next },
            WorkflowStepWire::Approval {
                title,
                next,
                rework,
            } => Self::Approval {
                title,
                next,
                rework,
            },
            WorkflowStepWire::Deliver {
                bot,
                runtime,
                profile,
                target_branch,
                strategy,
                sync_upstream,
                batch_size,
                test_command,
                next,
                rework,
                max_conflict_attempts,
            } => {
                let (bot, runtime) = resolve_wire_targets(bot, runtime, &[profile]);
                Self::Deliver {
                    bot,
                    runtime,
                    target_branch,
                    strategy,
                    sync_upstream,
                    batch_size,
                    test_command,
                    next,
                    rework,
                    max_conflict_attempts,
                }
            }
            WorkflowStepWire::Condition {
                pointer,
                equals,
                then,
                otherwise,
                max_reworks,
                then_is_rework,
                otherwise_is_rework,
            } => Self::Condition {
                pointer,
                equals,
                then,
                otherwise,
                max_reworks,
                then_is_rework,
                otherwise_is_rework,
            },
            WorkflowStepWire::Parallel {
                mode,
                failure_policy,
                min_quorum,
                timeout_seconds,
                publish_draft,
                branches,
                next,
                on_failure,
            } => Self::Parallel {
                mode,
                failure_policy,
                min_quorum,
                timeout_seconds,
                publish_draft,
                branches,
                next,
                on_failure,
            },
            WorkflowStepWire::Notify { message, next } => Self::Notify { message, next },
            WorkflowStepWire::Admit {
                agent_slot,
                max_ready,
                next,
            } => Self::Admit {
                agent_slot,
                max_ready,
                next,
            },
            WorkflowStepWire::BotPost {
                bot,
                message,
                title,
                embed,
                next,
            } => Self::BotPost {
                bot,
                message,
                title,
                embed,
                next,
            },
            WorkflowStepWire::BotAsk {
                bot,
                title,
                message,
                options,
                timeout_seconds,
                on_timeout,
                default_choice,
                next,
            } => Self::BotAsk {
                bot,
                title,
                message,
                options,
                timeout_seconds,
                on_timeout,
                default_choice,
                next,
            },
            WorkflowStepWire::Complete => Self::Complete,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", from = "WorkflowStepWire")]
pub enum WorkflowStep {
    Agent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bot: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<String>,
        instruction: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        next: Option<String>,
    },
    Script {
        run: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_directory: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_minutes: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "is_false")]
        continue_on_error: bool,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_failure: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_reworks: Option<u32>,
    },
    Move {
        column: String,
        next: Option<String>,
    },
    Approval {
        title: String,
        next: Option<String>,
        rework: Option<String>,
    },
    Deliver {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bot: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_branch: Option<String>,
        #[serde(default, skip_serializing_if = "is_default_merge_strategy")]
        strategy: MergeStrategy,
        #[serde(default = "default_sync_upstream", skip_serializing_if = "is_true")]
        sync_upstream: bool,
        #[serde(
            default = "default_merge_batch_size",
            skip_serializing_if = "is_default_merge_batch_size"
        )]
        batch_size: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        test_command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rework: Option<String>,
        /// Automatic merge-conflict hand-offs to the configured target (`bot` or `runtime`)
        /// or host default runtime per run before pausing for a human. `0` disables automatic
        /// conflict resolution.
        #[serde(
            default = "default_max_conflict_attempts",
            skip_serializing_if = "is_default_max_conflict_attempts"
        )]
        max_conflict_attempts: u32,
    },
    Condition {
        pointer: String,
        equals: Value,
        then: String,
        otherwise: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_reworks: Option<u32>,
        #[serde(default, skip_serializing_if = "is_false")]
        then_is_rework: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        otherwise_is_rework: bool,
    },
    Parallel {
        #[serde(default, skip_serializing_if = "is_default_parallel_mode")]
        mode: ParallelMode,
        #[serde(default, skip_serializing_if = "is_default_parallel_failure_policy")]
        failure_policy: ParallelFailurePolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_quorum: Option<u32>,
        #[serde(
            default = "default_parallel_timeout_seconds",
            skip_serializing_if = "is_default_parallel_timeout_seconds"
        )]
        timeout_seconds: u64,
        #[serde(default = "default_sync_upstream", skip_serializing_if = "is_true")]
        publish_draft: bool,
        branches: Vec<ParallelBranch>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_failure: Option<String>,
    },
    Notify {
        message: String,
        next: Option<String>,
    },
    /// Capacity gate: the run waits (`waiting_capacity`) until the scheduler admits it.
    /// Admission follows Board order within the Card's column.
    Admit {
        /// Wait for a free global automatic Agent slot (`scheduler.max_agents`).
        #[serde(default = "default_sync_upstream", skip_serializing_if = "is_true")]
        agent_slot: bool,
        /// At most this many Cards that passed this gate may remain in the gate's column
        /// (for example: keep at most K planned Cards waiting in Backlog).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_ready: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
    /// Post a message or rich embed to a Bot chat thread (`uses: bot.post`).
    BotPost {
        #[serde(default)]
        bot: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        embed: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
    /// Post an interactive question to a Bot chat thread and pause (`waiting_bot_ask`) until
    /// answered or timed out (`uses: bot.ask`).
    BotAsk {
        #[serde(default)]
        bot: String,
        title: String,
        message: String,
        options: Vec<BotAskOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_timeout: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_choice: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
    },
    Complete,
}
impl WorkflowStep {
    pub fn next(&self) -> Option<&str> {
        match self {
            Self::Agent { next, .. }
            | Self::Script { next, .. }
            | Self::Move { next, .. }
            | Self::Approval { next, .. }
            | Self::Deliver { next, .. }
            | Self::Admit { next, .. }
            | Self::Notify { next, .. }
            | Self::BotPost { next, .. }
            | Self::BotAsk { next, .. }
            | Self::Parallel { next, .. } => next.as_deref(),
            _ => None,
        }
    }

    pub fn agent_bot(&self) -> Option<&str> {
        match self {
            Self::Agent { bot, .. } => bot.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            _ => None,
        }
    }

    pub fn agent_runtime(&self) -> Option<&str> {
        match self {
            Self::Agent { runtime, .. } => {
                runtime.as_deref().map(str::trim).filter(|s| !s.is_empty())
            }
            _ => None,
        }
    }

    pub fn agent_target(&self) -> Option<&str> {
        self.agent_bot().or_else(|| self.agent_runtime())
    }

    pub fn deliver_bot(&self) -> Option<&str> {
        match self {
            Self::Deliver { bot, .. } => bot.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            _ => None,
        }
    }

    pub fn deliver_runtime(&self) -> Option<&str> {
        match self {
            Self::Deliver { runtime, .. } => {
                runtime.as_deref().map(str::trim).filter(|s| !s.is_empty())
            }
            _ => None,
        }
    }

    pub fn deliver_target(&self) -> Option<&str> {
        self.deliver_bot().or_else(|| self.deliver_runtime())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkflowRevision {
    #[serde(default)]
    pub host_id: String,
    #[serde(default)]
    pub source_yaml: Option<String>,
    pub id: String,
    pub project_id: String,
    pub workflow_id: String,
    pub revision: u64,
    pub definition: WorkflowDefinition,
    pub created_at: u64,
}
fn deserialize_optional_nonempty_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.filter(|s| !s.trim().is_empty()))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkflowRun {
    pub id: String,
    pub project_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_nonempty_string")]
    pub card_id: Option<String>,
    pub workflow_id: String,
    pub definition_revision: u64,
    pub definition: WorkflowDefinition,
    pub state: String,
    pub step: Option<String>,
    pub visit: u32,
    #[serde(default)]
    pub terminal_id: Option<String>,
    #[serde(default)]
    pub trigger_event_id: Option<String>,
    pub input_digest: String,
    pub inputs: Value,
    pub outputs: BTreeMap<String, Value>,
    pub history: Vec<Value>,
    pub error: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}
impl WorkflowRun {
    pub fn active(&self) -> bool {
        !matches!(
            self.state.as_str(),
            "completed" | "cancelled" | "superseded"
        )
    }

    /// True when this run executes without a bound Board Card (`card_id` is `None`).
    pub fn is_cardless(&self) -> bool {
        self.card_id.is_none()
    }

    /// True when the run's current step is a `Script` step.
    pub fn step_is_script(&self) -> bool {
        self.step.as_ref().is_some_and(|k| {
            matches!(
                self.definition.steps.get(k),
                Some(WorkflowStep::Script { .. })
            )
        })
    }

    /// True when the run's current step is a `Parallel` fan-out step.
    pub fn step_is_parallel(&self) -> bool {
        self.step.as_ref().is_some_and(|k| {
            matches!(
                self.definition.steps.get(k),
                Some(WorkflowStep::Parallel { .. })
            )
        })
    }

    /// Persisted automatic rework count for a specific step on this run.
    pub fn rework_count(&self, step_id: &str) -> u32 {
        self.inputs["rework_counts"]["steps"][step_id]
            .as_u64()
            .or_else(|| self.inputs["script_failures"][step_id].as_u64())
            .unwrap_or(0) as u32
    }

    /// Persisted total automatic rework count across all guarded loops on this run.
    pub fn rework_total(&self) -> u32 {
        self.inputs["rework_counts"]["total"].as_u64().unwrap_or(0) as u32
    }

    /// Active circuit-breaker pause state when `max_reworks` tripped `waiting_approval`.
    pub fn circuit_breaker(&self) -> Option<CircuitBreakerState> {
        let val = self.inputs.get("rework_counts")?.get("circuit_breaker")?;
        if val.is_null() {
            return None;
        }
        serde_json::from_value(val.clone()).ok()
    }

    /// Resolves a `workflow_step` reference (possibly suffixed with `:{visit}`) to a step ID.
    pub fn resolve_step_id<'a>(&'a self, step_ref: Option<&'a str>) -> Option<&'a str> {
        let Some(raw) = step_ref else {
            return self.step.as_deref();
        };
        if self.definition.steps.contains_key(raw) {
            return Some(raw);
        }
        if let Some((base, visit)) = raw.rsplit_once(':')
            && !visit.is_empty()
            && visit.chars().all(|c| c.is_ascii_digit())
            && self.definition.steps.contains_key(base)
        {
            return Some(base);
        }
        self.step.as_deref()
    }

    /// Custom environment layers for `step_ref`: workflow `env` < `$CANBAN_ENV` < step `env`.
    pub fn custom_env_for_step(&self, step_ref: Option<&str>) -> BTreeMap<String, String> {
        let mut env = self.definition.env.clone();
        if let Some(obj) = self.inputs["env"].as_object() {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), s.to_owned());
                }
            }
        }
        if let Some(step_id) = self.resolve_step_id(step_ref) {
            match self.definition.steps.get(step_id) {
                Some(WorkflowStep::Agent { env: step_env, .. })
                | Some(WorkflowStep::Script { env: step_env, .. }) => {
                    for (k, v) in step_env {
                        env.insert(k.clone(), v.clone());
                    }
                }
                _ => {}
            }
        }
        env
    }

    /// True when the run's current step is a `Deliver` (Queue Merge) step.
    pub fn step_is_deliver(&self) -> bool {
        self.step.as_ref().is_some_and(|k| {
            matches!(
                self.definition.steps.get(k),
                Some(WorkflowStep::Deliver { .. })
            )
        })
    }

    /// Monotonic queue ticket timestamp recorded when the run entered `Deliver`.
    pub fn merge_queued_at(&self) -> u64 {
        self.inputs["queued_at"].as_u64().unwrap_or(self.created_at)
    }

    /// Transient main-checkout wait reason while holding the head of a Project's merge queue.
    pub fn queue_pause_reason(&self) -> Option<&str> {
        self.inputs["queue_pause_reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// True when this run occupies a slot in its Project's active FIFO merge queue:
    /// either waiting to merge (`waiting_delivery`) or actively resolving a merge conflict
    /// at the head of the queue (`waiting_agent` / `running` at `Deliver`).
    pub fn in_merge_queue(&self, card: &Card) -> bool {
        card.active()
            && !card.resolved()
            && !card.hold_auto_merge
            && self.step_is_deliver()
            && matches!(
                self.state.as_str(),
                "waiting_delivery" | "waiting_batch" | "waiting_agent" | "running"
            )
    }
}

/// Orders active merge-queue runs for `project_id` in strict FIFO order by
/// `(queued_at, storage_index)`.
pub fn project_merge_queue<'a>(
    workflow_runs: &'a [WorkflowRun],
    cards: &[Card],
    project_id: &str,
) -> Vec<&'a WorkflowRun> {
    let cards_by_id: BTreeMap<&str, &Card> = cards.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut entries: Vec<(usize, &'a WorkflowRun)> = workflow_runs
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.project_id == project_id
                && r.card_id
                    .as_deref()
                    .and_then(|cid| cards_by_id.get(cid))
                    .is_some_and(|c| r.in_merge_queue(c))
        })
        .collect();
    entries.sort_by_key(|(idx, r)| (r.merge_queued_at(), *idx));
    entries.into_iter().map(|(_, r)| r).collect()
}

impl Snapshot {
    /// Active FIFO merge queue for `project_id`.
    pub fn merge_queue(&self, project_id: &str) -> Vec<&WorkflowRun> {
        project_merge_queue(&self.workflow_runs, &self.cards, project_id)
    }

    /// Returns `(1_based_position, total_in_queue, head_run)` when `card_id` is in its Project's active merge queue.
    pub fn merge_queue_status(&self, card_id: &str) -> Option<(usize, usize, &WorkflowRun)> {
        let card = self.cards.iter().find(|c| c.id == card_id)?;
        let queue = self.merge_queue(&card.project_id);
        let head = *queue.first()?;
        let pos = queue
            .iter()
            .position(|r| r.card_id.as_deref() == Some(card_id))?;
        Some((pos + 1, queue.len(), head))
    }

    /// Returns the currently active [`MergeBatch`] for `project_id`, if any.
    pub fn active_merge_batch_for_project(&self, project_id: &str) -> Option<&MergeBatch> {
        self.merge_batches
            .iter()
            .find(|b| b.project_id == project_id && b.active())
    }

    /// Returns `(batch, 1_based_non_evicted_index, total_non_evicted)` when `card_id` is actively
    /// participating in an active [`MergeBatch`].
    pub fn active_merge_batch_for_card(
        &self,
        card_id: &str,
    ) -> Option<(&MergeBatch, usize, usize)> {
        for batch in self.merge_batches.iter().filter(|b| b.active()) {
            let live_items: Vec<&MergeBatchItem> =
                batch.items.iter().filter(|item| !item.evicted).collect();
            if let Some(pos) = live_items.iter().position(|item| item.card_id == card_id) {
                return Some((batch, pos + 1, live_items.len()));
            }
        }
        None
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EventSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_related: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_initial: bool,
    /// When `true`, ignore events marked `data.self_action == true`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exclude_self: bool,
    /// Optional Bot slug selector for `event: bot.message` rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubscriptionTarget {
    Consumer,
    Workflow {
        workflow_id: String,
        entry: String,
        card_id: Option<String>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EventSubscription {
    pub id: String,
    pub revision: u64,
    pub selector: EventSelector,
    pub target: SubscriptionTarget,
    pub enabled: bool,
    pub cursor: u64,
    pub created_at: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EventDelivery {
    #[serde(default)]
    pub definition_revision: Option<u64>,
    pub id: String,
    pub subscription_id: String,
    pub subscription_revision: u64,
    pub event_id: String,
    pub offset: u64,
    pub selector: EventSelector,
    pub target: SubscriptionTarget,
    pub state: String,
    pub attempts: u32,
    pub next_attempt_at: u64,
    pub error: Option<String>,
    pub workflow_run_id: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct JournalEvent {
    pub offset: u64,
    #[serde(flatten)]
    pub event: Event,
}
/// Active SQL source reference. Original YAML lives on immutable revisions.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkflowSource {
    #[serde(default)]
    pub host_id: String,
    pub id: String,
    pub project_id: String,
    pub filename: String,
    pub workflow_id: String,
    pub revision: u64,
    pub hash: String,
    pub revision_id: String,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<WorkflowColumn>,
    pub rules: BTreeMap<String, WorkflowRule>,
}
/// One YAML file saved inside a reusable `WorkflowTemplate` collection.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowTemplateFile {
    pub filename: String,
    pub source: String,
}
/// Global reusable workflow source collection (for example `id = "default"` for new Projects).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowTemplate {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_project_name: Option<String>,
    pub sources: Vec<WorkflowTemplateFile>,
    pub updated_at: u64,
}
pub const DEFAULT_WORKFLOW_TEMPLATE_ID: &str = "default";
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleOverlap {
    #[default]
    Skip,
    Queue,
    Allow,
}

impl ScheduleOverlap {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Queue => "queue",
            Self::Allow => "allow",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Skip => "Skip overlap",
            Self::Queue => "Queue 1",
            Self::Allow => "Allow concurrent",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "skip" => Some(Self::Skip),
            "queue" => Some(Self::Queue),
            "allow" => Some(Self::Allow),
            _ => None,
        }
    }
}

pub fn is_default_schedule_overlap(v: &ScheduleOverlap) -> bool {
    *v == ScheduleOverlap::Skip
}

/// Optional Card creation settings for a scheduled `WorkflowRule`.
/// When omitted (`None`), the schedule runs in Cardless Terminal Agent mode.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScheduleCardConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// Provenance recorded on a `Card` created automatically by a scheduled workflow trigger.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleSourceRef {
    pub schedule_id: String,
    pub workflow_id: String,
    pub workflow_name: String,
    pub filename: String,
    pub rule_id: String,
    pub cron: String,
    pub run_id: String,
    pub run_number: u64,
    pub scheduled_at: u64,
}

/// Persistent timer state for an active scheduled `WorkflowRule` (`schedule:<project_id>:<workflow_id>:<rule_id>`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduleState {
    #[serde(default)]
    pub host_id: String,
    pub id: String,
    pub project_id: String,
    pub workflow_id: String,
    pub workflow_name: String,
    pub filename: String,
    pub rule_id: String,
    pub cron: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default)]
    pub overlap: ScheduleOverlap,
    pub creates_card: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub starts_with_script: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scheduled_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_id: Option<String>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default)]
    pub queued_triggers: u32,
    pub updated_at: u64,
}

/// Per-step execution trace entry recorded inside a Cardless [`ScheduledRun`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScheduledStepRecord {
    pub step_id: String,
    /// `"script"` | `"agent"` | `"notify"` | `"complete"`.
    pub kind: String,
    /// `"running"` | `"completed"` | `"failed"` | `"blocked"` | `"skipped"`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Persistent execution record for a scheduled workflow trigger (Card-creating or Cardless Terminal Agent).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ScheduledRun {
    #[serde(default)]
    pub host_id: String,
    pub id: String,
    pub schedule_id: String,
    pub project_id: String,
    pub workflow_id: String,
    pub workflow_name: String,
    pub filename: String,
    pub rule_id: String,
    pub cron: String,
    pub number: u64,
    /// `"cron"` or `"manual"`.
    pub trigger_kind: String,
    pub creates_card: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default)]
    pub cwd: String,
    /// One of `"queued"`, `"starting"`, `"running"`, `"completed"`, `"blocked"`, `"failed"`, `"skipped"`, `"cancelled"`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ScheduledStepRecord>,
    pub scheduled_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_requested_at: Option<u64>,
    pub updated_at: u64,
}

impl ScheduledRun {
    pub fn active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "queued" | "starting" | "unknown" | "running" | "working"
        )
    }

    pub fn short_id(&self) -> &str {
        self.id.rsplit(':').next().unwrap_or(&self.id)
    }
}

fn default_rule_event() -> String {
    "schedule".into()
}

fn is_empty_selector(s: &EventSelector) -> bool {
    *s == EventSelector::default()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRule {
    #[serde(default = "default_rule_event")]
    pub event: String,
    #[serde(default)]
    pub start_at: String,
    #[serde(default, rename = "match", skip_serializing_if = "is_empty_selector")]
    pub selector: EventSelector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "is_default_schedule_overlap")]
    pub overlap: ScheduleOverlap,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<ScheduleCardConfig>,
    /// Optional Bot slug delivery target for scheduled workflows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    /// When `true`, matching non-schedule events start a cardless `WorkflowRun` (`card_id: None`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub cardless: bool,
    #[serde(default = "enabled_rule")]
    pub enabled: bool,
}
impl Default for WorkflowRule {
    fn default() -> Self {
        Self {
            event: default_rule_event(),
            start_at: String::new(),
            selector: EventSelector::default(),
            cron: None,
            timezone: None,
            overlap: ScheduleOverlap::default(),
            card: None,
            bot: None,
            cardless: false,
            enabled: true,
        }
    }
}
impl WorkflowRule {
    pub fn is_schedule(&self) -> bool {
        self.event == "schedule" || self.cron.is_some()
    }

    pub fn is_github_event(&self) -> bool {
        self.event.starts_with("github.")
    }

    pub fn is_bot_message_event(&self) -> bool {
        self.event == "bot.message"
    }

    /// True when this non-schedule rule executes without a bound Board Card.
    /// `event: bot.message` rules are cardless by default.
    pub fn is_cardless_event(&self) -> bool {
        self.cardless || self.is_bot_message_event()
    }
}
fn enabled_rule() -> bool {
    true
}
/// A Project configuration conversation has no business Card or assignment.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ConfigurationSession {
    pub id: String,
    pub project_id: String,
    pub profile_id: String,
    pub provider_session_id: Option<String>,
    pub generation: u64,
    pub state: String,
    pub prompt: String,
    pub error: Option<String>,
}

/// One Card participating in an in-flight or historical merge batch.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeBatchItem {
    pub card_id: String,
    pub card_number: u64,
    pub workflow_run_id: String,
    pub branch: String,
    pub worktree: String,
    pub base_head: String,
    /// Target-branch HEAD SHA immediately before this Card's commits were integrated
    /// in the merge-queue worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrated_commit: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub evicted: bool,
}

/// Persistent record for a batch merge-queue execution (including any conflict resolution session).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MergeBatch {
    pub id: String,
    pub project_id: String,
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub target_branch: String,
    pub target_head: String,
    #[serde(default)]
    pub strategy: MergeStrategy,
    #[serde(default = "default_sync_upstream")]
    pub sync_upstream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_command: Option<String>,
    pub worktree: String,
    /// One of: "integrating", "testing", "queued", "running", "completed", "blocked", "failed", "cancelled".
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_card_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_output: Option<String>,
    #[serde(default)]
    pub items: Vec<MergeBatchItem>,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Exact Agent scheduling/launch facts; absent in legacy batches. Never infer from integration time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// Number of automatic re-queues performed after unexpected conflict-agent ACP child crashes.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub crash_retry_count: u32,
    pub created_at: u64,
    pub updated_at: u64,
}

impl MergeBatch {
    pub fn active(&self) -> bool {
        matches!(
            self.state.as_str(),
            "integrating" | "testing" | "queued" | "running"
        )
    }

    pub fn short_id(&self) -> &str {
        self.id.rsplit(':').next().unwrap_or(&self.id)
    }
}

fn default_sync_upstream() -> bool {
    true
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// Default maximum Cards combined into one batch on a `deliver` step.
pub const DEFAULT_MERGE_BATCH_SIZE: u32 = 5;
fn default_merge_batch_size() -> u32 {
    DEFAULT_MERGE_BATCH_SIZE
}
fn is_default_merge_batch_size(v: &u32) -> bool {
    *v == DEFAULT_MERGE_BATCH_SIZE
}

/// Default automatic merge-conflict rework attempts for a `deliver` step.
pub const DEFAULT_MAX_CONFLICT_ATTEMPTS: u32 = 3;
fn default_max_conflict_attempts() -> u32 {
    DEFAULT_MAX_CONFLICT_ATTEMPTS
}
fn is_default_max_conflict_attempts(v: &u32) -> bool {
    *v == DEFAULT_MAX_CONFLICT_ATTEMPTS
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[cfg(test)]
mod cardless_and_settings_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workflow_run_card_id_deserializes_empty_and_null_as_none() {
        let base = json!({
            "id": "run-1",
            "project_id": "proj-1",
            "workflow_id": "wf-1",
            "definition_revision": 1,
            "definition": {
                "id": "wf-1",
                "name": "Test",
                "entries": {"main": "done"},
                "steps": {"done": {"type": "complete"}}
            },
            "state": "running",
            "step": "done",
            "visit": 1,
            "input_digest": "abc",
            "inputs": {},
            "outputs": {},
            "history": [],
            "error": null,
            "created_at": 1,
            "updated_at": 1
        });
        for (card_val, expected) in [
            (Some(json!("")), None),
            (Some(json!("   ")), None),
            (Some(json!(null)), None),
            (None, None),
            (Some(json!("card-42")), Some("card-42")),
        ] {
            let mut obj = base.clone();
            if let Some(v) = card_val {
                obj["card_id"] = v;
            }
            let run: WorkflowRun = serde_json::from_value(obj).unwrap();
            assert_eq!(run.card_id.as_deref(), expected);
            assert_eq!(run.is_cardless(), expected.is_none());
        }

        // Verify backward-compatible WorkflowStep deserialization from legacy SQLite JSON.
        let step: WorkflowStep = serde_json::from_value(json!({
            "type": "agent",
            "default_agent": "developer",
            "instruction": "do work",
            "next": null
        }))
        .unwrap();
        assert_eq!(step.agent_bot(), None);
        assert_eq!(step.agent_runtime(), None);
        let ser = serde_json::to_value(&step).unwrap();
        assert!(ser.get("default_agent").is_none());
        assert!(ser.get("override").is_none());
        assert!(ser.get("profile").is_none());

        let step: WorkflowStep = serde_json::from_value(json!({
            "type": "agent",
            "override": "reviewer",
            "instruction": "review",
            "next": null
        }))
        .unwrap();
        assert_eq!((step.agent_bot(), step.agent_runtime()), (None, None));

        let step: WorkflowStep = serde_json::from_value(json!({
            "type": "agent",
            "default_agent": "codex",
            "instruction": "code",
            "next": null
        }))
        .unwrap();
        assert_eq!(
            (step.agent_bot(), step.agent_runtime()),
            (None, Some("codex"))
        );

        let step: WorkflowStep = serde_json::from_value(json!({
            "type": "agent",
            "default_agent": "herdr-custom",
            "instruction": "code",
            "next": null
        }))
        .unwrap();
        assert_eq!(
            (step.agent_bot(), step.agent_runtime()),
            (None, Some("herdr-custom"))
        );

        let step: WorkflowStep = serde_json::from_value(json!({
            "type": "agent",
            "profile": "ops-bot",
            "instruction": "ops",
            "next": null
        }))
        .unwrap();
        assert_eq!(
            (step.agent_bot(), step.agent_runtime()),
            (Some("ops-bot"), None)
        );

        let deliver_legacy: WorkflowStep = serde_json::from_value(json!({
            "type": "deliver",
            "profile": "merger"
        }))
        .unwrap();
        assert_eq!(
            (
                deliver_legacy.deliver_bot(),
                deliver_legacy.deliver_runtime()
            ),
            (None, None)
        );

        let deliver_rt: WorkflowStep = serde_json::from_value(json!({
            "type": "deliver",
            "profile": "agy"
        }))
        .unwrap();
        assert_eq!(
            (deliver_rt.deliver_bot(), deliver_rt.deliver_runtime()),
            (None, Some("agy"))
        );

        let deliver_bot: WorkflowStep = serde_json::from_value(json!({
            "type": "deliver",
            "profile": "release-bot"
        }))
        .unwrap();
        assert_eq!(
            (deliver_bot.deliver_bot(), deliver_bot.deliver_runtime()),
            (Some("release-bot"), None)
        );

        assert!(
            serde_json::from_value::<WorkflowStep>(json!({
                "type": "agent",
                "bogus_field": 1,
                "instruction": "x",
                "next": null
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<WorkflowStep>(json!({
                "type": "deliver",
                "bogus_field": 1
            }))
            .is_err()
        );
        let legacy_card: Card = serde_json::from_value(json!({
            "id": "c1",
            "project_id": "p1",
            "number": 1,
            "title": "Legacy",
            "body": "",
            "assignee": "developer",
            "stage": "backlog",
            "revision": 1,
            "attention": null,
            "archived_at": null,
            "archive": null,
            "archive_error": null,
            "worktree": null,
            "created_at": 1
        }))
        .unwrap();
        assert_eq!(legacy_card.id, "c1");
    }
}
