//! Vendor-agnostic normalization of ACP v1/v2 and backend-specific wire events into
//! canonical subagent (`AgentRun`) and multi-agent coordination (`Swarm`) primitives.
//!
//! Stage 2 protocol branches (`codex`, `agy`, `claude`/`opencode`/`gemini`/`pi`) extend
//! these entrypoints without leaking vendor-specific JSON layouts upward into `app-server`
//! or `ui`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use canban_chat::{
    AgentRunControlAction, AgentRunOrigin, AgentRunStatus, ChildTranscriptItem,
    ChildTranscriptPage, SubagentVisibilityTier, SwarmPlanStep, SwarmStatus,
};

use crate::{
    launch::AcpBackendKind,
    protocol::{AcpPermissionRequestParams, AcpSessionUpdateParams},
};

/// Typed error returned when an ACP backend or session does not support an optional
/// orchestration capability (such as live child transcript fetch or interactive control).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedCapabilityError {
    pub capability: String,
}

impl UnsupportedCapabilityError {
    pub fn new(capability: impl Into<String>) -> Self {
        Self {
            capability: capability.into(),
        }
    }
}

impl std::fmt::Display for UnsupportedCapabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UnsupportedCapability: {}", self.capability)
    }
}

impl std::error::Error for UnsupportedCapabilityError {}

/// Returns `true` when `err` (or any source in its anyhow chain) is an
/// [`UnsupportedCapabilityError`].
pub fn is_unsupported_capability(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.is::<UnsupportedCapabilityError>())
}

/// Canonical vendor-agnostic orchestration event emitted by ACP wire normalization.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AcpNormalizedEvent {
    AgentRunUpsert {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        swarm_ref: Option<String>,
        #[serde(default)]
        origin: AgentRunOrigin,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        roster_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        status: AgentRunStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        latest_activity: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<u8>,
        #[serde(default)]
        visibility_tier: SubagentVisibilityTier,
    },
    AgentRunStep {
        run_key: String,
        step_id: String,
        kind: String,
        name: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        raw_payload: Value,
    },
    SwarmUpsert {
        swarm_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        status: SwarmStatus,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        plan_steps: Vec<SwarmPlanStep>,
    },
    SwarmBoardPost {
        swarm_ref: String,
        seq: u64,
        sender: String,
        #[serde(default)]
        kind: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mentions: Vec<String>,
        text: String,
        timestamp_ms: u64,
    },
}

/// Capability-aware configuration passed into [`normalize_session_update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizeContext {
    pub backend: AcpBackendKind,
    /// When `false` (e.g. `pi`), generic tool names like `"task"` or `"agent"` are NOT
    /// classified as subagent spawns unless the wire frame explicitly declares `kind == "subagent"`
    /// or uses a structured `subagent_update` / ACP v2 event.
    pub allow_tool_name_heuristics: bool,
    pub default_visibility_tier: SubagentVisibilityTier,
}

impl NormalizeContext {
    pub fn for_backend(backend: AcpBackendKind) -> Self {
        match backend {
            AcpBackendKind::Pi => Self {
                backend,
                allow_tool_name_heuristics: false,
                default_visibility_tier: SubagentVisibilityTier::Opaque,
            },
            AcpBackendKind::Codex => Self {
                backend,
                allow_tool_name_heuristics: true,
                default_visibility_tier: SubagentVisibilityTier::FullTranscript,
            },
            AcpBackendKind::Agy => Self {
                backend,
                allow_tool_name_heuristics: true,
                default_visibility_tier: SubagentVisibilityTier::Coarse,
            },
        }
    }
}

/// Returns `true` when `name` matches a recognized subagent tool name across supported runtimes.
pub fn is_subagent_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "invoke_subagent" | "spawn_agent" | "subagent" | "task" | "agent"
    ) || lower.starts_with("invoke_subagent")
        || lower.starts_with("spawn_agent")
}

fn extract_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        val.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

fn extract_summary(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    extract_str(val, &["summary", "text", "result", "output", "message"]).map(str::to_owned)
}

fn extract_step_detail(
    arguments: &Value,
    output: Option<&Value>,
    error: Option<&str>,
) -> Option<String> {
    if let Some(err) = error.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(err.to_owned());
    }
    if let Some(out) = output.and_then(extract_summary) {
        return Some(out);
    }
    if let Some(s) = arguments.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    extract_str(
        arguments,
        &[
            "command", "path", "file", "query", "pattern", "target", "url",
        ],
    )
    .map(str::to_owned)
}

fn extract_claude_meta_parent(meta: Option<&Value>) -> Option<String> {
    let m = meta?;
    m.get("claudeCode")
        .or_else(|| m.get("claude_code"))
        .and_then(|cc| extract_str(cc, &["parentToolUseId", "parent_tool_use_id"]))
        .or_else(|| extract_str(m, &["parentToolUseId", "parent_tool_use_id"]))
        .map(str::to_owned)
}

/// Extracts parent run correlation key from an ACP `session/update` frame and its `_meta`.
///
/// Correlation priority:
/// 1. Explicit ACP v2 / structured parent fields (`parentRunId`, `parentSessionId`, `parentThreadId`)
/// 2. Standard/extended tool correlation (`parentToolCallId`, `parent_tool_call_id`, `agentThreadId`)
/// 3. Claude Code `_meta.claudeCode.parentToolUseId` (on either params `_meta` or `update._meta`)
/// 4. OpenCode `parentID` / `parent_id`
pub fn extract_parent_correlation(update: &Value, meta: Option<&Value>) -> Option<String> {
    if let Some(id) = extract_str(
        update,
        &[
            "parentRunId",
            "parent_run_id",
            "parentSessionId",
            "parent_session_id",
            "parentThreadId",
            "parent_thread_id",
            "parentToolCallId",
            "parent_tool_call_id",
            "agentThreadId",
            "agent_thread_id",
        ],
    ) {
        return Some(id.to_owned());
    }
    if let Some(id) =
        extract_claude_meta_parent(meta).or_else(|| extract_claude_meta_parent(update.get("_meta")))
    {
        return Some(id);
    }
    if let Some(id) = extract_str(update, &["parentID", "parent_id"]) {
        return Some(id.to_owned());
    }
    meta.and_then(|m| {
        extract_str(
            m,
            &[
                "parentRunId",
                "parent_run_id",
                "parentToolCallId",
                "parent_tool_call_id",
                "parentSessionId",
                "parent_session_id",
            ],
        )
        .map(str::to_owned)
    })
}

/// Extracts a parent/child run correlation key from an incoming `session/request_permission`
/// request (`params._meta`, `tool_call._meta`, `tool_call.parentToolCallId`, `agentThreadId`,
/// or `childSessionId`).
pub fn extract_permission_parent_correlation(
    params: &AcpPermissionRequestParams,
) -> Option<String> {
    extract_parent_correlation(&params.tool_call, params.effective_meta()).or_else(|| {
        extract_str(
            &params.tool_call,
            &[
                "childSessionId",
                "child_session_id",
                "subagentId",
                "subagent_id",
                "runId",
                "run_id",
            ],
        )
        .map(str::to_owned)
    })
}

fn parse_swarm_plan_steps(val: &Value) -> Vec<SwarmPlanStep> {
    let Some(arr) = val
        .get("planSteps")
        .or_else(|| val.get("plan_steps"))
        .or_else(|| val.get("plan"))
        .or_else(|| val.get("steps"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let label = extract_str(item, &["label", "title", "content", "step"])?.to_owned();
            let status = extract_str(item, &["status"])
                .unwrap_or("pending")
                .to_owned();
            let id = extract_str(item, &["id"]).map(str::to_owned);
            let owner = extract_str(item, &["owner", "assignee"]).map(str::to_owned);
            Some(SwarmPlanStep {
                id,
                label,
                status,
                owner,
            })
        })
        .collect()
}

/// Normalizes an ACP `session/update` notification into zero or more [`AcpNormalizedEvent`]s.
///
/// `known_run_keys` lists logical run keys already tracked on the current assistant message so
/// follow-up `tool_call_update` frames update the existing `AgentRun` even when heuristics are off.
pub fn normalize_session_update(
    ctx: &NormalizeContext,
    params: &AcpSessionUpdateParams,
    known_run_keys: &BTreeSet<String>,
    now_ms: u64,
) -> Vec<AcpNormalizedEvent> {
    let update = &params.update;
    let meta = params.effective_meta();
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        "subagent_update" | "subagent_started" | "subagent_delta" | "subagent_completed" => {
            let key = extract_str(
                update,
                &[
                    "childSessionId",
                    "child_session_id",
                    "agentThreadId",
                    "agent_thread_id",
                    "subagentId",
                    "subagent_id",
                    "toolCallId",
                    "tool_call_id",
                    "id",
                ],
            )
            .unwrap_or("subagent")
            .to_owned();
            let default_status = if kind == "subagent_completed" {
                AgentRunStatus::Completed
            } else {
                AgentRunStatus::Running
            };
            let status = extract_str(update, &["status"])
                .map(AgentRunStatus::from_str_lossy)
                .unwrap_or(default_status);
            let child_session_id = extract_str(
                update,
                &[
                    "childSessionId",
                    "child_session_id",
                    "agentThreadId",
                    "agent_thread_id",
                    "sessionID",
                ],
            )
            .map(str::to_owned);
            let origin = if update
                .get("childSessionId")
                .or_else(|| update.get("child_session_id"))
                .is_some()
            {
                AgentRunOrigin::AcpV2Subagent
            } else if update
                .get("agentThreadId")
                .or_else(|| update.get("agent_thread_id"))
                .is_some()
            {
                AgentRunOrigin::ChildSession
            } else if update
                .get("swarmId")
                .or_else(|| update.get("swarm_id"))
                .is_some()
            {
                AgentRunOrigin::SwarmWorker
            } else {
                AgentRunOrigin::SubagentTool
            };
            let visibility_tier = extract_str(update, &["visibilityTier", "visibility_tier"])
                .map(SubagentVisibilityTier::from_str_lossy)
                .unwrap_or(if child_session_id.is_some() {
                    SubagentVisibilityTier::FullTranscript
                } else {
                    ctx.default_visibility_tier
                });

            vec![AcpNormalizedEvent::AgentRunUpsert {
                key,
                parent_key: extract_parent_correlation(update, meta),
                swarm_ref: extract_str(update, &["swarmId", "swarm_id", "swarmRef", "swarm_ref"])
                    .map(str::to_owned),
                origin,
                role: extract_str(update, &["role", "agentRole", "agent"]).map(str::to_owned),
                roster_name: extract_str(update, &["rosterName", "roster_name", "nickname"])
                    .map(str::to_owned),
                model: extract_str(update, &["model"]).map(str::to_owned),
                status,
                task: extract_str(update, &["task", "prompt", "description"]).map(str::to_owned),
                latest_activity: extract_str(
                    update,
                    &["latestActivity", "latest_activity", "activity"],
                )
                .map(str::to_owned),
                summary: update
                    .get("summary")
                    .or_else(|| update.get("rawOutput"))
                    .or_else(|| update.get("output"))
                    .and_then(extract_summary),
                error: update.get("error").and_then(extract_summary),
                child_session_id,
                target_thread_id: extract_str(update, &["targetThreadId", "target_thread_id"])
                    .map(str::to_owned),
                depth: update
                    .get("depth")
                    .and_then(Value::as_u64)
                    .and_then(|d| u8::try_from(d).ok()),
                visibility_tier,
            }]
        }
        "swarm_update" => {
            let swarm_ref = extract_str(update, &["swarmId", "swarm_id", "swarmRef", "swarm_ref"])
                .unwrap_or("swarm")
                .to_owned();
            let title = extract_str(update, &["title", "name"]).map(str::to_owned);
            let status = extract_str(update, &["status"])
                .map(SwarmStatus::from_str_lossy)
                .unwrap_or(SwarmStatus::Active);
            let plan_steps = parse_swarm_plan_steps(update);
            vec![AcpNormalizedEvent::SwarmUpsert {
                swarm_ref,
                title,
                status,
                plan_steps,
            }]
        }
        "swarm_board_message" | "session_message" => {
            let swarm_ref = extract_str(update, &["swarmId", "swarm_id", "swarmRef", "swarm_ref"])
                .unwrap_or("swarm")
                .to_owned();
            let seq = update
                .get("seq")
                .or_else(|| update.get("sequence"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let sender = extract_str(update, &["sender", "agent", "from", "fromSessionId"])
                .unwrap_or("agent")
                .to_owned();
            let msg_kind = extract_str(update, &["kind", "messageKind"])
                .unwrap_or("post")
                .to_owned();
            let mentions = update
                .get("mentions")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let text = update
                .get("text")
                .or_else(|| update.get("content"))
                .and_then(extract_summary)
                .unwrap_or_default();
            let timestamp_ms = update
                .get("timestampMs")
                .or_else(|| update.get("timestamp_ms"))
                .or_else(|| update.get("createdAt"))
                .and_then(Value::as_u64)
                .unwrap_or(now_ms);
            if text.is_empty() || seq == 0 {
                return Vec::new();
            }
            vec![AcpNormalizedEvent::SwarmBoardPost {
                swarm_ref,
                seq,
                sender,
                kind: msg_kind,
                mentions,
                text,
                timestamp_ms,
            }]
        }
        "tool_call" | "tool_call_update" => {
            let call_id = extract_str(update, &["toolCallId", "tool_call_id", "id"])
                .unwrap_or("tool-call")
                .to_owned();
            let raw_name = extract_str(update, &["title", "name"]);
            let status_str = extract_str(update, &["status"])
                .unwrap_or("running")
                .to_owned();
            let arguments = update
                .get("rawInput")
                .or_else(|| update.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            let output = update
                .get("rawOutput")
                .or_else(|| update.get("output"))
                .cloned();
            let error = update.get("error").and_then(extract_summary);

            // 1. Check whether this tool call itself spawns/updates a subagent.
            let is_subagent_kind = update
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| k.eq_ignore_ascii_case("subagent"));
            let is_known_run = known_run_keys.contains(&call_id);
            let is_subagent_call = is_known_run
                || is_subagent_kind
                || (ctx.allow_tool_name_heuristics && raw_name.is_some_and(is_subagent_tool_name));

            let parent_key = extract_parent_correlation(update, meta);

            if is_subagent_call {
                let role = extract_str(
                    &arguments,
                    &[
                        "role",
                        "agent",
                        "subagent_type",
                        "subagent",
                        "agentRole",
                        "name",
                    ],
                )
                .or_else(|| extract_str(update, &["role", "agentRole", "agent"]))
                .or_else(|| raw_name.filter(|n| !is_subagent_tool_name(n)))
                .map(str::to_owned);
                let model = extract_str(&arguments, &["model"])
                    .or_else(|| extract_str(update, &["model"]))
                    .map(str::to_owned);
                let task = extract_str(
                    &arguments,
                    &["task", "prompt", "description", "instruction"],
                )
                .or_else(|| extract_str(update, &["task", "prompt", "description"]))
                .map(str::to_owned);
                let latest_activity =
                    extract_str(update, &["latestActivity", "latest_activity"]).map(str::to_owned);
                let summary = update
                    .get("summary")
                    .or(output.as_ref())
                    .and_then(extract_summary);
                let child_session_id = extract_str(
                    update,
                    &[
                        "childSessionId",
                        "child_session_id",
                        "sessionID",
                        "agent_id",
                        "agentId",
                    ],
                )
                .or_else(|| {
                    output.as_ref().and_then(|o| {
                        extract_str(
                            o,
                            &[
                                "childSessionId",
                                "child_session_id",
                                "sessionID",
                                "agent_id",
                                "agentId",
                            ],
                        )
                    })
                })
                .map(str::to_owned);
                let target_thread_id = extract_str(update, &["targetThreadId", "target_thread_id"])
                    .or_else(|| extract_str(&arguments, &["targetThreadId", "target_thread_id"]))
                    .map(str::to_owned);
                let visibility_tier =
                    if child_session_id.is_some() || ctx.backend == AcpBackendKind::Codex {
                        SubagentVisibilityTier::FullTranscript
                    } else {
                        ctx.default_visibility_tier
                    };

                return vec![AcpNormalizedEvent::AgentRunUpsert {
                    key: call_id,
                    parent_key,
                    swarm_ref: extract_str(update, &["swarmId", "swarm_id"]).map(str::to_owned),
                    origin: AgentRunOrigin::SubagentTool,
                    role,
                    roster_name: None,
                    model,
                    status: AgentRunStatus::from_str_lossy(&status_str),
                    task,
                    latest_activity,
                    summary,
                    error,
                    child_session_id,
                    target_thread_id,
                    depth: None,
                    visibility_tier,
                }];
            }

            // 2. Otherwise, if correlated to a parent AgentRun, emit an AgentRunStep.
            if let Some(run_key) = parent_key {
                let detail = extract_step_detail(&arguments, output.as_ref(), error.as_deref());
                let step_kind = update
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("tool_call")
                    .to_owned();
                return vec![AcpNormalizedEvent::AgentRunStep {
                    run_key,
                    step_id: call_id,
                    kind: step_kind,
                    name: raw_name.unwrap_or_default().to_owned(),
                    status: status_str,
                    detail,
                    raw_payload: update.clone(),
                }];
            }

            Vec::new()
        }
        _ => Vec::new(),
    }
}
