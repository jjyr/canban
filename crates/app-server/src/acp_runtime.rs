//! ACP session runtime manager for Bots and structured agent threads.
//!
//! Decouples session orchestration from OS process spawning via [`canban_acp::AgentTransport`]
//! so production (`AcpProcessTransport` backed by `canban-exec`) and DST (`SimAcpTransport`
//! over `tokio::io::duplex`) exercise the exact same lifecycle, delta persistence, permission
//! gating, cancellation, and startup crash reconciliation logic.

use super::*;
use crate::agent_state_machine::{AgentEffect, AgentEvent, AgentSessionPhase};
use canban_acp::{
    AcpAgentCapabilities, AcpBackendKind, AcpContentBlock, AcpEvent, AcpExecutionMode,
    AcpInitializeParams, AcpLaunchConfig, AcpModeOption, AcpPermissionOption, AcpPermissionRequest,
    AcpPermissionResponse, AcpSessionCancelParams, AcpSessionPromptParams, AcpSessionSetModeParams,
    AcpSessionSetModelParams, AcpSessionSteerParams, AcpStopReason, AgentTransport,
    McpBridgeConfig, ModeResolution, PermissionResponder, StructuredSession, is_acp_cancel_error,
    is_acp_invalid_params, is_acp_method_not_found, normalize_reasoning_effort,
    resolve_backend_mode,
};
use canban_bots::{
    AcpSessionRecord, AcpSessionState, ActionCard, ActionCardOption, Bot, BotCommandInfo,
    ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThread,
    ContextCompactionBuilder, DiffFileStat, PendingAction, PendingActionStatus, PlanStep,
    ResourceRef, SourceTrust, SubagentStep,
};
use canban_mcp::{McpActorKind, McpResourceRef, McpSourceTrust, McpTokenClaims};
use std::collections::BTreeMap;

/// Default TTL (2 hours) for short-lived per-session MCP bearer tokens.
const DEFAULT_MCP_TOKEN_TTL_MS: i64 = 2 * 60 * 60 * 1000;

/// Maximum nested cross-bot delegation depth allowed before rejecting potential loops.
pub(crate) const MAX_DELEGATION_DEPTH: usize = 4;

fn sanitize_bot_dir_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "bot".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Summary of startup crash reconciliation performed on ACP/Chat/Action state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReconcileReport {
    pub interrupted_messages: usize,
    pub interrupted_sessions: usize,
    pub superseded_permissions: usize,
}

/// Parameters describing a session prompt turn to execute on a `ChatThread`.
#[derive(Clone, Debug)]
pub struct SessionTurnRequest {
    pub thread_id: String,
    pub prompt_text: String,
    pub prompt_blocks: Vec<AcpContentBlock>,
    pub bot_id: Option<String>,
    pub profile_id: Option<String>,
    pub cwd: Option<String>,
    pub source_trust: SourceTrust,
    pub force_new_context: bool,
    pub extra_system_prompt: Option<String>,
    pub workflow_run_id: Option<String>,
    pub workflow_step_key: Option<String>,
    pub workflow_visit: Option<u32>,
    pub card_id: Option<String>,
    pub merge_batch_id: Option<String>,
    pub trigger_message_id: Option<String>,
    pub client_request_key: Option<String>,
}

fn resolve_effective_mode(
    backend_kind: AcpBackendKind,
    bot_opt: Option<&Bot>,
    source_trust: SourceTrust,
    available_modes: &[AcpModeOption],
) -> ModeResolution {
    // Hard security boundary: untrusted external channel senders ALWAYS clamp to Strict
    // regardless of the Bot's owner-facing default Mode (e.g. Auto).
    if source_trust == SourceTrust::UntrustedExternal {
        return resolve_backend_mode(backend_kind, AcpExecutionMode::Strict, available_modes);
    }

    if let Some(raw_mode) = bot_opt
        .and_then(|b| b.mode.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let abstract_mode = match raw_mode.to_ascii_lowercase().as_str() {
            "strict" => Some(AcpExecutionMode::Strict),
            "balanced" => Some(AcpExecutionMode::Balanced),
            "auto" => Some(AcpExecutionMode::Auto),
            _ => None,
        };
        return match abstract_mode {
            Some(exec_mode) => resolve_backend_mode(backend_kind, exec_mode, available_modes),
            None => ModeResolution {
                mode_id: Some(raw_mode.to_owned()),
                warning: None,
            },
        };
    }

    let exec_mode = match bot_opt
        .map(|b| b.permission_policy.tier())
        .unwrap_or_default()
    {
        canban_bots::PermissionTier::Strict => AcpExecutionMode::Strict,
        canban_bots::PermissionTier::Balanced => AcpExecutionMode::Balanced,
        canban_bots::PermissionTier::Auto => AcpExecutionMode::Auto,
    };
    resolve_backend_mode(backend_kind, exec_mode, available_modes)
}

fn map_acp_to_profile_backend(kind: AcpBackendKind) -> canban_runtimes::AcpBackendKind {
    match kind {
        AcpBackendKind::Agy => canban_runtimes::AcpBackendKind::Agy,
        AcpBackendKind::Codex => canban_runtimes::AcpBackendKind::Codex,
        AcpBackendKind::Pi => canban_runtimes::AcpBackendKind::Pi,
    }
}

fn clamp_desired_effort(
    backend_kind: AcpBackendKind,
    raw_desired_model: Option<&str>,
    desired_effort: Option<String>,
    available_models: &[canban_acp::AcpModelOption],
) -> Option<String> {
    if backend_kind == AcpBackendKind::Agy
        && raw_desired_model.is_some_and(canban_bots::is_orchestrator_model_id)
    {
        return None;
    }
    let eff = desired_effort?;
    if available_models.is_empty() {
        return Some(eff);
    }
    // When no explicit model is pinned on Agy, `supported_efforts_for_model(Agy, None, ...)`
    // returns empty regardless of whether the backend's default model supports effort; only
    // clamp against `available_models` when an explicit model is configured (or on Codex/Pi).
    if backend_kind == AcpBackendKind::Agy
        && raw_desired_model.map(str::trim).is_none_or(str::is_empty)
    {
        return Some(eff);
    }
    let supported =
        canban_acp::supported_efforts_for_model(backend_kind, raw_desired_model, available_models);
    if supported.iter().any(|s| s == &eff) {
        Some(eff)
    } else if eff == "xhigh" && supported.iter().any(|s| s == "max") {
        // `-max`-only models advertise `"max"` while canonical reasoning effort normalizes
        // `"max"` -> `"xhigh"`; preserve compatibility instead of silently clamping to `None`.
        Some("xhigh".to_owned())
    } else {
        None
    }
}

fn resolve_effective_wire_model_id(
    backend_kind: AcpBackendKind,
    raw_desired_model: Option<&str>,
    desired_effort: Option<&str>,
    available_models: &[canban_acp::AcpModelOption],
) -> Option<String> {
    if backend_kind == AcpBackendKind::Agy
        && raw_desired_model.is_some_and(canban_bots::is_orchestrator_model_id)
    {
        let raw = raw_desired_model.unwrap_or_default().trim();
        if !raw.eq_ignore_ascii_case(canban_bots::ORCHESTRATOR_MODEL_ID)
            && let Some(exact) = available_models
                .iter()
                .find(|m| m.id.trim().eq_ignore_ascii_case(raw))
        {
            return Some(exact.id.trim().to_owned());
        }
        if let Some(preferred) = available_models.iter().find(|m| {
            m.id.trim()
                .eq_ignore_ascii_case(canban_runtimes::AGY_ORCHESTRATOR_CLI_MODEL)
        }) {
            return Some(preferred.id.trim().to_owned());
        }
        if let Some(any_orch) = available_models.iter().find(|m| {
            let id = m.id.trim();
            !id.eq_ignore_ascii_case(canban_bots::ORCHESTRATOR_MODEL_ID)
                && id.to_ascii_lowercase().contains("orchestrator")
        }) {
            return Some(any_orch.id.trim().to_owned());
        }
        return Some(canban_runtimes::AGY_ORCHESTRATOR_CLI_MODEL.to_owned());
    }
    canban_acp::resolve_backend_model_id(
        backend_kind,
        raw_desired_model,
        desired_effort,
        available_models,
    )
}

fn build_agy_orchestrator_pre_args(
    orchestrator: Option<&canban_bots::OrchestratorConfig>,
    available_models: &[canban_acp::AcpModelOption],
    probed_agy_models: &[canban_runtimes::ModelOption],
) -> Vec<String> {
    let Some(cfg) = orchestrator else {
        return Vec::new();
    };
    let normalized = canban_acp::normalize_capabilities_for_backend(
        AcpBackendKind::Agy,
        &AcpAgentCapabilities {
            models: available_models.to_vec(),
            ..AcpAgentCapabilities::default()
        },
    );
    let mut catalog_models: Vec<canban_runtimes::ModelOption> = normalized
        .models
        .into_iter()
        .map(|m| canban_runtimes::ModelOption {
            id: m.id,
            label: m.name,
            supported_efforts: Some(m.supported_efforts),
            default_effort: m.default_effort,
            effort_labels: m.effort_labels,
        })
        .collect();
    if !probed_agy_models.is_empty() {
        catalog_models = canban_runtimes::merge_agy_models(&catalog_models, probed_agy_models);
    }
    if let Some(agy_entry) = canban_runtimes::builtin_catalog()
        .into_iter()
        .find(|e| e.id == "agy")
    {
        catalog_models =
            canban_runtimes::merge_agy_models(&catalog_models, &agy_entry.default_models);
    }
    let mut orch_obj = serde_json::Map::new();
    let planner_label = if let Some(ref planner_model) = cfg.planner_model {
        canban_runtimes::resolve_agy_orchestrator_role_label(
            &catalog_models,
            planner_model,
            cfg.planner_effort.as_deref(),
        )
    } else if let Some(ref planner_effort) = cfg.planner_effort {
        canban_runtimes::resolve_agy_orchestrator_role_label(
            &catalog_models,
            canban_runtimes::AGY_DEFAULT_PLANNER_MODEL,
            Some(planner_effort.as_str()),
        )
    } else {
        None
    };
    if let Some(label) = planner_label {
        orch_obj.insert("planner".to_owned(), serde_json::Value::String(label));
    }
    let executor_label = if let Some(ref worker_model) = cfg.worker_model {
        canban_runtimes::resolve_agy_orchestrator_role_label(
            &catalog_models,
            worker_model,
            cfg.worker_effort.as_deref(),
        )
    } else if let Some(ref worker_effort) = cfg.worker_effort {
        canban_runtimes::resolve_agy_orchestrator_role_label(
            &catalog_models,
            canban_runtimes::AGY_DEFAULT_WORKER_MODEL,
            Some(worker_effort.as_str()),
        )
    } else {
        None
    };
    if let Some(label) = executor_label {
        orch_obj.insert("executor".to_owned(), serde_json::Value::String(label));
    }
    if orch_obj.is_empty() {
        return Vec::new();
    }
    let mut root = serde_json::Map::new();
    root.insert(
        "orchestrator".to_owned(),
        serde_json::Value::Object(orch_obj),
    );
    match serde_json::to_string(&serde_json::Value::Object(root)) {
        Ok(json_str) => vec!["--settings".to_owned(), json_str],
        Err(_) => Vec::new(),
    }
}

const WARM_CANCEL_SETTLE_TIMEOUT_MS: u64 = 30_000;
/// Deterministic quiet window after the last idle async ACP update before finalizing an open
/// async wakeup `ChatMessage` (when no open permission or running tool call remains).
const IDLE_ASYNC_MSG_SETTLE_MS: u64 = 2_000;
/// Safety upper bound for finalizing an idle async wakeup `ChatMessage` whose tool call
/// stayed in-progress without sending a terminal update.
const IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS: u64 = 30_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionUpdateOutcome {
    Applied,
    NoOp,
    NotStreaming,
}

struct ActiveTurnPumpState {
    assistant_msg_id: Arc<Mutex<String>>,
    acp_session_id: String,
    bot_id: Option<String>,
    source_trust: SourceTrust,
    thread: ChatThread,
    cancel: TurnCancelToken,
    closed_tx: Option<tokio::sync::oneshot::Sender<String>>,
    /// Armed when an in-band `AcpEvent::SteerBoundary` arrives; rotates the active streaming
    /// assistant message onto a fresh `ChatMessage` (`sequence > steer_user.sequence`) upon
    /// the next post-steer output, permission request, or protocol error.
    pending_steer_rotate: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleResumeMode {
    /// Return to `PumpMode::Idle` and allow unsolicited idle output (normal `Completed` turn).
    NormalIdle,
    /// Return to `PumpMode::Idle` so unexpected EOF is still observed, but suppress unsolicited
    /// idle message creation until the next turn attaches (after explicit `chat.cancel`, BUG-P3).
    SuppressedAfterCancel,
    /// Stay in `PumpMode::Parked` across a cancel-then-steer handoff (zero Idle gap).
    StayParked,
}

enum AcpPumpCmd {
    /// Drain all currently buffered ACP events under the current pump mode, transition into
    /// `PumpMode::Parked` so no further Idle events are read until `AttachTurn` (or eviction),
    /// and report `(alive, async_msg_id)` so `drive_acp_turn` can finalize any open or freshly
    /// drained async wakeup message before starting the next turn.
    FlushAndPark {
        existing_async_msg: Option<String>,
        ack_tx: tokio::sync::oneshot::Sender<(bool, Option<String>)>,
    },
    /// Transition the persistent pump from Idle/Parked into ActiveTurn routing for a new turn.
    AttachTurn {
        state: Box<ActiveTurnPumpState>,
        ack_tx: tokio::sync::oneshot::Sender<()>,
    },
    /// Drain all trailing buffered events belonging to the active turn, notify `flushed_tx`
    /// (`true` if session is still alive, `false` if `Closed` was observed), and pause reading
    /// new events until `resume_rx` resolves with the target [`IdleResumeMode`].
    EndTurnAndPark {
        flushed_tx: tokio::sync::oneshot::Sender<bool>,
        resume_rx: tokio::sync::oneshot::Receiver<IdleResumeMode>,
    },
    /// Return a `Parked` (or pre-prompt cancelled) persistent pump back to `PumpMode::Idle` so
    /// unsolicited idle updates and unexpected idle EOFs continue to be observed.
    ResumeIdle {
        /// When true (e.g. `PrepareCancelled`), suppress unsolicited idle message creation
        /// until the next turn attaches while still observing unexpected EOF.
        suppress_unsolicited: bool,
    },
    /// Clear any unconsumed `pending_steer_rotate` on the active turn when a rejected native
    /// steer falls back to cancel-then-prompt so trailing pre-steer chunks never spuriously
    /// rotate ahead of the fallback turn.
    DisarmSteerRotate,
}

enum PumpMode {
    Idle,
    /// Parked between warm-reuse `FlushAndPark` and `AttachTurn`: does NOT poll
    /// `session.next_event()`, preventing any Idle update or permission from interleaving while
    /// `drive_acp_turn` finalizes `async_msg_id` and performs live model/mode switches.
    Parked,
    ActiveTurn(Box<ActiveTurnPumpState>),
}

fn is_tool_call_in_progress(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "running" | "in_progress" | "pending" | "waiting_permission"
    )
}

fn is_terminal_tool_call_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "failed" | "error" | "cancelled" | "canceled" | "interrupted"
    )
}

/// Extracts readable tool output from standard ACP v1 `tool_call` / `tool_call_update`
/// `content` entries (`type: "content"` text/resource blocks and `type: "diff"`
/// `path`/`oldText`/`newText` blocks) when `rawOutput`/`output` is omitted.
fn extract_acp_tool_call_content_output(update: &Value) -> Option<Value> {
    fn format_entry(entry: &Value, sections: &mut Vec<String>) {
        if let Some(s) = entry.as_str() {
            if !s.is_empty() {
                sections.push(s.to_owned());
            }
            return;
        }
        let Some(obj) = entry.as_object() else {
            return;
        };
        let entry_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "diff" => {
                let path = obj
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let old_text = obj
                    .get("oldText")
                    .or_else(|| obj.get("old_text"))
                    .and_then(Value::as_str);
                let new_text = obj
                    .get("newText")
                    .or_else(|| obj.get("new_text"))
                    .and_then(Value::as_str);
                let mut diff_lines = Vec::new();
                if let Some(p) = path {
                    diff_lines.push(format!("--- {p}"));
                }
                if let Some(old) = old_text
                    && !old.is_empty()
                {
                    for line in old.lines() {
                        diff_lines.push(format!("- {line}"));
                    }
                }
                if let Some(new) = new_text
                    && !new.is_empty()
                {
                    for line in new.lines() {
                        diff_lines.push(format!("+ {line}"));
                    }
                }
                if !diff_lines.is_empty() {
                    sections.push(diff_lines.join("\n"));
                }
            }
            "content" => {
                if let Some(inner) = obj.get("content") {
                    format_entry(inner, sections);
                } else if let Some(t) = obj.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    sections.push(t.to_owned());
                }
            }
            "resource" => {
                if let Some(res) = obj.get("resource") {
                    if let Some(t) = res.get("text").and_then(Value::as_str)
                        && !t.is_empty()
                    {
                        sections.push(t.to_owned());
                    } else if let Some(uri) = res.get("uri").and_then(Value::as_str)
                        && !uri.is_empty()
                    {
                        sections.push(uri.to_owned());
                    }
                }
            }
            _ => {
                if let Some(t) = obj.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    sections.push(t.to_owned());
                } else if let Some(inner) = obj.get("content") {
                    format_entry(inner, sections);
                }
            }
        }
    }

    let content = update.get("content")?;
    if content.is_null() {
        return None;
    }
    let mut sections = Vec::new();
    match content {
        Value::Array(items) => {
            for item in items {
                format_entry(item, &mut sections);
            }
        }
        other => format_entry(other, &mut sections),
    }
    if sections.is_empty() {
        None
    } else {
        Some(Value::String(sections.join("\n")))
    }
}

const MAX_TOOL_CALL_CONTENT_OUTPUT_BYTES: usize = 256 * 1024;

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn merge_tool_call_output(
    existing: &mut Option<Value>,
    incoming: Option<Value>,
    from_content_array: bool,
) {
    let Some(mut next_val) = incoming else {
        return;
    };
    if from_content_array && let Value::String(ref mut next) = next_val {
        if next.len() > MAX_TOOL_CALL_CONTENT_OUTPUT_BYTES {
            *next = truncate_utf8_bytes(next, MAX_TOOL_CALL_CONTENT_OUTPUT_BYTES);
        }
        if let Some(Value::String(prev)) = existing.as_mut() {
            if next.is_empty() || *prev == *next {
                return;
            }
            if next.starts_with(prev.as_str()) {
                *prev = next.clone();
                return;
            }
            if prev.len() >= MAX_TOOL_CALL_CONTENT_OUTPUT_BYTES {
                return;
            }
            if !prev.is_empty() {
                prev.push('\n');
            }
            let remaining = MAX_TOOL_CALL_CONTENT_OUTPUT_BYTES.saturating_sub(prev.len());
            if next.len() <= remaining {
                prev.push_str(next);
            } else {
                prev.push_str(&truncate_utf8_bytes(next, remaining));
            }
            return;
        }
    }
    *existing = Some(next_val);
}

fn message_has_running_tool_call(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|p| match p {
        ChatContentPart::ToolCall { status, .. } => is_tool_call_in_progress(status),
        _ => false,
    })
}

fn message_has_open_action_card(msg: &ChatMessage) -> bool {
    msg.parts
        .iter()
        .any(|p| matches!(p, ChatContentPart::ActionCard(card) if card.status == "open"))
}

/// Collects logical child subagent run keys for ACP wire normalization while strictly excluding
/// the parent/coordinator's own `provider_session_id` so coordinator `agent_message_chunk` and
/// `agent_thought_chunk` frames are never hijacked as child `AgentRunStep`s when an `agy` swarm
/// roster includes `coordinator` with `conversation_id == parent_provider_session_id`.
fn collect_child_run_keys(
    runs: Vec<canban_bots::AgentRunRecord>,
    parent_provider_session_id: Option<&str>,
) -> std::collections::BTreeSet<String> {
    let parent_sid = parent_provider_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut known_keys = std::collections::BTreeSet::new();
    for run in runs {
        let is_self_coordinator = run
            .provider_session_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|psid| Some(psid) == parent_sid)
            || (run.swarm_id.is_some()
                && (run.roster_name.as_deref() == Some("coordinator")
                    || run.role.eq_ignore_ascii_case("coordinator")));
        known_keys.insert(run.provider_run_key);
        if !is_self_coordinator && let Some(psid) = run.provider_session_id {
            known_keys.insert(psid);
        }
    }
    known_keys
}

struct LiveAcpSession {
    thread_id: String,
    /// Unique per-spawned-process identifier used to scope MCP token lifetime strictly to this
    /// live child process (never reused across respawns).
    live_process_id: String,
    acp_session_id: String,
    provider_session_id: String,
    backend_kind: AcpBackendKind,
    profile_id: String,
    bot_id: Option<String>,
    cwd: String,
    generation: u64,
    source_trust: SourceTrust,
    active_model: Option<String>,
    active_mode: Option<String>,
    active_reasoning_effort: Option<String>,
    active_orchestrator: Option<canban_bots::OrchestratorConfig>,
    session: Arc<dyn StructuredSession>,
    /// Single-source-of-truth abstract lifecycle phase for this live session.
    phase: AgentSessionPhase,
    /// True after a cancelled turn settles until the next turn attaches, suppressing late
    /// post-cancel trailing updates from creating ghost async messages (BUG-P3).
    suppress_unsolicited_idle: bool,
    /// Deterministic timestamp (`self.now_ms()`) of the last meaningful idle async activity.
    last_async_activity_ms: u64,
    /// Control channel to the single persistent per-session event pump task.
    pump_cmd_tx: tokio::sync::mpsc::UnboundedSender<AcpPumpCmd>,
    /// Session-lifetime cancellation token cancelled only when this `LiveAcpSession` is
    /// permanently evicted/closed/stopped (never reset on warm reuse).
    session_cancel: TurnCancelToken,
    /// Recorded close reason if the persistent event pump observed `AcpEvent::Closed` / `None`.
    closed_reason: Option<String>,
    /// Broadcast settlement signal created when cancellation starts on this warm session.
    /// Signalled (`true`) when the cancelling turn settles cleanly or when evicted/aborted.
    cancelling: Option<tokio::sync::watch::Sender<bool>>,
    /// Force-abort signal used when an evicted or cancel-timed-out warm session must tear down
    /// its in-flight `session_prompt` loop immediately so `kill_on_drop` reaps the hung child.
    abort_turn: Arc<tokio::sync::Notify>,
    aborted: Arc<std::sync::atomic::AtomicBool>,
    /// FIFO tail receiver chaining rapid pipelined native steers (`P2 -> P3 -> ...`) in strict
    /// arrival order without falling back to `session/cancel`.
    native_steer_tail: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Shared active assistant message ID cell for the currently running turn, updated atomically
    /// when a native steer rotates to a fresh post-steer assistant message. Also serves as a
    /// unique per-turn identity (`Arc::ptr_eq`) across rotations.
    active_msg_id_cell: Option<Arc<Mutex<String>>>,
}

/// Claim ticket returned by [`AppServer::try_claim_native_steer`] carrying the target live
/// session, the claimed turn's cancellation token, shared turn message cell, and FIFO ordering
/// channel for rapid steers.
pub(crate) struct NativeSteerClaim {
    pub(crate) session: Arc<dyn StructuredSession>,
    pub(crate) provider_session_id: String,
    pub(crate) turn_msg_cell: Arc<Mutex<String>>,
    pub(crate) turn_cancel: Option<TurnCancelToken>,
    pub(crate) prev_steer_done: Option<tokio::sync::oneshot::Receiver<()>>,
    pub(crate) done_tx: tokio::sync::oneshot::Sender<()>,
}

impl LiveAcpSession {
    fn signal_evicted(&self) {
        self.session_cancel.cancel();
        self.aborted
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.abort_turn.notify_waiters();
        if let Some(ref tx) = self.cancelling {
            let _ = tx.send(true);
        }
    }

    fn arm_cancel_settle_signal(&mut self) {
        if self.cancelling.is_none() {
            let (tx, _rx) = tokio::sync::watch::channel(false);
            self.cancelling = Some(tx);
        }
    }

    fn notify_cancel_settled(&mut self) {
        if let Some(tx) = self.cancelling.take() {
            let _ = tx.send(true);
        }
    }
}

/// Hooks extracted from an interrupted turn during `chat.steer` so the replacement steered turn
/// inherits workflow, delegation, and merge-batch continuity seamlessly.
#[derive(Clone, Debug, Default)]
pub(crate) struct InheritedTurnHooks {
    pub delegation: Option<DelegationWriteback>,
    pub workflow: Option<WorkflowTurnHook>,
    pub merge_batch: Option<MergeBatchTurnHook>,
    pub delegation_chain: Vec<String>,
}

impl InheritedTurnHooks {
    pub(crate) fn is_empty(&self) -> bool {
        self.delegation.is_none()
            && self.workflow.is_none()
            && self.merge_batch.is_none()
            && self.delegation_chain.is_empty()
    }
}

/// Controls whether cancelling an active turn terminates its attached hooks (`Cancel`) or
/// extracts them for inheritance by an immediately following steered turn (`Steer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelMode {
    Cancel,
    Steer,
}

struct PendingPermissionEntry {
    acp_session_id: String,
    thread_id: String,
    message_id: String,
    responder: Arc<PermissionResponder>,
    options: Vec<AcpPermissionOption>,
}

/// Callback metadata for writing a delegated target Bot's turn outcome back onto the
/// caller Bot's `ChatContentPart::Subagent` card.
#[derive(Clone, Debug)]
pub(crate) struct DelegationWriteback {
    pub caller_thread_id: String,
    pub caller_message_id: String,
    pub subagent_id: String,
}

/// Callback metadata for advancing or failing a `WorkflowRun` `Agent` step when its
/// Bot ACP turn finishes.
#[derive(Clone, Debug)]
pub(crate) struct WorkflowTurnHook {
    pub workflow_run_id: String,
    pub workflow_step_key: String,
    pub visit: Option<u32>,
    pub card_id: Option<String>,
    pub bot_id: Option<String>,
    pub thread_id: String,
}

/// Callback metadata for failing an active `MergeBatch` if its Merge Agent ACP turn
/// finishes or fails while `batch.state == "running"` without calling `batch.report`.
#[derive(Clone, Debug)]
pub(crate) struct MergeBatchTurnHook {
    pub batch_id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct TurnCancelToken {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl TurnCancelToken {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
}

pub(crate) struct PreparedAcpTurn {
    pub(crate) assistant_msg: ChatMessage,
    pub(crate) acp_session_id: String,
    pub(crate) backend_kind: AcpBackendKind,
    pub(crate) profile_id: String,
    pub(crate) cwd: String,
    pub(crate) bot_opt: Option<Bot>,
    pub(crate) thread: ChatThread,
    pub(crate) prev_session: Option<AcpSessionRecord>,
    pub(crate) compacted_ctx: String,
}

#[derive(Clone, Debug)]
struct ActiveTurnContext {
    assistant_msg_id: String,
    trigger_message_id: Option<String>,
    bot_id: Option<String>,
    delegation_chain: Vec<String>,
    workflow_run_id: Option<String>,
    workflow_step_key: Option<String>,
    card_id: Option<String>,
    cancel: TurnCancelToken,
}

/// Drop guard that releases an active per-thread turn reservation and ensures any unconsumed
/// [`DelegationWriteback`], [`WorkflowTurnHook`], [`MergeBatchTurnHook`], or still-streaming
/// `ChatMessage` / active `AcpSessionRecord` is finalized if the spawned task panics, is aborted,
/// exits on graceful server stop, or fails abnormally.
struct ActiveTurnGuard {
    server: Arc<AppServer>,
    thread_id: String,
    assistant_msg_id: Arc<Mutex<String>>,
    acp_session_id: String,
    disarmed: bool,
}

impl ActiveTurnGuard {
    fn current_msg_id(&self) -> String {
        self.assistant_msg_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Marks the turn as cleanly settled and releases its active-turn reservation immediately
    /// so back-to-back turns can proceed without racing abnormal drop cleanup.
    fn disarm(&mut self) {
        self.disarmed = true;
        let active_msg_id = self.current_msg_id();
        self.server
            .acp_runtime
            .release_active_turn(&self.thread_id, &active_msg_id);
        if let Ok(mut folded) = self.server.acp_runtime.folded_swarm_tool_calls.lock() {
            folded.remove(&active_msg_id);
        }
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        let active_msg_id = self.current_msg_id();
        if self.disarmed {
            self.server
                .acp_runtime
                .release_active_turn(&self.thread_id, &active_msg_id);
            if let Ok(mut folded) = self.server.acp_runtime.folded_swarm_tool_calls.lock() {
                folded.remove(&active_msg_id);
            }
            return;
        }
        let abrupt_crash = self
            .server
            .sim_abrupt_crash
            .load(std::sync::atomic::Ordering::SeqCst);
        let graceful_stop = self.server.stopped();
        let unwinding = std::thread::panicking();
        let can_lock_store = !unwinding || self.server.store.try_lock().is_ok();
        if !abrupt_crash {
            // If this turn still owns `live_sessions[thread_id]` on drop, `drive_acp_turn`
            // exited abnormally (panic, abort, unhandled error, or graceful stop) without
            // settling cleanly. Route through the state machine (`TurnGuardDropped`) to evict,
            // signal waiting steer/send, revoke the process-scoped MCP token, and converge DB/hooks.
            let evicted_live = if let Ok(mut live_map) =
                self.server.acp_runtime.live_sessions.lock()
                && live_map.get(&self.thread_id).is_some_and(|e| {
                    e.active_msg_id_cell
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c, &self.assistant_msg_id))
                        || e.phase.active_msg_id() == Some(active_msg_id.as_str())
                }) {
                live_map.remove(&self.thread_id)
            } else {
                None
            };
            if let Some(mut old) = evicted_live {
                let reason = if graceful_stop {
                    "Agent turn interrupted by server shutdown".to_owned()
                } else {
                    "Agent turn terminated unexpectedly".to_owned()
                };
                let effects = old.phase.transition(AgentEvent::TurnGuardDropped {
                    graceful_stop,
                    reason,
                });
                if can_lock_store {
                    self.server.execute_agent_effects(
                        &self.thread_id,
                        old.backend_kind,
                        Some(&mut old),
                        effects,
                    );
                } else {
                    old.signal_evicted();
                    self.server
                        .mcp_registry
                        .revoke_session(&old.live_process_id);
                }
            }
            if let Ok(mut folded) = self.server.acp_runtime.folded_swarm_tool_calls.lock() {
                folded.remove(&active_msg_id);
            }
            // Cancel and remove only pending permissions bound strictly to this turn's
            // `assistant_msg_id` so a newer turn reusing `acp_session_id` is never disturbed.
            let cancelled_responders: Vec<Arc<PermissionResponder>> =
                if let Ok(mut perms) = self.server.acp_runtime.pending_permissions.lock() {
                    let mut out = Vec::new();
                    perms.retain(|_, v| {
                        if v.message_id == active_msg_id {
                            out.push(Arc::clone(&v.responder));
                            false
                        } else {
                            true
                        }
                    });
                    out
                } else {
                    Vec::new()
                };
            if !cancelled_responders.is_empty() {
                self.server
                    .cancel_permission_responders(cancelled_responders);
            }
            if can_lock_store {
                let now_ms = self.server.now_ms();
                let (final_msg_status, final_sess_state, err_reason) = if graceful_stop {
                    (
                        ChatMessageStatus::Interrupted,
                        AcpSessionState::Interrupted,
                        "Agent turn interrupted by server shutdown",
                    )
                } else {
                    (
                        ChatMessageStatus::Failed,
                        AcpSessionState::Failed,
                        "Agent turn terminated unexpectedly",
                    )
                };
                let mut store_guard = if unwinding {
                    self.server.store.try_lock().ok()
                } else {
                    self.server.store.lock().ok()
                };
                let cleanup_res = store_guard.as_mut().and_then(|store| {
                    let msg_streaming = store
                        .db()
                        .get_chat_message(&active_msg_id)
                        .ok()
                        .flatten()
                        .is_some_and(|m| m.status == ChatMessageStatus::Streaming);
                    if !msg_streaming {
                        return None;
                    }
                    // Re-check turn ownership INSIDE `store.lock()` (strict lock order:
                    // `store -> active_turns -> live_sessions`) so a concurrently prepared
                    // newer turn reusing `acp_session_id` (`Starting`) can never be clobbered.
                    let superseded_now = self
                        .server
                        .is_turn_superseded(&self.thread_id, &active_msg_id);
                    store
                        .write_topic("chat", |db| {
                            let mut finalized_msg = None;
                            if let Some(mut msg) = db.get_chat_message(&active_msg_id)?
                                && msg.status == ChatMessageStatus::Streaming
                            {
                                if msg.parts.is_empty()
                                    && final_msg_status == ChatMessageStatus::Failed
                                {
                                    msg.parts.push(ChatContentPart::Text {
                                        text: err_reason.to_owned(),
                                    });
                                }
                                msg.status = final_msg_status;
                                msg.updated_at = now_ms;
                                db.update_chat_message(&msg)?;
                                finalized_msg = Some(msg);
                            }
                            if !superseded_now
                                && finalized_msg.is_some()
                                && let Some(mut sess) = db.get_acp_session(&self.acp_session_id)?
                                && sess.state.is_active()
                            {
                                sess.state = final_sess_state;
                                if final_sess_state == AcpSessionState::Failed {
                                    sess.last_error = Some(err_reason.to_owned());
                                }
                                sess.updated_at = now_ms;
                                db.save_acp_session(&sess)?;
                            }
                            let (orch_count, orch_msgs) =
                                if !superseded_now && finalized_msg.is_some() {
                                    db.reconcile_orchestration_for_thread(
                                        &self.thread_id,
                                        Some(&self.acp_session_id),
                                        now_ms,
                                        err_reason,
                                    )?
                                } else {
                                    (0, Vec::new())
                                };
                            let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                            if let Some(ref mut msg) = finalized_msg
                                && let Some(refreshed) = db.get_chat_message(&msg.id)?
                            {
                                *msg = refreshed;
                            }
                            Ok((finalized_msg, orch_count, orch_msgs))
                        })
                        .ok()
                });
                drop(store_guard);
                if let Some((finalized_msg, orch_count, orch_msgs)) = cleanup_res {
                    // On graceful shutdown, keep `channel_pending_reply:{msg_id}` intact so
                    // `notify_interrupted_channel_replies()` delivers the restart notice on boot.
                    if !graceful_stop {
                        self.server
                            .clear_pending_channel_reply_target(&active_msg_id);
                    }
                    if let Some(ref msg) = finalized_msg {
                        self.server.emit_chat_delta(&self.thread_id, msg);
                    }
                    for extra in &orch_msgs {
                        if finalized_msg.as_ref().is_none_or(|m| m.id != extra.id) {
                            self.server.emit_chat_delta(&self.thread_id, extra);
                        }
                    }
                    if orch_count > 0 || !orch_msgs.is_empty() {
                        self.server
                            .emit_orchestration_delta(&self.thread_id, None, None, None);
                    }
                    self.server.wake_runtime();
                }
            }
        }
        if let Some(hook) = self
            .server
            .acp_runtime
            .take_delegation_writeback(&active_msg_id)
            && !abrupt_crash
            && can_lock_store
        {
            if graceful_stop {
                self.server.apply_delegation_writeback(
                    &hook,
                    "interrupted",
                    None,
                    Some("Delegated turn interrupted by server shutdown".to_owned()),
                );
            } else {
                self.server.apply_delegation_writeback(
                    &hook,
                    "failed",
                    None,
                    Some("Delegated turn terminated unexpectedly".to_owned()),
                );
            }
        }
        if let Some(wf_hook) = self.server.acp_runtime.take_workflow_hook(&active_msg_id)
            && !abrupt_crash
            && can_lock_store
        {
            if graceful_stop {
                self.server.apply_workflow_turn_outcome(
                    &wf_hook,
                    ChatMessageStatus::Interrupted,
                    None,
                    Some("Workflow bot turn interrupted by server shutdown".to_owned()),
                );
            } else {
                self.server.apply_workflow_turn_outcome(
                    &wf_hook,
                    ChatMessageStatus::Failed,
                    None,
                    Some("Workflow bot turn terminated unexpectedly".to_owned()),
                );
            }
        }
        if let Some(mb_hook) = self
            .server
            .acp_runtime
            .take_merge_batch_hook(&active_msg_id)
            && !abrupt_crash
            && !graceful_stop
            && can_lock_store
        {
            // On graceful shutdown, leave `MergeBatch` in `running` so `reconcile_startup_db`
            // re-queues and resumes the Merge Agent on restart without discarding merge progress.
            self.server.apply_merge_batch_turn_outcome(
                &mb_hook,
                ChatMessageStatus::Failed,
                Some("Merge batch turn terminated unexpectedly".to_owned()),
                true,
            );
        }
        // Release `active_turns[thread_id]` last so no newer turn can race in mid-cleanup.
        self.server
            .acp_runtime
            .release_active_turn(&self.thread_id, &active_msg_id);
    }
}

#[derive(Clone, Debug, Default)]
struct LiveTokenUsageState {
    latest_context: Option<canban_types::ContextUsage>,
    latest_turn_hint: Option<canban_types::TokenUsage>,
}

/// Per-`AppServer` ACP runtime state (zero process-global mutable statics).
pub struct AcpRuntime {
    transport: RwLock<Arc<dyn AgentTransport>>,
    live_sessions: Mutex<BTreeMap<String, LiveAcpSession>>,
    pending_permissions: Mutex<BTreeMap<String, Arc<PendingPermissionEntry>>>,
    capabilities: Mutex<BTreeMap<String, AcpAgentCapabilities>>,
    capabilities_persist_lock: Mutex<()>,
    bot_commands: Mutex<BTreeMap<String, Vec<BotCommandInfo>>>,
    runtime_commands: Mutex<BTreeMap<String, Vec<BotCommandInfo>>>,
    workspace_commands: Mutex<BTreeMap<(String, String), Vec<BotCommandInfo>>>,
    runtime_last_probed_ms: Mutex<BTreeMap<String, u64>>,
    custom_transport: std::sync::atomic::AtomicBool,
    runtime_cache_loaded: std::sync::atomic::AtomicBool,
    capabilities_cache_loaded: std::sync::atomic::AtomicBool,
    delegation_writebacks: Mutex<BTreeMap<String, DelegationWriteback>>,
    workflow_hooks: Mutex<BTreeMap<String, WorkflowTurnHook>>,
    merge_batch_hooks: Mutex<BTreeMap<String, MergeBatchTurnHook>>,
    active_turns: Mutex<BTreeMap<String, ActiveTurnContext>>,
    thread_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    folded_swarm_tool_calls: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
    token_usage_state: Mutex<BTreeMap<String, LiveTokenUsageState>>,
}

impl AcpRuntime {
    pub fn new(transport: Arc<dyn AgentTransport>) -> Self {
        Self {
            transport: RwLock::new(transport),
            live_sessions: Mutex::new(BTreeMap::new()),
            pending_permissions: Mutex::new(BTreeMap::new()),
            capabilities: Mutex::new(BTreeMap::new()),
            capabilities_persist_lock: Mutex::new(()),
            bot_commands: Mutex::new(BTreeMap::new()),
            runtime_commands: Mutex::new(BTreeMap::new()),
            workspace_commands: Mutex::new(BTreeMap::new()),
            runtime_last_probed_ms: Mutex::new(BTreeMap::new()),
            custom_transport: std::sync::atomic::AtomicBool::new(false),
            runtime_cache_loaded: std::sync::atomic::AtomicBool::new(false),
            capabilities_cache_loaded: std::sync::atomic::AtomicBool::new(false),
            delegation_writebacks: Mutex::new(BTreeMap::new()),
            workflow_hooks: Mutex::new(BTreeMap::new()),
            merge_batch_hooks: Mutex::new(BTreeMap::new()),
            active_turns: Mutex::new(BTreeMap::new()),
            thread_locks: Mutex::new(BTreeMap::new()),
            folded_swarm_tool_calls: Mutex::new(BTreeMap::new()),
            token_usage_state: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn thread_lock(&self, thread_id: &str) -> Arc<Mutex<()>> {
        let canonical = bots::canonical_thread_id(thread_id);
        let mut locks = self.thread_locks.lock().unwrap();
        Arc::clone(
            locks
                .entry(canonical.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    pub(crate) fn has_active_turn(&self, thread_id: &str) -> bool {
        let canonical = bots::canonical_thread_id(thread_id);
        let in_active = self.active_turns.lock().unwrap().contains_key(canonical);
        let in_live = self
            .live_sessions
            .lock()
            .unwrap()
            .get(canonical)
            .is_some_and(|s| s.phase.is_busy_uninterrupted());
        in_active || in_live
    }

    pub(crate) fn has_active_workflow_turn(&self, workflow_run_id: &str, step_key: &str) -> bool {
        self.active_turns.lock().unwrap().values().any(|ctx| {
            ctx.workflow_run_id.as_deref() == Some(workflow_run_id)
                && ctx.workflow_step_key.as_deref() == Some(step_key)
        }) || self
            .workflow_hooks
            .lock()
            .unwrap()
            .values()
            .any(|h| h.workflow_run_id == workflow_run_id && h.workflow_step_key == step_key)
    }

    pub(crate) fn active_threads_for_workflow_run(&self, workflow_run_id: &str) -> Vec<String> {
        let mut threads: Vec<String> = self
            .active_turns
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ctx)| ctx.workflow_run_id.as_deref() == Some(workflow_run_id))
            .map(|(tid, _)| tid.clone())
            .collect();
        for hook in self.workflow_hooks.lock().unwrap().values() {
            if hook.workflow_run_id == workflow_run_id && !threads.contains(&hook.thread_id) {
                threads.push(hook.thread_id.clone());
            }
        }
        threads
    }

    pub(crate) fn active_threads_for_card_workflows(&self, card_id: &str) -> Vec<String> {
        let mut threads: Vec<String> = self
            .active_turns
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ctx)| {
                ctx.workflow_run_id.is_some() && ctx.card_id.as_deref() == Some(card_id)
            })
            .map(|(tid, _)| tid.clone())
            .collect();
        for hook in self.workflow_hooks.lock().unwrap().values() {
            if hook.card_id.as_deref() == Some(card_id) && !threads.contains(&hook.thread_id) {
                threads.push(hook.thread_id.clone());
            }
        }
        threads
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_acquire_active_turn(
        &self,
        thread_id: &str,
        bot_id: Option<String>,
        delegation_chain: Vec<String>,
        workflow_run_id: Option<String>,
        workflow_step_key: Option<String>,
        card_id: Option<String>,
    ) -> Result<TurnCancelToken> {
        let mut active = self.active_turns.lock().unwrap();
        let live_busy = self
            .live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .is_some_and(|s| s.phase.is_busy_uninterrupted());
        if active.contains_key(thread_id) || live_busy {
            anyhow::bail!("Thread '{thread_id}' is busy (already has an active agent turn)");
        }
        let cancel = TurnCancelToken::new();
        active.insert(
            thread_id.to_owned(),
            ActiveTurnContext {
                assistant_msg_id: String::new(),
                trigger_message_id: None,
                bot_id,
                delegation_chain,
                workflow_run_id,
                workflow_step_key,
                card_id,
                cancel: cancel.clone(),
            },
        );
        Ok(cancel)
    }

    pub(crate) fn bind_active_turn_message(
        &self,
        thread_id: &str,
        assistant_msg_id: &str,
        trigger_message_id: Option<String>,
        bot_id: Option<String>,
    ) {
        if let Some(ctx) = self.active_turns.lock().unwrap().get_mut(thread_id) {
            ctx.assistant_msg_id = assistant_msg_id.to_owned();
            if trigger_message_id.is_some() {
                ctx.trigger_message_id = trigger_message_id;
            }
            if bot_id.is_some() {
                ctx.bot_id = bot_id;
            }
        }
    }

    pub(crate) fn release_active_turn(&self, thread_id: &str, assistant_msg_id: &str) {
        let mut active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        if active
            .get(thread_id)
            .is_some_and(|c| c.assistant_msg_id == assistant_msg_id)
        {
            active.remove(thread_id);
        }
    }

    pub(crate) fn active_delegation_chain_for_bot(&self, bot_id: &str) -> Vec<String> {
        self.active_turns
            .lock()
            .unwrap()
            .values()
            .find(|ctx| ctx.bot_id.as_deref() == Some(bot_id))
            .map(|ctx| ctx.delegation_chain.clone())
            .unwrap_or_default()
    }

    pub(crate) fn register_delegation_writeback(
        &self,
        target_assistant_msg_id: String,
        hook: DelegationWriteback,
    ) {
        self.delegation_writebacks
            .lock()
            .unwrap()
            .insert(target_assistant_msg_id, hook);
    }

    pub(crate) fn take_delegation_writeback(
        &self,
        target_assistant_msg_id: &str,
    ) -> Option<DelegationWriteback> {
        self.delegation_writebacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(target_assistant_msg_id)
    }

    pub(crate) fn register_workflow_hook(&self, assistant_msg_id: String, hook: WorkflowTurnHook) {
        self.workflow_hooks
            .lock()
            .unwrap()
            .insert(assistant_msg_id, hook);
    }

    pub(crate) fn take_workflow_hook(&self, assistant_msg_id: &str) -> Option<WorkflowTurnHook> {
        self.workflow_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(assistant_msg_id)
    }

    pub(crate) fn register_merge_batch_hook(
        &self,
        assistant_msg_id: String,
        hook: MergeBatchTurnHook,
    ) {
        self.merge_batch_hooks
            .lock()
            .unwrap()
            .insert(assistant_msg_id, hook);
    }

    pub(crate) fn take_merge_batch_hook(
        &self,
        assistant_msg_id: &str,
    ) -> Option<MergeBatchTurnHook> {
        self.merge_batch_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(assistant_msg_id)
    }

    /// Atomically rotates in-memory turn ownership, state-machine active message ID, shared
    /// turn message cell, hooks, and folded swarm tool calls from `old_msg_id` to `new_msg_id`.
    ///
    /// Strict lock order: caller may hold `store.lock()`; this method acquires
    /// `active_turns` -> `live_sessions` -> leaf locks (`msg_id_cell`, hooks, folded map).
    pub(crate) fn commit_turn_message_rotation(
        &self,
        thread_id: &str,
        msg_id_cell: &Arc<Mutex<String>>,
        old_msg_id: &str,
        new_msg_id: &str,
    ) {
        {
            let mut active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ctx) = active.get_mut(thread_id)
                && ctx.assistant_msg_id == old_msg_id
            {
                ctx.assistant_msg_id = new_msg_id.to_owned();
            }
            let mut live_map = self.live_sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(live) = live_map.get_mut(thread_id)
                && live
                    .active_msg_id_cell
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, msg_id_cell))
            {
                let _ = live.phase.transition(AgentEvent::RotateActiveMessage {
                    new_msg_id: new_msg_id.to_owned(),
                });
            }
            // Strict lock order: `store -> active_turns -> live_sessions -> pending_permissions`.
            // Rebind any permission responder opened on `old_msg_id` between claim and rotation
            // so `finalize_acp_turn` and `ActiveTurnGuard::drop` still own and cancel it cleanly.
            let mut perms = self
                .pending_permissions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for entry in perms.values_mut() {
                if entry.message_id == old_msg_id {
                    *entry = Arc::new(PendingPermissionEntry {
                        acp_session_id: entry.acp_session_id.clone(),
                        thread_id: entry.thread_id.clone(),
                        message_id: new_msg_id.to_owned(),
                        responder: Arc::clone(&entry.responder),
                        options: entry.options.clone(),
                    });
                }
            }
            drop(perms);
            *msg_id_cell.lock().unwrap_or_else(|e| e.into_inner()) = new_msg_id.to_owned();
        }
        if let Some(hook) = self.take_delegation_writeback(old_msg_id) {
            self.register_delegation_writeback(new_msg_id.to_owned(), hook);
        }
        if let Some(hook) = self.take_workflow_hook(old_msg_id) {
            self.register_workflow_hook(new_msg_id.to_owned(), hook);
        }
        if let Some(hook) = self.take_merge_batch_hook(old_msg_id) {
            self.register_merge_batch_hook(new_msg_id.to_owned(), hook);
        }
        if let Ok(mut folded) = self.folded_swarm_tool_calls.lock()
            && let Some(entries) = folded.remove(old_msg_id)
        {
            folded
                .entry(new_msg_id.to_owned())
                .or_default()
                .extend(entries);
        }
    }

    pub fn cached_capabilities(&self, backend: &str) -> Option<AcpAgentCapabilities> {
        self.capabilities.lock().unwrap().get(backend).cloned()
    }

    pub fn all_cached_capabilities(&self) -> BTreeMap<String, AcpAgentCapabilities> {
        self.capabilities.lock().unwrap().clone()
    }

    pub fn update_capabilities(&self, backend: &str, mut caps: AcpAgentCapabilities) -> bool {
        let mut map = self.capabilities.lock().unwrap();
        // Preserve previously discovered models/modes if a `session/load` handshake omits them.
        if let Some(prev) = map.get(backend) {
            if caps.models.is_empty() && !prev.models.is_empty() {
                caps.models = prev.models.clone();
                let preserve_prev_effort = caps.current_model_id.is_none()
                    || caps
                        .current_model_id
                        .as_deref()
                        .zip(prev.current_model_id.as_deref())
                        .is_some_and(|(cur, old)| cur.trim().eq_ignore_ascii_case(old.trim()));
                if caps.current_model_id.is_none() {
                    caps.current_model_id = prev.current_model_id.clone();
                }
                if caps.current_effort.is_none() && preserve_prev_effort {
                    caps.current_effort = prev.current_effort.clone();
                }
            }
            if caps.modes.is_empty() && !prev.modes.is_empty() {
                caps.modes = prev.modes.clone();
                if caps.current_mode_id.is_none() {
                    caps.current_mode_id = prev.current_mode_id.clone();
                }
            }
            if prev == &caps {
                return false;
            }
        }
        map.insert(backend.to_owned(), caps);
        true
    }

    pub(crate) fn is_custom_transport(&self) -> bool {
        self.custom_transport
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn transport(&self) -> Arc<dyn AgentTransport> {
        self.transport.read().unwrap().clone()
    }

    pub fn set_transport(&self, transport: Arc<dyn AgentTransport>) {
        *self.transport.write().unwrap() = transport;
        self.custom_transport
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn has_live_session(&self, thread_id: &str) -> bool {
        self.live_sessions.lock().unwrap().contains_key(thread_id)
    }

    pub(crate) fn live_session_handle(
        &self,
        thread_id: &str,
    ) -> Option<Arc<dyn StructuredSession>> {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .map(|entry| Arc::clone(&entry.session))
    }

    pub fn has_pending_permission(&self, action_id: &str) -> bool {
        self.pending_permissions
            .lock()
            .unwrap()
            .contains_key(action_id)
    }

    pub fn clear_in_memory(&self) {
        let evicted: Vec<LiveAcpSession> = {
            let mut live = self.live_sessions.lock().unwrap();
            std::mem::take(&mut *live).into_values().collect()
        };
        for old in evicted {
            old.signal_evicted();
        }
        self.pending_permissions.lock().unwrap().clear();
        self.bot_commands.lock().unwrap().clear();
        self.runtime_commands.lock().unwrap().clear();
        self.workspace_commands.lock().unwrap().clear();
        self.delegation_writebacks.lock().unwrap().clear();
        self.workflow_hooks.lock().unwrap().clear();
        self.active_turns.lock().unwrap().clear();
        self.folded_swarm_tool_calls.lock().unwrap().clear();
        self.token_usage_state.lock().unwrap().clear();
    }

    pub fn active_message_for_thread(&self, thread_id: &str) -> Option<(String, String)> {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .and_then(|sess| {
                if sess.phase.is_busy_uninterrupted()
                    && let Some(msg_id) = sess.phase.active_msg_id()
                {
                    Some((thread_id.to_owned(), msg_id.to_owned()))
                } else {
                    None
                }
            })
    }

    pub fn active_message_for_bot(&self, bot_id: &str) -> Option<(String, String)> {
        self.live_sessions
            .lock()
            .unwrap()
            .iter()
            .find_map(|(thread_id, sess)| {
                if sess.phase.is_busy_uninterrupted()
                    && sess.bot_id.as_deref() == Some(bot_id)
                    && let Some(msg_id) = sess.phase.active_msg_id()
                {
                    Some((thread_id.clone(), msg_id.to_owned()))
                } else {
                    None
                }
            })
    }

    /// Read-only inspection of a thread's current live session phase (for DST/oracle assertions).
    pub fn live_session_phase(&self, thread_id: &str) -> Option<AgentSessionPhase> {
        let canonical = bots::canonical_thread_id(thread_id);
        self.live_sessions
            .lock()
            .unwrap()
            .get(canonical)
            .map(|s| s.phase.clone())
    }

    /// Read-only snapshot of all live sessions' `(thread_id, live_process_id, acp_session_id, phase)`
    /// for DST oracle live-DB parity checks.
    pub fn live_session_snapshots(&self) -> Vec<(String, String, String, AgentSessionPhase)> {
        self.live_sessions
            .lock()
            .unwrap()
            .values()
            .map(|s| {
                (
                    s.thread_id.clone(),
                    s.live_process_id.clone(),
                    s.acp_session_id.clone(),
                    s.phase.clone(),
                )
            })
            .collect()
    }
}

/// Pure SQLite startup crash reconciliation helper invoked during `AppServer::open_with_env`
/// and [`AppServer::reconcile_startup_state`].
pub(crate) fn reconcile_startup_db(db: Db<'_>, now_ms: u64) -> Result<ReconcileReport> {
    let interrupted_messages = db.mark_streaming_messages_interrupted(now_ms)?;
    let _ = db.mark_inflight_delegations_interrupted(now_ms)?;
    let _ = db.reconcile_inflight_orchestration(now_ms)?;
    let interrupted_sessions = db.mark_active_acp_sessions_interrupted(now_ms)?;
    let superseded_permissions = db.supersede_orphaned_permission_actions(now_ms)?;
    // Reconcile any in-flight Bot-dispatched `waiting_agent` workflow runs so they never
    // remain permanently wedged after an abrupt crash/restart.
    for mut run in db.list::<WorkflowRun>()? {
        if !run.active() || run.state != "waiting_agent" || run.inputs.get("bot_dispatch").is_none()
        {
            continue;
        }
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("bot_dispatch");
        }
        let reason = "Interrupted by server restart";
        if let Some(card_id) = run.card_id.clone() {
            run.state = "failed".into();
            run.error = Some(reason.to_owned());
            run.history.push(json!({
                "step": run.step,
                "visit": run.visit,
                "event": "interrupted",
                "error": reason,
                "at": now_ms,
            }));
            run.updated_at = now_ms;
            db.save(&run)?;
            if let Ok(mut card) = db.get::<Card>(&card_id) {
                attention(db, &mut card, reason, now_ms)?;
                card.revision += 1;
                db.save(&card)?;
            }
        } else {
            let _ = canban_workflow_engine::runtime::complete_cardless_agent_at(
                db,
                &mut run,
                json!({
                    "error": reason,
                    "message": reason,
                }),
                "failed",
                now_ms,
            );
        }
    }
    // Re-queue any in-flight ACP-backed `MergeBatch` (`state == "running"`, `thread_id.is_some()`)
    // whose in-memory `MergeBatchTurnHook` and ACP process were lost across a restart so
    // `pump_merge_batches` automatically resumes the Merge Agent on the preserved `_merge_queue`
    // worktree with a fresh live hook (and zero leaked `max_agents` slots while queued).
    for mut batch in db.list::<canban_types::MergeBatch>()? {
        if batch.state == "running" && batch.thread_id.is_some() {
            batch.state = "queued".into();
            batch.started_at = None;
            batch.updated_at = now_ms;
            db.save(&batch)?;
        }
    }
    Ok(ReconcileReport {
        interrupted_messages,
        interrupted_sessions,
        superseded_permissions,
    })
}

fn map_profile_backend(kind: canban_runtimes::AcpBackendKind) -> AcpBackendKind {
    match kind {
        canban_runtimes::AcpBackendKind::Agy => AcpBackendKind::Agy,
        canban_runtimes::AcpBackendKind::Codex => AcpBackendKind::Codex,
        canban_runtimes::AcpBackendKind::Pi => AcpBackendKind::Pi,
    }
}

fn map_source_trust_to_mcp(trust: SourceTrust) -> McpSourceTrust {
    match trust {
        SourceTrust::TrustedOwner => McpSourceTrust::TrustedOwner,
        SourceTrust::UntrustedExternal => McpSourceTrust::UntrustedExternal,
    }
}

fn map_resource_ref_to_mcp(r: &ResourceRef) -> McpResourceRef {
    McpResourceRef {
        kind: r.kind.clone(),
        id: r.id.clone(),
        scope_id: r.scope_id.clone(),
    }
}

fn is_terminal_subagent_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed" | "done" | "failed" | "error" | "cancelled" | "canceled" | "interrupted"
    )
}

fn is_subagent_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "invoke_subagent" | "spawn_agent" | "subagent" | "task"
    ) || lower.starts_with("invoke_subagent")
        || lower.starts_with("spawn_agent")
}

fn extract_str_field<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        val.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

fn extract_summary_from_value(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    extract_str_field(val, &["summary", "text", "result", "output", "message"]).map(str::to_owned)
}

fn extract_step_detail(
    arguments: &Value,
    output: Option<&Value>,
    error: Option<&str>,
) -> Option<String> {
    if let Some(err) = error.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(err.to_owned());
    }
    if let Some(out) = output.and_then(extract_summary_from_value) {
        return Some(out);
    }
    if let Some(s) = arguments.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    extract_str_field(
        arguments,
        &[
            "command", "path", "file", "query", "pattern", "target", "url",
        ],
    )
    .map(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
fn upsert_subagent_part(
    parts: &mut Vec<ChatContentPart>,
    subagent_id: String,
    role: Option<String>,
    model: Option<String>,
    status: Option<String>,
    task: Option<String>,
    latest_activity: Option<String>,
    summary: Option<String>,
    error: Option<String>,
    target_thread_id: Option<String>,
    now_ms: u64,
) -> usize {
    if let Some((
        idx,
        ChatContentPart::Subagent {
            role: existing_role,
            model: existing_model,
            status: existing_status,
            task: existing_task,
            latest_activity: existing_activity,
            summary: existing_summary,
            error: existing_error,
            started_at,
            finished_at,
            target_thread_id: existing_target_thread_id,
            ..
        },
    )) = parts
        .iter_mut()
        .enumerate()
        .find(|(_, p)| matches!(p, ChatContentPart::Subagent { id, .. } if id == &subagent_id))
    {
        if let Some(r) = role.filter(|s| !s.is_empty()) {
            *existing_role = r;
        }
        if model.is_some() {
            *existing_model = model;
        }
        if let Some(next_status) = status
            && !(is_terminal_subagent_status(existing_status)
                && !is_terminal_subagent_status(&next_status))
        {
            *existing_status = next_status;
        }
        let terminal = is_terminal_subagent_status(existing_status);
        if let Some(t) = task.filter(|s| !s.is_empty()) {
            *existing_task = t;
        }
        if latest_activity.is_some() {
            *existing_activity = latest_activity.as_deref().map(|s| {
                canban_bots::truncate_bounded_chars(s, canban_bots::MAX_SWARM_ACTIVITY_CHARS)
            });
        }
        if summary.is_some() {
            *existing_summary = summary;
        }
        if error.is_some() {
            *existing_error = error;
        }
        if started_at.is_none() {
            *started_at = Some(now_ms);
        }
        if terminal && finished_at.is_none() {
            *finished_at = Some(now_ms);
        }
        if target_thread_id.is_some() {
            *existing_target_thread_id = target_thread_id;
        }
        idx
    } else {
        let initial_status = status.unwrap_or_else(|| "running".to_owned());
        let terminal = is_terminal_subagent_status(&initial_status);
        let idx = parts.len();
        parts.push(ChatContentPart::Subagent {
            id: subagent_id,
            role: role
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "subagent".to_owned()),
            model,
            status: initial_status,
            task: task.unwrap_or_default(),
            latest_activity: latest_activity.as_deref().map(|s| {
                canban_bots::truncate_bounded_chars(s, canban_bots::MAX_SWARM_ACTIVITY_CHARS)
            }),
            steps: Vec::new(),
            summary,
            error,
            started_at: Some(now_ms),
            finished_at: terminal.then_some(now_ms),
            target_thread_id,
            run_id: None,
            parent_run_id: None,
            depth: 1,
            nested_run_count: 0,
            swarm_id: None,
            child_session_id: None,
            step_count: 0,
            has_transcript: false,
            pending_action_id: None,
            visibility_tier: canban_bots::SubagentVisibilityTier::Coarse,
        });
        idx
    }
}

fn acp_command_to_bot_command(c: canban_acp::AcpAvailableCommand) -> BotCommandInfo {
    BotCommandInfo {
        name: c.name,
        description: c.description,
        input_hint: c.input_hint,
        kind: c.kind,
        scope: c.scope,
    }
}

fn parse_available_commands_update(update: &Value) -> Option<Vec<BotCommandInfo>> {
    canban_acp::parse_available_commands_update(update)
        .map(|cmds| cmds.into_iter().map(acp_command_to_bot_command).collect())
}

fn normalize_workspace_cwd_key(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.len() <= 1 {
        return trimmed.to_owned();
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        trimmed
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_default()
    } else {
        stripped.to_owned()
    }
}

fn normalize_backend_kind(raw_agent: &str) -> Option<AcpBackendKind> {
    canban_runtimes::AcpBackendKind::parse(raw_agent.trim()).map(map_profile_backend)
}

fn merge_project_skills(
    base: Vec<BotCommandInfo>,
    discovered: Vec<BotCommandInfo>,
) -> Vec<BotCommandInfo> {
    let mut base_meta: BTreeMap<String, (Option<String>, String)> = BTreeMap::new();
    for cmd in &base {
        let key = cmd.name.to_ascii_lowercase();
        base_meta
            .entry(key)
            .or_insert_with(|| (cmd.input_hint.clone(), cmd.description.clone()));
    }

    let mut seen = std::collections::BTreeSet::new();
    let mut merged = Vec::with_capacity(discovered.len() + base.len());

    // 1. Project skills discovered from the active backend's recommended skill dirs.
    for mut skill in discovered {
        let key = skill.name.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        if let Some((hint, desc)) = base_meta.get(&key) {
            if skill.input_hint.is_none() {
                skill.input_hint = hint.clone();
            }
            if skill.description.trim().is_empty() && !desc.trim().is_empty() {
                skill.description = desc.clone();
            }
        }
        if skill.kind.is_none() {
            skill.kind = Some("skill".to_owned());
        }
        skill.scope = Some("project".to_owned());
        merged.push(skill);
    }

    // 2. Session-advertised project-scoped items (e.g. Codex `skills/list` repo skills).
    for cmd in &base {
        if cmd.scope.as_deref() != Some("project") {
            continue;
        }
        let key = cmd.name.to_ascii_lowercase();
        if seen.insert(key) {
            merged.push(cmd.clone());
        }
    }

    // 3. Remaining global commands and skills preserving original order.
    for cmd in base {
        let key = cmd.name.to_ascii_lowercase();
        if seen.insert(key) {
            merged.push(cmd);
        }
    }

    merged
}

struct CommandsQuery {
    bot_id: Option<String>,
    acp_agent: String,
    runtime_only: bool,
    workspace_cwd: Option<String>,
}

/// Apply an incoming ACP `session/update` JSON payload onto `parts`, returning the incremental
/// [`ChatDeltaPatch`] describing the mutation if modified.
fn apply_session_update_to_parts_with_options(
    msg_id: &str,
    parts: &mut Vec<ChatContentPart>,
    update: &Value,
    now_ms: u64,
    allow_subagent_classification: bool,
) -> Option<ChatDeltaPatch> {
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match kind {
        "agent_message_chunk" | "text_delta" | "text" => {
            let chunk = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))
                .unwrap_or("");
            if chunk.is_empty() {
                return None;
            }
            let part_index = if let Some(ChatContentPart::Text { text }) = parts.last_mut() {
                text.push_str(chunk);
                parts.len() - 1
            } else {
                let idx = parts.len();
                parts.push(ChatContentPart::Text {
                    text: chunk.to_owned(),
                });
                idx
            };
            Some(ChatDeltaPatch::AppendText {
                message_id: msg_id.to_owned(),
                part_index,
                delta: chunk.to_owned(),
            })
        }
        "agent_thought_chunk" | "thinking_delta" | "thinking" => {
            let chunk = update
                .get("content")
                .and_then(|c| c.get("text").and_then(Value::as_str).or_else(|| c.as_str()))
                .or_else(|| update.get("text").and_then(Value::as_str))
                .unwrap_or("");
            if chunk.is_empty() {
                return None;
            }
            let part_index = if let Some(ChatContentPart::Thinking { text }) = parts.last_mut() {
                text.push_str(chunk);
                parts.len() - 1
            } else {
                let idx = parts.len();
                parts.push(ChatContentPart::Thinking {
                    text: chunk.to_owned(),
                });
                idx
            };
            Some(ChatDeltaPatch::AppendThinking {
                message_id: msg_id.to_owned(),
                part_index,
                delta: chunk.to_owned(),
            })
        }
        "plan" => {
            let entries = update
                .get("entries")
                .or_else(|| update.get("steps"))
                .and_then(Value::as_array);
            let entries = entries?;
            let steps: Vec<PlanStep> = entries
                .iter()
                .filter_map(|e| {
                    let label = e
                        .get("content")
                        .or_else(|| e.get("label"))
                        .and_then(Value::as_str)?
                        .to_owned();
                    let status = e
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("pending")
                        .to_owned();
                    Some(PlanStep { label, status })
                })
                .collect();
            let part_index = if let Some((idx, ChatContentPart::Plan { steps: existing })) = parts
                .iter_mut()
                .enumerate()
                .rev()
                .find(|(_, p)| matches!(p, ChatContentPart::Plan { .. }))
            {
                if *existing == steps {
                    return None;
                }
                *existing = steps;
                idx
            } else {
                let idx = parts.len();
                parts.push(ChatContentPart::Plan { steps });
                idx
            };
            Some(ChatDeltaPatch::UpsertPart {
                message_id: msg_id.to_owned(),
                part_index,
                part: parts[part_index].clone(),
            })
        }
        "subagent_update" | "subagent_started" | "subagent_delta" | "subagent_completed"
            if allow_subagent_classification =>
        {
            let subagent_id = extract_str_field(
                update,
                &[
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
                "completed"
            } else {
                "running"
            };
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_status)
                .to_owned();
            let role =
                extract_str_field(update, &["role", "agentRole", "agent"]).map(str::to_owned);
            let model = extract_str_field(update, &["model"]).map(str::to_owned);
            let task =
                extract_str_field(update, &["task", "prompt", "description"]).map(str::to_owned);
            let latest_activity =
                extract_str_field(update, &["latestActivity", "latest_activity", "activity"])
                    .map(str::to_owned);
            let summary = update
                .get("summary")
                .or_else(|| update.get("rawOutput"))
                .or_else(|| update.get("output"))
                .and_then(extract_summary_from_value);
            let error = update.get("error").and_then(extract_summary_from_value);
            let target_thread_id =
                extract_str_field(update, &["targetThreadId", "target_thread_id"])
                    .map(str::to_owned);

            let prev_part = parts
                .iter()
                .find(|p| matches!(p, ChatContentPart::Subagent { id, .. } if id == &subagent_id))
                .cloned();
            let part_index = upsert_subagent_part(
                parts,
                subagent_id,
                role,
                model,
                Some(status),
                task,
                latest_activity,
                summary,
                error,
                target_thread_id,
                now_ms,
            );
            if prev_part.as_ref() == Some(&parts[part_index]) {
                return None;
            }
            Some(ChatDeltaPatch::UpsertPart {
                message_id: msg_id.to_owned(),
                part_index,
                part: parts[part_index].clone(),
            })
        }
        "tool_call" | "tool_call_update" => {
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("tool_call_id"))
                .or_else(|| update.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("tool-call")
                .to_owned();
            let raw_name = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let name = raw_name.unwrap_or("tool").to_owned();
            let raw_status = update
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let status = raw_status.unwrap_or("running").to_owned();
            let arguments = update
                .get("rawInput")
                .or_else(|| update.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            let explicit_output = update
                .get("rawOutput")
                .or_else(|| update.get("output"))
                .filter(|v| !v.is_null())
                .cloned();
            let output_from_content = explicit_output.is_none();
            let output = explicit_output.or_else(|| extract_acp_tool_call_content_output(update));
            let error = update.get("error").and_then(extract_summary_from_value);

            // 1. If this tool call belongs to an existing Subagent via `parentToolCallId`,
            //    nest it into `Subagent.steps` and update `latest_activity`.
            if allow_subagent_classification
                && let Some(parent_id) =
                    extract_str_field(update, &["parentToolCallId", "parent_tool_call_id"])
                && let Some((
                    part_index,
                    ChatContentPart::Subagent {
                        steps,
                        step_count,
                        latest_activity,
                        ..
                    },
                )) = parts.iter_mut().enumerate().find(
                    |(_, p)| matches!(p, ChatContentPart::Subagent { id, .. } if id == parent_id),
                )
            {
                let detail = extract_step_detail(&arguments, output.as_ref(), error.as_deref());
                if let Some(existing_step) = steps.iter_mut().find(|s| s.id == call_id) {
                    let prev_step = existing_step.clone();
                    let prev_activity = latest_activity.clone();
                    if raw_name.is_some() {
                        existing_step.name = name.clone();
                    }
                    if let Some(next_status) = raw_status
                        && !(is_terminal_tool_call_status(&existing_step.status)
                            && is_tool_call_in_progress(next_status))
                    {
                        existing_step.status = next_status.to_owned();
                    }
                    if detail.is_some() {
                        existing_step.detail = detail.clone();
                    }
                    let active_label = match existing_step.detail.as_deref() {
                        Some(d) if !d.is_empty() && existing_step.name != "tool" => {
                            format!("{}: {d}", existing_step.name)
                        }
                        Some(d) if !d.is_empty() => d.to_owned(),
                        _ => existing_step.name.clone(),
                    };
                    *latest_activity = Some(canban_bots::truncate_bounded_chars(
                        &active_label,
                        canban_bots::MAX_SWARM_ACTIVITY_CHARS,
                    ));
                    if *existing_step == prev_step && *latest_activity == prev_activity {
                        return None;
                    }
                } else {
                    let active_label = match detail.as_deref() {
                        Some(d) if !d.is_empty() && name != "tool" => format!("{name}: {d}"),
                        Some(d) if !d.is_empty() => d.to_owned(),
                        _ => name.clone(),
                    };
                    steps.push(SubagentStep {
                        id: call_id,
                        name,
                        status,
                        detail,
                    });
                    *step_count = (*step_count).saturating_add(1);
                    if steps.len() > canban_bots::MAX_INLINE_SUBAGENT_STEPS {
                        let excess = steps.len() - canban_bots::MAX_INLINE_SUBAGENT_STEPS;
                        steps.drain(0..excess);
                    }
                    *latest_activity = Some(canban_bots::truncate_bounded_chars(
                        &active_label,
                        canban_bots::MAX_SWARM_ACTIVITY_CHARS,
                    ));
                }
                return Some(ChatDeltaPatch::UpsertPart {
                    message_id: msg_id.to_owned(),
                    part_index,
                    part: parts[part_index].clone(),
                });
            }

            // 2. If this tool call represents a Subagent spawn/update, upsert `ChatContentPart::Subagent`.
            let existing_subagent = allow_subagent_classification
                && parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::Subagent { id, .. } if id == &call_id));
            let is_subagent_kind = allow_subagent_classification
                && update
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.eq_ignore_ascii_case("subagent"));
            let is_subagent_call = existing_subagent
                || is_subagent_kind
                || (allow_subagent_classification && raw_name.is_some_and(is_subagent_tool_name));

            if is_subagent_call {
                let role = extract_str_field(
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
                .or_else(|| extract_str_field(update, &["role", "agentRole", "agent"]))
                .or_else(|| raw_name.filter(|n| !is_subagent_tool_name(n)))
                .map(str::to_owned);
                let model = extract_str_field(&arguments, &["model"])
                    .or_else(|| extract_str_field(update, &["model"]))
                    .map(str::to_owned);
                let task = extract_str_field(
                    &arguments,
                    &["task", "prompt", "description", "instruction"],
                )
                .or_else(|| extract_str_field(update, &["task", "prompt", "description"]))
                .map(str::to_owned);
                let latest_activity =
                    extract_str_field(update, &["latestActivity", "latest_activity"])
                        .map(str::to_owned);
                let summary = update
                    .get("summary")
                    .or(output.as_ref())
                    .and_then(extract_summary_from_value);
                let target_thread_id =
                    extract_str_field(update, &["targetThreadId", "target_thread_id"])
                        .or_else(|| {
                            extract_str_field(&arguments, &["targetThreadId", "target_thread_id"])
                        })
                        .map(str::to_owned);

                let prev_part = parts
                    .iter()
                    .find(|p| matches!(p, ChatContentPart::Subagent { id, .. } if id == &call_id))
                    .cloned();
                let part_index = upsert_subagent_part(
                    parts,
                    call_id,
                    role,
                    model,
                    raw_status.map(str::to_owned),
                    task,
                    latest_activity,
                    summary,
                    error,
                    target_thread_id,
                    now_ms,
                );
                if prev_part.as_ref() == Some(&parts[part_index]) {
                    return None;
                }
                return Some(ChatDeltaPatch::UpsertPart {
                    message_id: msg_id.to_owned(),
                    part_index,
                    part: parts[part_index].clone(),
                });
            }

            let part_index =
                if let Some((idx, existing_part)) = parts.iter_mut().enumerate().find(
                    |(_, p)| matches!(p, ChatContentPart::ToolCall { id, .. } if id == &call_id),
                ) {
                    let prev_part = existing_part.clone();
                    if let ChatContentPart::ToolCall {
                        name: existing_name,
                        arguments: existing_args,
                        status: existing_status,
                        output: existing_out,
                        error: existing_err,
                        ..
                    } = existing_part
                    {
                        if name != "tool" {
                            *existing_name = name;
                        }
                        if !arguments.is_null() {
                            *existing_args = arguments;
                        }
                        if let Some(next_status) = raw_status
                            && !(is_terminal_tool_call_status(existing_status)
                                && is_tool_call_in_progress(next_status))
                        {
                            *existing_status = next_status.to_owned();
                        }
                        merge_tool_call_output(existing_out, output, output_from_content);
                        if error.is_some() {
                            *existing_err = error;
                        }
                    }
                    if *existing_part == prev_part {
                        return None;
                    }
                    idx
                } else {
                    let idx = parts.len();
                    parts.push(ChatContentPart::ToolCall {
                        id: call_id,
                        name,
                        arguments,
                        status,
                        output,
                        error,
                    });
                    idx
                };
            Some(ChatDeltaPatch::UpsertPart {
                message_id: msg_id.to_owned(),
                part_index,
                part: parts[part_index].clone(),
            })
        }
        "diff_summary" => {
            let summary = update
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let files_changed = update
                .get("files_changed")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let insertions = update
                .get("insertions")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let deletions = update.get("deletions").and_then(Value::as_u64).unwrap_or(0) as u32;
            let files: Vec<DiffFileStat> = update
                .get("files")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let part_index = parts.len();
            parts.push(ChatContentPart::DiffSummary {
                summary,
                files_changed,
                insertions,
                deletions,
                files,
            });
            Some(ChatDeltaPatch::UpsertPart {
                message_id: msg_id.to_owned(),
                part_index,
                part: parts[part_index].clone(),
            })
        }
        "" => {
            // Best-effort fallback ONLY for plain text updates without an explicit
            // `sessionUpdate` / `type` tag. Non-text ACP v1 frames (`usage_update`,
            // `user_message_chunk`, `session_info_update`, etc.) must NEVER leak top-level
            // `"text"` into assistant `ChatContentPart::Text`.
            if let Some(text_chunk) = update.get("text").and_then(Value::as_str)
                && !text_chunk.is_empty()
            {
                let part_index = if let Some(ChatContentPart::Text { text }) = parts.last_mut() {
                    text.push_str(text_chunk);
                    parts.len() - 1
                } else {
                    let idx = parts.len();
                    parts.push(ChatContentPart::Text {
                        text: text_chunk.to_owned(),
                    });
                    idx
                };
                return Some(ChatDeltaPatch::AppendText {
                    message_id: msg_id.to_owned(),
                    part_index,
                    delta: text_chunk.to_owned(),
                });
            }
            None
        }
        _ => None,
    }
}

impl AppServer {
    /// Reconciles crashed/in-flight ACP sessions, streaming chat messages, and orphaned
    /// permission actions on startup.
    pub fn reconcile_startup_state(&self) -> Result<ReconcileReport> {
        self.acp_runtime.clear_in_memory();
        let now_ms = self.now_ms();
        let report = self
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| reconcile_startup_db(db, now_ms))?;
        Ok(report)
    }

    /// Swaps the ACP [`AgentTransport`] seam (used by DST to inject `SimAcpTransport`).
    pub fn set_acp_transport(&self, transport: Arc<dyn AgentTransport>) {
        self.acp_runtime.set_transport(transport);
    }

    /// Returns cached ACP capabilities discovered from `initialize` and `session/new` per backend.
    pub fn acp_agent_capabilities(&self) -> BTreeMap<String, AcpAgentCapabilities> {
        if !self.acp_runtime.is_custom_transport() {
            self.load_capabilities_cache_once();
        }
        self.acp_runtime.all_cached_capabilities()
    }

    fn capabilities_cache_path(&self) -> PathBuf {
        self.home.join("acp_capabilities_cache.json")
    }

    fn load_capabilities_cache_once(&self) {
        if self
            .acp_runtime
            .capabilities_cache_loaded
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let path = self.capabilities_cache_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        let Ok(map) = serde_json::from_str::<BTreeMap<String, AcpAgentCapabilities>>(&raw) else {
            return;
        };
        for (k, v) in map {
            self.acp_runtime.update_capabilities(&k, v);
        }
    }

    fn persist_capabilities_cache(&self) {
        if self.acp_runtime.is_custom_transport() {
            return;
        }
        let _persist_guard = self.acp_runtime.capabilities_persist_lock.lock().unwrap();
        let snapshot = self.acp_runtime.all_cached_capabilities();
        if snapshot.is_empty() {
            return;
        }
        let path = self.capabilities_cache_path();
        if let Ok(bytes) = serde_json::to_vec(&snapshot) {
            let _ = canban_context::atomic_with_durability(&path, &bytes, self.fs_durability);
        }
    }

    pub(crate) fn record_acp_capabilities(
        &self,
        backend: &str,
        caps: AcpAgentCapabilities,
    ) -> bool {
        let changed = self.acp_runtime.update_capabilities(backend, caps);
        if changed {
            self.persist_capabilities_cache();
            self.emit("acp_runtimes", None);
        }
        changed
    }

    pub(crate) fn clear_runtime_probe_throttle(&self) {
        self.acp_runtime
            .runtime_last_probed_ms
            .lock()
            .unwrap()
            .clear();
    }

    pub(crate) fn mark_runtime_probed(&self, backend: &str) {
        self.acp_runtime
            .runtime_last_probed_ms
            .lock()
            .unwrap()
            .insert(backend.to_owned(), self.now_ms());
    }

    /// Actively probes an installed ACP runtime (`initialize` + `session/new`) with bounded
    /// per-phase and total timeouts, recording discovered capabilities and any immediately
    /// buffered slash commands.
    ///
    /// Returns `Ok((capabilities_changed, discovered_models))` or `Err(reason)` so a failing
    /// backend never aborts sibling probes.
    pub(crate) async fn probe_acp_runtime_now(
        &self,
        profile_kind: canban_runtimes::AcpBackendKind,
        program_override: Option<String>,
    ) -> std::result::Result<(bool, bool), String> {
        const PROBE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        const PROBE_INIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        const PROBE_SESSION_NEW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
        const PROBE_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

        let backend_kind = map_profile_backend(profile_kind);
        let transport = self.acp_runtime.transport();
        let mut launch_cfg = AcpLaunchConfig::new(backend_kind, self.home.clone());
        if let Some(prog) = program_override.filter(|s| !s.trim().is_empty()) {
            launch_cfg.program_override = Some(prog);
        }

        let probe_fut = async {
            let sess = tokio::time::timeout(PROBE_CONNECT_TIMEOUT, transport.connect(&launch_cfg))
                .await
                .map_err(|_| format!("Timed out connecting to {}", backend_kind.as_str()))?
                .map_err(|e| format!("{e:#}"))?;
            let init = tokio::time::timeout(
                PROBE_INIT_TIMEOUT,
                sess.initialize(AcpInitializeParams::default()),
            )
            .await
            .map_err(|_| format!("Timed out initializing {}", backend_kind.as_str()))?
            .map_err(|e| format!("{e:#}"))?;
            let created = tokio::time::timeout(
                PROBE_SESSION_NEW_TIMEOUT,
                sess.session_new(launch_cfg.session_new_params()),
            )
            .await
            .map_err(|_| {
                format!(
                    "Timed out starting probe session for {}",
                    backend_kind.as_str()
                )
            })?
            .map_err(|e| format!("{e:#}"))?;
            let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
            let had_models = !caps.models.is_empty();
            let changed = self.record_acp_capabilities(backend_kind.as_str(), caps);
            self.acp_runtime
                .runtime_last_probed_ms
                .lock()
                .unwrap()
                .insert(backend_kind.as_str().to_owned(), self.now_ms());
            while let Some(ev) = sess.try_next_event() {
                if let AcpEvent::SessionUpdate(upd) = ev
                    && self.maybe_record_available_commands(None, backend_kind, None, &upd.update)
                {
                    break;
                }
            }
            Ok((changed, had_models))
        };

        tokio::time::timeout(PROBE_TOTAL_TIMEOUT, probe_fut)
            .await
            .map_err(|_| format!("Timed out probing {}", backend_kind.as_str()))?
    }

    /// Returns cached slash commands & skills for an ACP runtime backend (`acp_agent`).
    pub fn runtime_available_commands(
        &self,
        raw_agent: &str,
    ) -> (Vec<BotCommandInfo>, &'static str) {
        let trimmed = raw_agent.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            return (Vec::new(), "empty");
        }
        let norm_agent = canban_runtimes::AcpBackendKind::parse(&trimmed)
            .map(|k| map_profile_backend(k).as_str().to_owned())
            .unwrap_or(trimmed);
        if let Some(cmds) = self
            .acp_runtime
            .runtime_commands
            .lock()
            .unwrap()
            .get(&norm_agent)
            .cloned()
        {
            return (cmds, "runtime_cache");
        }
        (Vec::new(), "empty")
    }

    /// Returns cached slash commands & skills for `bot_id` and their source:
    /// 1. `"session"` if the bot has a per-bot `available_commands_update` cache entry,
    /// 2. `"runtime_cache"` if another session on the same `acp_agent` populated the runtime cache,
    /// 3. `"empty"` otherwise.
    pub fn bot_available_commands(&self, bot_id: &str) -> (Vec<BotCommandInfo>, &'static str) {
        let canonical = bots::canonical_bot_id(bot_id);
        let (resolved_bot_id, acp_agent) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let bot = db
                .get_bot(canonical)
                .ok()
                .flatten()
                .or_else(|| db.get_bot_by_slug(canonical).ok().flatten());
            match bot {
                Some(b) => {
                    let agent = if !b.acp_agent.trim().is_empty() {
                        b.acp_agent.trim().to_ascii_lowercase()
                    } else {
                        b.profile_id.trim().to_ascii_lowercase()
                    };
                    (b.id, agent)
                }
                None => (canonical.to_owned(), String::new()),
            }
        };
        if let Some(cmds) = self
            .acp_runtime
            .bot_commands
            .lock()
            .unwrap()
            .get(&resolved_bot_id)
            .cloned()
        {
            return (cmds, "session");
        }
        self.runtime_available_commands(&acp_agent)
    }

    fn is_project_workspace_cwd(&self, cwd: &str) -> bool {
        let trimmed = cwd.trim();
        if trimmed.is_empty() {
            return false;
        }
        let path = Path::new(trimmed);
        path != self.home && !path.starts_with(self.home.join("bots"))
    }

    fn resolve_card_workspace_cwd(&self, db: Db<'_>, card_id: &str) -> Option<String> {
        let card = db.get::<Card>(card_id).ok()?;
        if let Some(path) = card
            .workspace
            .as_ref()
            .map(|w| w.path.trim())
            .filter(|s| !s.is_empty() && self.is_project_workspace_cwd(s))
        {
            return Some(path.to_owned());
        }
        if let Some(wt) = card
            .worktree
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && self.is_project_workspace_cwd(s))
        {
            return Some(wt.to_owned());
        }
        let project = db.get::<Project>(&card.project_id).ok()?;
        (!project.directory.trim().is_empty() && self.is_project_workspace_cwd(&project.directory))
            .then_some(project.directory)
    }

    fn resolve_merge_batch_workspace_cwd(&self, db: Db<'_>, batch_id: &str) -> Option<String> {
        let batch = db.get::<canban_types::MergeBatch>(batch_id).ok()?;
        if !batch.worktree.trim().is_empty() && self.is_project_workspace_cwd(&batch.worktree) {
            return Some(batch.worktree);
        }
        let project = db.get::<Project>(&batch.project_id).ok()?;
        (!project.directory.trim().is_empty() && self.is_project_workspace_cwd(&project.directory))
            .then_some(project.directory)
    }

    fn resolve_thread_workspace_cwd(&self, db: Db<'_>, thread: &ChatThread) -> Option<String> {
        let merge_batch_id = match &thread.owner {
            canban_bots::ThreadOwner::Resource(r) if r.kind == "merge_batch" => Some(r.id.as_str()),
            _ => thread
                .id
                .strip_prefix("thread:merge_batch:")
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        };
        if let Some(batch_id) = merge_batch_id
            && let Some(dir) = self.resolve_merge_batch_workspace_cwd(db, batch_id)
        {
            return Some(dir);
        }
        let card_id = thread
            .id
            .strip_prefix("thread:card:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(match &thread.owner {
                canban_bots::ThreadOwner::Resource(r) if r.kind == "card" => Some(r.id.as_str()),
                _ => None,
            });
        if let Some(card_id) = card_id
            && let Some(dir) = self.resolve_card_workspace_cwd(db, card_id)
        {
            return Some(dir);
        }
        let is_bot_thread = matches!(thread.owner, canban_bots::ThreadOwner::Bot { .. })
            || thread.id.starts_with("thread:bot:");
        if is_bot_thread {
            return None;
        }
        let scope_id = match &thread.owner {
            canban_bots::ThreadOwner::Resource(r) => r.scope_id.as_deref(),
            canban_bots::ThreadOwner::Bot { .. } => None,
        }
        .or(thread.scope_id.as_deref());
        if let Some(scope_id) = scope_id
            && !is_global_project_id(scope_id)
            && let Ok(project) = db.get::<Project>(scope_id)
            && !project.directory.trim().is_empty()
            && self.is_project_workspace_cwd(&project.directory)
        {
            return Some(project.directory);
        }
        None
    }

    fn workspace_available_commands(
        &self,
        raw_agent: &str,
        workspace_cwd: &str,
    ) -> (Vec<BotCommandInfo>, &'static str) {
        let trimmed = raw_agent.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            return (Vec::new(), "empty");
        }
        let norm_agent = normalize_backend_kind(&trimmed)
            .map(|k| k.as_str().to_owned())
            .unwrap_or(trimmed);
        let ws_key = normalize_workspace_cwd_key(workspace_cwd);
        if let Some(cmds) = self
            .acp_runtime
            .workspace_commands
            .lock()
            .unwrap()
            .get(&(norm_agent, ws_key))
            .cloned()
        {
            return (cmds, "session");
        }
        self.runtime_available_commands(raw_agent)
    }

    fn resolve_commands_query(
        &self,
        p: &Value,
        default_to_main_bot: bool,
    ) -> Result<CommandsQuery> {
        let cfg = self.config();
        let explicit_agent = p
            .get("acp_agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_thread = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_project = p
            .get("project_id")
            .or_else(|| p.get("scope_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let explicit_cwd = p
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut workspace_cwd = explicit_cwd
            .filter(|c| self.is_project_workspace_cwd(c))
            .map(str::to_owned);
        let mut resolved_thread: Option<ChatThread> = None;

        if workspace_cwd.is_none() || explicit_agent.is_none() {
            let store = self.store.lock().unwrap();
            let db = store.db();
            if let Some(raw_tid) = raw_thread {
                let canonical_tid = bots::canonical_thread_id(raw_tid);
                resolved_thread = db.get_chat_thread(canonical_tid)?;
                if workspace_cwd.is_none() {
                    workspace_cwd = if let Some(ref thread) = resolved_thread {
                        self.resolve_thread_workspace_cwd(db, thread)
                    } else if let Some(card_id) = canonical_tid
                        .strip_prefix("thread:card:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.resolve_card_workspace_cwd(db, card_id)
                    } else if let Some(batch_id) = canonical_tid
                        .strip_prefix("thread:merge_batch:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.resolve_merge_batch_workspace_cwd(db, batch_id)
                    } else {
                        None
                    };
                }
            }
            if workspace_cwd.is_none()
                && let Some(pid) = raw_project
                && !is_global_project_id(pid)
                && let Ok(project) = db.get::<Project>(pid)
                && !project.directory.trim().is_empty()
                && self.is_project_workspace_cwd(&project.directory)
            {
                workspace_cwd = Some(project.directory);
            }
        }

        if let Some(raw_agent) = explicit_agent {
            let agent = crate::bots::normalize_acp_agent_from_input(raw_agent, &cfg)
                .unwrap_or_else(|| raw_agent.to_ascii_lowercase());
            return Ok(CommandsQuery {
                bot_id: None,
                acp_agent: agent,
                runtime_only: true,
                workspace_cwd,
            });
        }

        if raw_thread.is_some() {
            if let Some(thread) = resolved_thread {
                if let Some(agent) = thread
                    .acp_agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Ok(CommandsQuery {
                        bot_id: None,
                        acp_agent: agent.to_owned(),
                        runtime_only: true,
                        workspace_cwd,
                    });
                }
                let thread_bot_id = thread.bot_id.as_deref().or(match &thread.owner {
                    canban_bots::ThreadOwner::Bot { bot_id } => Some(bot_id.as_str()),
                    _ => None,
                });
                if let Some(bid) = thread_bot_id {
                    let cbid = bots::canonical_bot_id(bid);
                    let store = self.store.lock().unwrap();
                    let db = store.db();
                    if let Some(bot) = db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?) {
                        let agent = if !bot.acp_agent.trim().is_empty() {
                            bot.acp_agent
                        } else if !canban_types::is_legacy_role_id(&bot.profile_id)
                            && !bot.profile_id.trim().is_empty()
                        {
                            bot.profile_id
                        } else {
                            self.default_acp_agent()
                        };
                        return Ok(CommandsQuery {
                            bot_id: Some(bot.id),
                            acp_agent: agent,
                            runtime_only: false,
                            workspace_cwd,
                        });
                    }
                }
            }
            let fallback = self.default_acp_agent();
            return Ok(CommandsQuery {
                bot_id: None,
                acp_agent: fallback,
                runtime_only: true,
                workspace_cwd,
            });
        }

        let raw_bot = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(default_to_main_bot.then_some(canban_bots::MAIN_BOT_ID));
        if let Some(raw_id) = raw_bot {
            let canonical = bots::canonical_bot_id(raw_id);
            let store = self.store.lock().unwrap();
            let db = store.db();
            let bot = db
                .get_bot(canonical)?
                .or(db.get_bot_by_slug(canonical)?)
                .with_context(|| format!("Bot not found: {raw_id}"))?;
            let agent = if !bot.acp_agent.trim().is_empty() {
                bot.acp_agent
            } else if !canban_types::is_legacy_role_id(&bot.profile_id)
                && !bot.profile_id.trim().is_empty()
            {
                bot.profile_id
            } else {
                self.default_acp_agent()
            };
            return Ok(CommandsQuery {
                bot_id: Some(bot.id),
                acp_agent: agent,
                runtime_only: false,
                workspace_cwd,
            });
        }

        let fallback = self.default_acp_agent();
        Ok(CommandsQuery {
            bot_id: None,
            acp_agent: fallback,
            runtime_only: true,
            workspace_cwd,
        })
    }

    fn commands_list_inner(&self, p: Value, default_to_main_bot: bool) -> Result<Value> {
        let query = self.resolve_commands_query(&p, default_to_main_bot)?;
        let use_live_cache = !self
            .acp_runtime
            .custom_transport
            .load(std::sync::atomic::Ordering::Relaxed);
        if use_live_cache {
            self.load_runtime_commands_cache_once();
        }
        let (commands, source) = if let Some(ref ws_cwd) = query.workspace_cwd {
            let (base_cmds, base_source) =
                self.workspace_available_commands(&query.acp_agent, ws_cwd);
            let discovered = normalize_backend_kind(&query.acp_agent)
                .map(|backend| {
                    canban_acp::discover_project_skills(&backend, Path::new(ws_cwd))
                        .into_iter()
                        .map(acp_command_to_bot_command)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let has_discovered = !discovered.is_empty();
            let merged = merge_project_skills(base_cmds, discovered);
            let src = if base_source == "empty" && has_discovered {
                "workspace"
            } else {
                base_source
            };
            (merged, src)
        } else if query.runtime_only {
            self.runtime_available_commands(&query.acp_agent)
        } else if let Some(ref bid) = query.bot_id {
            self.bot_available_commands(bid)
        } else {
            self.runtime_available_commands(&query.acp_agent)
        };
        if use_live_cache {
            // Stale-while-revalidate: return cached commands immediately in 0ms, and refresh
            // in the background if this runtime hasn't been probed recently.
            self.maybe_spawn_background_commands_probe(&query.acp_agent);
        }
        let mut resp = json!({
            "acp_agent": query.acp_agent,
            "source": source,
            "commands": commands,
        });
        if let Some(bid) = query.bot_id {
            resp["bot_id"] = json!(bid);
        }
        Ok(resp)
    }

    pub(super) fn acp_commands_list_rpc(&self, p: Value) -> Result<Value> {
        self.commands_list_inner(p, false)
    }

    pub(super) fn bot_commands_list_rpc(&self, p: Value) -> Result<Value> {
        self.commands_list_inner(p, true)
    }

    fn runtime_commands_cache_path(&self) -> PathBuf {
        self.home.join("acp_commands_cache.json")
    }

    fn load_runtime_commands_cache_once(&self) {
        if self
            .acp_runtime
            .runtime_cache_loaded
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let path = self.runtime_commands_cache_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return;
        };
        #[derive(serde::Deserialize)]
        struct DiskCommandsCache {
            runtimes: BTreeMap<String, Vec<BotCommandInfo>>,
            #[serde(default)]
            probed_at_ms: BTreeMap<String, u64>,
        }
        if let Ok(disk) = serde_json::from_str::<DiskCommandsCache>(&raw) {
            let mut cache = self.acp_runtime.runtime_commands.lock().unwrap();
            for (k, v) in disk.runtimes {
                if !v.is_empty() {
                    cache.entry(k).or_insert(v);
                }
            }
            drop(cache);
            let mut probed = self.acp_runtime.runtime_last_probed_ms.lock().unwrap();
            for (k, ts) in disk.probed_at_ms {
                probed.entry(k).or_insert(ts);
            }
            return;
        }
        // Backward-compatible load for legacy plain map format.
        let Ok(map) = serde_json::from_str::<BTreeMap<String, Vec<BotCommandInfo>>>(&raw) else {
            return;
        };
        let mut cache = self.acp_runtime.runtime_commands.lock().unwrap();
        for (k, v) in map {
            if !v.is_empty() {
                cache.entry(k).or_insert(v);
            }
        }
    }

    fn persist_runtime_commands_cache(&self) {
        if self
            .acp_runtime
            .custom_transport
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let runtimes = self.acp_runtime.runtime_commands.lock().unwrap().clone();
        if runtimes.is_empty() {
            return;
        }
        let probed_at_ms = self
            .acp_runtime
            .runtime_last_probed_ms
            .lock()
            .unwrap()
            .clone();
        let payload = json!({
            "runtimes": runtimes,
            "probed_at_ms": probed_at_ms,
        });
        let path = self.runtime_commands_cache_path();
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    pub(crate) fn maybe_spawn_background_commands_probe(&self, raw_agent: &str) {
        const COMMANDS_REFRESH_TTL_MS: u64 = 24 * 60 * 60 * 1000;
        let Some(profile_kind) = canban_runtimes::AcpBackendKind::parse(raw_agent) else {
            return;
        };
        let backend_kind = map_profile_backend(profile_kind);
        let key = backend_kind.as_str().to_owned();
        let now_ms = self.now_ms();
        {
            let mut probed = self.acp_runtime.runtime_last_probed_ms.lock().unwrap();
            if let Some(&last_ms) = probed.get(&key)
                && now_ms.saturating_sub(last_ms) < COMMANDS_REFRESH_TTL_MS
            {
                return;
            }
            probed.insert(key, now_ms);
        }
        let Some(handle) = self.runtime_handle.lock().unwrap().clone() else {
            return;
        };
        let Some(server) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        handle.spawn(async move {
            let cwd = server.home.clone();
            let launch_cfg = AcpLaunchConfig::new(backend_kind, cwd);
            let transport = server.acp_runtime.transport();
            let Ok(sess) = transport.connect(&launch_cfg).await else {
                return;
            };
            let init_params = AcpInitializeParams::default();
            let Ok(Ok(init)) = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                sess.initialize(init_params),
            )
            .await
            else {
                return;
            };
            let Ok(Ok(created)) = tokio::time::timeout(
                std::time::Duration::from_secs(8),
                sess.session_new(launch_cfg.session_new_params()),
            )
            .await
            else {
                return;
            };
            let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
            server.record_acp_capabilities(backend_kind.as_str(), caps);
            // Wait briefly for `available_commands_update` (e.g. agy / pi-acp / codex skills/list).
            for _ in 0..8 {
                match tokio::time::timeout(std::time::Duration::from_millis(400), sess.next_event())
                    .await
                {
                    Ok(Some(AcpEvent::SessionUpdate(upd))) => {
                        if server.maybe_record_available_commands(
                            None,
                            backend_kind,
                            None,
                            &upd.update,
                        ) {
                            break;
                        }
                    }
                    Ok(Some(_)) => continue,
                    _ => break,
                }
            }
        });
    }

    fn maybe_record_available_commands(
        &self,
        bot_id: Option<&str>,
        backend_kind: AcpBackendKind,
        workspace_cwd: Option<&str>,
        update: &Value,
    ) -> bool {
        let Some(commands) = parse_available_commands_update(update) else {
            return false;
        };
        if let Some(ws_cwd) = workspace_cwd.filter(|c| self.is_project_workspace_cwd(c)) {
            let key = (
                backend_kind.as_str().to_owned(),
                normalize_workspace_cwd_key(ws_cwd),
            );
            let changed = {
                let mut ws_cache = self.acp_runtime.workspace_commands.lock().unwrap();
                if commands.is_empty() {
                    ws_cache.remove(&key).is_some()
                } else {
                    let prev_same = ws_cache.get(&key) == Some(&commands);
                    ws_cache.insert(key, commands);
                    !prev_same
                }
            };
            if changed {
                self.emit("bot_commands", None);
            }
            return true;
        }
        let canonical_bot = bot_id.map(|b| bots::canonical_bot_id(b).to_owned());
        let mut updated_bot = false;
        if let Some(ref cid) = canonical_bot {
            // Do not let an in-flight invalidated turn from an old runtime re-poison `bot_commands`
            // after `bot.update` switched the bot to a different `acp_agent`.
            let still_matches_backend = {
                let store = self.store.lock().unwrap();
                store
                    .db()
                    .get_bot(cid)
                    .ok()
                    .flatten()
                    .map(|b| {
                        b.acp_agent
                            .trim()
                            .eq_ignore_ascii_case(backend_kind.as_str())
                    })
                    .unwrap_or(true)
            };
            if still_matches_backend {
                let mut bot_cache = self.acp_runtime.bot_commands.lock().unwrap();
                if commands.is_empty() {
                    bot_cache.remove(cid);
                } else {
                    bot_cache.insert(cid.clone(), commands.clone());
                }
                updated_bot = true;
            }
        }
        let mut updated_runtime = false;
        if !commands.is_empty() {
            let runtime_key = backend_kind.as_str().to_owned();
            self.acp_runtime
                .runtime_last_probed_ms
                .lock()
                .unwrap()
                .insert(runtime_key.clone(), self.now_ms());
            let mut rt_cache = self.acp_runtime.runtime_commands.lock().unwrap();
            let changed = rt_cache.get(&runtime_key) != Some(&commands);
            rt_cache.insert(runtime_key, commands);
            drop(rt_cache);
            if changed {
                updated_runtime = true;
                self.persist_runtime_commands_cache();
            }
        }
        if updated_runtime {
            // Wildcard notify so any other Bot sharing this ACP runtime picks up the fresh list.
            self.emit("bot_commands", None);
        } else if updated_bot || canonical_bot.is_none() {
            self.emit("bot_commands", canonical_bot);
        }
        true
    }

    /// Cancels all active ACP turns for `bot_id` across all threads and invalidates its sessions.
    pub fn cancel_bot_turns(&self, bot_id: &str) {
        let canonical = bots::canonical_bot_id(bot_id);
        let primary_thread = canban_bots::bot_thread_id(canonical);
        let mut thread_ids: std::collections::BTreeSet<String> = {
            let live = self.acp_runtime.live_sessions.lock().unwrap();
            live.iter()
                .filter(|(tid, sess)| {
                    sess.bot_id.as_deref() == Some(canonical) || tid.as_str() == primary_thread
                })
                .map(|(tid, _)| tid.clone())
                .collect()
        };
        thread_ids.insert(primary_thread);
        for tid in thread_ids {
            let _ = self.cancel_acp_turn(&tid);
            self.evict_live_session(&tid);
        }
        self.invalidate_bot_sessions(canonical);
    }

    /// Invalidates all warm ACP sessions for `bot_id`, revokes their MCP tokens, and marks
    /// persisted idle sessions closed so the next turn rotates cleanly with updated config/memory.
    /// Any currently active turn is flagged `invalidated = true` and evicted on completion.
    pub fn invalidate_bot_sessions(&self, bot_id: &str) {
        let canonical = bots::canonical_bot_id(bot_id);
        let removed_cmds = self
            .acp_runtime
            .bot_commands
            .lock()
            .unwrap()
            .remove(canonical)
            .is_some();
        if removed_cmds {
            self.emit("bot_commands", Some(canonical.to_owned()));
        }
        let primary_thread = canban_bots::bot_thread_id(canonical);
        let mut invalidated_threads = std::collections::BTreeSet::from([primary_thread.clone()]);
        let removed_sessions: Vec<LiveAcpSession> = {
            let mut live = self.acp_runtime.live_sessions.lock().unwrap();
            let mut keys_to_remove = Vec::new();
            for (tid, sess) in live.iter_mut() {
                if sess.bot_id.as_deref() == Some(canonical) || tid.as_str() == primary_thread {
                    if sess.phase.has_active_turn() {
                        let _ = sess.phase.transition(AgentEvent::Invalidate);
                    } else {
                        invalidated_threads.insert(tid.clone());
                        keys_to_remove.push(tid.clone());
                    }
                }
            }
            keys_to_remove
                .into_iter()
                .filter_map(|k| live.remove(&k))
                .collect()
        };
        for old in removed_sessions {
            self.cleanup_evicted_live_session(old, true);
        }
        let now_ms = self.now_ms();
        let _ = self.store.lock().unwrap().write_topic("chat", |db| {
            if let Ok(all_threads) = db.list_chat_threads(true) {
                for th in all_threads {
                    if th.bot_id.as_deref() == Some(canonical) {
                        invalidated_threads.insert(th.id);
                    }
                }
            }
            for tid in &invalidated_threads {
                if let Some(mut sess) = db.latest_acp_session_for_thread(tid)?
                    && !sess.state.is_active()
                    && sess.provider_session_id.is_some()
                {
                    sess.provider_session_id = None;
                    sess.state = AcpSessionState::Closed;
                    sess.generation = sess.generation.saturating_add(1);
                    sess.updated_at = now_ms;
                    db.save_acp_session(&sess)?;
                }
            }
            Ok(())
        });
    }

    /// Resolves a runtime ID strictly against configured direct runtimes and
    /// `canban_runtimes::resolve_engine`, never returning legacy role identities or
    /// silently falling back to `config.default_agent` or `config.runtimes.first()`.
    fn resolve_acp_runtime(&self, config: &Config, runtime_id: &str) -> Result<RuntimeConfig> {
        let trimmed = runtime_id.trim();
        if trimmed.is_empty() {
            anyhow::bail!("Runtime not found: {runtime_id}");
        }
        if let Some(runtime) = config
            .runtimes
            .iter()
            .find(|p| p.id == trimmed && !p.is_identity())
        {
            return Ok(runtime.clone());
        }
        if let Ok(runtime) = canban_runtimes::resolve_engine(config, trimmed, Some(&self.home)) {
            return Ok(runtime);
        }
        anyhow::bail!("Runtime not found: {trimmed}");
    }

    /// Resolves the ACP backend and launch configuration for a runtime + cwd + optional MCP bridge.
    fn build_acp_launch_config(
        &self,
        profile: &RuntimeConfig,
        cwd: &str,
        mcp_bridge: McpBridgeConfig,
        compacted_context: Option<String>,
    ) -> Result<(AcpBackendKind, AcpLaunchConfig)> {
        let backend = canban_runtimes::acp_backend_for_runtime(profile)
            .map(map_profile_backend)
            .with_context(|| {
                format!(
                    "Runtime '{}' is not backed by a supported agent backend",
                    profile.id
                )
            })?;
        let mut launch = AcpLaunchConfig::new(backend, PathBuf::from(cwd));
        launch.mcp_bridge = Some(mcp_bridge);
        launch.system_prompt_append = compacted_context;
        if backend == AcpBackendKind::Codex
            && profile.command_name().eq_ignore_ascii_case("codex-acp")
        {
            launch.program_override = Some(profile.command_name());
        } else if let Some(acp_cfg) = canban_runtimes::resolve_acp_runtime_config(profile)
            && !acp_cfg.binary.trim().is_empty()
            && acp_cfg.binary != backend.default_program()
        {
            launch.program_override = Some(acp_cfg.binary);
        }
        let program = launch.program().to_owned();
        let empty_env = BTreeMap::new();
        if let Some(found) = canban_runtimes::find_local_executable_with_runner(
            &program,
            &empty_env,
            self.exec_runner.as_ref(),
        ) {
            launch.program_override = Some(found.to_string_lossy().into_owned());
        }
        Ok((backend, launch))
    }

    /// Resolves the workspace directory for a thread:
    /// - Explicit `cwd` override wins when non-empty.
    /// - Card threads (`thread:card:<card_id>` or `ThreadOwner::Resource("card")`) resolve to
    ///   the Card's managed worktree (`card.workspace.path` / `card.worktree`), falling back to
    ///   the Card's `project.directory`.
    /// - Layer-1 Bot threads (`thread:bot:<bot_id>` or `ThreadOwner::Bot { bot_id }`) resolve
    ///   to `<home>/bots/<sanitized_bot_id>/` (auto-created), NEVER defaulting to `project.directory`.
    /// - Other threads fall back to `project.directory` (if scoped) or `self.home`.
    fn resolve_thread_cwd(
        &self,
        db: Db<'_>,
        thread: &ChatThread,
        explicit: Option<&str>,
    ) -> String {
        if let Some(cwd) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return cwd.to_owned();
        }
        let merge_batch_id = match &thread.owner {
            canban_bots::ThreadOwner::Resource(r) if r.kind == "merge_batch" => Some(r.id.as_str()),
            _ => thread
                .id
                .strip_prefix("thread:merge_batch:")
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        };
        if let Some(batch_id) = merge_batch_id
            && let Ok(batch) = db.get::<canban_types::MergeBatch>(batch_id)
        {
            if !batch.worktree.trim().is_empty() {
                return batch.worktree;
            }
            if let Ok(project) = db.get::<Project>(&batch.project_id)
                && !project.directory.trim().is_empty()
            {
                return project.directory;
            }
        }
        let card_id = thread
            .id
            .strip_prefix("thread:card:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(match &thread.owner {
                canban_bots::ThreadOwner::Resource(r) if r.kind == "card" => Some(r.id.as_str()),
                _ => None,
            });
        if let Some(card_id) = card_id
            && let Ok(card) = db.get::<Card>(card_id)
        {
            if let Some(path) = card
                .workspace
                .as_ref()
                .map(|w| w.path.trim())
                .filter(|s| !s.is_empty())
            {
                return path.to_owned();
            }
            if let Some(wt) = card
                .worktree
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return wt.to_owned();
            }
            if let Ok(project) = db.get::<Project>(&card.project_id)
                && !project.directory.trim().is_empty()
            {
                return project.directory;
            }
        }
        let bot_id = match &thread.owner {
            canban_bots::ThreadOwner::Bot { bot_id } => Some(bot_id.as_str()),
            _ => thread
                .id
                .strip_prefix("thread:bot:")
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        };
        if let Some(bot_id) = bot_id {
            let canonical = bots::canonical_bot_id(bot_id);
            let dir_name = sanitize_bot_dir_name(canonical);
            let bot_dir = self.home.join("bots").join(dir_name);
            let _ = std::fs::create_dir_all(&bot_dir);
            return bot_dir.to_string_lossy().into_owned();
        }
        let scope_id = match &thread.owner {
            canban_bots::ThreadOwner::Resource(r) => r.scope_id.as_deref(),
            canban_bots::ThreadOwner::Bot { .. } => None,
        }
        .or(thread.scope_id.as_deref());
        if let Some(scope_id) = scope_id
            && !is_global_project_id(scope_id)
            && let Ok(project) = db.get::<Project>(scope_id)
            && !project.directory.trim().is_empty()
        {
            return project.directory;
        }
        self.home.to_string_lossy().into_owned()
    }

    /// Resolves runtime-level default `(model, effort, orchestrator)` from Canban's
    /// `config.runtimes[backend]` (Layer 3), falling back on real hosts (`allow_system_fs`) to
    /// the pluggable CLI settings adapter (Layer 3.5, e.g. `agy` `settings.json`).
    pub(crate) fn resolve_runtime_defaults(
        &self,
        config: &Config,
        backend_kind: AcpBackendKind,
        profile: Option<&RuntimeConfig>,
    ) -> canban_runtimes::RuntimeDefaults {
        let profile_owned;
        let resolved_prof = match profile {
            Some(p) => Some(p),
            None => {
                profile_owned = config
                    .runtimes
                    .iter()
                    .find(|p| p.id.eq_ignore_ascii_case(backend_kind.as_str()) && !p.is_identity())
                    .cloned();
                profile_owned.as_ref()
            }
        };

        let prof_model = resolved_prof
            .and_then(|p| p.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let prof_effort = resolved_prof
            .and_then(|p| p.effort.as_deref())
            .and_then(normalize_reasoning_effort)
            .map(str::to_owned);
        let prof_orch = resolved_prof.and_then(RuntimeConfig::effective_orchestrator);

        if let Some(ref m) = prof_model {
            if backend_kind == AcpBackendKind::Agy && canban_bots::is_orchestrator_model_id(m) {
                let orchestrator =
                    prof_orch.or_else(|| canban_bots::legacy_agy_orchestrator_preset(m));
                return canban_runtimes::RuntimeDefaults {
                    model: Some(canban_bots::ORCHESTRATOR_MODEL_ID.to_owned()),
                    effort: None,
                    orchestrator,
                };
            }
            return canban_runtimes::RuntimeDefaults {
                model: Some(m.clone()),
                effort: prof_effort,
                orchestrator: None,
            };
        }

        let allow_system_fs =
            self.exec_runner.is_system() && !self.acp_runtime.is_custom_transport();
        if allow_system_fs {
            let mut cli_models: Vec<canban_runtimes::ModelOption> = Vec::new();
            if backend_kind == AcpBackendKind::Agy {
                if let Some(caps) = self.acp_runtime.cached_capabilities(backend_kind.as_str()) {
                    let norm =
                        canban_acp::normalize_capabilities_for_backend(AcpBackendKind::Agy, &caps);
                    cli_models = norm
                        .models
                        .into_iter()
                        .map(|m| canban_runtimes::ModelOption {
                            id: m.id,
                            label: m.name,
                            supported_efforts: Some(m.supported_efforts),
                            default_effort: m.default_effort,
                            effort_labels: m.effort_labels,
                        })
                        .collect();
                }
                let probed = self.probed_agy_models();
                if !probed.is_empty() {
                    cli_models = canban_runtimes::merge_agy_models(&cli_models, &probed);
                }
            }
            let mut cli_defaults = canban_runtimes::read_cli_runtime_defaults(
                map_acp_to_profile_backend(backend_kind),
                None,
                &cli_models,
            );
            if cli_defaults.model.is_some() {
                let cli_is_orch = backend_kind == AcpBackendKind::Agy
                    && cli_defaults
                        .model
                        .as_deref()
                        .is_some_and(canban_bots::is_orchestrator_model_id);
                if !cli_is_orch && let Some(pe) = prof_effort {
                    cli_defaults.effort = Some(pe);
                }
                return cli_defaults;
            }
        }

        canban_runtimes::RuntimeDefaults {
            model: None,
            effort: prof_effort,
            orchestrator: None,
        }
    }

    /// Single backend session configuration resolver unifying Conversation, Bot, Task, Workflow,
    /// Schedule, Channel, and MergeBatch turns onto `canban_bots::resolve_session_config`.
    fn resolve_session_target(
        &self,
        config: &Config,
        thread: &ChatThread,
        bot_opt: Option<&Bot>,
        backend_kind: AcpBackendKind,
        profile: Option<&RuntimeConfig>,
        default_agent: &str,
    ) -> canban_bots::ResolvedSessionConfig {
        let runtime_defaults = self.resolve_runtime_defaults(config, backend_kind, profile);

        let norm_bot_agent = bot_opt.map(|bot| {
            let a = bot.acp_agent.trim();
            let raw = if !a.is_empty() {
                a
            } else {
                let p = bot.profile_id.trim();
                if canban_types::is_legacy_role_id(p) {
                    ""
                } else {
                    p
                }
            };
            if raw.is_empty() {
                default_agent.to_owned()
            } else {
                crate::bots::normalize_acp_agent_from_input(raw, config)
                    .unwrap_or_else(|| raw.to_owned())
            }
        });
        let norm_bot_backend = norm_bot_agent
            .as_deref()
            .and_then(normalize_backend_kind)
            .map(|bk| bk.as_str().to_owned())
            .or(norm_bot_agent);

        let thread_layer = canban_bots::SessionConfigLayer {
            agent: Some(backend_kind.as_str()),
            model: thread
                .acp_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            effort: thread
                .reasoning_effort
                .as_deref()
                .and_then(normalize_reasoning_effort),
            orchestrator: thread.orchestrator.as_ref(),
        };
        let bot_layer = bot_opt.map(|bot| canban_bots::SessionConfigLayer {
            agent: norm_bot_backend.as_deref(),
            model: bot
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            effort: bot
                .reasoning_effort
                .as_deref()
                .and_then(normalize_reasoning_effort),
            orchestrator: bot.orchestrator.as_ref(),
        });
        let runtime_layer = canban_bots::SessionConfigLayer {
            agent: Some(backend_kind.as_str()),
            model: runtime_defaults.model.as_deref(),
            effort: runtime_defaults.effort.as_deref(),
            orchestrator: runtime_defaults.orchestrator.as_ref(),
        };

        canban_bots::resolve_session_config(
            thread_layer,
            bot_layer,
            runtime_layer,
            default_agent,
            backend_kind == AcpBackendKind::Agy,
            canban_bots::HandshakeFallback::default(),
            |_| None,
        )
    }

    /// Spawns or drives a session prompt turn asynchronously on the server's Tokio runtime.
    ///
    /// Returns the created streaming assistant `ChatMessage` ID immediately after persisting
    /// the initial `streaming` row so callers can correlate deltas.
    pub fn spawn_session_turn(self: &Arc<Self>, req: SessionTurnRequest) -> Result<Option<String>> {
        self.spawn_session_turn_with_outbound_target(req, None)
    }

    pub(crate) fn spawn_session_turn_with_outbound_target(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> Result<Option<String>> {
        self.spawn_session_turn_inner(req, None, Vec::new(), outbound_target)
    }

    /// Spawns a session prompt turn asynchronously, optionally registering a [`DelegationWriteback`]
    /// hook and `delegation_chain` so the caller Bot's `Subagent` part is updated when the target
    /// turn finishes and nested delegations cannot form cycles.
    pub(crate) fn spawn_session_turn_with_delegation(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        delegation: Option<DelegationWriteback>,
        delegation_chain: Vec<String>,
    ) -> Result<Option<String>> {
        self.spawn_session_turn_inner(req, delegation, delegation_chain, None)
    }

    pub(crate) fn spawn_prepared_acp_turn(
        self: &Arc<Self>,
        handle: tokio::runtime::Handle,
        req: SessionTurnRequest,
        prepared: PreparedAcpTurn,
        cancel: TurnCancelToken,
        delegation: Option<DelegationWriteback>,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> String {
        self.spawn_prepared_acp_turn_with_hooks(
            handle,
            req,
            prepared,
            cancel,
            InheritedTurnHooks {
                delegation,
                ..Default::default()
            },
            outbound_target,
        )
    }

    pub(crate) fn spawn_prepared_acp_turn_with_hooks(
        self: &Arc<Self>,
        handle: tokio::runtime::Handle,
        req: SessionTurnRequest,
        prepared: PreparedAcpTurn,
        cancel: TurnCancelToken,
        inherited_hooks: InheritedTurnHooks,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> String {
        let canonical_tid = bots::canonical_thread_id(&req.thread_id).to_owned();
        let PreparedAcpTurn {
            assistant_msg,
            acp_session_id,
            backend_kind,
            profile_id,
            cwd,
            bot_opt,
            thread,
            prev_session,
            compacted_ctx,
        } = prepared;
        let assistant_msg_id = assistant_msg.id.clone();
        self.emit_chat_delta(&thread.id, &assistant_msg);
        self.acp_runtime.bind_active_turn_message(
            &canonical_tid,
            &assistant_msg_id,
            req.trigger_message_id.clone(),
            bot_opt.as_ref().map(|b| b.id.clone()),
        );
        if let Some(hook) = inherited_hooks.delegation {
            self.acp_runtime
                .register_delegation_writeback(assistant_msg_id.clone(), hook);
        }
        if let Some(wf_hook) = inherited_hooks.workflow {
            self.acp_runtime
                .register_workflow_hook(assistant_msg_id.clone(), wf_hook);
        } else if let (Some(wf_run_id), Some(wf_step_key)) =
            (req.workflow_run_id.clone(), req.workflow_step_key.clone())
        {
            self.acp_runtime.register_workflow_hook(
                assistant_msg_id.clone(),
                WorkflowTurnHook {
                    workflow_run_id: wf_run_id,
                    workflow_step_key: wf_step_key,
                    visit: req.workflow_visit,
                    card_id: req.card_id.clone(),
                    bot_id: bot_opt
                        .as_ref()
                        .map(|b| b.id.clone())
                        .or_else(|| req.bot_id.clone()),
                    thread_id: thread.id.clone(),
                },
            );
        }
        if let Some(mb_hook) = inherited_hooks.merge_batch {
            self.acp_runtime
                .register_merge_batch_hook(assistant_msg_id.clone(), mb_hook);
        } else if let Some(batch_id) = req.merge_batch_id.clone() {
            self.acp_runtime.register_merge_batch_hook(
                assistant_msg_id.clone(),
                MergeBatchTurnHook { batch_id },
            );
        }
        if let Some(target) = outbound_target {
            self.persist_pending_channel_reply_target(&assistant_msg_id, &target);
            self.channel_runtime
                .lock()
                .unwrap()
                .pending_reply_targets
                .insert(assistant_msg_id.clone(), target);
        }
        let server = Arc::clone(self);
        let active_msg_id_cell = Arc::new(Mutex::new(assistant_msg_id.clone()));
        let guard = ActiveTurnGuard {
            server: Arc::clone(self),
            thread_id: canonical_tid,
            assistant_msg_id: Arc::clone(&active_msg_id_cell),
            acp_session_id: acp_session_id.clone(),
            disarmed: false,
        };
        handle.spawn(async move {
            let mut turn_guard = guard;
            let res = server
                .drive_acp_turn(
                    req,
                    Arc::clone(&active_msg_id_cell),
                    acp_session_id.clone(),
                    backend_kind,
                    profile_id,
                    cwd,
                    bot_opt,
                    thread,
                    prev_session,
                    compacted_ctx,
                    cancel,
                )
                .await;
            match res {
                Ok(()) => {
                    // Injectable DST fault seam: simulate an unexpected task panic right
                    // after `drive_acp_turn` settles cleanly, before `ActiveTurnGuard` is
                    // disarmed, verifying that an armed drop never clobbers a newer turn.
                    if server
                        .check_failpoint("acp.turn.panic_after_cancel_settle")
                        .is_err()
                    {
                        panic!("DST injected panic after ACP turn settle before guard disarm");
                    }
                    // Preserve canonical graceful-shutdown (`self.stopped()`) and simulated
                    // abrupt-crash drop semantics; disarm on clean non-shutdown completion.
                    if !server.stopped() && !server.sim_abrupt_crash.load(Ordering::SeqCst) {
                        turn_guard.disarm();
                        // Injectable DST scheduling seam: keep the task alive briefly after
                        // disarming so a back-to-back `chat.send` can start on the reused
                        // session before `turn_guard` drops.
                        if server
                            .check_failpoint("acp.turn.delay_after_disarm")
                            .is_err()
                        {
                            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        }
                    }
                }
                Err(err) => {
                    let cur_msg_id = active_msg_id_cell
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    server.mark_acp_turn_failed(&cur_msg_id, &acp_session_id, &err.to_string());
                }
            }
        });
        assistant_msg_id
    }

    fn spawn_session_turn_inner(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        delegation: Option<DelegationWriteback>,
        delegation_chain: Vec<String>,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> Result<Option<String>> {
        let handle = self.runtime_handle.lock().unwrap().clone();
        let Some(handle) = handle else {
            return Ok(None);
        };
        let canonical_tid = bots::canonical_thread_id(&req.thread_id).to_owned();
        let thread_lock = self.acp_runtime.thread_lock(&canonical_tid);
        let _thread_guard = thread_lock.lock().unwrap();
        let cancel = self.acp_runtime.try_acquire_active_turn(
            &canonical_tid,
            req.bot_id
                .as_deref()
                .map(|b| bots::canonical_bot_id(b).to_owned()),
            delegation_chain,
            req.workflow_run_id.clone(),
            req.workflow_step_key.clone(),
            req.card_id.clone(),
        )?;
        struct SlotReleaseGuard<'a> {
            server: &'a AppServer,
            thread_id: String,
            armed: bool,
        }
        impl Drop for SlotReleaseGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.server
                        .acp_runtime
                        .release_active_turn(&self.thread_id, "");
                }
            }
        }
        let mut slot_guard = SlotReleaseGuard {
            server: self,
            thread_id: canonical_tid.clone(),
            armed: true,
        };
        let prepared = self.prepare_acp_turn(&req)?;
        slot_guard.armed = false;
        let assistant_msg_id = self.spawn_prepared_acp_turn(
            handle,
            req,
            prepared,
            cancel,
            delegation,
            outbound_target,
        );
        Ok(Some(assistant_msg_id))
    }

    /// Runs a session prompt turn to completion directly on the caller's async task (useful in DST
    /// and deterministic in-process verification).
    pub async fn run_session_turn(
        self: &Arc<Self>,
        req: SessionTurnRequest,
    ) -> Result<ChatMessage> {
        let canonical_tid = bots::canonical_thread_id(&req.thread_id).to_owned();
        let (
            assistant_msg_id,
            acp_session_id,
            backend_kind,
            profile_id,
            cwd,
            bot_opt,
            thread,
            prev_session,
            compacted_ctx,
            cancel,
            mut turn_guard,
        ) = {
            let thread_lock = self.acp_runtime.thread_lock(&canonical_tid);
            let _thread_guard = thread_lock.lock().unwrap();
            let cancel = self.acp_runtime.try_acquire_active_turn(
                &canonical_tid,
                req.bot_id
                    .as_deref()
                    .map(|b| bots::canonical_bot_id(b).to_owned()),
                Vec::new(),
                req.workflow_run_id.clone(),
                req.workflow_step_key.clone(),
                req.card_id.clone(),
            )?;
            struct SlotReleaseGuard<'a> {
                server: &'a AppServer,
                thread_id: String,
                armed: bool,
            }
            impl Drop for SlotReleaseGuard<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        self.server
                            .acp_runtime
                            .release_active_turn(&self.thread_id, "");
                    }
                }
            }
            let mut slot_guard = SlotReleaseGuard {
                server: self,
                thread_id: canonical_tid.clone(),
                armed: true,
            };
            let prepared = self.prepare_acp_turn(&req)?;
            slot_guard.armed = false;
            let PreparedAcpTurn {
                assistant_msg,
                acp_session_id,
                backend_kind,
                profile_id,
                cwd,
                bot_opt,
                thread,
                prev_session,
                compacted_ctx,
            } = prepared;
            let assistant_msg_id = assistant_msg.id.clone();
            self.emit_chat_delta(&thread.id, &assistant_msg);
            self.acp_runtime.bind_active_turn_message(
                &canonical_tid,
                &assistant_msg_id,
                req.trigger_message_id.clone(),
                bot_opt.as_ref().map(|b| b.id.clone()),
            );
            if let (Some(wf_run_id), Some(wf_step_key)) =
                (req.workflow_run_id.clone(), req.workflow_step_key.clone())
            {
                self.acp_runtime.register_workflow_hook(
                    assistant_msg_id.clone(),
                    WorkflowTurnHook {
                        workflow_run_id: wf_run_id,
                        workflow_step_key: wf_step_key,
                        visit: req.workflow_visit,
                        card_id: req.card_id.clone(),
                        bot_id: bot_opt
                            .as_ref()
                            .map(|b| b.id.clone())
                            .or_else(|| req.bot_id.clone()),
                        thread_id: thread.id.clone(),
                    },
                );
            }
            if let Some(batch_id) = req.merge_batch_id.clone() {
                self.acp_runtime.register_merge_batch_hook(
                    assistant_msg_id.clone(),
                    MergeBatchTurnHook { batch_id },
                );
            }
            let active_msg_id_cell = Arc::new(Mutex::new(assistant_msg_id.clone()));
            let turn_guard = ActiveTurnGuard {
                server: Arc::clone(self),
                thread_id: canonical_tid,
                assistant_msg_id: Arc::clone(&active_msg_id_cell),
                acp_session_id: acp_session_id.clone(),
                disarmed: false,
            };
            (
                active_msg_id_cell,
                acp_session_id,
                backend_kind,
                profile_id,
                cwd,
                bot_opt,
                thread,
                prev_session,
                compacted_ctx,
                cancel,
                turn_guard,
            )
        };
        if let Err(err) = self
            .drive_acp_turn(
                req,
                Arc::clone(&assistant_msg_id),
                acp_session_id.clone(),
                backend_kind,
                profile_id,
                cwd,
                bot_opt,
                thread,
                prev_session,
                compacted_ctx,
                cancel,
            )
            .await
        {
            let cur_msg_id = assistant_msg_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.mark_acp_turn_failed(&cur_msg_id, &acp_session_id, &err.to_string());
            return Err(err);
        }
        if !self.stopped() && !self.sim_abrupt_crash.load(Ordering::SeqCst) {
            turn_guard.disarm();
        }
        let final_msg_id = assistant_msg_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let store = self.store.lock().unwrap();
        store
            .db()
            .get_chat_message(&final_msg_id)?
            .context("assistant chat message missing after agent turn")
    }

    pub(crate) fn ensure_card_worktree_for_thread(
        &self,
        canonical_tid: &str,
        cwd_override: Option<&str>,
    ) {
        if cwd_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let card_id_for_worktree = canonical_tid
                .strip_prefix("thread:card:")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let store = self.store.lock().unwrap();
                    store
                        .db()
                        .get_chat_thread(canonical_tid)
                        .ok()
                        .flatten()
                        .and_then(|th| match th.owner {
                            canban_bots::ThreadOwner::Resource(r) if r.kind == "card" => Some(r.id),
                            _ => None,
                        })
                });
            if let Some(card_id) = card_id_for_worktree {
                let _ = self.ensure_card_worktree(&card_id, None);
            }
        }
    }

    fn prepare_acp_turn(&self, req: &SessionTurnRequest) -> Result<PreparedAcpTurn> {
        let config = self.config();
        let now_ms = self.now_ms();
        let canonical_tid = bots::canonical_thread_id(&req.thread_id);
        self.flush_buffered_idle_events_before_turn(canonical_tid);
        self.ensure_card_worktree_for_thread(canonical_tid, req.cwd.as_deref());
        let mut store = self.store.lock().unwrap();
        store.write_topic("chat", |db| {
            self.prepare_acp_turn_in_tx(db, &config, now_ms, req)
        })
    }

    pub(crate) fn prepare_acp_turn_in_tx(
        &self,
        db: Db<'_>,
        config: &Config,
        now_ms: u64,
        req: &SessionTurnRequest,
    ) -> Result<PreparedAcpTurn> {
        let canonical_tid = bots::canonical_thread_id(&req.thread_id);
        let thread = db
            .get_chat_thread(canonical_tid)?
            .with_context(|| format!("Chat thread not found: {}", req.thread_id))?;
        let default_acp_agent = bots::resolve_default_acp_agent(config, self.exec_runner.as_ref());
        let raw_req_profile = req
            .profile_id
            .as_deref()
            .map(str::trim)
            .map(|s| s.trim_start_matches('@'))
            .filter(|s| !s.is_empty());
        // If `req.profile_id` matches a user-created Bot, honor that Bot first (even if its slug
        // happens to match a legacy role alias). Otherwise, treat legacy role aliases
        // (`developer`/`reviewer`/`planner`/`merger`) as no explicit override.
        let profile_bot_match = if req.bot_id.is_none()
            && let Some(candidate) = raw_req_profile
        {
            let cbid = bots::canonical_bot_id(candidate);
            db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?)
        } else {
            None
        };
        let req_profile_id = raw_req_profile
            .filter(|rp| profile_bot_match.is_some() || !canban_types::is_legacy_role_id(rp));
        let role_free_runtime = req.bot_id.is_none() && req_profile_id.is_some();
        let (bot_opt, matched_via_role_alias) = if let Some(found) = profile_bot_match {
            (Some(found), true)
        } else if role_free_runtime {
            (None, false)
        } else if let Some(bid) = req.bot_id.as_deref().or(thread.bot_id.as_deref()) {
            let cbid = bots::canonical_bot_id(bid);
            let found = db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?);
            (found, false)
        } else {
            (None, false)
        };
        if let Some(ref bot) = bot_opt {
            anyhow::ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
        }
        let req_matches_bot_alias = bot_opt
            .as_ref()
            .is_some_and(|b| req_profile_id.is_some_and(|rp| rp == b.id || rp == b.slug));
        let thread_acp_agent = thread
            .acp_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s));
        let bot_agent = || {
            bot_opt
                .as_ref()
                .map(|b| {
                    let agent = b.acp_agent.trim();
                    if !agent.is_empty() {
                        agent
                    } else {
                        b.profile_id.trim()
                    }
                })
                .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
        };
        let resolved_profile_id =
            if matched_via_role_alias || req_matches_bot_alias || req_profile_id.is_none() {
                thread_acp_agent
                    .or_else(bot_agent)
                    .or(req_profile_id.filter(|rp| !canban_types::is_legacy_role_id(rp)))
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_acp_agent.clone())
            } else {
                req_profile_id
                    .or(thread_acp_agent)
                    .or_else(bot_agent)
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_acp_agent.clone())
            };
        let profile = self.resolve_acp_runtime(config, &resolved_profile_id)?;
        let backend_kind = canban_runtimes::acp_backend_for_runtime(&profile)
            .map(map_profile_backend)
            .with_context(|| {
                format!(
                    "Runtime '{}' is not backed by a supported agent backend",
                    profile.id
                )
            })?;
        let cwd = self.resolve_thread_cwd(db, &thread, req.cwd.as_deref());
        let prev_session = db.latest_acp_session_for_thread(&thread.id)?;

        let role_instruction = bot_opt
            .as_ref()
            .map(|b| b.role_instruction.clone())
            .unwrap_or_default();
        let memory = match bot_opt.as_ref() {
            Some(b) => db.get_bot_memory(&b.id)?,
            None => None,
        };
        let recent_messages = db.list_recent_chat_messages(&thread.id, 20)?;
        let prev_turn_bot_id: Option<String> = recent_messages
            .iter()
            .rev()
            .find(|m| matches!(m.sender_kind, ChatSenderKind::Bot | ChatSenderKind::Agent))
            .and_then(|m| (m.sender_kind == ChatSenderKind::Bot).then(|| m.sender_id.clone()));
        let current_bot_id = bot_opt.as_ref().map(|b| b.id.clone());
        let same_bot_as_prev = prev_turn_bot_id == current_bot_id
            || (prev_turn_bot_id.is_none() && current_bot_id == thread.bot_id);
        let can_resume_prev = !req.force_new_context
            && same_bot_as_prev
            && prev_session.as_ref().is_some_and(|prev| {
                prev.profile_id == profile.id
                    && prev.backend_kind == backend_kind.as_str()
                    && prev.cwd == cwd
            });
        let summary_messages = if req.force_new_context {
            Vec::new()
        } else {
            let mut filtered: Vec<ChatMessage> =
                if let Some(trigger_id) = req.trigger_message_id.as_deref() {
                    recent_messages
                        .into_iter()
                        .filter(|m| m.id != trigger_id)
                        .collect()
                } else {
                    recent_messages
                };
            if req.trigger_message_id.is_none() {
                let prompt_trimmed = req.prompt_text.trim();
                if !prompt_trimmed.is_empty()
                    && filtered.last().is_some_and(|m| {
                        m.sender_kind == ChatSenderKind::User
                            && m.preview_text(4000).as_deref().map(str::trim)
                                == Some(prompt_trimmed)
                    })
                {
                    filtered.pop();
                }
            }
            filtered
        };
        let mut compacted = ContextCompactionBuilder::new(role_instruction)
            .with_memory(memory)
            .with_recent_messages(summary_messages)
            .build();
        if req.card_id.is_none()
            && req.workflow_run_id.is_none()
            && req.cwd.is_none()
            && (matches!(thread.owner, canban_bots::ThreadOwner::Bot { .. })
                || thread.id.starts_with("thread:bot:"))
        {
            let bot_workspace_guidance = format!(
                "Workspace Policy:\n\
                 - Your working directory is your dedicated bot directory (`{cwd}`), not a project repository worktree.\n\
                 - Never edit project repository files directly from this Bot thread. Any project repository code change MUST be performed by creating a task via `canban_dispatch_card`: start it in `develop` for automated workflow delivery, or keep it in `backlog` for interactive work in its isolated worktree.\n\
                 - When speaking to the user, refer to work items as tasks (not \"cards\")."
            );
            if !compacted.is_empty() {
                compacted.push_str("\n\n");
            }
            compacted.push_str(&bot_workspace_guidance);
        }
        if let Some(extra) = req.extra_system_prompt.as_deref().map(str::trim)
            && !extra.is_empty()
        {
            if !compacted.is_empty() {
                compacted.push_str("\n\n");
            }
            compacted.push_str(extra);
        }

        let generation = if req.force_new_context {
            prev_session
                .as_ref()
                .map_or(1, |s| s.generation.saturating_add(1))
        } else {
            prev_session.as_ref().map_or(1, |s| s.generation)
        };

        let (has_warm_session_for_prev, has_idle_warm_session_for_prev) =
            prev_session.as_ref().map_or((false, false), |prev| {
                self.acp_runtime
                    .live_sessions
                    .lock()
                    .unwrap()
                    .get(&thread.id)
                    .map_or((false, false), |live| {
                        let same_live = live.acp_session_id == prev.id
                            && !live.phase.is_invalidated()
                            && !live.phase.is_dead()
                            && live.closed_reason.is_none();
                        (same_live, same_live && !live.phase.has_active_turn())
                    })
            });
        let acp_session_id = if can_resume_prev
            && let Some(prev) = prev_session.as_ref()
            && (prev.state == AcpSessionState::Idle
                || (prev.state == AcpSessionState::Interrupted && has_warm_session_for_prev)
                || has_idle_warm_session_for_prev)
        {
            prev.id.clone()
        } else {
            format!("acp-{}", self.next_id())
        };

        let max_agents = config.scheduler.max_agents;
        if max_agents > 0 {
            let admission = db.admission_snapshot()?;
            let active = canban_scheduler::active_count_at(&admission, now_ms);
            let already_active_same_id = admission
                .acp_sessions
                .iter()
                .any(|s| s.id == acp_session_id && s.state.is_active());
            let reserved_by_this_batch = req.merge_batch_id.as_deref().is_some_and(|bid| {
                admission.merge_batches.iter().any(|b| {
                    b.id == bid
                        && matches!(
                            b.state.as_str(),
                            "starting" | "unknown" | "running" | "working"
                        )
                        && !b.thread_id.as_deref().is_some_and(|tid| {
                            admission
                                .acp_sessions
                                .iter()
                                .any(|s| s.thread_id == tid && s.state.is_active())
                        })
                })
            });
            let effective_active = if reserved_by_this_batch {
                active.saturating_sub(1)
            } else {
                active
            };
            if !already_active_same_id && effective_active >= max_agents {
                anyhow::bail!(
                    "Agent concurrency budget reached ({effective_active}/{max_agents}); wait for an active run to finish"
                );
            }
        }

        let session_rec = AcpSessionRecord {
            id: acp_session_id.clone(),
            thread_id: thread.id.clone(),
            profile_id: profile.id.clone(),
            backend_kind: backend_kind.as_str().to_owned(),
            provider_session_id: if can_resume_prev {
                prev_session
                    .as_ref()
                    .and_then(|s| s.provider_session_id.clone())
            } else {
                None
            },
            cwd: cwd.clone(),
            state: AcpSessionState::Starting,
            owner: thread.owner.clone(),
            generation,
            last_error: None,
            created_at: prev_session
                .as_ref()
                .filter(|p| p.id == acp_session_id)
                .map_or(now_ms, |p| p.created_at),
            updated_at: now_ms,
        };
        db.save_acp_session(&session_rec)?;
        let resumable_prev_session = if can_resume_prev { prev_session } else { None };

        let (sender_kind, sender_id, msg_profile_id) = match bot_opt.as_ref() {
            Some(bot) => (ChatSenderKind::Bot, bot.id.clone(), None),
            None => (
                ChatSenderKind::Agent,
                "task_agent".to_owned(),
                Some(profile.id.clone()),
            ),
        };
        let assistant_msg = ChatMessage {
            id: format!("msg-{}", self.next_id()),
            thread_id: thread.id.clone(),
            sequence: 0,
            client_request_key: None,
            sender_kind,
            sender_id,
            profile_id: msg_profile_id,
            external_sender: None,
            parts: Vec::new(),
            status: ChatMessageStatus::Streaming,
            created_at: now_ms,
            updated_at: now_ms,
        };
        let (inserted, _) = db.append_chat_message(&assistant_msg)?;
        // Bind `(assistant_msg_id, trigger_message_id)` while still holding `store.lock()`
        // (strict lock order `store -> active_turns`) so zero unlocked race window exists
        // between committing `U2`/`A2` and an idle pump update seeing the queued turn.
        self.acp_runtime.bind_active_turn_message(
            canonical_tid,
            &inserted.id,
            req.trigger_message_id.clone(),
            bot_opt.as_ref().map(|b| b.id.clone()),
        );
        Ok(PreparedAcpTurn {
            assistant_msg: inserted,
            acp_session_id,
            backend_kind,
            profile_id: profile.id,
            cwd,
            bot_opt,
            thread,
            prev_session: resumable_prev_session,
            compacted_ctx: compacted,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_acp_turn(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        active_msg_id_cell: Arc<Mutex<String>>,
        acp_session_id: String,
        backend_kind: AcpBackendKind,
        profile_id: String,
        cwd: String,
        bot_opt: Option<Bot>,
        thread: ChatThread,
        prev_session: Option<AcpSessionRecord>,
        compacted_ctx: String,
        cancel: TurnCancelToken,
    ) -> Result<()> {
        let assistant_msg_id = active_msg_id_cell
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.check_failpoint("acp.turn.before_connect")?;
        if cancel.is_cancelled() {
            return Ok(());
        }

        // Cleans up a turn cancelled before reaching `session_prompt`.
        // - During warm reuse (`PreparingTurn`), transitions via `PrepareCancelled` so the warm
        //   child process stays alive and parked for immediate steer reuse (zero respawn!).
        // - During cold spawn (`Connecting` before `live_sessions` insertion), revokes ONLY the
        //   uninserted `live_process_id` token without touching any other process.
        let cleanup_on_cancel = |local_uninserted_proc_id: Option<&str>,
                                 pump_attached_to_this_turn: Option<
            &tokio::sync::mpsc::UnboundedSender<AcpPumpCmd>,
        >| {
            let (effects, dead_session, maybe_backend, cancel_settle_tx, live_pump_tx) = {
                let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                if let Some(live) = live_map.get_mut(&thread.id)
                    && (live
                        .active_msg_id_cell
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c, &active_msg_id_cell))
                        || live.phase.active_msg_id() == Some(assistant_msg_id.as_str()))
                {
                    let bk = live.backend_kind;
                    let ptx = live.pump_cmd_tx.clone();
                    let effs = live.phase.transition(AgentEvent::PrepareCancelled);
                    live.suppress_unsolicited_idle = true;
                    live.active_msg_id_cell = None;
                    let settle_tx = live.cancelling.take();
                    if live.phase.is_dead() {
                        let old = live_map.remove(&thread.id);
                        (effs, old, Some(bk), settle_tx, None)
                    } else {
                        (effs, None, Some(bk), settle_tx, Some(ptx))
                    }
                } else {
                    (Vec::new(), None, None, None, None)
                }
            };
            let resume_idle = effects
                .iter()
                .any(|e| matches!(e, AgentEffect::ResumeIdleOutput));
            let keep_parked = effects
                .iter()
                .any(|e| matches!(e, AgentEffect::PauseIdleOutputForSteer));
            if dead_session.is_none() {
                if resume_idle {
                    if let Some(tx) = live_pump_tx.as_ref().or(pump_attached_to_this_turn) {
                        let _ = tx.send(AcpPumpCmd::ResumeIdle {
                            suppress_unsolicited: true,
                        });
                    }
                } else if keep_parked && let Some(tx) = pump_attached_to_this_turn {
                    // Return pump to `PumpMode::Parked` so no idle async message can slip in.
                    let (flush_tx, _flush_rx) = tokio::sync::oneshot::channel();
                    let _ = tx.send(AcpPumpCmd::FlushAndPark {
                        existing_async_msg: None,
                        ack_tx: flush_tx,
                    });
                }
            }
            if let Some(mut old) = dead_session {
                self.execute_agent_effects(&thread.id, old.backend_kind, Some(&mut old), effects);
            } else if let Some(bk) = maybe_backend {
                self.execute_agent_effects(&thread.id, bk, None, effects);
            } else if let Some(proc_id) = local_uninserted_proc_id {
                self.mcp_registry.revoke_session(proc_id);
            }
            if let Some(tx) = cancel_settle_tx {
                let _ = tx.send(true);
            }
        };

        let now_ms = self.now_ms();

        let turn_bot_id = bot_opt.as_ref().map(|b| b.id.clone());
        let cfg = self.config();
        let default_agent = self.default_acp_agent();
        let profile_for_defaults = self.resolve_acp_runtime(&cfg, &profile_id).ok();
        let resolved_session = self.resolve_session_target(
            &cfg,
            &thread,
            bot_opt.as_ref(),
            backend_kind,
            profile_for_defaults.as_ref(),
            &default_agent,
        );
        let raw_desired_model = resolved_session.configured_model;
        let raw_desired_effort = resolved_session.configured_effort;
        let effective_orchestrator = resolved_session.effective_orchestrator;
        let cached_caps = self.acp_runtime.cached_capabilities(backend_kind.as_str());
        let cached_available_models = cached_caps
            .as_ref()
            .map(|c| c.models.clone())
            .unwrap_or_default();
        let cached_available_modes = cached_caps.map(|c| c.modes).unwrap_or_default();
        let desired_effort = clamp_desired_effort(
            backend_kind,
            raw_desired_model.as_deref(),
            raw_desired_effort.clone(),
            &cached_available_models,
        );
        let desired_model = resolve_effective_wire_model_id(
            backend_kind,
            raw_desired_model.as_deref(),
            desired_effort.as_deref(),
            &cached_available_models,
        );
        let desired_mode_res = resolve_effective_mode(
            backend_kind,
            bot_opt.as_ref(),
            req.source_trust,
            &cached_available_modes,
        );
        if let Some(ref warn) = desired_mode_res.warning {
            eprintln!(
                "Canban agent mode warning (thread={}, backend={}): {warn}",
                thread.id,
                backend_kind.as_str()
            );
        }
        let desired_mode = desired_mode_res.mode_id;

        // 1. Warm reuse -> 2. session/load -> 3. fallback session/new
        // Warm reuse requires an exact match on `source_trust` and `bot_id` (in addition to
        // backend, profile, cwd, and Agy orchestrator config) so a `TrustedOwner` MCP token or
        // another Bot's memory/instructions/policy can never leak across turns. If only `model`,
        // `mode`, or `reasoning_effort` changed on a warm session, attempt live switching via
        // `session/set_model` / `session/set_mode` / `set_reasoning_effort`; if unsupported,
        // evict and rotate cleanly on this turn.
        let matches_live_config = |existing: &LiveAcpSession| {
            existing.closed_reason.is_none()
                && existing.backend_kind == backend_kind
                && existing.profile_id == profile_id
                && existing.bot_id == turn_bot_id
                && existing.cwd == cwd
                && existing.source_trust == req.source_trust
                && (backend_kind != AcpBackendKind::Agy
                    || existing.active_orchestrator == effective_orchestrator)
        };
        let warm_candidate = if !req.force_new_context {
            // If the warm session for this thread is currently settling a `session/cancel`
            // from `chat.cancel` or `chat.steer` AND still matches this turn's engine/orchestrator
            // config, await its settlement with a bounded deterministic timeout so the next turn
            // serializes cleanly onto the exact same warm ACP process without a cold respawn or
            // dual-process race. When the cancelling session no longer matches (e.g. engine or
            // Agy orchestrator switched), skip waiting and evict it lazily below.
            let pending_cancel_rx = {
                let live = self.acp_runtime.live_sessions.lock().unwrap();
                live.get(&thread.id).and_then(|existing| {
                    if existing.phase.is_cancelling()
                        && !existing.phase.is_invalidated()
                        && matches_live_config(existing)
                    {
                        existing.cancelling.as_ref().map(|tx| {
                            (
                                tx.subscribe(),
                                existing.phase.active_msg_id().map(str::to_owned),
                            )
                        })
                    } else {
                        None
                    }
                })
            };
            if let Some((mut cancel_rx, cancelling_msg_id)) = pending_cancel_rx {
                let settle_wait = async {
                    let _ = cancel_rx.wait_for(|&settled| settled).await;
                };
                let settled_in_time = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(());
                    }
                    res = tokio::time::timeout(
                        std::time::Duration::from_millis(WARM_CANCEL_SETTLE_TIMEOUT_MS),
                        settle_wait,
                    ) => res.is_ok(),
                };
                if !settled_in_time {
                    // Hung cancel: transition via `CancelSettleTimeout`, evict the unresponsive
                    // warm session, reap its child process, revoke its process-scoped MCP token,
                    // and fall back to cold-spawn + `session/load`.
                    let evicted = {
                        let mut live = self.acp_runtime.live_sessions.lock().unwrap();
                        if live.get(&thread.id).is_some_and(|e| {
                            e.phase.is_cancelling()
                                && e.phase.active_msg_id().map(str::to_owned) == cancelling_msg_id
                        }) {
                            live.remove(&thread.id)
                        } else {
                            None
                        }
                    };
                    if let Some(mut old) = evicted {
                        let effects = old.phase.transition(AgentEvent::CancelSettleTimeout);
                        self.execute_agent_effects(
                            &thread.id,
                            old.backend_kind,
                            Some(&mut old),
                            effects,
                        );
                    }
                }
            }

            let mut live = self.acp_runtime.live_sessions.lock().unwrap();
            if cancel.is_cancelled() {
                return Ok(());
            }
            let can_reuse = live.get(&thread.id).is_some_and(|existing| {
                existing.phase.can_reuse_warm() && matches_live_config(existing)
            });
            if can_reuse {
                let existing = live.get_mut(&thread.id).unwrap();
                let prev_async_msg = existing.phase.async_msg_id().map(str::to_owned);
                let _ = existing.phase.transition(AgentEvent::BeginPrepareTurn {
                    session_id: acp_session_id.clone(),
                    active_msg_id: assistant_msg_id.clone(),
                });
                existing.acp_session_id = acp_session_id.clone();
                existing.cancelling = None;
                existing.aborted.store(false, Ordering::SeqCst);
                existing.native_steer_tail = None;
                existing.active_msg_id_cell = Some(Arc::clone(&active_msg_id_cell));
                Some((
                    existing.session.clone(),
                    existing.provider_session_id.clone(),
                    existing.acp_session_id.clone(),
                    existing.live_process_id.clone(),
                    existing.generation,
                    existing.active_model.clone(),
                    existing.active_mode.clone(),
                    existing.active_reasoning_effort.clone(),
                    Arc::clone(&existing.abort_turn),
                    Arc::clone(&existing.aborted),
                    existing.pump_cmd_tx.clone(),
                    prev_async_msg,
                ))
            } else {
                let displaced = if live.get(&thread.id).is_some_and(|e| {
                    !e.phase.has_active_turn()
                        || (e.phase.is_cancelling()
                            && (e.phase.is_invalidated() || !matches_live_config(e)))
                }) {
                    live.remove(&thread.id)
                } else {
                    None
                };
                drop(live);
                if let Some(old) = displaced {
                    let mark_closed = old.acp_session_id != acp_session_id;
                    self.cleanup_evicted_live_session(old, mark_closed);
                }
                None
            }
        } else {
            // Drop any stale warm session on explicit New Context.
            self.evict_live_session(&thread.id);
            None
        };

        let mut force_fresh_session = req.force_new_context;
        let warm_reused = if let Some((
            sess,
            provider_id,
            existing_id,
            _existing_proc_id,
            session_gen,
            prev_model,
            prev_mode,
            prev_effort,
            abort_turn,
            aborted,
            pump_cmd_tx,
            prev_async_msg,
        )) = warm_candidate
        {
            // Flush buffered Idle events into any open async wakeup message AND park the pump in
            // `PumpMode::Parked` so zero Idle updates or permissions can interleave while we
            // finalize `async_msg_id`, perform live model/mode switches, and `AttachTurn`.
            let (flush_tx, flush_rx) = tokio::sync::oneshot::channel();
            let (mut warm_alive, flushed_async_msg) = if pump_cmd_tx
                .send(AcpPumpCmd::FlushAndPark {
                    existing_async_msg: prev_async_msg.clone(),
                    ack_tx: flush_tx,
                })
                .is_ok()
            {
                let res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        cleanup_on_cancel(None, None);
                        return Ok(());
                    }
                    r = flush_rx => r,
                };
                match res {
                    Ok((alive, mid)) => (alive, mid),
                    Err(_) => (false, prev_async_msg),
                }
            } else {
                (false, prev_async_msg)
            };
            if cancel.is_cancelled() {
                cleanup_on_cancel(None, None);
                return Ok(());
            }

            // Finalize any open (or freshly flushed) async wakeup message BEFORE switching into
            // the new turn.
            if let Some(async_mid) = flushed_async_msg {
                let (msg_status, err_opt) = if warm_alive {
                    (ChatMessageStatus::Completed, None)
                } else {
                    (
                        ChatMessageStatus::Failed,
                        Some("Agent session closed before next turn".to_owned()),
                    )
                };
                self.finalize_async_acp_message(
                    &async_mid,
                    &thread.id,
                    &existing_id,
                    backend_kind,
                    msg_status,
                    None,
                    err_opt,
                );
            }

            if !warm_alive {
                let removed = {
                    let mut live = self.acp_runtime.live_sessions.lock().unwrap();
                    if live
                        .get(&thread.id)
                        .is_some_and(|e| e.acp_session_id == existing_id)
                    {
                        live.remove(&thread.id)
                    } else {
                        None
                    }
                };
                if let Some(old) = removed {
                    let mark_closed = old.acp_session_id != acp_session_id;
                    self.cleanup_evicted_live_session(old, mark_closed);
                }
                None
            } else {
                let mut live_switch_ok = true;
                if desired_model != prev_model {
                    match desired_model {
                        Some(ref model_id) => {
                            let res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    cleanup_on_cancel(None, None);
                                    return Ok(());
                                }
                                r = sess.session_set_model(AcpSessionSetModelParams {
                                    session_id: provider_id.clone(),
                                    model_id: model_id.clone(),
                                }) => r,
                            };
                            if cancel.is_cancelled() {
                                cleanup_on_cancel(None, None);
                                return Ok(());
                            }
                            if res.is_err() {
                                live_switch_ok = false;
                            }
                        }
                        None => {
                            // Clearing model back to provider default requires session rotation.
                            live_switch_ok = false;
                        }
                    }
                }
                if live_switch_ok && desired_mode != prev_mode {
                    match desired_mode {
                        Some(ref mode_id) => {
                            let res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    cleanup_on_cancel(None, None);
                                    return Ok(());
                                }
                                r = sess.session_set_mode(AcpSessionSetModeParams {
                                    session_id: provider_id.clone(),
                                    mode_id: mode_id.clone(),
                                }) => r,
                            };
                            if cancel.is_cancelled() {
                                cleanup_on_cancel(None, None);
                                return Ok(());
                            }
                            if let Err(err) = res {
                                if !is_acp_method_not_found(&err) {
                                    eprintln!(
                                        "Canban agent session/set_mode warning (thread={}, backend={}, mode_id={mode_id}): {err:#}; rotating session",
                                        thread.id,
                                        backend_kind.as_str()
                                    );
                                }
                                live_switch_ok = false;
                            }
                        }
                        None => {
                            // Clearing mode back to provider default requires session rotation.
                            live_switch_ok = false;
                        }
                    }
                }
                if live_switch_ok && desired_effort != prev_effort {
                    let res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            cleanup_on_cancel(None, None);
                            return Ok(());
                        }
                        r = sess.set_reasoning_effort(desired_effort.clone()) => r,
                    };
                    if cancel.is_cancelled() {
                        cleanup_on_cancel(None, None);
                        return Ok(());
                    }
                    if res.is_err() {
                        live_switch_ok = false;
                    }
                }
                let mut turn_closed_rx = None;
                if live_switch_ok {
                    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
                    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                    let attached = pump_cmd_tx
                        .send(AcpPumpCmd::AttachTurn {
                            state: Box::new(ActiveTurnPumpState {
                                assistant_msg_id: Arc::clone(&active_msg_id_cell),
                                acp_session_id: acp_session_id.clone(),
                                bot_id: turn_bot_id.clone(),
                                source_trust: req.source_trust,
                                thread: thread.clone(),
                                cancel: cancel.clone(),
                                closed_tx: Some(closed_tx),
                                pending_steer_rotate: false,
                            }),
                            ack_tx,
                        })
                        .is_ok();
                    if attached {
                        let ack_res = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                cleanup_on_cancel(None, Some(&pump_cmd_tx));
                                return Ok(());
                            }
                            r = ack_rx => r,
                        };
                        if ack_res.is_ok() {
                            turn_closed_rx = Some(closed_rx);
                        } else {
                            warm_alive = false;
                        }
                    } else {
                        warm_alive = false;
                    }
                }
                if live_switch_ok
                    && warm_alive
                    && let Some(closed_rx) = turn_closed_rx
                {
                    let mut live = self.acp_runtime.live_sessions.lock().unwrap();
                    if cancel.is_cancelled() {
                        drop(live);
                        cleanup_on_cancel(None, Some(&pump_cmd_tx));
                        return Ok(());
                    }
                    if let Some(existing) = live.get_mut(&thread.id) {
                        existing.suppress_unsolicited_idle = false;
                        existing.active_model = desired_model.clone();
                        existing.active_mode = desired_mode.clone();
                        existing.active_reasoning_effort = desired_effort.clone();
                    }
                    Some((
                        sess,
                        provider_id,
                        existing_id,
                        session_gen,
                        abort_turn,
                        aborted,
                        pump_cmd_tx,
                        closed_rx,
                    ))
                } else {
                    let removed = {
                        let mut live = self.acp_runtime.live_sessions.lock().unwrap();
                        if live
                            .get(&thread.id)
                            .is_some_and(|e| e.acp_session_id == existing_id)
                        {
                            live.remove(&thread.id)
                        } else {
                            None
                        }
                    };
                    if let Some(old) = removed {
                        let mark_closed = old.acp_session_id != acp_session_id;
                        self.cleanup_evicted_live_session(old, mark_closed);
                    }
                    if !live_switch_ok {
                        force_fresh_session = true;
                    }
                    None
                }
            }
        } else {
            None
        };

        let (
            session,
            provider_session_id,
            started_fresh,
            turn_abort_notify,
            turn_aborted,
            pump_cmd_tx,
            mut turn_closed_rx,
        ) = if let Some((
            sess,
            provider_id,
            _existing_id,
            _gen,
            abort_turn,
            aborted,
            pump_cmd_tx,
            closed_rx,
        )) = warm_reused
        {
            (
                sess,
                provider_id,
                false,
                abort_turn,
                aborted,
                pump_cmd_tx,
                closed_rx,
            )
        } else {
            let enabled_toolsets = bot_opt
                .as_ref()
                .map(|b| b.enabled_toolsets.clone())
                .unwrap_or_else(|| {
                    canban_bots::DEFAULT_PROJECT_TOOLSETS
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect()
                });
            let actor_kind = match &thread.owner {
                canban_bots::ThreadOwner::Bot { .. } => McpActorKind::Bot,
                canban_bots::ThreadOwner::Resource(r) if r.kind == "conversation" => {
                    McpActorKind::Bot
                }
                canban_bots::ThreadOwner::Resource(r) if r.kind == "card" => {
                    McpActorKind::CardAgent
                }
                canban_bots::ThreadOwner::Resource(_) => McpActorKind::WorkflowAgent,
            };
            let resource_ref = match &thread.owner {
                canban_bots::ThreadOwner::Bot { .. } => None,
                canban_bots::ThreadOwner::Resource(r) => Some(map_resource_ref_to_mcp(r)),
            };
            let claims = McpTokenClaims {
                actor_kind,
                bot_id: bot_opt.as_ref().map(|b| b.id.clone()),
                scope_id: thread.scope_id.clone(),
                resource_ref,
                source_trust: map_source_trust_to_mcp(req.source_trust),
                enabled_toolsets,
                issued_at: now_ms as i64,
                expires_at: (now_ms as i64).saturating_add(DEFAULT_MCP_TOKEN_TTL_MS),
            };
            if cancel.is_cancelled() {
                cleanup_on_cancel(None, None);
                return Ok(());
            }
            // Bind MCP token lifetime strictly to this unique spawned process instance so an old
            // turn's cleanup or failed cold-spawn can NEVER revoke a warm process's MCP token.
            let live_process_id = format!("proc-{}", self.next_id());
            let raw_token = self.mcp_registry.issue_token(&live_process_id, claims)?;
            struct UninsertedProcTokenGuard<'a> {
                server: &'a AppServer,
                proc_id: Option<String>,
            }
            impl Drop for UninsertedProcTokenGuard<'_> {
                fn drop(&mut self) {
                    if let Some(pid) = self.proc_id.take() {
                        self.server.mcp_registry.revoke_session(&pid);
                    }
                }
            }
            let mut proc_token_guard = UninsertedProcTokenGuard {
                server: self,
                proc_id: Some(live_process_id.clone()),
            };
            let mcp_bridge = McpBridgeConfig::new(
                self.cli.to_string_lossy().into_owned(),
                raw_token,
                self.mcp_endpoint().to_string_lossy().into_owned(),
            );

            let config = self.config();
            let profile = self.resolve_acp_runtime(&config, &profile_id)?;
            let (_, mut launch_cfg) = self.build_acp_launch_config(
                &profile,
                &cwd,
                mcp_bridge,
                (!compacted_ctx.is_empty()).then_some(compacted_ctx.clone()),
            )?;
            launch_cfg.model = desired_model.clone();
            launch_cfg.mode = desired_mode.clone();
            launch_cfg.reasoning_effort = desired_effort.clone();
            if backend_kind == AcpBackendKind::Agy
                && raw_desired_model
                    .as_deref()
                    .is_some_and(canban_bots::is_orchestrator_model_id)
            {
                let probed_agy = self.probed_agy_models();
                let orch_args = build_agy_orchestrator_pre_args(
                    effective_orchestrator.as_ref(),
                    &cached_available_models,
                    &probed_agy,
                );
                launch_cfg.pre_args.extend(orch_args);
            }

            let transport = self.acp_runtime.transport();
            let sess = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Ok(());
                }
                r = transport.connect(&launch_cfg) => r?,
            };
            if cancel.is_cancelled() {
                return Ok(());
            }
            let init = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Ok(());
                }
                r = sess.initialize(AcpInitializeParams::default()) => r?,
            };
            if cancel.is_cancelled() {
                return Ok(());
            }

            let prior_provider_id = if force_fresh_session {
                None
            } else {
                prev_session
                    .as_ref()
                    .and_then(|s| s.provider_session_id.clone())
            };

            let (provider_id, fresh) = if let Some(prev_pid) = prior_provider_id {
                let mut load_fut = sess.session_load(launch_cfg.session_load_params(&prev_pid));
                let load_res = loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Ok(());
                        }
                        res = &mut load_fut => break res,
                        ev = sess.next_event() => {
                            if matches!(ev, Some(AcpEvent::Closed { .. }) | None) {
                                break Err(anyhow::anyhow!(
                                    "Agent session closed during session/load"
                                ));
                            }
                            // Capture `available_commands_update` if advertised during load;
                            // discard historical chat replay notifications so they neither
                            // fill the bounded event channel nor leak into the upcoming turn.
                            if let Some(AcpEvent::SessionUpdate(update)) = ev {
                                self.maybe_record_available_commands(
                                    turn_bot_id.as_deref(),
                                    backend_kind,
                                    Some(cwd.as_str()),
                                    &update.update,
                                );
                            }
                        }
                    }
                };
                if cancel.is_cancelled() {
                    return Ok(());
                }
                match load_res {
                    Ok(loaded) => {
                        // Drain any replay notifications already buffered ahead of the
                        // `session/load` response before starting the new turn.
                        while let Some(ev) = sess.try_next_event() {
                            match ev {
                                AcpEvent::Closed { reason } => {
                                    anyhow::bail!(
                                        "{}",
                                        reason.unwrap_or_else(|| {
                                            "Agent session closed after session/load".to_owned()
                                        })
                                    );
                                }
                                AcpEvent::SessionUpdate(update) => {
                                    self.maybe_record_available_commands(
                                        turn_bot_id.as_deref(),
                                        backend_kind,
                                        Some(cwd.as_str()),
                                        &update.update,
                                    );
                                }
                                _ => {}
                            }
                        }
                        if self
                            .acp_runtime
                            .cached_capabilities(backend_kind.as_str())
                            .is_none()
                        {
                            let caps = AcpAgentCapabilities::from_handshake(&init, None);
                            self.record_acp_capabilities(backend_kind.as_str(), caps);
                        }
                        let resolved = if loaded.session_id.trim().is_empty() {
                            prev_pid
                        } else {
                            loaded.session_id
                        };
                        (resolved, false)
                    }
                    Err(load_err) => {
                        // If the transport closed / EOF'd during `session/load`, fail cleanly
                        // rather than attempting `session/new` on a dead pipe.
                        let msg_lower = load_err.to_string().to_ascii_lowercase();
                        if msg_lower.contains("closed") || msg_lower.contains("eof") {
                            return Err(load_err);
                        }
                        let created = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return Ok(());
                            }
                            r = sess.session_new(launch_cfg.session_new_params()) => r?,
                        };
                        if cancel.is_cancelled() {
                            return Ok(());
                        }
                        let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
                        self.record_acp_capabilities(backend_kind.as_str(), caps);
                        (created.session_id, true)
                    }
                }
            } else {
                let created = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(());
                    }
                    r = sess.session_new(launch_cfg.session_new_params()) => r?,
                };
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
                self.record_acp_capabilities(backend_kind.as_str(), caps);
                (created.session_id, true)
            };

            let fresh_caps = self.acp_runtime.cached_capabilities(backend_kind.as_str());
            let available_models = fresh_caps
                .as_ref()
                .map(|c| c.models.clone())
                .unwrap_or_default();
            let available_modes = fresh_caps.map(|c| c.modes).unwrap_or_default();
            let resolved_effort = clamp_desired_effort(
                backend_kind,
                raw_desired_model.as_deref(),
                raw_desired_effort,
                &available_models,
            );
            let resolved_model_id = resolve_effective_wire_model_id(
                backend_kind,
                raw_desired_model.as_deref(),
                resolved_effort.as_deref(),
                &available_models,
            );
            if let Some(ref model_id) = resolved_model_id {
                let set_model_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(());
                    }
                    r = sess.session_set_model(AcpSessionSetModelParams {
                        session_id: provider_id.clone(),
                        model_id: model_id.clone(),
                    }) => r,
                };
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if let Err(err) = set_model_res
                    && !is_acp_method_not_found(&err)
                {
                    return Err(err);
                }
            }
            let resolved_mode = resolve_effective_mode(
                backend_kind,
                bot_opt.as_ref(),
                req.source_trust,
                &available_modes,
            );
            if let Some(ref warn) = resolved_mode.warning {
                eprintln!(
                    "Canban agent mode warning (thread={}, backend={}): {warn}",
                    thread.id,
                    backend_kind.as_str()
                );
            }
            let mut resolved_mode_id = resolved_mode.mode_id;
            if let Some(ref mode_id) = resolved_mode_id {
                let set_mode_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(());
                    }
                    r = sess.session_set_mode(AcpSessionSetModeParams {
                        session_id: provider_id.clone(),
                        mode_id: mode_id.clone(),
                    }) => r,
                };
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if let Err(err) = set_mode_res {
                    if is_acp_method_not_found(&err) {
                        // Backend does not implement `session/set_mode`; continue silently.
                    } else if is_acp_invalid_params(&err) {
                        eprintln!(
                            "Canban agent session/set_mode rejected (thread={}, backend={}, mode_id={mode_id}): {err:#}; continuing with backend default mode",
                            thread.id,
                            backend_kind.as_str()
                        );
                        resolved_mode_id = None;
                    } else {
                        return Err(err);
                    }
                }
            }
            if resolved_effort.is_some() {
                let set_effort_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(());
                    }
                    r = sess.set_reasoning_effort(resolved_effort.clone()) => r,
                };
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if let Err(err) = set_effort_res
                    && !is_acp_method_not_found(&err)
                {
                    return Err(err);
                }
            }

            let generation = if force_fresh_session {
                prev_session
                    .as_ref()
                    .map_or(1, |s| s.generation.saturating_add(1))
            } else {
                prev_session.as_ref().map_or(1, |s| s.generation)
            };

            let abort_turn = Arc::new(tokio::sync::Notify::new());
            let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let session_cancel = TurnCancelToken::new();
            let (pump_cmd_tx, pump_cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
            let displaced = {
                let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                if cancel.is_cancelled() {
                    return Ok(());
                }
                // Ownership of `live_process_id`'s MCP token transfers to `LiveAcpSession`.
                proc_token_guard.proc_id = None;
                live_map.insert(
                    thread.id.clone(),
                    LiveAcpSession {
                        thread_id: thread.id.clone(),
                        live_process_id: live_process_id.clone(),
                        acp_session_id: acp_session_id.clone(),
                        provider_session_id: provider_id.clone(),
                        backend_kind,
                        profile_id: profile_id.clone(),
                        bot_id: turn_bot_id.clone(),
                        cwd: cwd.clone(),
                        generation,
                        source_trust: req.source_trust,
                        active_model: resolved_model_id,
                        active_mode: resolved_mode_id,
                        active_reasoning_effort: resolved_effort,
                        active_orchestrator: effective_orchestrator,
                        session: Arc::clone(&sess),
                        phase: AgentSessionPhase::Connecting {
                            live_process_id,
                            session_id: acp_session_id.clone(),
                            active_msg_id: assistant_msg_id.clone(),
                            invalidated: false,
                        },
                        suppress_unsolicited_idle: false,
                        last_async_activity_ms: 0,
                        pump_cmd_tx: pump_cmd_tx.clone(),
                        session_cancel: session_cancel.clone(),
                        closed_reason: None,
                        cancelling: None,
                        abort_turn: Arc::clone(&abort_turn),
                        aborted: Arc::clone(&aborted),
                        native_steer_tail: None,
                        active_msg_id_cell: Some(Arc::clone(&active_msg_id_cell)),
                    },
                )
            };
            if let Some(old) = displaced {
                let mark_closed = old.acp_session_id != acp_session_id;
                self.cleanup_evicted_live_session(old, mark_closed);
            }
            self.spawn_acp_session_pump(
                thread.clone(),
                acp_session_id.clone(),
                backend_kind,
                profile_id.clone(),
                turn_bot_id.clone(),
                cwd.clone(),
                req.source_trust,
                Arc::clone(&sess),
                session_cancel,
                pump_cmd_rx,
                PumpMode::ActiveTurn(Box::new(ActiveTurnPumpState {
                    assistant_msg_id: Arc::clone(&active_msg_id_cell),
                    acp_session_id: acp_session_id.clone(),
                    bot_id: turn_bot_id.clone(),
                    source_trust: req.source_trust,
                    thread: thread.clone(),
                    cancel: cancel.clone(),
                    closed_tx: Some(closed_tx),
                    pending_steer_rotate: false,
                })),
            );
            (
                sess,
                provider_id,
                fresh,
                abort_turn,
                aborted,
                pump_cmd_tx,
                closed_rx,
            )
        };

        if cancel.is_cancelled() {
            cleanup_on_cancel(None, Some(&pump_cmd_tx));
            return Ok(());
        }

        // Update persisted ACP session row to Running with provider_session_id only if the turn
        // is still Starting and not cancelled inside the store lock.
        let transitioned = self.update_acp_session_state(
            &acp_session_id,
            AcpSessionState::Running,
            Some(provider_session_id.clone()),
            None,
            &cancel,
        )?;
        if !transitioned {
            if cancel.is_cancelled() {
                cleanup_on_cancel(None, Some(&pump_cmd_tx));
                self.finalize_acp_turn(
                    &assistant_msg_id,
                    &thread.id,
                    &acp_session_id,
                    ChatMessageStatus::Interrupted,
                    AcpSessionState::Interrupted,
                    None,
                    false,
                    false,
                );
            } else {
                let reason =
                    "Agent session state changed unexpectedly before turn started".to_owned();
                let removed = {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if live_map
                        .get(&thread.id)
                        .is_some_and(|e| e.phase.active_msg_id() == Some(assistant_msg_id.as_str()))
                    {
                        live_map.remove(&thread.id)
                    } else {
                        None
                    }
                };
                if let Some(mut old) = removed {
                    let effects = old.phase.transition(AgentEvent::PromptFailed { reason });
                    self.execute_agent_effects(
                        &thread.id,
                        old.backend_kind,
                        Some(&mut old),
                        effects,
                    );
                } else {
                    self.mark_acp_turn_failed(&assistant_msg_id, &acp_session_id, &reason);
                }
            }
            return Ok(());
        }

        // Build prompt content blocks. For non-Agy backends on a fresh session, inject
        // compacted context as a leading system preamble block.
        let mut prompt_blocks = Vec::new();
        if started_fresh && !backend_kind.supports_system_prompt_meta() && !compacted_ctx.is_empty()
        {
            prompt_blocks.push(AcpContentBlock::text(format!(
                "[System Context]\n{compacted_ctx}"
            )));
        }
        if !req.prompt_blocks.is_empty() {
            prompt_blocks.extend(req.prompt_blocks.clone());
        } else {
            prompt_blocks.push(AcpContentBlock::text(req.prompt_text.clone()));
        }

        let mut canban_meta = serde_json::Map::new();
        canban_meta.insert("thread_id".to_owned(), json!(thread.id));
        if let Some(ref trigger_id) = req.trigger_message_id {
            canban_meta.insert("trigger_message_id".to_owned(), json!(trigger_id));
        }
        if let Some(ref req_key) = req.client_request_key {
            canban_meta.insert("client_request_key".to_owned(), json!(req_key));
        }
        let prompt_params = AcpSessionPromptParams {
            session_id: provider_session_id.clone(),
            prompt: prompt_blocks,
            meta: Some(json!({ "canban": Value::Object(canban_meta) })),
        };

        // If the persistent pump already observed session close before `session/prompt`
        // dispatch, transition via `StreamClosed` and fail this turn (unless stopping/crashing).
        match turn_closed_rx.try_recv() {
            Ok(err_msg) => {
                if self.stopped() || self.sim_abrupt_crash.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let removed = {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if live_map
                        .get(&thread.id)
                        .is_some_and(|e| e.phase.active_msg_id() == Some(assistant_msg_id.as_str()))
                    {
                        live_map.remove(&thread.id)
                    } else {
                        None
                    }
                };
                if let Some(mut old) = removed {
                    let effects = old
                        .phase
                        .transition(AgentEvent::StreamClosed { reason: err_msg });
                    self.execute_agent_effects(
                        &thread.id,
                        old.backend_kind,
                        Some(&mut old),
                        effects,
                    );
                }
                return Ok(());
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                if self.stopped() || self.sim_abrupt_crash.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let removed = {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if live_map
                        .get(&thread.id)
                        .is_some_and(|e| e.phase.active_msg_id() == Some(assistant_msg_id.as_str()))
                    {
                        live_map.remove(&thread.id)
                    } else {
                        None
                    }
                };
                if let Some(mut old) = removed {
                    let effects = old.phase.transition(AgentEvent::StreamClosed {
                        reason: "Agent session closed before session/prompt".to_owned(),
                    });
                    self.execute_agent_effects(
                        &thread.id,
                        old.backend_kind,
                        Some(&mut old),
                        effects,
                    );
                }
                return Ok(());
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
        }

        if cancel.is_cancelled() {
            cleanup_on_cancel(None, Some(&pump_cmd_tx));
            return Ok(());
        }

        // Construct the `session_prompt` future BEFORE transitioning `PromptStarted` so
        // `AcpStdioClient::start_session_prompt` synchronously registers its `ActivePromptSlot`
        // with zero pre-registration race window against immediate `chat.steer` calls.
        let mut prompt_fut = session.session_prompt(prompt_params);

        // Transition state machine into `RunningPrompt` before polling `session/prompt`.
        {
            let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
            if let Some(live) = live_map.get_mut(&thread.id)
                && live.phase.active_msg_id() == Some(assistant_msg_id.as_str())
            {
                let _ = live.phase.transition(AgentEvent::PromptStarted {
                    supports_native_steer: session.supports_native_steer(),
                });
            }
        }

        // Capture pre-turn Git state concurrently off the prompt-dispatch critical path so
        // `session/prompt` dispatches with 0ms git subprocess delay.
        let git_before_task = thread
            .scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_global_project_id(s))
            .map(|pid| {
                let srv = Arc::clone(self);
                let pid = pid.to_owned();
                if self.inline_workers {
                    tokio::spawn(async move { srv.capture_turn_git_snapshot(Some(&pid)) })
                } else {
                    tokio::task::spawn_blocking(move || srv.capture_turn_git_snapshot(Some(&pid)))
                }
            });

        // Drive `session_prompt` while the persistent per-session pump consumes `session.next_event()`
        // and routes updates/permissions to `assistant_msg_id`. Listen for forced eviction/cancel-timeout
        // abort or mid-turn stream close signaled by the pump.
        let final_res: Result<canban_acp::AcpSessionPromptResult> = tokio::select! {
            biased;
            res = &mut prompt_fut => res,
            _ = async {
                loop {
                    let notified = turn_abort_notify.notified();
                    if turn_aborted.load(Ordering::SeqCst) {
                        return;
                    }
                    notified.await;
                    if turn_aborted.load(Ordering::SeqCst) {
                        return;
                    }
                }
            } => {
                Err(anyhow::anyhow!(
                    "Agent turn aborted after cancel timeout or session eviction"
                ))
            }
            closed = &mut turn_closed_rx => {
                match closed {
                    Ok(reason) => Err(anyhow::anyhow!(reason)),
                    Err(_) => Err(anyhow::anyhow!("Agent event stream closed mid-turn")),
                }
            }
        };

        // Determine whether `final_res` represents a healthy settle (`Ok(stop_reason)` OR
        // standard JSON-RPC cancellation error while cancelling) vs an unexpected failure/EOF.
        let settled_cancelled = match &final_res {
            Ok(prompt_res) => Some(prompt_res.parsed_stop_reason() == AcpStopReason::Cancelled),
            Err(err) => {
                let is_cancelling = cancel.is_cancelled()
                    || self
                        .acp_runtime
                        .live_sessions
                        .lock()
                        .unwrap()
                        .get(&thread.id)
                        .is_some_and(|e| {
                            e.active_msg_id_cell
                                .as_ref()
                                .is_some_and(|c| Arc::ptr_eq(c, &active_msg_id_cell))
                                && e.phase.is_cancelling()
                        });
                if is_cancelling && is_acp_cancel_error(err) {
                    Some(true)
                } else {
                    None
                }
            }
        };

        if let Some(was_cancelled) = settled_cancelled {
            // Injectable DST fault seam: simulate an unexpected task panic while still owning
            // `live_sessions[thread_id]` in `CancellingPrompt`, exercising armed
            // `ActiveTurnGuard::drop` -> `TurnGuardDropped` while a steered Turn 2 is `Starting`.
            if was_cancelled
                && self
                    .check_failpoint("acp.turn.panic_before_cancel_settle")
                    .is_err()
            {
                panic!("DST injected panic before ACP cancel settle");
            }
            // Flush all trailing buffered frames from the wire reader onto the latest active
            // assistant message (processing any trailing `SteerBoundary` + post-steer chunks)
            // and hold Idle transitions until `finalize_acp_turn` + state transition finish.
            let (flushed_tx, flushed_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
            let pump_alive = if pump_cmd_tx
                .send(AcpPumpCmd::EndTurnAndPark {
                    flushed_tx,
                    resume_rx,
                })
                .is_ok()
            {
                matches!(flushed_rx.await, Ok(true))
            } else {
                false
            };

            if !was_cancelled && backend_kind == AcpBackendKind::Agy {
                let _ = self.poll_swarm_observations(&thread.id);
            }

            let prompt_token_usage = final_res
                .as_ref()
                .ok()
                .and_then(|r| r.token_usage(backend_kind));

            let (effects, dead_session, cancel_settle_tx, current_msg_id, active_model_snapshot) = {
                let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                let cur_mid = active_msg_id_cell
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(live) = live_map.get_mut(&thread.id)
                    && live
                        .active_msg_id_cell
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c, &active_msg_id_cell))
                {
                    let active_model = live.active_model.clone();
                    let close_reason = live.closed_reason.clone();
                    let effs = live.phase.transition(AgentEvent::PromptSettled {
                        cancelled: was_cancelled,
                        pump_alive,
                        close_reason,
                    });
                    live.suppress_unsolicited_idle = was_cancelled;
                    live.active_msg_id_cell = None;
                    live.native_steer_tail = None;
                    let settle_tx = live.cancelling.take();
                    if live.phase.is_dead() {
                        (
                            effs,
                            live_map.remove(&thread.id),
                            settle_tx,
                            cur_mid,
                            active_model,
                        )
                    } else {
                        (effs, None, settle_tx, cur_mid, active_model)
                    }
                } else {
                    (Vec::new(), None, None, cur_mid, None)
                }
            };

            let turn_usage_status = if was_cancelled {
                "interrupted"
            } else {
                "completed"
            };
            // Persist token usage BEFORE emitting terminal `FullMessage(Completed)` so no
            // SQLite write sits between terminal delta delivery and `ActiveTurnGuard::drop`
            // (preventing instant client auto-drain from racing `active_turns` release).
            self.record_turn_token_usage(
                &thread,
                &acp_session_id,
                Some(&current_msg_id),
                backend_kind,
                active_model_snapshot.as_deref(),
                prompt_token_usage,
                turn_usage_status,
            );

            let keep_parked = effects
                .iter()
                .any(|e| matches!(e, AgentEffect::PauseIdleOutputForSteer));
            let has_finalize_effect = effects
                .iter()
                .any(|e| matches!(e, AgentEffect::FinalizeActiveTurn { .. }));

            if let Some(mut old) = dead_session {
                self.execute_agent_effects(&thread.id, old.backend_kind, Some(&mut old), effects);
            } else {
                self.execute_agent_effects(&thread.id, backend_kind, None, effects);
            }

            if !has_finalize_effect {
                let (msg_status, sess_state) = if was_cancelled {
                    (ChatMessageStatus::Interrupted, AcpSessionState::Interrupted)
                } else {
                    (ChatMessageStatus::Completed, AcpSessionState::Idle)
                };
                self.finalize_acp_turn(
                    &current_msg_id,
                    &thread.id,
                    &acp_session_id,
                    msg_status,
                    sess_state,
                    None,
                    false,
                    false,
                );
            }

            // Resume pump in `PumpMode::Idle` (suppressing post-cancel trailing frames when
            // `was_cancelled == true` so late abort chunks never spawn ghost async messages,
            // BUG-P3) OR keep in `PumpMode::Parked` when a steer is pending!
            let resume_mode = if keep_parked {
                IdleResumeMode::StayParked
            } else if was_cancelled {
                IdleResumeMode::SuppressedAfterCancel
            } else {
                IdleResumeMode::NormalIdle
            };
            let _ = resume_tx.send(resume_mode);
            if let Some(tx) = cancel_settle_tx {
                let _ = tx.send(true);
            }

            if !was_cancelled
                && !cancel.is_cancelled()
                && !self.sim_abrupt_crash.load(Ordering::SeqCst)
                && let Some(before_handle) = git_before_task
            {
                let srv = Arc::clone(self);
                let tid = thread.id.clone();
                let mid = current_msg_id.clone();
                let sid = acp_session_id.clone();
                let cancel_git = cancel.clone();
                tokio::spawn(async move {
                    if srv.sim_abrupt_crash.load(Ordering::SeqCst)
                        || cancel_git.is_cancelled()
                        || !srv.can_attach_post_turn_git_changes(&tid, &mid, &sid)
                    {
                        return;
                    }
                    if let Ok(git_before) = before_handle.await
                        && !git_before.is_empty()
                    {
                        if srv.sim_abrupt_crash.load(Ordering::SeqCst)
                            || cancel_git.is_cancelled()
                            || !srv.can_attach_post_turn_git_changes(&tid, &mid, &sid)
                        {
                            return;
                        }
                        if srv.inline_workers {
                            srv.attach_observed_git_changes_to_message(
                                &tid,
                                &mid,
                                &sid,
                                &cancel_git,
                                &git_before,
                            );
                        } else {
                            let srv_blocking = Arc::clone(&srv);
                            let _ = tokio::task::spawn_blocking(move || {
                                srv_blocking.attach_observed_git_changes_to_message(
                                    &tid,
                                    &mid,
                                    &sid,
                                    &cancel_git,
                                    &git_before,
                                );
                            })
                            .await;
                        }
                    }
                });
            }
            Ok(())
        } else {
            let err = final_res.unwrap_err();
            // On graceful server stop or simulated abrupt crash, return `Ok(())` so
            // `ActiveTurnGuard::drop` performs canonical shutdown (`Interrupted`, preserving
            // channel reply notices and `MergeBatch` `running`) or crash no-op recovery.
            if self.stopped() || self.sim_abrupt_crash.load(Ordering::SeqCst) {
                return Ok(());
            }
            let (removed, cur_mid_err, err_model_snapshot) = {
                let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                let cur_mid = active_msg_id_cell
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if live_map.get(&thread.id).is_some_and(|e| {
                    e.active_msg_id_cell
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c, &active_msg_id_cell))
                }) {
                    let removed = live_map.remove(&thread.id);
                    let model = removed.as_ref().and_then(|s| s.active_model.clone());
                    (removed, cur_mid, model)
                } else {
                    (None, cur_mid, None)
                }
            };
            self.record_turn_token_usage(
                &thread,
                &acp_session_id,
                Some(&cur_mid_err),
                backend_kind,
                err_model_snapshot.as_deref(),
                None,
                if cancel.is_cancelled() {
                    "interrupted"
                } else {
                    "failed"
                },
            );
            if let Some(mut old) = removed {
                let reason = err.to_string();
                let effects = old.phase.transition(AgentEvent::PromptFailed { reason });
                self.execute_agent_effects(&thread.id, old.backend_kind, Some(&mut old), effects);
                // If this was a cancelled turn whose transport died, we already finalized cleanly
                // via the state machine (no double-call to `mark_acp_turn_failed`).
                return Ok(());
            }
            if cancel.is_cancelled() {
                return Ok(());
            }
            Err(err)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_acp_session_pump(
        self: &Arc<Self>,
        thread: ChatThread,
        acp_session_id: String,
        backend_kind: AcpBackendKind,
        profile_id: String,
        bot_id: Option<String>,
        cwd: String,
        source_trust: SourceTrust,
        session: Arc<dyn StructuredSession>,
        session_cancel: TurnCancelToken,
        mut pump_cmd_rx: tokio::sync::mpsc::UnboundedReceiver<AcpPumpCmd>,
        initial_mode: PumpMode,
    ) {
        let server = Arc::clone(self);
        let mut stop_rx = self.stop_receiver();
        tokio::spawn(async move {
            let mut mode = initial_mode;
            let mut suppress_unsolicited_idle = false;
            let mut attached_completed_msg_id: Option<String> = None;
            let mut idle_thread = thread;
            let mut idle_acp_session_id = acp_session_id;
            let mut idle_bot_id = bot_id;
            let mut idle_source_trust = source_trust;

            loop {
                if session_cancel.is_cancelled() {
                    break;
                }
                if *stop_rx.borrow() {
                    if !server.sim_abrupt_crash.load(Ordering::SeqCst) {
                        server.handle_pump_server_stop(&idle_thread.id, &idle_acp_session_id);
                    }
                    break;
                }
                tokio::select! {
                    biased;
                    _ = session_cancel.cancelled() => {
                        break;
                    }
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            if !server.sim_abrupt_crash.load(Ordering::SeqCst) {
                                server.handle_pump_server_stop(&idle_thread.id, &idle_acp_session_id);
                            }
                            break;
                        }
                    }
                    cmd = pump_cmd_rx.recv() => {
                        let Some(cmd) = cmd else {
                            break;
                        };
                        match cmd {
                            AcpPumpCmd::FlushAndPark {
                                mut existing_async_msg,
                                ack_tx,
                            } => {
                                let mut closed_err: Option<String> = None;
                                while let Some(ev) = session.try_next_event() {
                                    if let Some(reason) = server.process_pump_event(
                                        &mut mode,
                                        suppress_unsolicited_idle,
                                        &mut attached_completed_msg_id,
                                        &idle_thread,
                                        &idle_acp_session_id,
                                        backend_kind,
                                        &profile_id,
                                        idle_bot_id.as_deref(),
                                        &cwd,
                                        idle_source_trust,
                                        &session_cancel,
                                        Some(&mut existing_async_msg),
                                        ev,
                                    ) {
                                        closed_err = Some(reason);
                                        break;
                                    }
                                }
                                if let Some(reason) = closed_err {
                                    server.handle_pump_closed(
                                        &mut mode,
                                        &idle_thread.id,
                                        &idle_acp_session_id,
                                        reason,
                                    );
                                    let _ = ack_tx.send((false, existing_async_msg));
                                    break;
                                }
                                mode = PumpMode::Parked;
                                let _ = ack_tx.send((true, existing_async_msg));
                            }
                            AcpPumpCmd::AttachTurn { state, ack_tx } => {
                                idle_thread = state.thread.clone();
                                idle_acp_session_id = state.acp_session_id.clone();
                                idle_bot_id = state.bot_id.clone();
                                idle_source_trust = state.source_trust;
                                suppress_unsolicited_idle = false;
                                attached_completed_msg_id = None;
                                mode = PumpMode::ActiveTurn(state);
                                let _ = ack_tx.send(());
                            }
                            AcpPumpCmd::EndTurnAndPark {
                                flushed_tx,
                                resume_rx,
                            } => {
                                let mut closed_err: Option<String> = None;
                                while let Some(ev) = session.try_next_event() {
                                    match ev {
                                        AcpEvent::Closed { reason } => {
                                            closed_err = Some(reason.unwrap_or_else(|| {
                                                "Agent session closed after turn".to_owned()
                                            }));
                                            break;
                                        }
                                        other => {
                                            let _ = server.process_pump_event(
                                                &mut mode,
                                                false,
                                                &mut attached_completed_msg_id,
                                                &idle_thread,
                                                &idle_acp_session_id,
                                                backend_kind,
                                                &profile_id,
                                                idle_bot_id.as_deref(),
                                                &cwd,
                                                idle_source_trust,
                                                &session_cancel,
                                                None,
                                                other,
                                            );
                                        }
                                    }
                                }
                                if let Some(ref reason) = closed_err {
                                    let mut live_map =
                                        server.acp_runtime.live_sessions.lock().unwrap();
                                    if let Some(live) = live_map.get_mut(&idle_thread.id)
                                        && live.acp_session_id == idle_acp_session_id
                                    {
                                        live.closed_reason = Some(reason.clone());
                                    }
                                }
                                attached_completed_msg_id = None;
                                mode = PumpMode::Parked;
                                let _ = flushed_tx.send(closed_err.is_none());
                                let resume_mode = tokio::select! {
                                    biased;
                                    _ = session_cancel.cancelled() => {
                                        break;
                                    }
                                    res = stop_rx.changed() => {
                                        if res.is_err() || *stop_rx.borrow() {
                                            if !server.sim_abrupt_crash.load(Ordering::SeqCst) {
                                                server.handle_pump_server_stop(
                                                    &idle_thread.id,
                                                    &idle_acp_session_id,
                                                );
                                            }
                                            break;
                                        }
                                        IdleResumeMode::StayParked
                                    }
                                    r = resume_rx => r.unwrap_or(IdleResumeMode::StayParked),
                                };
                                if let Some(reason) = closed_err {
                                    server.handle_pump_closed(
                                        &mut mode,
                                        &idle_thread.id,
                                        &idle_acp_session_id,
                                        reason,
                                    );
                                    break;
                                }
                                match resume_mode {
                                    IdleResumeMode::NormalIdle => {
                                        suppress_unsolicited_idle = false;
                                        mode = PumpMode::Idle;
                                    }
                                    IdleResumeMode::SuppressedAfterCancel => {
                                        suppress_unsolicited_idle = true;
                                        mode = PumpMode::Idle;
                                    }
                                    IdleResumeMode::StayParked => {}
                                }
                            }
                            AcpPumpCmd::ResumeIdle {
                                suppress_unsolicited,
                            } => {
                                if suppress_unsolicited {
                                    suppress_unsolicited_idle = true;
                                }
                                attached_completed_msg_id = None;
                                mode = PumpMode::Idle;
                            }
                            AcpPumpCmd::DisarmSteerRotate => {
                                if let PumpMode::ActiveTurn(ref mut state) = mode {
                                    state.pending_steer_rotate = false;
                                }
                            }
                        }
                    }
                    ev = session.next_event(), if !matches!(mode, PumpMode::Parked) => {
                        match ev {
                            Some(event) => {
                                if let Some(reason) = server.process_pump_event(
                                    &mut mode,
                                    suppress_unsolicited_idle,
                                    &mut attached_completed_msg_id,
                                    &idle_thread,
                                    &idle_acp_session_id,
                                    backend_kind,
                                    &profile_id,
                                    idle_bot_id.as_deref(),
                                    &cwd,
                                    idle_source_trust,
                                    &session_cancel,
                                    None,
                                    event,
                                ) {
                                    server.handle_pump_closed(
                                        &mut mode,
                                        &idle_thread.id,
                                        &idle_acp_session_id,
                                        reason,
                                    );
                                    break;
                                }
                            }
                            None => {
                                server.handle_pump_closed(
                                    &mut mode,
                                    &idle_thread.id,
                                    &idle_acp_session_id,
                                    "Agent event stream closed mid-turn".to_owned(),
                                );
                                break;
                            }
                        }
                    }
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn process_pump_event(
        &self,
        mode: &mut PumpMode,
        suppress_unsolicited_idle: bool,
        attached_completed_msg_id: &mut Option<String>,
        idle_thread: &ChatThread,
        idle_acp_session_id: &str,
        backend_kind: AcpBackendKind,
        profile_id: &str,
        idle_bot_id: Option<&str>,
        cwd: &str,
        idle_source_trust: SourceTrust,
        session_cancel: &TurnCancelToken,
        flush_async_msg: Option<&mut Option<String>>,
        ev: AcpEvent,
    ) -> Option<String> {
        match mode {
            PumpMode::Parked => match ev {
                AcpEvent::Closed { reason } => {
                    Some(reason.unwrap_or_else(|| "Agent session closed".to_owned()))
                }
                _ => None,
            },
            PumpMode::ActiveTurn(state) => {
                let ActiveTurnPumpState {
                    assistant_msg_id,
                    acp_session_id,
                    bot_id,
                    source_trust,
                    thread,
                    cancel,
                    pending_steer_rotate,
                    ..
                } = state.as_mut();
                match ev {
                    AcpEvent::SteerBoundary => {
                        if !cancel.is_cancelled() {
                            *pending_steer_rotate = true;
                        }
                        None
                    }
                    AcpEvent::SessionUpdate(update) => {
                        if !self.maybe_record_available_commands(
                            bot_id.as_deref(),
                            backend_kind,
                            Some(cwd),
                            &update.update,
                        ) {
                            let _ = self.handle_acp_session_update(
                                assistant_msg_id,
                                pending_steer_rotate,
                                cancel,
                                &thread.id,
                                acp_session_id,
                                backend_kind,
                                &update,
                            );
                        }
                        None
                    }
                    AcpEvent::PermissionRequest(perm_req) => {
                        if !cancel.is_cancelled() {
                            self.maybe_rotate_active_turn_message(
                                assistant_msg_id,
                                pending_steer_rotate,
                                cancel,
                                &thread.id,
                            );
                            let cur_msg_id = assistant_msg_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            self.handle_acp_permission_request(
                                acp_session_id,
                                thread,
                                &cur_msg_id,
                                bot_id.as_deref(),
                                *source_trust,
                                cancel,
                                false,
                                perm_req,
                            );
                        }
                        None
                    }
                    AcpEvent::ProtocolError { message, .. } => {
                        if !cancel.is_cancelled() {
                            self.maybe_rotate_active_turn_message(
                                assistant_msg_id,
                                pending_steer_rotate,
                                cancel,
                                &thread.id,
                            );
                            let cur_msg_id = assistant_msg_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            self.append_system_note_to_message(&cur_msg_id, &thread.id, &message);
                        }
                        None
                    }
                    AcpEvent::Closed { reason } => {
                        Some(reason.unwrap_or_else(|| "Agent session closed mid-turn".to_owned()))
                    }
                    AcpEvent::Notification { .. } => None,
                }
            }
            PumpMode::Idle => match ev {
                AcpEvent::SessionUpdate(update) => {
                    if !session_cancel.is_cancelled() {
                        if suppress_unsolicited_idle {
                            // Still record slash-command capability updates, but suppress late
                            // post-cancel trailing frames from creating ghost async messages.
                            let _ = self.maybe_record_available_commands(
                                idle_bot_id,
                                backend_kind,
                                Some(cwd),
                                &update.update,
                            );
                        } else {
                            self.handle_idle_acp_session_update(
                                &idle_thread.id,
                                idle_acp_session_id,
                                backend_kind,
                                profile_id,
                                idle_bot_id,
                                cwd,
                                flush_async_msg,
                                Some(attached_completed_msg_id),
                                &update,
                            );
                        }
                    }
                    None
                }
                AcpEvent::PermissionRequest(perm_req) => {
                    if session_cancel.is_cancelled() {
                        return None;
                    }
                    if suppress_unsolicited_idle {
                        self.cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                        return None;
                    }
                    // If a new user turn is already Starting on this thread/session (including
                    // during `FlushAndPark` handoff), never clobber `AcpSessionState::Starting`
                    // or spawn a ghost async message; cancel the stale idle permission responder.
                    let turn_starting = flush_async_msg.is_some()
                        || self.acp_runtime.has_active_turn(&idle_thread.id)
                        || self
                            .store
                            .lock()
                            .unwrap()
                            .db()
                            .get_acp_session(idle_acp_session_id)
                            .ok()
                            .flatten()
                            .is_some_and(|s| s.state == AcpSessionState::Starting);
                    if turn_starting {
                        self.cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                        return None;
                    }
                    if let Some(async_msg_id) = self.ensure_idle_async_message(
                        &idle_thread.id,
                        idle_acp_session_id,
                        backend_kind,
                        profile_id,
                        idle_bot_id,
                        None,
                    ) {
                        self.handle_acp_permission_request(
                            idle_acp_session_id,
                            idle_thread,
                            &async_msg_id,
                            idle_bot_id,
                            idle_source_trust,
                            session_cancel,
                            true,
                            perm_req,
                        );
                        let now_ms = self.now_ms();
                        let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                        if let Some(live) = live_map.get_mut(&idle_thread.id)
                            && live.acp_session_id == idle_acp_session_id
                            && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                        {
                            live.last_async_activity_ms = now_ms;
                        }
                    } else {
                        self.cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                    }
                    None
                }
                AcpEvent::ProtocolError { message, .. } => {
                    if !session_cancel.is_cancelled()
                        && !suppress_unsolicited_idle
                        && !message.trim().is_empty()
                        && let Some(async_msg_id) = self.ensure_idle_async_message(
                            &idle_thread.id,
                            idle_acp_session_id,
                            backend_kind,
                            profile_id,
                            idle_bot_id,
                            flush_async_msg,
                        )
                    {
                        self.append_system_note_to_message(
                            &async_msg_id,
                            &idle_thread.id,
                            &message,
                        );
                        let now_ms = self.now_ms();
                        let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                        if let Some(live) = live_map.get_mut(&idle_thread.id)
                            && live.acp_session_id == idle_acp_session_id
                            && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                        {
                            live.last_async_activity_ms = now_ms;
                        }
                        self.wake_runtime();
                    }
                    None
                }
                AcpEvent::Closed { reason } => {
                    Some(reason.unwrap_or_else(|| "Agent session closed".to_owned()))
                }
                AcpEvent::Notification { .. } | AcpEvent::SteerBoundary => None,
            },
        }
    }

    fn handle_pump_closed(
        &self,
        mode: &mut PumpMode,
        thread_id: &str,
        acp_session_id: &str,
        reason: String,
    ) {
        match mode {
            PumpMode::ActiveTurn(state) => {
                {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if let Some(live) = live_map.get_mut(thread_id)
                        && live.acp_session_id == acp_session_id
                    {
                        live.closed_reason = Some(reason.clone());
                    }
                }
                if let Some(tx) = state.closed_tx.take() {
                    let _ = tx.send(reason);
                }
            }
            PumpMode::Idle | PumpMode::Parked => {
                let removed = {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if live_map
                        .get(thread_id)
                        .is_some_and(|e| e.acp_session_id == acp_session_id)
                    {
                        if let Some(live) = live_map.get_mut(thread_id) {
                            live.closed_reason = Some(reason.clone());
                        }
                        live_map.remove(thread_id)
                    } else {
                        None
                    }
                };
                if let Some(mut old) = removed {
                    // Route idle/parked unexpected EOF through the abstract state machine so
                    // any streaming `async_msg_id` is marked `Failed` (NEVER `Completed`) and
                    // `AcpSessionRecord` converges to `Failed` with `last_error`.
                    let effects = old.phase.transition(AgentEvent::StreamClosed { reason });
                    self.execute_agent_effects(
                        thread_id,
                        old.backend_kind,
                        Some(&mut old),
                        effects,
                    );
                }
            }
        }
    }

    fn handle_pump_server_stop(&self, thread_id: &str, acp_session_id: &str) {
        let removed = {
            let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
            if live_map
                .get(thread_id)
                .is_some_and(|e| e.acp_session_id == acp_session_id && !e.phase.has_active_turn())
            {
                live_map.remove(thread_id)
            } else {
                None
            }
        };
        if let Some(mut old) = removed {
            let effects = old.phase.transition(AgentEvent::ServerStop);
            self.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
        }
    }

    fn cancel_permission_responders(&self, responders: Vec<Arc<PermissionResponder>>) {
        for responder in responders {
            let bg_resp = AcpPermissionResponse::cancelled();
            let responder_bg = Arc::clone(&responder);
            let spawned = self.spawn_bg(async move {
                let _ = responder_bg.respond(bg_resp).await;
            });
            if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = responder.respond(AcpPermissionResponse::cancelled()).await;
                });
            }
        }
    }

    /// Unified side-effect executor for [`AgentSessionPhase::transition`].
    ///
    /// All lifecycle transitions (`drive_acp_turn`, `ActiveTurnGuard::drop`, `handle_pump_closed`,
    /// `handle_pump_server_stop`, `cleanup_evicted_live_session`, `cancel_acp_turn_inner_mode`)
    /// route through this single executor so process eviction, process-scoped MCP token
    /// revocation, permission cancellation, and DB/hook convergence never diverge.
    fn execute_agent_effects(
        &self,
        thread_id: &str,
        backend_kind: AcpBackendKind,
        mut live_opt: Option<&mut LiveAcpSession>,
        effects: Vec<AgentEffect>,
    ) {
        // Identify the specific message owned by this transition (if any) so stale/evicted
        // turn teardown never cancels pending permissions belonging to a newer active turn.
        let scoped_msg_id = effects.iter().find_map(|eff| match eff {
            AgentEffect::FinalizeActiveTurn { msg_id, .. }
            | AgentEffect::FinalizeAsyncMessage { msg_id, .. } => Some(msg_id.clone()),
            _ => None,
        });
        for effect in effects {
            match effect {
                AgentEffect::SendCancel => {
                    if let Some(live) = live_opt.as_deref() {
                        let drop_cancel_wire = self
                            .check_failpoint("acp.cancel.drop_wire_notification")
                            .is_err();
                        if !drop_cancel_wire {
                            let session_bg = Arc::clone(&live.session);
                            let provider_bg = live.provider_session_id.clone();
                            let spawned = self.spawn_bg(async move {
                                let _ = session_bg
                                    .session_cancel(AcpSessionCancelParams {
                                        session_id: provider_bg,
                                    })
                                    .await;
                            });
                            if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
                                let session = Arc::clone(&live.session);
                                let provider_id = live.provider_session_id.clone();
                                handle.spawn(async move {
                                    let _ = session
                                        .session_cancel(AcpSessionCancelParams {
                                            session_id: provider_id,
                                        })
                                        .await;
                                });
                            }
                        }
                    }
                }
                AgentEffect::ArmCancelSettleSignal => {
                    if let Some(live) = live_opt.as_deref_mut() {
                        live.arm_cancel_settle_signal();
                    }
                }
                AgentEffect::NotifyCancelSettled => {
                    if let Some(live) = live_opt.as_deref_mut() {
                        live.notify_cancel_settled();
                    }
                }
                AgentEffect::PauseIdleOutputForSteer | AgentEffect::ResumeIdleOutput => {
                    // Handled by `drive_acp_turn`'s `EndTurnAndPark` resume channel.
                }
                AgentEffect::SignalProcessEvicted => {
                    if let Some(live) = live_opt.as_deref() {
                        live.signal_evicted();
                        if let Ok(mut folded) = self.acp_runtime.folded_swarm_tool_calls.lock() {
                            folded.remove(&format!("__idle_session__:{}", live.acp_session_id));
                        }
                    }
                }
                AgentEffect::RevokeSessionAuth { live_process_id } => {
                    self.mcp_registry.revoke_session(&live_process_id);
                }
                AgentEffect::CancelPendingPermissions {
                    session_id: acp_session_id,
                } => {
                    // Strict lock order: `active_turns -> pending_permissions`.
                    let cancelled_responders: Vec<Arc<PermissionResponder>> = {
                        let active = self
                            .acp_runtime
                            .active_turns
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let active_owner_msg_id = active
                            .get(thread_id)
                            .map(|c| c.assistant_msg_id.as_str())
                            .filter(|mid| !mid.is_empty());
                        let mut perms = self
                            .acp_runtime
                            .pending_permissions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let mut out = Vec::new();
                        perms.retain(|_, v| {
                            let owned_by_this =
                                scoped_msg_id.as_deref() == Some(v.message_id.as_str());
                            let owned_by_newer = active_owner_msg_id
                                .is_some_and(|mid| v.message_id == mid)
                                && !owned_by_this;
                            if owned_by_newer {
                                return true;
                            }
                            let matches_target = owned_by_this
                                || v.acp_session_id == acp_session_id
                                || (live_opt.is_none() && v.thread_id == thread_id);
                            if matches_target {
                                out.push(Arc::clone(&v.responder));
                                false
                            } else {
                                true
                            }
                        });
                        out
                    };
                    self.cancel_permission_responders(cancelled_responders);
                }
                AgentEffect::FinalizeActiveTurn {
                    msg_id,
                    session_id: acp_session_id,
                    msg_status,
                    session_state,
                    error,
                    unexpected_exit,
                    preserve_merge_batch_running,
                } => {
                    self.finalize_acp_turn(
                        &msg_id,
                        thread_id,
                        &acp_session_id,
                        msg_status,
                        session_state,
                        error,
                        unexpected_exit,
                        preserve_merge_batch_running,
                    );
                }
                AgentEffect::FinalizeAsyncMessage {
                    msg_id,
                    session_id: acp_session_id,
                    msg_status,
                    session_state,
                    error,
                } => {
                    self.finalize_async_acp_message(
                        &msg_id,
                        thread_id,
                        &acp_session_id,
                        backend_kind,
                        msg_status,
                        session_state,
                        error,
                    );
                }
                AgentEffect::UpdateSessionState {
                    session_id: acp_session_id,
                    state,
                    error,
                    clear_provider_session_id,
                } => {
                    let now_ms = self.now_ms();
                    let _ = self.store.lock().unwrap().write_topic("chat", |db| {
                        if let Some(mut sess) = db.get_acp_session(&acp_session_id)? {
                            let should_update = match state {
                                AcpSessionState::Closed => {
                                    sess.state != AcpSessionState::Starting
                                        && (clear_provider_session_id
                                            || sess.state != AcpSessionState::Closed)
                                }
                                AcpSessionState::Interrupted => {
                                    sess.state != AcpSessionState::Starting
                                        && sess.state.is_active()
                                }
                                AcpSessionState::Failed => {
                                    sess.state != AcpSessionState::Starting
                                        && sess.state != AcpSessionState::Closed
                                }
                                AcpSessionState::Idle => {
                                    sess.state != AcpSessionState::Starting
                                        && sess.state != AcpSessionState::Closed
                                }
                                _ => false,
                            };
                            if should_update {
                                sess.state = state;
                                if let Some(ref err) = error {
                                    sess.last_error = Some(err.clone());
                                }
                                if clear_provider_session_id {
                                    sess.provider_session_id = None;
                                    sess.generation = sess.generation.saturating_add(1);
                                }
                                sess.updated_at = now_ms;
                                db.save_acp_session(&sess)?;
                            }
                        }
                        let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                        Ok(())
                    });
                    self.wake_runtime();
                }
            }
        }
    }

    fn cleanup_evicted_live_session(&self, mut old: LiveAcpSession, mark_session_closed: bool) {
        let thread_id = old.thread_id.clone();
        let backend_kind = old.backend_kind;
        let effects = old.phase.transition(AgentEvent::EvictNormal {
            mark_session_closed,
        });
        self.execute_agent_effects(&thread_id, backend_kind, Some(&mut old), effects);
    }

    /// Synchronously drains any already-buffered idle ACP events for `thread_id` before
    /// persisting a new user/assistant turn (`U2`/`A2`), without blocking or `.await`ing
    /// (safe on single-threaded Tokio runtimes).
    pub(crate) fn flush_buffered_idle_events_before_turn(&self, thread_id: &str) {
        let canonical_tid = bots::canonical_thread_id(thread_id);
        let idle_snapshot = {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            live_map.get(canonical_tid).and_then(|live| {
                if !live.phase.has_active_turn()
                    && !live.phase.is_dead()
                    && live.closed_reason.is_none()
                {
                    Some((
                        Arc::clone(&live.session),
                        live.acp_session_id.clone(),
                        live.backend_kind,
                        live.profile_id.clone(),
                        live.bot_id.clone(),
                        live.cwd.clone(),
                        live.suppress_unsolicited_idle,
                    ))
                } else {
                    None
                }
            })
        };
        let Some((
            session,
            acp_session_id,
            backend_kind,
            profile_id,
            bot_id,
            cwd,
            suppress_unsolicited,
        )) = idle_snapshot
        else {
            return;
        };
        while let Some(ev) = session.try_next_event() {
            match ev {
                AcpEvent::SessionUpdate(update) => {
                    if suppress_unsolicited {
                        let _ = self.maybe_record_available_commands(
                            bot_id.as_deref(),
                            backend_kind,
                            Some(&cwd),
                            &update.update,
                        );
                    } else {
                        self.handle_idle_acp_session_update(
                            canonical_tid,
                            &acp_session_id,
                            backend_kind,
                            &profile_id,
                            bot_id.as_deref(),
                            &cwd,
                            None,
                            None,
                            &update,
                        );
                    }
                }
                AcpEvent::Closed { reason } => {
                    let reason = reason.unwrap_or_else(|| "Agent session closed".to_owned());
                    let mut mode = PumpMode::Idle;
                    self.handle_pump_closed(&mut mode, canonical_tid, &acp_session_id, reason);
                    break;
                }
                AcpEvent::PermissionRequest(perm_req) => {
                    self.cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                }
                AcpEvent::ProtocolError { .. }
                | AcpEvent::Notification { .. }
                | AcpEvent::SteerBoundary => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_idle_acp_session_update(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        backend_kind: AcpBackendKind,
        profile_id: &str,
        bot_id: Option<&str>,
        cwd: &str,
        mut flush_async_msg: Option<&mut Option<String>>,
        attached_completed_msg_id: Option<&mut Option<String>>,
        update_params: &canban_acp::AcpSessionUpdateParams,
    ) {
        if self.maybe_record_available_commands(
            bot_id,
            backend_kind,
            Some(cwd),
            &update_params.update,
        ) {
            return;
        }
        if self.maybe_handle_usage_update_frame(
            thread_id,
            acp_session_id,
            backend_kind,
            update_params,
        ) {
            return;
        }

        let is_flushing_for_turn = flush_async_msg.is_some();
        let existing_async_msg = if let Some(slot) = flush_async_msg.as_deref() {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            if !live_map.contains_key(thread_id) {
                return;
            }
            slot.clone()
        } else {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            let Some(live) = live_map.get(thread_id) else {
                return;
            };
            if live.acp_session_id != acp_session_id || live.phase.has_active_turn() {
                return;
            }
            live.phase.async_msg_id().map(str::to_owned)
        };

        if let Some(ref existing_mid) = existing_async_msg {
            let idle_msg_cell = Arc::new(Mutex::new(existing_mid.clone()));
            let mut no_rotate = false;
            let idle_cancel = TurnCancelToken::new();
            match self.handle_acp_session_update(
                &idle_msg_cell,
                &mut no_rotate,
                &idle_cancel,
                thread_id,
                acp_session_id,
                backend_kind,
                update_params,
            ) {
                SessionUpdateOutcome::Applied => {
                    if !is_flushing_for_turn {
                        let now_ms = self.now_ms();
                        let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                        if let Some(live) = live_map.get_mut(thread_id)
                            && live.acp_session_id == acp_session_id
                            && live.phase.async_msg_id() == Some(existing_mid.as_str())
                        {
                            live.last_async_activity_ms = now_ms;
                        }
                        self.wake_runtime();
                    }
                    return;
                }
                SessionUpdateOutcome::NoOp => return,
                SessionUpdateOutcome::NotStreaming => {
                    if let Some(slot) = flush_async_msg.as_deref_mut() {
                        if slot.as_deref() == Some(existing_mid.as_str()) {
                            *slot = None;
                        }
                    } else {
                        let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                        if let Some(live) = live_map.get_mut(thread_id)
                            && live.acp_session_id == acp_session_id
                            && live.phase.async_msg_id() == Some(existing_mid.as_str())
                        {
                            let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
                        }
                    }
                }
            }
        }

        // Lazily create an async wakeup `ChatMessage` ONLY if `update_params` actually produces
        // meaningful parts on a new message. Updates that target an existing active `SwarmGroup`
        // (anchored on an earlier turn) are applied directly onto that swarm's owner message so
        // we NEVER create an empty ghost assistant message.
        let now_ms = self.now_ms();
        let agy_folded_entry = if backend_kind == AcpBackendKind::Agy {
            update_params
                .update
                .get("toolCallId")
                .or_else(|| update_params.update.get("tool_call_id"))
                .or_else(|| update_params.update.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|call_id| {
                    let raw_name = update_params
                        .update
                        .get("title")
                        .or_else(|| update_params.update.get("name"))
                        .and_then(Value::as_str)?;
                    let canon = canban_acp::canonical_agy_swarm_tool_name(raw_name)?;
                    Some((call_id.to_owned(), canon.to_owned()))
                })
        } else {
            None
        };
        let session_folded_key = format!("__idle_session__:{acp_session_id}");
        let mut folded_map = if backend_kind == AcpBackendKind::Agy {
            let mut guard = self.acp_runtime.folded_swarm_tool_calls.lock().unwrap();
            if let Some((ref call_id, ref canon)) = agy_folded_entry {
                guard
                    .entry(session_folded_key.clone())
                    .or_default()
                    .insert(call_id.clone(), canon.clone());
            }
            guard.get(&session_folded_key).cloned().unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        if let Some((ref call_id, ref canon)) = agy_folded_entry {
            folded_map.insert(call_id.clone(), canon.clone());
        }

        enum IdleUpdateDbResult {
            NoOp,
            ExistingOwnerUpdated {
                owner_msg: Option<ChatMessage>,
                orch_res: super::orchestration::OrchestrationApplyResult,
            },
            AttachedToPriorCompleted {
                msg: ChatMessage,
                orch_res: Option<super::orchestration::OrchestrationApplyResult>,
            },
            CreatedNewAsync {
                msg: ChatMessage,
                orch_res: Option<super::orchestration::OrchestrationApplyResult>,
            },
        }

        let canonical_tid = bots::canonical_thread_id(thread_id);
        let prev_attached_id = attached_completed_msg_id
            .as_deref()
            .and_then(|opt| opt.clone());
        let mut next_id = || self.next_id();
        let db_res = {
            let mut store = self.store.lock().unwrap();
            store
                .write_silent(|db| {
                    if db.get_chat_thread(thread_id)?.is_none() {
                        return Ok(IdleUpdateDbResult::NoOp);
                    }
                    let parent_provider_sid = db
                        .get_acp_session(acp_session_id)?
                        .and_then(|s| s.provider_session_id);
                    let thread_swarms = db.list_swarm_groups_for_thread(thread_id)?;
                    let active_swarm_ref = thread_swarms
                        .iter()
                        .rev()
                        .find(|s| s.status.is_active())
                        .or_else(|| thread_swarms.last())
                        .map(|s| s.provider_swarm_ref.clone());
                    let norm_ctx = canban_acp::NormalizeContext::for_backend(backend_kind)
                        .with_folded_tool_names(folded_map.clone())
                        .with_active_swarm_ref(active_swarm_ref)
                        .with_parent_session_id(parent_provider_sid.clone());
                    let thread_runs = db.list_agent_runs(thread_id, None, None, true)?;
                    let known_keys =
                        collect_child_run_keys(thread_runs, parent_provider_sid.as_deref());
                    let normalized = canban_acp::normalize_session_update(
                        &norm_ctx,
                        update_params,
                        &known_keys,
                        now_ms,
                    );
                    if !normalized.is_empty() {
                        // If all normalized events target an existing `SwarmGroup` on this thread
                        // (active OR already terminal, e.g. trailing `swarm(kill)`/`read_board`
                        // after workers completed), apply directly onto that swarm's owner message
                        // so we NEVER spawn an empty ghost assistant message.
                        let target_swarm = thread_swarms.iter().rev().find(|sw| {
                            normalized.iter().all(|ev| match ev {
                                canban_acp::AcpNormalizedEvent::SwarmUpsert {
                                    swarm_ref, ..
                                }
                                | canban_acp::AcpNormalizedEvent::SwarmBoardPost {
                                    swarm_ref,
                                    ..
                                } => swarm_ref == &sw.provider_swarm_ref,
                                canban_acp::AcpNormalizedEvent::AgentRunUpsert {
                                    swarm_ref,
                                    ..
                                } => swarm_ref.as_deref() == Some(sw.provider_swarm_ref.as_str()),
                                canban_acp::AcpNormalizedEvent::AgentRunStep {
                                    run_key, ..
                                } => known_keys.contains(run_key),
                            })
                        });
                        if let Some(sw) = target_swarm
                            && let Some(mut owner_msg) = db.get_chat_message(&sw.message_id)?
                        {
                            let apply_res = super::orchestration::apply_normalized_events_in_tx(
                                db,
                                thread_id,
                                &mut owner_msg,
                                Some(acp_session_id),
                                normalized,
                                now_ms,
                                &mut next_id,
                            )?;
                            let updated_owner = if apply_res.msg_changed {
                                owner_msg.updated_at = now_ms;
                                db.update_chat_message(&owner_msg)?;
                                Some(owner_msg)
                            } else {
                                None
                            };
                            return Ok(IdleUpdateDbResult::ExistingOwnerUpdated {
                                owner_msg: updated_owner,
                                orch_res: apply_res,
                            });
                        }
                    } else {
                        let mut probe_parts = Vec::new();
                        let Some(_) = apply_session_update_to_parts_with_options(
                            "__probe__",
                            &mut probe_parts,
                            &update_params.update,
                            now_ms,
                            false,
                        ) else {
                            return Ok(IdleUpdateDbResult::NoOp);
                        };
                        if probe_parts.is_empty()
                            || probe_parts.iter().all(|p| {
                                matches!(p, ChatContentPart::Plan { steps } if steps.is_empty())
                            })
                        {
                            return Ok(IdleUpdateDbResult::NoOp);
                        }
                    }

                    // Bug #2 (immutable sequences): if a newly queued turn `(U2?, A2)` has already
                    // been persisted on `thread_id` while this pre-turn unsolicited idle frame was
                    // still in flight on stdout, NEVER append a new `async_msg` at `seq > U2.seq`
                    // and NEVER retroactively shift `U2`/`A2`'s persisted sequences. Instead, attach
                    // the pre-turn unsolicited update onto the immediately preceding `Completed`
                    // assistant message (`seq < U2.seq`) in place with immutable sequences.
                    // Strict lock order: `store` (held) -> `active_turns`.
                    let queued_turn = {
                        let active = self.acp_runtime.active_turns.lock().unwrap();
                        active
                            .get(canonical_tid)
                            .filter(|ctx| !ctx.assistant_msg_id.is_empty())
                            .map(|ctx| {
                                (ctx.assistant_msg_id.clone(), ctx.trigger_message_id.clone())
                            })
                    };
                    if let Some((queued_asst_id, queued_trigger_id)) = queued_turn
                        && let Some(queued_asst) = db.get_chat_message(&queued_asst_id)?
                        && queued_asst.thread_id == thread_id
                        && queued_asst.status == ChatMessageStatus::Streaming
                        && queued_asst.parts.is_empty()
                        && queued_asst.sequence > 0
                    {
                        let mut before_seq = queued_asst.sequence;
                        if let Some(ref trig_id) = queued_trigger_id
                            && let Some(trig_msg) = db.get_chat_message(trig_id)?
                            && trig_msg.thread_id == thread_id
                            && trig_msg.sequence > 0
                            && trig_msg.sequence < before_seq
                        {
                            before_seq = trig_msg.sequence;
                        }
                        let prior_id: Option<String> = db
                            .conn
                            .query_row(
                                "SELECT id FROM chat_messages \
                                 WHERE thread_id = ?1 AND sequence < ?2 \
                                   AND sender_kind != 'user' AND status = 'completed' \
                                 ORDER BY sequence DESC LIMIT 1",
                                rusqlite::params![thread_id, before_seq as i64],
                                |r| r.get(0),
                            )
                            .ok();
                        if let Some(pid) = prior_id
                            && let Some(mut prior_msg) = db.get_chat_message(&pid)?
                        {
                            let (changed, orch_res) = if !normalized.is_empty() {
                                let apply_res =
                                    super::orchestration::apply_normalized_events_in_tx(
                                        db,
                                        thread_id,
                                        &mut prior_msg,
                                        Some(acp_session_id),
                                        normalized,
                                        now_ms,
                                        &mut next_id,
                                    )?;
                                (apply_res.msg_changed, Some(apply_res))
                            } else {
                                let is_first_attach =
                                    prev_attached_id.as_deref() != Some(prior_msg.id.as_str());
                                let update_kind = update_params
                                    .update
                                    .get("sessionUpdate")
                                    .or_else(|| update_params.update.get("session_update"))
                                    .or_else(|| update_params.update.get("type"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let is_text_update = matches!(
                                    update_kind,
                                    "agent_message_chunk" | "text_delta" | "text" | ""
                                );
                                let added_sep = if is_first_attach
                                    && is_text_update
                                    && let Some(ChatContentPart::Text { text }) =
                                        prior_msg.parts.last_mut()
                                    && !text.is_empty()
                                    && !text.ends_with('\n')
                                {
                                    text.push_str("\n\n");
                                    true
                                } else {
                                    false
                                };
                                let patch = apply_session_update_to_parts_with_options(
                                    &prior_msg.id,
                                    &mut prior_msg.parts,
                                    &update_params.update,
                                    now_ms,
                                    false,
                                );
                                if patch.is_none()
                                    && added_sep
                                    && let Some(ChatContentPart::Text { text }) =
                                        prior_msg.parts.last_mut()
                                    && text.ends_with("\n\n")
                                {
                                    let new_len = text.len().saturating_sub(2);
                                    text.truncate(new_len);
                                }
                                (patch.is_some(), None)
                            };
                            if !changed {
                                return Ok(IdleUpdateDbResult::NoOp);
                            }
                            prior_msg.updated_at =
                                prior_msg.updated_at.saturating_add(1).max(now_ms);
                            db.update_chat_message(&prior_msg)?;
                            return Ok(IdleUpdateDbResult::AttachedToPriorCompleted {
                                msg: prior_msg,
                                orch_res,
                            });
                        }
                    }

                    let sender_kind = if bot_id.is_some() {
                        ChatSenderKind::Bot
                    } else {
                        ChatSenderKind::Agent
                    };
                    let sender_id = bot_id.unwrap_or(profile_id).to_owned();
                    let msg_id = format!("msg-{}", next_id());
                    let new_msg = ChatMessage {
                        id: msg_id.clone(),
                        thread_id: thread_id.to_owned(),
                        sequence: 0,
                        client_request_key: None,
                        sender_kind,
                        sender_id,
                        profile_id: Some(profile_id.to_owned()),
                        external_sender: None,
                        parts: Vec::new(),
                        status: ChatMessageStatus::Streaming,
                        created_at: now_ms,
                        updated_at: now_ms,
                    };
                    let (mut msg, _) = db.append_chat_message(&new_msg)?;
                    let orch_res = if !normalized.is_empty() {
                        let apply_res = super::orchestration::apply_normalized_events_in_tx(
                            db,
                            thread_id,
                            &mut msg,
                            Some(acp_session_id),
                            normalized,
                            now_ms,
                            &mut next_id,
                        )?;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        Some(apply_res)
                    } else {
                        let _ = apply_session_update_to_parts_with_options(
                            &msg.id,
                            &mut msg.parts,
                            &update_params.update,
                            now_ms,
                            false,
                        );
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        None
                    };
                    Ok(IdleUpdateDbResult::CreatedNewAsync { msg, orch_res })
                })
                .unwrap_or(IdleUpdateDbResult::NoOp)
        };

        match db_res {
            IdleUpdateDbResult::NoOp => {}
            IdleUpdateDbResult::ExistingOwnerUpdated {
                owner_msg,
                orch_res,
            } => {
                if let Some(ref owner) = owner_msg {
                    self.emit_chat_delta(thread_id, owner);
                }
                for extra_msg in &orch_res.extra_updated_messages {
                    self.emit_chat_delta(thread_id, extra_msg);
                }
                if orch_res.touched_swarm_id.is_some() || orch_res.touched_run_id.is_some() {
                    let touched_swarm = orch_res.touched_swarm_id.is_some();
                    self.emit_orchestration_delta(
                        thread_id,
                        orch_res.touched_swarm_id,
                        orch_res.touched_run_id,
                        orch_res.board_head_seq,
                    );
                    self.emit("chat", None);
                    if touched_swarm {
                        let _ = self.poll_swarm_observations(thread_id);
                    }
                }
            }
            IdleUpdateDbResult::AttachedToPriorCompleted { msg, orch_res } => {
                if let Some(slot) = attached_completed_msg_id {
                    *slot = Some(msg.id.clone());
                }
                self.emit_chat_delta(thread_id, &msg);
                self.emit("chat", None);
                if let Some(res) = orch_res {
                    for extra_msg in &res.extra_updated_messages {
                        self.emit_chat_delta(thread_id, extra_msg);
                    }
                    if res.touched_swarm_id.is_some() || res.touched_run_id.is_some() {
                        let touched_swarm = res.touched_swarm_id.is_some();
                        self.emit_orchestration_delta(
                            thread_id,
                            res.touched_swarm_id,
                            res.touched_run_id,
                            res.board_head_seq,
                        );
                        if touched_swarm {
                            let _ = self.poll_swarm_observations(thread_id);
                        }
                    }
                }
            }
            IdleUpdateDbResult::CreatedNewAsync { msg, orch_res } => {
                if let Some((call_id, canon)) = agy_folded_entry {
                    self.acp_runtime
                        .folded_swarm_tool_calls
                        .lock()
                        .unwrap()
                        .entry(msg.id.clone())
                        .or_default()
                        .insert(call_id, canon);
                }

                let still_live = if let Some(slot) = flush_async_msg {
                    *slot = Some(msg.id.clone());
                    true
                } else {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if let Some(live) = live_map.get_mut(thread_id)
                        && live.acp_session_id == acp_session_id
                        && !live.phase.has_active_turn()
                    {
                        let _ = live.phase.transition(AgentEvent::AsyncMessageOpened {
                            msg_id: msg.id.clone(),
                        });
                        live.last_async_activity_ms = now_ms;
                        true
                    } else {
                        false
                    }
                };

                self.emit_chat_delta(thread_id, &msg);
                self.emit("chat", None);
                if let Some(res) = orch_res {
                    for extra_msg in &res.extra_updated_messages {
                        self.emit_chat_delta(thread_id, extra_msg);
                    }
                    if res.touched_swarm_id.is_some() || res.touched_run_id.is_some() {
                        let touched_swarm = res.touched_swarm_id.is_some();
                        self.emit_orchestration_delta(
                            thread_id,
                            res.touched_swarm_id,
                            res.touched_run_id,
                            res.board_head_seq,
                        );
                        if touched_swarm {
                            let _ = self.poll_swarm_observations(thread_id);
                        }
                    }
                }
                if !still_live {
                    self.finalize_async_acp_message(
                        &msg.id,
                        thread_id,
                        acp_session_id,
                        backend_kind,
                        ChatMessageStatus::Completed,
                        None,
                        None,
                    );
                } else {
                    self.wake_runtime();
                }
            }
        }
    }

    fn ensure_idle_async_message(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        backend_kind: AcpBackendKind,
        profile_id: &str,
        bot_id: Option<&str>,
        flush_async_msg: Option<&mut Option<String>>,
    ) -> Option<String> {
        let is_flushing = flush_async_msg.is_some();
        let existing = if let Some(slot) = flush_async_msg.as_deref() {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            if !live_map.contains_key(thread_id) {
                return None;
            }
            slot.clone()
        } else {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            let live = live_map.get(thread_id)?;
            if live.acp_session_id != acp_session_id || live.phase.has_active_turn() {
                return None;
            }
            live.phase.async_msg_id().map(str::to_owned)
        };
        if let Some(mid) = existing {
            let still_streaming = self
                .store
                .lock()
                .unwrap()
                .db()
                .get_chat_message(&mid)
                .ok()
                .flatten()
                .is_some_and(|m| m.status == ChatMessageStatus::Streaming);
            if still_streaming {
                return Some(mid);
            }
        }
        // Never allocate a new idle async message at `seq > U2.sequence` once a new turn has
        // already been queued on `thread_id` (Bug #2 immutable sequence order).
        if is_flushing || self.acp_runtime.has_active_turn(thread_id) {
            return None;
        }

        let now_ms = self.now_ms();
        let sender_kind = if bot_id.is_some() {
            ChatSenderKind::Bot
        } else {
            ChatSenderKind::Agent
        };
        let sender_id = bot_id.unwrap_or(profile_id).to_owned();
        let new_msg = ChatMessage {
            id: format!("msg-{}", self.next_id()),
            thread_id: thread_id.to_owned(),
            sequence: 0,
            client_request_key: None,
            sender_kind,
            sender_id,
            profile_id: Some(profile_id.to_owned()),
            external_sender: None,
            parts: Vec::new(),
            status: ChatMessageStatus::Streaming,
            created_at: now_ms,
            updated_at: now_ms,
        };
        let inserted = self
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| {
                if db.get_chat_thread(thread_id)?.is_none() {
                    return Ok(None);
                }
                let (msg, _) = db.append_chat_message(&new_msg)?;
                Ok(Some(msg))
            })
            .ok()
            .flatten()?;

        let still_live = if let Some(slot) = flush_async_msg {
            *slot = Some(inserted.id.clone());
            true
        } else {
            let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
            if let Some(live) = live_map.get_mut(thread_id)
                && live.acp_session_id == acp_session_id
                && !live.phase.has_active_turn()
            {
                let _ = live.phase.transition(AgentEvent::AsyncMessageOpened {
                    msg_id: inserted.id.clone(),
                });
                live.last_async_activity_ms = now_ms;
                true
            } else {
                false
            }
        };
        self.emit_chat_delta(thread_id, &inserted);
        if !still_live {
            self.finalize_async_acp_message(
                &inserted.id,
                thread_id,
                acp_session_id,
                backend_kind,
                ChatMessageStatus::Completed,
                None,
                None,
            );
            return None;
        }
        self.wake_runtime();
        Some(inserted.id)
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_async_acp_message(
        &self,
        msg_id: &str,
        thread_id: &str,
        acp_session_id: &str,
        backend_kind: AcpBackendKind,
        msg_status: ChatMessageStatus,
        target_sess_state: Option<AcpSessionState>,
        error: Option<String>,
    ) {
        if msg_status == ChatMessageStatus::Completed && backend_kind == AcpBackendKind::Agy {
            let _ = self.poll_swarm_observations(thread_id);
        }
        self.acp_runtime
            .folded_swarm_tool_calls
            .lock()
            .unwrap()
            .remove(msg_id);
        let cancelled_responders: Vec<Arc<PermissionResponder>> = {
            // Strict lock order: `active_turns -> pending_permissions`.
            let active_turn_present = self
                .acp_runtime
                .active_turns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(thread_id);
            let mut perms = self
                .acp_runtime
                .pending_permissions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            perms.retain(|_, v| {
                if v.message_id == msg_id
                    || (!active_turn_present
                        && matches!(
                            target_sess_state,
                            Some(AcpSessionState::Closed | AcpSessionState::Failed)
                        )
                        && v.acp_session_id == acp_session_id)
                {
                    out.push(Arc::clone(&v.responder));
                    false
                } else {
                    true
                }
            });
            out
        };
        let now_ms = self.now_ms();
        let (final_msg, orch_reconciled, orch_updated_msgs) = {
            let mut store = self.store.lock().unwrap();
            store
                .write_topic("chat", |db| {
                    let mut finalized = None;
                    if let Some(mut msg) = db.get_chat_message(msg_id)?
                        && msg.status == ChatMessageStatus::Streaming
                    {
                        // Supersede any still-open permission actions specifically bound to this
                        // async wakeup message and sync their inline ActionCard statuses.
                        let _ = db.conn.execute(
                            "UPDATE pending_actions SET status = 'superseded', resolved_at = ?1 \
                             WHERE status = 'open' AND kind = 'permission' AND message_id = ?2",
                            rusqlite::params![now_ms as i64, msg_id],
                        )?;
                        for part in &mut msg.parts {
                            if let ChatContentPart::ActionCard(card) = part
                                && card.status == "open"
                            {
                                card.status = "superseded".to_owned();
                            }
                        }
                        if msg_status == ChatMessageStatus::Failed
                            && msg.parts.is_empty()
                            && let Some(ref err_text) = error
                            && !err_text.trim().is_empty()
                        {
                            msg.parts.push(ChatContentPart::Text {
                                text: err_text.trim().to_owned(),
                            });
                        }
                        msg.status = msg_status;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        finalized = Some(msg);
                    }
                    if let Some(new_state) = target_sess_state
                        && let Some(mut sess) = db.get_acp_session(acp_session_id)?
                    {
                        let should_update = match new_state {
                            AcpSessionState::Idle => {
                                sess.state != AcpSessionState::Starting
                                    && sess.state != AcpSessionState::Closed
                            }
                            AcpSessionState::Closed => {
                                sess.state != AcpSessionState::Starting
                                    && sess.state != AcpSessionState::Closed
                            }
                            AcpSessionState::Failed => {
                                sess.state != AcpSessionState::Starting
                                    && sess.state != AcpSessionState::Closed
                            }
                            AcpSessionState::Interrupted => {
                                sess.state != AcpSessionState::Starting && sess.state.is_active()
                            }
                            _ => false,
                        };
                        if should_update {
                            sess.state = new_state;
                            if new_state == AcpSessionState::Failed {
                                sess.last_error = error.clone();
                            }
                            sess.updated_at = now_ms;
                            db.save_acp_session(&sess)?;
                        }
                    }
                    let (orch_count, orch_msgs) = if finalized.is_some() {
                        if msg_status == ChatMessageStatus::Completed {
                            db.settle_completed_turn_orchestration(
                                thread_id,
                                msg_id,
                                acp_session_id,
                                now_ms,
                            )?
                        } else if target_sess_state.is_some() {
                            let reason =
                                error.as_deref().unwrap_or("Async agent wakeup interrupted");
                            db.reconcile_orchestration_for_thread(
                                thread_id,
                                Some(acp_session_id),
                                now_ms,
                                reason,
                            )?
                        } else {
                            (0, Vec::new())
                        }
                    } else {
                        (0, Vec::new())
                    };
                    let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                    let refreshed = if let Some(msg) = finalized {
                        Some(db.get_chat_message(msg_id)?.unwrap_or(msg))
                    } else {
                        None
                    };
                    Ok((refreshed, orch_count, orch_msgs))
                })
                .unwrap_or((None, 0, Vec::new()))
        };
        self.cancel_permission_responders(cancelled_responders);
        if let Some(ref msg) = final_msg {
            self.emit_chat_delta(thread_id, msg);
            for extra in &orch_updated_msgs {
                if extra.id != msg.id {
                    self.emit_chat_delta(thread_id, extra);
                }
            }
            if orch_reconciled > 0 || !orch_updated_msgs.is_empty() {
                self.emit_orchestration_delta(thread_id, None, None, None);
            }
            if msg_status == ChatMessageStatus::Completed {
                self.deliver_channel_outbound_reply(thread_id, msg);
                let preview = msg
                    .preview_text(160)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Bot update completed".to_owned());
                self.dispatch_web_push(WebPushMessage {
                    title: "Bot reply".to_owned(),
                    body: preview,
                    url: crate::web_push::build_deep_link(&[("thread", thread_id)]),
                    tag: Some(format!("thread:{thread_id}")),
                });
            } else {
                self.clear_pending_channel_reply_target(&msg.id);
            }
        }
        self.wake_runtime();
    }

    /// Computes the earliest deterministic virtual-clock deadline (`ms`) at which an open idle
    /// async wakeup `ChatMessage` will become eligible for settlement in `AppServer::tick()`.
    pub(crate) fn idle_async_acp_settle_deadline(&self) -> Option<u64> {
        let candidates: Vec<(String, String, u64)> = {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            live_map
                .values()
                .filter_map(|live| {
                    if !live.phase.has_active_turn()
                        && let Some(mid) = live.phase.async_msg_id()
                    {
                        Some((
                            live.acp_session_id.clone(),
                            mid.to_owned(),
                            live.last_async_activity_ms,
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        };
        if candidates.is_empty() {
            return None;
        }
        let open_perm_sessions: std::collections::BTreeSet<String> = self
            .acp_runtime
            .pending_permissions
            .lock()
            .unwrap()
            .values()
            .map(|p| p.acp_session_id.clone())
            .collect();
        let store = self.store.lock().unwrap();
        let db = store.db();
        let mut earliest: Option<u64> = None;
        for (acp_session_id, msg_id, last_activity_ms) in candidates {
            if open_perm_sessions.contains(&acp_session_id) {
                continue;
            }
            let Ok(Some(msg)) = db.get_chat_message(&msg_id) else {
                continue;
            };
            if msg.status != ChatMessageStatus::Streaming || message_has_open_action_card(&msg) {
                continue;
            }
            let settle_ms = if message_has_running_tool_call(&msg) {
                IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS
            } else {
                IDLE_ASYNC_MSG_SETTLE_MS
            };
            let deadline = last_activity_ms.saturating_add(settle_ms);
            earliest = Some(earliest.map_or(deadline, |e| e.min(deadline)));
        }
        earliest
    }

    /// Deterministically settles open idle async wakeup `ChatMessage` rows whose warm ACP
    /// sessions have been quiescent for `IDLE_ASYNC_MSG_SETTLE_MS` (with no open permission
    /// actions and no still-running tool calls, or after `IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS`).
    /// Driven purely by `self.now_ms()` from `AppServer::tick()`.
    pub(crate) fn settle_idle_async_acp_messages(&self) -> Result<usize> {
        let now_ms = self.now_ms();
        let candidates: Vec<(String, String, AcpBackendKind, String, u64)> = {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            live_map
                .values()
                .filter_map(|live| {
                    if !live.phase.has_active_turn()
                        && let Some(mid) = live.phase.async_msg_id()
                    {
                        Some((
                            live.thread_id.clone(),
                            live.acp_session_id.clone(),
                            live.backend_kind,
                            mid.to_owned(),
                            live.last_async_activity_ms,
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        };
        if candidates.is_empty() {
            return Ok(0);
        }

        let mut settled = 0usize;
        for (thread_id, acp_session_id, backend_kind, async_msg_id, last_activity_ms) in candidates
        {
            if now_ms.saturating_sub(last_activity_ms) < IDLE_ASYNC_MSG_SETTLE_MS {
                continue;
            }
            let has_live_perm = self
                .acp_runtime
                .pending_permissions
                .lock()
                .unwrap()
                .values()
                .any(|p| p.acp_session_id == acp_session_id || p.message_id == async_msg_id);
            if has_live_perm {
                continue;
            }

            enum SettleInspect {
                ClearStale,
                Wait,
                Ready(u64),
            }

            let inspect = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                match db.get_chat_message(&async_msg_id)? {
                    None => SettleInspect::ClearStale,
                    Some(msg) if msg.status != ChatMessageStatus::Streaming => {
                        SettleInspect::ClearStale
                    }
                    Some(msg) if message_has_open_action_card(&msg) => SettleInspect::Wait,
                    Some(msg) => {
                        let has_db_open_perm = db
                            .list_pending_actions(Some(PendingActionStatus::Open), 200)?
                            .iter()
                            .any(|a| {
                                a.kind == "permission"
                                    && (a.message_id.as_deref() == Some(async_msg_id.as_str())
                                        || a.acp_session_id.as_deref()
                                            == Some(acp_session_id.as_str()))
                            });
                        if has_db_open_perm {
                            SettleInspect::Wait
                        } else if message_has_running_tool_call(&msg) {
                            SettleInspect::Ready(IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS)
                        } else {
                            SettleInspect::Ready(IDLE_ASYNC_MSG_SETTLE_MS)
                        }
                    }
                }
            };

            let required_settle_ms = match inspect {
                SettleInspect::ClearStale => {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if let Some(live) = live_map.get_mut(&thread_id)
                        && live.acp_session_id == acp_session_id
                        && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                    {
                        let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
                    }
                    continue;
                }
                SettleInspect::Wait => continue,
                SettleInspect::Ready(ms) => ms,
            };

            if now_ms.saturating_sub(last_activity_ms) < required_settle_ms {
                continue;
            }

            let claimed = {
                let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                if let Some(live) = live_map.get_mut(&thread_id)
                    && !live.phase.has_active_turn()
                    && live.acp_session_id == acp_session_id
                    && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                    && now_ms.saturating_sub(live.last_async_activity_ms) >= required_settle_ms
                {
                    let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
                    true
                } else {
                    false
                }
            };
            if !claimed {
                continue;
            }

            self.finalize_async_acp_message(
                &async_msg_id,
                &thread_id,
                &acp_session_id,
                backend_kind,
                ChatMessageStatus::Completed,
                Some(AcpSessionState::Idle),
                None,
            );
            settled += 1;
        }
        Ok(settled)
    }

    /// Finalizes `old_msg` (`Completed` if non-empty, `Interrupted` if empty so zero empty
    /// `Completed` ghost row is ever persisted) and appends a fresh `Streaming` assistant
    /// message at the next thread sequence (`strictly > steer_user.sequence`).
    fn rotate_streaming_message_in_tx(
        db: canban_storage::Db<'_>,
        old_msg: &mut ChatMessage,
        now_ms: u64,
        next_id: &mut impl FnMut() -> String,
    ) -> Result<(ChatMessage, ChatMessage)> {
        old_msg.status = if !old_msg.parts.is_empty() {
            ChatMessageStatus::Completed
        } else {
            ChatMessageStatus::Interrupted
        };
        old_msg.updated_at = now_ms;
        db.update_chat_message(old_msg)?;
        let finalized_old = old_msg.clone();
        let new_msg = ChatMessage {
            id: format!("msg-{}", next_id()),
            thread_id: old_msg.thread_id.clone(),
            sequence: 0,
            client_request_key: None,
            sender_kind: old_msg.sender_kind,
            sender_id: old_msg.sender_id.clone(),
            profile_id: old_msg.profile_id.clone(),
            external_sender: None,
            parts: Vec::new(),
            status: ChatMessageStatus::Streaming,
            created_at: now_ms,
            updated_at: now_ms,
        };
        let (saved_new, _) = db.append_chat_message(&new_msg)?;
        Ok((finalized_old, saved_new))
    }

    /// Returns `true` when `update` is a `tool_call_update` targeting an existing
    /// `ChatContentPart::ToolCall` already present on `parts`, so a post-boundary completion
    /// update for a pre-steer tool updates that tool in-place instead of splitting/duplicating
    /// it onto a rotated message.
    fn updates_existing_tool_call_on_msg(update: &Value, parts: &[ChatContentPart]) -> bool {
        let kind = update
            .get("sessionUpdate")
            .or_else(|| update.get("kind"))
            .or_else(|| update.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind != "tool_call_update" {
            return false;
        }
        let Some(call_id) = update
            .get("toolCallId")
            .or_else(|| update.get("tool_call_id"))
            .or_else(|| update.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        parts
            .iter()
            .any(|p| matches!(p, ChatContentPart::ToolCall { id, .. } if id == call_id))
    }

    /// Rotates the active streaming assistant message if `pending_steer_rotate` is armed before
    /// attaching a post-steer `PermissionRequest` or `ProtocolError` system note.
    fn maybe_rotate_active_turn_message(
        &self,
        msg_id_cell: &Arc<Mutex<String>>,
        pending_steer_rotate: &mut bool,
        cancel: &TurnCancelToken,
        thread_id: &str,
    ) {
        if !*pending_steer_rotate {
            return;
        }
        if cancel.is_cancelled() {
            *pending_steer_rotate = false;
            return;
        }
        let now_ms = self.now_ms();
        let mut next_id = || self.next_id();
        let rotated = {
            let mut store = self.store.lock().unwrap();
            if cancel.is_cancelled() {
                *pending_steer_rotate = false;
                None
            } else {
                let old_msg_id = msg_id_cell
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let res = store.write_silent(|db| {
                    let Some(mut old_msg) = db.get_chat_message(&old_msg_id)? else {
                        return Ok(None);
                    };
                    if old_msg.status != ChatMessageStatus::Streaming {
                        return Ok(None);
                    }
                    Self::rotate_streaming_message_in_tx(db, &mut old_msg, now_ms, &mut next_id)
                        .map(Some)
                });
                match res {
                    Ok(Some((old_msg, new_msg))) => {
                        self.acp_runtime.commit_turn_message_rotation(
                            thread_id,
                            msg_id_cell,
                            &old_msg.id,
                            &new_msg.id,
                        );
                        *pending_steer_rotate = false;
                        Some((old_msg, new_msg))
                    }
                    _ => None,
                }
            }
        };
        if let Some((old_msg, new_msg)) = rotated {
            self.migrate_channel_reply_target_on_rotate(thread_id, &old_msg, &new_msg.id);
            // Emit the new `Streaming` message before the finalized old message so UI streaming
            // indicators and queue auto-drain never flicker across native steer rotation.
            if !cancel.is_cancelled() {
                self.emit_chat_delta(thread_id, &new_msg);
            }
            self.emit_chat_delta(thread_id, &old_msg);
            self.emit("chat", None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_acp_session_update(
        &self,
        msg_id_cell: &Arc<Mutex<String>>,
        pending_steer_rotate: &mut bool,
        cancel: &TurnCancelToken,
        thread_id: &str,
        acp_session_id: &str,
        backend_kind: AcpBackendKind,
        update_params: &canban_acp::AcpSessionUpdateParams,
    ) -> SessionUpdateOutcome {
        if self.maybe_handle_usage_update_frame(
            thread_id,
            acp_session_id,
            backend_kind,
            update_params,
        ) {
            return SessionUpdateOutcome::NoOp;
        }
        let now_ms = self.now_ms();
        let agy_folded_entry = if backend_kind == AcpBackendKind::Agy {
            update_params
                .update
                .get("toolCallId")
                .or_else(|| update_params.update.get("tool_call_id"))
                .or_else(|| update_params.update.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|call_id| {
                    let raw_name = update_params
                        .update
                        .get("title")
                        .or_else(|| update_params.update.get("name"))
                        .and_then(Value::as_str)?;
                    let canon = canban_acp::canonical_agy_swarm_tool_name(raw_name)?;
                    Some((call_id.to_owned(), canon.to_owned()))
                })
        } else {
            None
        };
        let mut next_id = || self.next_id();

        let (outcome, patch_opt, full_msg_opt, orch_res, rotated) = {
            let mut store = self.store.lock().unwrap();
            if cancel.is_cancelled() {
                *pending_steer_rotate = false;
            }
            let cur_msg_id = msg_id_cell
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let folded_map = if backend_kind == AcpBackendKind::Agy {
                let mut guard = self.acp_runtime.folded_swarm_tool_calls.lock().unwrap();
                if let Some((ref call_id, ref canon)) = agy_folded_entry {
                    guard
                        .entry(cur_msg_id.clone())
                        .or_default()
                        .insert(call_id.clone(), canon.clone());
                }
                guard.get(&cur_msg_id).cloned().unwrap_or_default()
            } else {
                BTreeMap::new()
            };
            let should_rotate = *pending_steer_rotate && !cancel.is_cancelled();
            let tx_res = store.write_silent(|db| {
                let Some(mut msg) = db.get_chat_message(&cur_msg_id)? else {
                    return Ok((SessionUpdateOutcome::NotStreaming, None, None, None, None));
                };
                if msg.status != ChatMessageStatus::Streaming {
                    return Ok((SessionUpdateOutcome::NotStreaming, None, None, None, None));
                }

                let parent_provider_sid = db
                    .get_acp_session(acp_session_id)?
                    .and_then(|s| s.provider_session_id);
                let thread_swarms = db.list_swarm_groups_for_thread(thread_id)?;
                let active_swarm_ref = thread_swarms
                    .iter()
                    .rev()
                    .find(|s| s.status.is_active())
                    .map(|s| s.provider_swarm_ref.clone());
                let norm_ctx = canban_acp::NormalizeContext::for_backend(backend_kind)
                    .with_folded_tool_names(folded_map.clone())
                    .with_active_swarm_ref(active_swarm_ref)
                    .with_parent_session_id(parent_provider_sid.clone());

                let thread_runs = db.list_agent_runs(thread_id, None, None, true)?;
                let known_keys =
                    collect_child_run_keys(thread_runs, parent_provider_sid.as_deref());
                let normalized = canban_acp::normalize_session_update(
                    &norm_ctx,
                    update_params,
                    &known_keys,
                    now_ms,
                );
                if !normalized.is_empty() {
                    if should_rotate {
                        // Do not rotate onto an empty assistant message when every normalized
                        // event only updates an already-known pre-steer swarm or standalone
                        // subagent run; keep `pending_steer_rotate` armed for actual post-steer
                        // content or newly spawned orchestration.
                        let targets_existing_orchestration_only =
                            normalized.iter().all(|ev| match ev {
                                canban_acp::AcpNormalizedEvent::SwarmUpsert {
                                    swarm_ref, ..
                                }
                                | canban_acp::AcpNormalizedEvent::SwarmBoardPost {
                                    swarm_ref,
                                    ..
                                } => thread_swarms
                                    .iter()
                                    .any(|sw| sw.provider_swarm_ref == *swarm_ref),
                                canban_acp::AcpNormalizedEvent::AgentRunUpsert {
                                    key,
                                    swarm_ref,
                                    child_session_id,
                                    ..
                                } => {
                                    known_keys.contains(key)
                                        || child_session_id
                                            .as_deref()
                                            .is_some_and(|cs| known_keys.contains(cs))
                                        || swarm_ref.as_deref().is_some_and(|sr| {
                                            thread_swarms
                                                .iter()
                                                .any(|sw| sw.provider_swarm_ref == sr)
                                        })
                                }
                                canban_acp::AcpNormalizedEvent::AgentRunStep {
                                    run_key, ..
                                } => known_keys.contains(run_key),
                            });
                        if !targets_existing_orchestration_only {
                            let (finalized_old, mut new_msg) =
                                Self::rotate_streaming_message_in_tx(
                                    db,
                                    &mut msg,
                                    now_ms,
                                    &mut next_id,
                                )?;
                            let apply_res = super::orchestration::apply_normalized_events_in_tx(
                                db,
                                thread_id,
                                &mut new_msg,
                                Some(acp_session_id),
                                normalized,
                                now_ms,
                                &mut next_id,
                            )?;
                            if apply_res.msg_changed {
                                new_msg.updated_at = now_ms;
                                db.update_chat_message(&new_msg)?;
                            }
                            return Ok((
                                SessionUpdateOutcome::Applied,
                                None,
                                Some(new_msg.clone()),
                                Some(apply_res),
                                Some((finalized_old, new_msg)),
                            ));
                        }
                    }
                    let apply_res = super::orchestration::apply_normalized_events_in_tx(
                        db,
                        thread_id,
                        &mut msg,
                        Some(acp_session_id),
                        normalized,
                        now_ms,
                        &mut next_id,
                    )?;
                    let updated_msg = if apply_res.msg_changed {
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        Some(msg)
                    } else {
                        None
                    };
                    return Ok((
                        SessionUpdateOutcome::Applied,
                        None,
                        updated_msg,
                        Some(apply_res),
                        None,
                    ));
                }

                if should_rotate
                    && !Self::updates_existing_tool_call_on_msg(&update_params.update, &msg.parts)
                {
                    // Only rotate onto a fresh post-steer assistant message when the update
                    // produces actual visible/structured parts (ignoring `usage_update` or
                    // no-op frames so zero empty ghost message is ever created, and updating
                    // pre-steer `ToolCall`s in-place on `msg` without splitting them).
                    let mut probe_parts = Vec::new();
                    if apply_session_update_to_parts_with_options(
                        "__probe__",
                        &mut probe_parts,
                        &update_params.update,
                        now_ms,
                        false,
                    )
                    .is_none()
                    {
                        return Ok((SessionUpdateOutcome::NoOp, None, None, None, None));
                    }
                    let (finalized_old, mut new_msg) =
                        Self::rotate_streaming_message_in_tx(db, &mut msg, now_ms, &mut next_id)?;
                    let _ = apply_session_update_to_parts_with_options(
                        &new_msg.id,
                        &mut new_msg.parts,
                        &update_params.update,
                        now_ms,
                        false,
                    );
                    new_msg.updated_at = now_ms;
                    db.update_chat_message(&new_msg)?;
                    return Ok((
                        SessionUpdateOutcome::Applied,
                        None,
                        Some(new_msg.clone()),
                        None,
                        Some((finalized_old, new_msg)),
                    ));
                }

                // `normalize_session_update` above is authoritative for subagent/swarm
                // classification (including `pi` capability gating), so disable legacy
                // subagent heuristics on fallback.
                if let Some(patch) = apply_session_update_to_parts_with_options(
                    &cur_msg_id,
                    &mut msg.parts,
                    &update_params.update,
                    now_ms,
                    false,
                ) {
                    msg.updated_at = now_ms;
                    db.update_chat_message(&msg)?;
                    Ok((SessionUpdateOutcome::Applied, Some(patch), None, None, None))
                } else {
                    Ok((SessionUpdateOutcome::NoOp, None, None, None, None))
                }
            });
            match tx_res {
                Ok((outcome, patch_opt, full_msg_opt, orch_res, rotated)) => {
                    if let Some((ref old_msg, ref new_msg)) = rotated {
                        // Commit in-memory rotation STILL HOLDING `store.lock()` so no
                        // concurrent turn settlement, guard drop, or fallback can observe
                        // a half-rotated state.
                        self.acp_runtime.commit_turn_message_rotation(
                            thread_id,
                            msg_id_cell,
                            &old_msg.id,
                            &new_msg.id,
                        );
                        *pending_steer_rotate = false;
                    }
                    (outcome, patch_opt, full_msg_opt, orch_res, rotated)
                }
                Err(_) => (SessionUpdateOutcome::NoOp, None, None, None, None),
            }
        };

        if let Some((ref old_msg, ref new_msg)) = rotated {
            self.migrate_channel_reply_target_on_rotate(thread_id, old_msg, &new_msg.id);
            // Emit the newly created `Streaming` message (with first post-steer content already
            // populated) BEFORE the finalized superseded message so Desktop/Mobile UI streaming
            // state and queue auto-drain never flicker across native steer rotation.
            if !cancel.is_cancelled() {
                self.emit_chat_delta(thread_id, new_msg);
            }
            self.emit_chat_delta(thread_id, old_msg);
            self.emit("chat", None);
        } else if let Some(patch) = patch_opt {
            self.emit_chat_delta_patch(thread_id, &patch);
        } else if let Some(msg) = full_msg_opt {
            self.emit_chat_delta(thread_id, &msg);
        }
        if let Some(res) = orch_res {
            for extra_msg in &res.extra_updated_messages {
                if rotated.as_ref().is_none_or(|(old_m, new_m)| {
                    extra_msg.id != old_m.id && extra_msg.id != new_m.id
                }) {
                    self.emit_chat_delta(thread_id, extra_msg);
                }
            }
            if res.touched_swarm_id.is_some() || res.touched_run_id.is_some() {
                let touched_swarm = res.touched_swarm_id.is_some();
                self.emit_orchestration_delta(
                    thread_id,
                    res.touched_swarm_id,
                    res.touched_run_id,
                    res.board_head_seq,
                );
                self.emit("chat", None);
                if touched_swarm {
                    let _ = self.poll_swarm_observations(thread_id);
                }
            }
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_acp_permission_request(
        &self,
        acp_session_id: &str,
        thread: &ChatThread,
        msg_id: &str,
        bot_id: Option<&str>,
        source_trust: SourceTrust,
        cancel: &TurnCancelToken,
        is_idle_async: bool,
        perm_req: AcpPermissionRequest,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let now_ms = self.now_ms();
        let action_id = format!("act-{}", self.next_id());
        let title = perm_req
            .params
            .tool_call
            .get("title")
            .or_else(|| perm_req.params.tool_call.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Permission required".to_owned());
        let body = extract_permission_body(&perm_req.params.tool_call, &title);

        let options_card: Vec<ActionCardOption> = perm_req
            .params
            .options
            .iter()
            .map(|o| {
                let style = match o.kind.as_str() {
                    "allow_once" => "primary",
                    "allow_always" => "secondary",
                    "reject_once" | "reject_always" => "danger",
                    _ => "secondary",
                };
                ActionCardOption {
                    id: o.option_id.clone(),
                    label: o.name.clone(),
                    style: Some(style.to_owned()),
                }
            })
            .collect();

        let resource_ref = match &thread.owner {
            canban_bots::ThreadOwner::Bot { .. } => None,
            canban_bots::ThreadOwner::Resource(r) => Some(r.clone()),
        };

        let payload = json!({
            "acp_request_id": perm_req.id,
            "session_id": perm_req.params.session_id,
            "tool_call": perm_req.params.tool_call,
            "options": perm_req.params.options,
        });

        let pending = PendingAction {
            id: action_id.clone(),
            host_id: "local".to_owned(),
            kind: "permission".to_owned(),
            status: PendingActionStatus::Open,
            thread_id: thread.id.clone(),
            message_id: Some(msg_id.to_owned()),
            bot_id: bot_id.map(str::to_owned),
            scope_id: thread.scope_id.clone(),
            resource_ref: resource_ref.clone(),
            acp_session_id: Some(acp_session_id.to_owned()),
            source_trust,
            title: title.clone(),
            payload: payload.clone(),
            expires_at: None,
            created_at: now_ms,
            resolved_at: None,
            resolved_by: None,
            resolution_request_key: None,
            resolution: None,
            host_offline: false,
        };

        // Persist PendingAction BEFORE pausing/registering the responder so crash recovery
        // always observes durable state.
        let perm_correlation = canban_acp::extract_permission_parent_correlation(&perm_req.params);
        let (updated_msg, correlated_run_delta) = {
            let mut store = self.store.lock().unwrap();
            store
                .write_topic("chat", |db| {
                    if cancel.is_cancelled() {
                        return Ok((None, None));
                    }
                    let Some(mut msg) = db.get_chat_message(msg_id)? else {
                        return Ok((None, None));
                    };
                    if msg.status != ChatMessageStatus::Streaming {
                        return Ok((None, None));
                    }
                    if let Some(mut sess) = db.get_acp_session(acp_session_id)? {
                        if is_idle_async && sess.state == AcpSessionState::Starting {
                            return Ok((None, None));
                        }
                        sess.state = AcpSessionState::WaitingPermission;
                        sess.updated_at = now_ms;
                        db.save_acp_session(&sess)?;
                    }
                    db.save_pending_action(&pending)?;
                    msg.parts.push(ChatContentPart::ActionCard(ActionCard {
                        action_id: action_id.clone(),
                        kind: "permission".to_owned(),
                        title,
                        body,
                        status: "open".to_owned(),
                        options: options_card,
                        resource_ref,
                        payload,
                    }));
                    let correlated = if let Some(ref corr) = perm_correlation {
                        super::orchestration::correlate_permission_to_agent_run_in_tx(
                            db, &thread.id, &mut msg, corr, &action_id, now_ms,
                        )?
                    } else {
                        None
                    };
                    msg.updated_at = now_ms;
                    db.update_chat_message(&msg)?;
                    Ok((Some(msg), correlated))
                })
                .unwrap_or((None, None))
        };

        let Some(msg) = updated_msg else {
            if is_idle_async {
                self.cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
            }
            return;
        };

        self.acp_runtime.pending_permissions.lock().unwrap().insert(
            action_id,
            Arc::new(PendingPermissionEntry {
                acp_session_id: acp_session_id.to_owned(),
                thread_id: thread.id.clone(),
                message_id: msg_id.to_owned(),
                responder: Arc::new(perm_req.responder),
                options: perm_req.params.options,
            }),
        );

        self.emit_chat_delta(&thread.id, &msg);
        if let Some((swarm_id, run_id)) = correlated_run_delta {
            self.emit_orchestration_delta(&thread.id, swarm_id, Some(run_id), None);
        }
        self.dispatch_web_push(WebPushMessage {
            title: "Action required".to_owned(),
            body: pending.title.clone(),
            url: crate::web_push::build_deep_link(&[
                ("thread", &thread.id),
                ("action", &pending.id),
            ]),
            tag: Some(format!("action:{}", pending.id)),
        });
    }

    /// Responds to a live ACP `session/request_permission` after `action.resolve` CAS wins.
    pub(crate) fn resolve_acp_permission(
        &self,
        action: &PendingAction,
        resolution: &Value,
    ) -> Result<bool> {
        let entry = self
            .acp_runtime
            .pending_permissions
            .lock()
            .unwrap()
            .remove(&action.id);
        let Some(entry) = entry else {
            return Ok(false);
        };

        let response = if let Some(option_id) = resolution
            .get("option_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            AcpPermissionResponse::selected(option_id)
        } else if resolution.get("approved").and_then(Value::as_bool) == Some(true)
            || resolution.get("decision").and_then(Value::as_str) == Some("approve")
        {
            let chosen = entry
                .options
                .iter()
                .find(|o| o.kind.contains("allow") || o.option_id.contains("allow"))
                .or_else(|| entry.options.first())
                .map(|o| o.option_id.clone())
                .unwrap_or_else(|| "allow_once".to_owned());
            AcpPermissionResponse::selected(chosen)
        } else {
            AcpPermissionResponse::cancelled()
        };

        let now_ms = self.now_ms();
        let _ = self.store.lock().unwrap().write_topic("chat", |db| {
            if let Some(mut sess) = db.get_acp_session(&entry.acp_session_id)?
                && sess.state == AcpSessionState::WaitingPermission
            {
                sess.state = AcpSessionState::Running;
                sess.updated_at = now_ms;
                db.save_acp_session(&sess)?;
            }
            Ok(())
        });

        let touched_idle_async = {
            let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
            if let Some(live) = live_map.get_mut(&entry.thread_id)
                && live.acp_session_id == entry.acp_session_id
                && !live.phase.has_active_turn()
                && live.phase.async_msg_id().is_some()
            {
                live.last_async_activity_ms = now_ms;
                true
            } else {
                false
            }
        };
        if touched_idle_async {
            self.wake_runtime();
        }

        let responder = Arc::clone(&entry.responder);
        let bg_response = response.clone();
        let spawned = self.spawn_bg(async move {
            let _ = responder.respond(bg_response).await;
        });
        if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
            let responder = Arc::clone(&entry.responder);
            handle.spawn(async move {
                let _ = responder.respond(response).await;
            });
        }
        Ok(true)
    }

    /// Returns whether `thread_id` currently holds a warm in-memory ACP session.
    pub fn has_live_acp_session(&self, thread_id: &str) -> bool {
        let thread_id = bots::canonical_thread_id(thread_id);
        self.acp_runtime.has_live_session(thread_id)
    }

    /// Read-only inspection of `thread_id`'s current live ACP session phase (for DST/oracle).
    pub fn live_acp_session_phase(
        &self,
        thread_id: &str,
    ) -> Option<crate::agent_state_machine::AgentSessionPhase> {
        self.acp_runtime.live_session_phase(thread_id)
    }

    /// Read-only snapshot of all live ACP sessions for DST/oracle live-DB parity checks.
    pub fn live_acp_session_snapshots(
        &self,
    ) -> Vec<(
        String,
        String,
        String,
        crate::agent_state_machine::AgentSessionPhase,
    )> {
        self.acp_runtime.live_session_snapshots()
    }

    /// Returns the number of active MCP bearer tokens in the server's token registry.
    pub fn active_mcp_token_count(&self) -> usize {
        self.mcp_registry.active_token_count()
    }

    /// Returns `true` if `raw_token` is currently valid in the server's MCP token registry.
    pub fn verify_mcp_token(&self, raw_token: &str) -> bool {
        self.mcp_registry.verify(raw_token).is_ok()
    }

    /// Evicts any warm ACP session for `thread_id`, signals forced abort to any in-flight
    /// prompt loop, and revokes its MCP token. Used by `chat.new_context`, explicit rotation,
    /// and shutdown/error cleanup (NOT by normal `chat.cancel` / `chat.steer`).
    pub fn evict_live_session(&self, thread_id: &str) {
        let thread_id = bots::canonical_thread_id(thread_id);
        let removed = self
            .acp_runtime
            .live_sessions
            .lock()
            .unwrap()
            .remove(thread_id);
        if let Some(old) = removed {
            self.cleanup_evicted_live_session(old, true);
        }
    }

    /// Evicts any warm ACP sessions whose persisted `acp_sessions` row has been removed from DB
    /// (for example after `project.archive` or `project.delete` cascades project bot/card rows).
    pub(crate) fn evict_orphaned_live_sessions(&self) {
        let candidates: Vec<(String, String)> = {
            let live = self.acp_runtime.live_sessions.lock().unwrap();
            live.iter()
                .map(|(tid, sess)| (tid.clone(), sess.acp_session_id.clone()))
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let orphaned: Vec<String> = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            candidates
                .into_iter()
                .filter(|(_, sid)| db.get_acp_session(sid).ok().flatten().is_none())
                .map(|(tid, _)| tid)
                .collect()
        };
        for tid in orphaned {
            self.evict_live_session(&tid);
        }
    }

    /// Cancels any active turns and evicts all warm live ACP sessions bound to `card_id`
    /// (including `thread:card:{card_id}`, workflow-bound threads for the card, and any live
    /// session whose persisted `ChatThread` owner is this card).
    pub fn evict_live_sessions_for_card(&self, card_id: &str) {
        let mut thread_ids = vec![format!("thread:card:{card_id}")];
        for tid in self.acp_runtime.active_threads_for_card_workflows(card_id) {
            if !thread_ids.contains(&tid) {
                thread_ids.push(tid);
            }
        }
        let live_tids: Vec<String> = {
            let live = self.acp_runtime.live_sessions.lock().unwrap();
            live.keys().cloned().collect()
        };
        if !live_tids.is_empty() {
            let store = self.store.lock().unwrap();
            let db = store.db();
            for tid in live_tids {
                if thread_ids.contains(&tid) {
                    continue;
                }
                if let Ok(Some(thread)) = db.get_chat_thread(&tid)
                    && matches!(
                        &thread.owner,
                        canban_bots::ThreadOwner::Resource(r)
                            if r.kind == "card" && r.id == card_id
                    )
                {
                    thread_ids.push(tid);
                }
            }
        }
        for tid in thread_ids {
            let _ = self.cancel_acp_turn(&tid);
            self.evict_live_session(&tid);
        }
    }

    /// Cancels any active turns and evicts all warm live ACP sessions whose `cwd` resides
    /// under `dir` (for example when a worktree is removed or garbage-collected).
    pub fn evict_live_sessions_under_dir(&self, dir: &Path) {
        if dir.as_os_str().is_empty() {
            return;
        }
        let canonical_dir = dir.canonicalize().ok();
        let matching: Vec<String> = {
            let live = self.acp_runtime.live_sessions.lock().unwrap();
            live.iter()
                .filter_map(|(tid, sess)| {
                    if sess.cwd.is_empty() {
                        return None;
                    }
                    let cwd_path = Path::new(&sess.cwd);
                    let under = cwd_path.starts_with(dir)
                        || canonical_dir.as_ref().is_some_and(|cdir| {
                            cwd_path.starts_with(cdir)
                                || cwd_path
                                    .canonicalize()
                                    .ok()
                                    .is_some_and(|ccwd| ccwd.starts_with(cdir))
                        });
                    under.then(|| tid.clone())
                })
                .collect()
        };
        for tid in matching {
            let _ = self.cancel_acp_turn(&tid);
            self.evict_live_session(&tid);
        }
    }

    /// Cancels an active ACP turn on `thread_id`, marks partial streaming messages `interrupted`,
    /// supersedes open permission actions for that session, and frees the slot while keeping a
    /// healthy warm ACP child process and its MCP token alive for fast warm reuse on the next turn.
    pub fn cancel_acp_turn(&self, thread_id: &str) -> Result<bool> {
        let thread_lock = self.acp_runtime.thread_lock(thread_id);
        let _thread_guard = thread_lock.lock().unwrap();
        self.cancel_acp_turn_inner(thread_id)
    }

    pub(crate) fn cancel_acp_turn_inner(&self, thread_id: &str) -> Result<bool> {
        let (cancelled, _) = self.cancel_acp_turn_inner_mode(thread_id, CancelMode::Cancel)?;
        Ok(cancelled)
    }

    /// Resolves the effective `(backend_kind, profile_id, effective_orchestrator)` configured for
    /// `thread_id` under current DB/config state without mutating or tainting any live session.
    fn resolve_thread_live_session_target(
        &self,
        thread_id: &str,
        bot_override: Option<&str>,
        profile_override: Option<&str>,
    ) -> Option<(
        AcpBackendKind,
        String,
        Option<canban_bots::OrchestratorConfig>,
    )> {
        let config = self.config();
        let default_agent = self.default_acp_agent();
        let raw_req_profile = profile_override
            .map(str::trim)
            .map(|s| s.trim_start_matches('@'))
            .filter(|s| !s.is_empty());
        let (thread, bot_opt, matched_via_role_alias, req_profile_id) = {
            let store = self.store.lock().ok()?;
            let db = store.db();
            let thread = db.get_chat_thread(thread_id).ok()??;
            let profile_bot_match = if bot_override.is_none()
                && let Some(candidate) = raw_req_profile
            {
                let cbid = bots::canonical_bot_id(candidate);
                db.get_bot(cbid)
                    .ok()
                    .flatten()
                    .or_else(|| db.get_bot_by_slug(cbid).ok().flatten())
            } else {
                None
            };
            let req_profile_id = raw_req_profile
                .filter(|rp| profile_bot_match.is_some() || !canban_types::is_legacy_role_id(rp));
            let role_free_runtime = bot_override.is_none() && req_profile_id.is_some();
            let (bot_opt, matched_via_role_alias) = if let Some(found) = profile_bot_match {
                (Some(found), true)
            } else if role_free_runtime {
                (None, false)
            } else if let Some(bid) =
                bot_override
                    .or(thread.bot_id.as_deref())
                    .or(match &thread.owner {
                        canban_bots::ThreadOwner::Bot { bot_id } => Some(bot_id.as_str()),
                        canban_bots::ThreadOwner::Resource(_) => None,
                    })
            {
                let cbid = bots::canonical_bot_id(bid);
                let found = db
                    .get_bot(cbid)
                    .ok()
                    .flatten()
                    .or_else(|| db.get_bot_by_slug(cbid).ok().flatten());
                (found, false)
            } else {
                (None, false)
            };
            (thread, bot_opt, matched_via_role_alias, req_profile_id)
        };

        let req_matches_bot_alias = bot_opt
            .as_ref()
            .is_some_and(|b| req_profile_id.is_some_and(|rp| rp == b.id || rp == b.slug));
        let thread_acp_agent = thread
            .acp_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s));
        let bot_agent = || {
            bot_opt
                .as_ref()
                .map(|b| {
                    let agent = b.acp_agent.trim();
                    if !agent.is_empty() {
                        agent
                    } else {
                        b.profile_id.trim()
                    }
                })
                .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
        };
        let resolved_profile_id =
            if matched_via_role_alias || req_matches_bot_alias || req_profile_id.is_none() {
                thread_acp_agent
                    .or_else(bot_agent)
                    .or(req_profile_id.filter(|rp| !canban_types::is_legacy_role_id(rp)))
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_agent.clone())
            } else {
                req_profile_id
                    .or(thread_acp_agent)
                    .or_else(bot_agent)
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_agent.clone())
            };
        let profile = self
            .resolve_acp_runtime(&config, &resolved_profile_id)
            .ok()?;
        let backend_kind =
            canban_runtimes::acp_backend_for_runtime(&profile).map(map_profile_backend)?;
        let resolved_session = self.resolve_session_target(
            &config,
            &thread,
            bot_opt.as_ref(),
            backend_kind,
            Some(&profile),
            &default_agent,
        );
        Some((
            backend_kind,
            profile.id,
            resolved_session.effective_orchestrator,
        ))
    }

    /// Attempts to claim a live `RunningPrompt` (or pipelined `SteeringNative`) session for native
    /// in-turn steering (Codex `turn/steer` or `Agy` concurrent `session/prompt` baton-handoff)
    /// without cancelling or respawning the process.
    ///
    /// Returns `Some(NativeSteerClaim)` when the live session supports native steer, is not
    /// invalidated, has no open `pending_permissions` for this thread/session/turn, and matches
    /// the thread's current configured engine/profile/orchestrator and any caller overrides.
    pub(crate) fn try_claim_native_steer(
        &self,
        thread_id: &str,
        bot_override: Option<&str>,
        profile_override: Option<&str>,
        cwd_override: Option<&str>,
    ) -> Option<NativeSteerClaim> {
        let thread_id = bots::canonical_thread_id(thread_id);
        {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            let entry = live_map.get(thread_id)?;
            if !entry.phase.can_native_steer() || entry.closed_reason.is_some() {
                return None;
            }
        }
        let (desired_backend, desired_profile, desired_orchestrator) =
            self.resolve_thread_live_session_target(thread_id, bot_override, profile_override)?;

        // Strict lock order: `thread_lock` (caller) -> `active_turns` -> `live_sessions` ->
        // `pending_permissions`. Capture the claimed turn's cancellation token so an explicit
        // `chat.cancel` settling quickly before `spawn_native_steer_or_fallback` runs can never
        // resurrect the cancelled turn.
        let active_turns = self.acp_runtime.active_turns.lock().unwrap();
        let turn_cancel = active_turns.get(thread_id).map(|c| c.cancel.clone());
        if turn_cancel
            .as_ref()
            .is_some_and(TurnCancelToken::is_cancelled)
        {
            return None;
        }
        let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
        let entry = live_map.get_mut(thread_id)?;
        if !entry.phase.can_native_steer() || entry.closed_reason.is_some() {
            return None;
        }
        if entry.backend_kind != desired_backend || entry.profile_id != desired_profile {
            return None;
        }
        if desired_backend == AcpBackendKind::Agy
            && entry.active_orchestrator != desired_orchestrator
        {
            return None;
        }
        if let Some(bid) = bot_override
            && entry.bot_id.as_deref() != Some(bots::canonical_bot_id(bid))
        {
            return None;
        }
        if let Some(pid) = profile_override
            && entry.profile_id != pid
        {
            return None;
        }
        if let Some(cwd) = cwd_override
            && entry.cwd != cwd
        {
            return None;
        }
        let active_msg_id = entry.phase.active_msg_id()?.to_owned();
        let turn_msg_cell = Arc::clone(entry.active_msg_id_cell.as_ref()?);
        if let Some(ctx) = active_turns.get(thread_id)
            && !ctx.assistant_msg_id.is_empty()
            && ctx.assistant_msg_id != active_msg_id
        {
            return None;
        }
        // Do NOT send native steer (especially concurrent `session/prompt` on `Agy`) into an
        // unanswered `session/request_permission`.
        {
            let perms = self.acp_runtime.pending_permissions.lock().unwrap();
            let has_open_permission = perms.values().any(|p| {
                p.thread_id == thread_id
                    || p.acp_session_id == entry.acp_session_id
                    || p.message_id == active_msg_id
            });
            if has_open_permission {
                return None;
            }
        }
        let _ = entry.phase.transition(AgentEvent::RequestNativeSteer);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let prev_steer_done = entry.native_steer_tail.replace(done_rx);
        Some(NativeSteerClaim {
            session: Arc::clone(&entry.session),
            provider_session_id: entry.provider_session_id.clone(),
            turn_msg_cell,
            turn_cancel,
            prev_steer_done,
            done_tx,
        })
    }

    /// Releases a claimed native steer transition back to `RunningPrompt` when DB persistence
    /// failed or resolved idempotently without dispatching a steer RPC.
    pub(crate) fn release_native_steer_claim(&self, thread_id: &str) {
        let thread_id = bots::canonical_thread_id(thread_id);
        let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
        if let Some(entry) = live_map.get_mut(thread_id) {
            let _ = entry.phase.transition(AgentEvent::NativeSteerFailed);
        }
    }

    /// Executes an already-claimed native steer RPC asynchronously, falling back seamlessly to
    /// cancel-then-prompt (preserving all inherited hooks) if the backend rejects native steer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_native_steer_or_fallback(
        self: &Arc<Self>,
        handle: tokio::runtime::Handle,
        thread_id: String,
        claim: NativeSteerClaim,
        steer_params: AcpSessionSteerParams,
        fallback_turn_req: SessionTurnRequest,
    ) {
        let server = Arc::clone(self);
        let handle_for_fallback = handle.clone();
        handle.spawn(async move {
            let NativeSteerClaim {
                session,
                turn_msg_cell,
                turn_cancel,
                prev_steer_done,
                done_tx,
                ..
            } = claim;
            let _done_tx = done_tx;
            if let Some(prev) = prev_steer_done {
                let _ = prev.await;
            }
            // If an explicit `chat.cancel` cancelled this turn while we waited in FIFO order
            // (even if the cancel already settled the session back to `Idle`), abort cleanly
            // without sending a stale steer or resurrecting the cancelled turn.
            if turn_cancel
                .as_ref()
                .is_some_and(TurnCancelToken::is_cancelled)
            {
                return;
            }
            {
                let live_map = server.acp_runtime.live_sessions.lock().unwrap();
                if let Some(live) = live_map.get(&thread_id)
                    && live
                        .active_msg_id_cell
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c, &turn_msg_cell))
                    && live.phase.is_cancelling()
                {
                    return;
                }
            }
            match session.session_steer(steer_params).await {
                Ok(_) => {
                    let mut live_map = server.acp_runtime.live_sessions.lock().unwrap();
                    if let Some(live) = live_map.get_mut(&thread_id)
                        && live
                            .active_msg_id_cell
                            .as_ref()
                            .is_some_and(|c| Arc::ptr_eq(c, &turn_msg_cell))
                    {
                        let _ = live.phase.transition(AgentEvent::NativeSteerSucceeded);
                    }
                }
                Err(_) => {
                    // Fallback to cancel-then-prompt (or immediate warm prompt if turn just ended),
                    // inheriting any active workflow/delegation/merge-batch hooks.
                    // Acquire `thread_lock` BEFORE transitioning `NativeSteerFailed` so no
                    // concurrent `chat.steer` can claim a second native steer before we cancel.
                    let thread_lock = server.acp_runtime.thread_lock(&thread_id);
                    let _thread_guard = thread_lock.lock().unwrap();
                    let explicitly_cancelled = turn_cancel
                        .as_ref()
                        .is_some_and(TurnCancelToken::is_cancelled)
                        || {
                            let mut live_map = server.acp_runtime.live_sessions.lock().unwrap();
                            if let Some(live) = live_map.get_mut(&thread_id)
                                && live
                                    .active_msg_id_cell
                                    .as_ref()
                                    .is_some_and(|c| Arc::ptr_eq(c, &turn_msg_cell))
                            {
                                if live.phase.is_cancelling() {
                                    true
                                } else {
                                    let _ = live.phase.transition(AgentEvent::NativeSteerFailed);
                                    if matches!(live.phase, AgentSessionPhase::RunningPrompt { .. })
                                    {
                                        let _ =
                                            live.pump_cmd_tx.send(AcpPumpCmd::DisarmSteerRotate);
                                    }
                                    false
                                }
                            } else {
                                false
                            }
                        };
                    if explicitly_cancelled {
                        return;
                    }
                    let current_msg_id = turn_msg_cell
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    // Guard against stale-claim race: if a newer turn has already superseded
                    // `current_msg_id` on this thread, abort the stale fallback without clobbering it.
                    if server.is_turn_superseded(&thread_id, &current_msg_id) {
                        return;
                    }
                    // Guard against archived threads and explicitly interrupted turns (defense in
                    // depth if `chat.cancel` settled to `Idle` before fallback ran).
                    let abort_fallback = {
                        let store = server.store.lock().unwrap();
                        let archived = store
                            .db()
                            .get_chat_thread(&thread_id)
                            .ok()
                            .flatten()
                            .is_some_and(|th| th.archived);
                        let claimed_interrupted = turn_cancel.is_none()
                            && store
                                .db()
                                .get_chat_message(&current_msg_id)
                                .ok()
                                .flatten()
                                .is_some_and(|m| m.status == ChatMessageStatus::Interrupted);
                        archived || claimed_interrupted
                    };
                    if abort_fallback {
                        return;
                    }
                    server.ensure_card_worktree_for_thread(
                        &thread_id,
                        fallback_turn_req.cwd.as_deref(),
                    );
                    let Ok((_, inherited, cancel)) = server.cancel_acp_turn_and_reserve_steer(
                        &thread_id,
                        fallback_turn_req
                            .bot_id
                            .as_deref()
                            .map(|b| bots::canonical_bot_id(b).to_owned()),
                    ) else {
                        return;
                    };
                    struct FallbackHooksGuard<'a> {
                        server: &'a AppServer,
                        hooks: Option<InheritedTurnHooks>,
                    }
                    impl Drop for FallbackHooksGuard<'_> {
                        fn drop(&mut self) {
                            if let Some(hooks) = self.hooks.take()
                                && !hooks.is_empty()
                            {
                                self.server.fire_inherited_hooks_interrupted(hooks);
                            }
                        }
                    }
                    struct FallbackSlotGuard<'a> {
                        server: &'a AppServer,
                        thread_id: String,
                        armed: bool,
                    }
                    impl Drop for FallbackSlotGuard<'_> {
                        fn drop(&mut self) {
                            if self.armed {
                                self.server
                                    .acp_runtime
                                    .release_active_turn(&self.thread_id, "");
                            }
                        }
                    }
                    let mut hooks_guard = FallbackHooksGuard {
                        server: &server,
                        hooks: (!inherited.is_empty()).then_some(inherited),
                    };
                    let mut slot_guard = FallbackSlotGuard {
                        server: &server,
                        thread_id: thread_id.clone(),
                        armed: true,
                    };
                    // Injectable DST concurrency seam: simulate a competing turn attempting to
                    // acquire `active_turns[thread_id]` immediately after steer cancel. With
                    // atomic slot reservation, the competitor is cleanly rejected as busy.
                    let _sim_competitor = if server
                        .check_failpoint("acp.steer.concurrent_competitor_after_cancel")
                        .is_err()
                    {
                        server
                            .acp_runtime
                            .try_acquire_active_turn(&thread_id, None, Vec::new(), None, None, None)
                            .ok()
                            .map(|_| FallbackSlotGuard {
                                server: &server,
                                thread_id: thread_id.clone(),
                                armed: true,
                            })
                    } else {
                        None
                    };
                    if _sim_competitor.is_some() {
                        return;
                    }
                    let mut req = fallback_turn_req;
                    if let Some(wf) = hooks_guard.hooks.as_ref().and_then(|h| h.workflow.as_ref()) {
                        req.workflow_run_id = Some(wf.workflow_run_id.clone());
                        req.workflow_step_key = Some(wf.workflow_step_key.clone());
                        req.workflow_visit = wf.visit;
                        req.card_id = wf.card_id.clone();
                    }
                    if let Some(mb) = hooks_guard
                        .hooks
                        .as_ref()
                        .and_then(|h| h.merge_batch.as_ref())
                    {
                        req.merge_batch_id = Some(mb.batch_id.clone());
                    }
                    if let Ok(prepared) = server.prepare_acp_turn(&req) {
                        slot_guard.armed = false;
                        let inherited = hooks_guard.hooks.take().unwrap_or_default();
                        server.spawn_prepared_acp_turn_with_hooks(
                            handle_for_fallback,
                            req,
                            prepared,
                            cancel,
                            inherited,
                            None,
                        );
                    }
                }
            }
        });
    }

    /// Returns `true` if a newer turn has already reserved or started on `thread_id`
    /// (`active_turns` or `live_sessions`), strictly honoring lock order
    /// `active_turns -> live_sessions` (safe to call while holding `store.lock()`).
    pub(crate) fn is_turn_superseded(&self, thread_id: &str, assistant_msg_id: &str) -> bool {
        let superseded_in_active = self
            .acp_runtime
            .active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(thread_id)
            .is_some_and(|c| c.assistant_msg_id != assistant_msg_id);
        let superseded_in_live = self
            .acp_runtime
            .live_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(thread_id)
            .and_then(|l| l.phase.active_msg_id())
            .is_some_and(|mid| mid != assistant_msg_id);
        superseded_in_active || superseded_in_live
    }

    /// Fires extracted [`InheritedTurnHooks`] as `Interrupted` if a steering replacement turn
    /// fails to launch after extracting them.
    pub(crate) fn fire_inherited_hooks_interrupted(&self, hooks: InheritedTurnHooks) {
        if let Some(hook) = hooks.delegation {
            self.apply_delegation_writeback(
                &hook,
                "interrupted",
                None,
                Some("Delegated turn cancelled".to_owned()),
            );
        }
        if let Some(wf_hook) = hooks.workflow {
            self.apply_workflow_turn_outcome(
                &wf_hook,
                ChatMessageStatus::Interrupted,
                None,
                Some("Workflow bot turn cancelled".to_owned()),
            );
        }
        if let Some(mb_hook) = hooks.merge_batch {
            self.apply_merge_batch_turn_outcome(
                &mb_hook,
                ChatMessageStatus::Interrupted,
                Some("Merge batch turn cancelled".to_owned()),
                false,
            );
        }
    }

    /// Atomically cancels any active turn on `thread_id` in `CancelMode::Steer` AND reserves the
    /// replacement turn's `active_turns[thread_id]` slot in the same mutex critical section so
    /// `active_turns[thread_id]` NEVER has a `None` gap while `session/cancel` is in flight.
    pub(crate) fn cancel_acp_turn_and_reserve_steer(
        &self,
        thread_id: &str,
        bot_id: Option<String>,
    ) -> Result<(bool, InheritedTurnHooks, TurnCancelToken)> {
        let (cancelled, hooks, token_opt) = self.cancel_acp_turn_inner_mode_with_reserve(
            thread_id,
            CancelMode::Steer,
            Some(bot_id),
        )?;
        Ok((
            cancelled,
            hooks,
            token_opt.expect("steer slot reservation must return a TurnCancelToken"),
        ))
    }

    pub(crate) fn cancel_acp_turn_inner_mode(
        &self,
        thread_id: &str,
        mode: CancelMode,
    ) -> Result<(bool, InheritedTurnHooks)> {
        let (cancelled, hooks, _) =
            self.cancel_acp_turn_inner_mode_with_reserve(thread_id, mode, None)?;
        Ok((cancelled, hooks))
    }

    fn cancel_acp_turn_inner_mode_with_reserve(
        &self,
        thread_id: &str,
        mode: CancelMode,
        reserve_bot_id: Option<Option<String>>,
    ) -> Result<(bool, InheritedTurnHooks, Option<TurnCancelToken>)> {
        let thread_id = bots::canonical_thread_id(thread_id);
        let for_steer = mode == CancelMode::Steer;
        let now_ms = self.now_ms();
        struct ReserveSlotGuard<'a> {
            server: &'a AppServer,
            thread_id: String,
            armed: bool,
        }
        impl Drop for ReserveSlotGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.server
                        .acp_runtime
                        .release_active_turn(&self.thread_id, "");
                }
            }
        }
        let mut replacement_token = None;
        let mut reserve_guard = ReserveSlotGuard {
            server: self,
            thread_id: thread_id.to_owned(),
            armed: false,
        };
        let removed_active = {
            let mut active = self.acp_runtime.active_turns.lock().unwrap();
            let prev = active.remove(thread_id);
            if let Some(bot_id) = reserve_bot_id {
                let token = TurnCancelToken::new();
                active.insert(
                    thread_id.to_owned(),
                    ActiveTurnContext {
                        assistant_msg_id: String::new(),
                        trigger_message_id: None,
                        bot_id,
                        delegation_chain: prev
                            .as_ref()
                            .map(|c| c.delegation_chain.clone())
                            .unwrap_or_default(),
                        workflow_run_id: prev.as_ref().and_then(|c| c.workflow_run_id.clone()),
                        workflow_step_key: prev.as_ref().and_then(|c| c.workflow_step_key.clone()),
                        card_id: prev.as_ref().and_then(|c| c.card_id.clone()),
                        cancel: token.clone(),
                    },
                );
                replacement_token = Some(token);
                reserve_guard.armed = true;
            }
            prev
        };
        let mut explicit_msg_ids: Vec<String> = Vec::new();
        let mut inherited = InheritedTurnHooks::default();
        if let Some(ref ctx) = removed_active {
            if !ctx.assistant_msg_id.is_empty() {
                explicit_msg_ids.push(ctx.assistant_msg_id.clone());
            }
            ctx.cancel.cancel();
            if for_steer {
                inherited.delegation_chain = ctx.delegation_chain.clone();
            }
        }
        let (
            had_active_live,
            cancel_effects,
            cancel_backend,
            cancel_session_info,
            live_active_msg_id,
        ) = {
            let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
            if let Some(entry) = live_map.get_mut(thread_id)
                && (entry.phase.has_active_turn() || entry.phase.async_msg_id().is_some())
            {
                let active_mid = entry.phase.active_msg_id().map(str::to_owned);
                if let Some(ref mid) = active_mid {
                    if !explicit_msg_ids.iter().any(|m| m == mid) {
                        explicit_msg_ids.push(mid.clone());
                    }
                    self.acp_runtime
                        .folded_swarm_tool_calls
                        .lock()
                        .unwrap()
                        .remove(mid);
                }
                if let Some(async_mid) = entry.phase.async_msg_id() {
                    if !explicit_msg_ids.iter().any(|m| m == async_mid) {
                        explicit_msg_ids.push(async_mid.to_owned());
                    }
                    self.acp_runtime
                        .folded_swarm_tool_calls
                        .lock()
                        .unwrap()
                        .remove(async_mid);
                }
                let effs = entry
                    .phase
                    .transition(AgentEvent::RequestCancel { for_steer });
                for eff in &effs {
                    if matches!(eff, AgentEffect::ArmCancelSettleSignal) {
                        entry.arm_cancel_settle_signal();
                    }
                }
                let info = (
                    Arc::clone(&entry.session),
                    entry.provider_session_id.clone(),
                );
                (true, effs, Some(entry.backend_kind), Some(info), active_mid)
            } else {
                (false, Vec::new(), None, None, None)
            }
        };

        // Execute non-mutating effects (`SendCancel`, `CancelPendingPermissions`,
        // `FinalizeAsyncMessage`) outside the `live_sessions` lock.
        if let Some((session, provider_id)) = cancel_session_info {
            for eff in &cancel_effects {
                if matches!(eff, AgentEffect::SendCancel) {
                    // Injectable DST fault seam: simulate an unresponsive ACP child that ignores
                    // `session/cancel`, exercising the bounded settle timeout + cold respawn fallback.
                    let drop_cancel_wire = self
                        .check_failpoint("acp.cancel.drop_wire_notification")
                        .is_err();
                    if !drop_cancel_wire {
                        let session_bg = Arc::clone(&session);
                        let provider_bg = provider_id.clone();
                        let spawned = self.spawn_bg(async move {
                            let _ = session_bg
                                .session_cancel(AcpSessionCancelParams {
                                    session_id: provider_bg,
                                })
                                .await;
                        });
                        if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
                            let session = Arc::clone(&session);
                            let provider_id = provider_id.clone();
                            handle.spawn(async move {
                                let _ = session
                                    .session_cancel(AcpSessionCancelParams {
                                        session_id: provider_id,
                                    })
                                    .await;
                            });
                        }
                    }
                }
            }
        }
        if let Some(bk) = cancel_backend {
            let remaining: Vec<AgentEffect> = cancel_effects
                .into_iter()
                .filter(|e| {
                    !matches!(
                        e,
                        AgentEffect::SendCancel | AgentEffect::ArmCancelSettleSignal
                    )
                })
                .collect();
            self.execute_agent_effects(thread_id, bk, None, remaining);
        }

        // Remove any in-memory permission responders bound to this thread and respond cancelled
        // so an idle or active ACP child never hangs waiting for a superseded permission reply.
        let cancelled_responders: Vec<Arc<PermissionResponder>> = {
            let mut perms = self.acp_runtime.pending_permissions.lock().unwrap();
            let mut out = Vec::new();
            perms.retain(|_, v| {
                if v.thread_id == thread_id {
                    out.push(Arc::clone(&v.responder));
                    false
                } else {
                    true
                }
            });
            out
        };
        self.cancel_permission_responders(cancelled_responders);

        let (cancelled, interrupted_msgs, reconciled_orch_count, orch_updated_msgs) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                let mut changed = had_active_live || removed_active.is_some();
                let mut interrupted = Vec::new();
                let msgs = db.list_recent_chat_messages(thread_id, 50)?;
                for mut msg in msgs {
                    if msg.status == ChatMessageStatus::Streaming {
                        msg.status = ChatMessageStatus::Interrupted;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        interrupted.push(msg);
                        changed = true;
                    }
                }
                // Also explicitly interrupt any active/async message IDs tracked in memory even if
                // more than 50 messages were appended since that turn began.
                for mid in &explicit_msg_ids {
                    if interrupted.iter().any(|m| m.id == *mid) {
                        continue;
                    }
                    if let Some(mut msg) = db.get_chat_message(mid)?
                        && msg.status == ChatMessageStatus::Streaming
                    {
                        msg.status = ChatMessageStatus::Interrupted;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        interrupted.push(msg);
                        changed = true;
                    }
                }
                if db.mark_active_acp_sessions_interrupted_for_thread(thread_id, now_ms)? > 0 {
                    changed = true;
                }
                let (orch_reconciled, orch_msgs) = db.reconcile_orchestration_for_thread(
                    thread_id,
                    None,
                    now_ms,
                    "Turn cancelled",
                )?;
                if orch_reconciled > 0 || !orch_msgs.is_empty() {
                    changed = true;
                }
                let superseded_perms = db.supersede_orphaned_permission_actions(now_ms)?;
                if superseded_perms > 0 {
                    changed = true;
                }
                // Refresh interrupted messages so emitted chat.delta reflects reconciled inline parts
                // (orchestration updates and superseded permission ActionCards).
                for msg in &mut interrupted {
                    if let Some(refreshed) = db.get_chat_message(&msg.id)? {
                        *msg = refreshed;
                    } else if let Some(refreshed) = orch_msgs.iter().find(|m| m.id == msg.id) {
                        *msg = refreshed.clone();
                    }
                }
                Ok((changed, interrupted, orch_reconciled, orch_msgs))
            })?;
        for msg in &interrupted_msgs {
            self.clear_pending_channel_reply_target(&msg.id);
            self.emit_chat_delta(thread_id, msg);
            if let Some(hook) = self.acp_runtime.take_delegation_writeback(&msg.id) {
                if for_steer {
                    inherited.delegation = Some(hook);
                } else {
                    self.apply_delegation_writeback(
                        &hook,
                        "interrupted",
                        msg.preview_text(400),
                        Some("Delegated turn cancelled".to_owned()),
                    );
                }
            }
            if let Some(wf_hook) = self.acp_runtime.take_workflow_hook(&msg.id) {
                if for_steer {
                    inherited.workflow = Some(wf_hook);
                } else {
                    self.apply_workflow_turn_outcome(
                        &wf_hook,
                        ChatMessageStatus::Interrupted,
                        msg.preview_text(400),
                        Some("Workflow bot turn cancelled".to_owned()),
                    );
                }
            }
            if let Some(mb_hook) = self.acp_runtime.take_merge_batch_hook(&msg.id) {
                if for_steer {
                    inherited.merge_batch = Some(mb_hook);
                } else {
                    self.apply_merge_batch_turn_outcome(
                        &mb_hook,
                        ChatMessageStatus::Interrupted,
                        Some("Merge batch turn cancelled".to_owned()),
                        false,
                    );
                }
            }
        }
        // Also check `removed_active.assistant_msg_id` and `live_active_msg_id` in case the
        // previous turn's message was already finalized or not in `interrupted_msgs` while hooks
        // were still registered.
        if for_steer {
            for candidate_mid in removed_active
                .as_ref()
                .map(|c| c.assistant_msg_id.as_str())
                .filter(|s| !s.is_empty())
                .into_iter()
                .chain(live_active_msg_id.as_deref())
            {
                if inherited.delegation.is_none() {
                    inherited.delegation =
                        self.acp_runtime.take_delegation_writeback(candidate_mid);
                }
                if inherited.workflow.is_none() {
                    inherited.workflow = self.acp_runtime.take_workflow_hook(candidate_mid);
                }
                if inherited.merge_batch.is_none() {
                    inherited.merge_batch = self.acp_runtime.take_merge_batch_hook(candidate_mid);
                }
            }
        }
        if reserve_guard.armed {
            let mut active = self.acp_runtime.active_turns.lock().unwrap();
            if let Some(ctx) = active.get_mut(thread_id)
                && ctx.assistant_msg_id.is_empty()
            {
                if !inherited.delegation_chain.is_empty() {
                    ctx.delegation_chain = inherited.delegation_chain.clone();
                }
                if let Some(ref wf) = inherited.workflow {
                    ctx.workflow_run_id = Some(wf.workflow_run_id.clone());
                    ctx.workflow_step_key = Some(wf.workflow_step_key.clone());
                    ctx.card_id = wf.card_id.clone();
                }
            }
            // Ownership of the reserved slot now transfers to the caller.
            reserve_guard.armed = false;
        }
        for msg in &orch_updated_msgs {
            if !interrupted_msgs.iter().any(|m| m.id == msg.id) {
                self.emit_chat_delta(thread_id, msg);
            }
        }
        if reconciled_orch_count > 0 || !orch_updated_msgs.is_empty() {
            self.emit_orchestration_delta(thread_id, None, None, None);
        }
        if cancelled {
            self.wake_runtime();
        }
        Ok((cancelled, inherited, replacement_token))
    }

    /// Cancels any active ACP turn associated with `workflow_run_id`.
    pub fn cancel_workflow_turns(&self, workflow_run_id: &str) -> bool {
        let threads = self
            .acp_runtime
            .active_threads_for_workflow_run(workflow_run_id);
        let mut any = false;
        for tid in threads {
            if self.cancel_acp_turn(&tid).unwrap_or(false) {
                any = true;
            }
        }
        any
    }

    /// Cancels any active workflow-bound ACP turn associated with `card_id`.
    pub fn cancel_card_workflow_turns(&self, card_id: &str) -> bool {
        let threads = self.acp_runtime.active_threads_for_card_workflows(card_id);
        let mut any = false;
        for tid in threads {
            if self.cancel_acp_turn(&tid).unwrap_or(false) {
                any = true;
            }
        }
        any
    }

    /// Drops the warm session for `thread_id` and marks `provider_session_id` cleared so the
    /// next turn starts a fresh `session/new` with `ContextCompactionBuilder`.
    pub fn reset_thread_context(&self, thread_id: &str) -> Result<u64> {
        let thread_id = bots::canonical_thread_id(thread_id);
        let thread_lock = self.acp_runtime.thread_lock(thread_id);
        let _thread_guard = thread_lock.lock().unwrap();
        let _ = self.cancel_acp_turn_inner(thread_id)?;
        self.evict_live_session(thread_id);
        let now_ms = self.now_ms();
        let next_gen = self.store.lock().unwrap().write_topic("chat", |db| {
            let thread = match db.get_chat_thread(thread_id)? {
                Some(th) => th,
                None => {
                    if let Some(card_id) = thread_id.strip_prefix("thread:card:")
                        && let Ok(card) = db.get::<Card>(card_id)
                    {
                        let created =
                            crate::chat::build_default_card_thread(thread_id, &card, now_ms);
                        db.save_chat_thread(&created)?;
                        created
                    } else {
                        anyhow::bail!("Chat thread not found: {thread_id}");
                    }
                }
            };
            let prev = db.latest_acp_session_for_thread(&thread.id)?;
            let prev_id_to_clear = prev.as_ref().map(|s| s.id.clone());
            let next_generation = prev.as_ref().map_or(2, |s| s.generation.saturating_add(1));
            if let Some(mut sess) = prev {
                sess.provider_session_id = None;
                sess.state = AcpSessionState::Closed;
                sess.generation = next_generation;
                sess.updated_at = now_ms;
                db.save_acp_session(&sess)?;
            } else {
                let sentinel = AcpSessionRecord {
                    id: format!("acp-{}", self.next_id()),
                    thread_id: thread.id.clone(),
                    profile_id: String::new(),
                    backend_kind: String::new(),
                    provider_session_id: None,
                    cwd: String::new(),
                    state: AcpSessionState::Closed,
                    owner: thread.owner.clone(),
                    generation: next_generation,
                    last_error: None,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                db.save_acp_session(&sentinel)?;
            }
            Ok((next_generation, prev_id_to_clear))
        })?;
        let (next_gen, prev_id_to_clear) = next_gen;
        if let Some(prev_sid) = prev_id_to_clear {
            self.acp_runtime
                .token_usage_state
                .lock()
                .unwrap()
                .remove(&prev_sid);
        }
        self.emit_chat_delta_patch(
            thread_id,
            &canban_bots::ChatDeltaPatch::SessionTokenUsage {
                session_usage: None,
            },
        );
        Ok(next_gen)
    }

    pub(crate) fn active_session_token_usage_for_thread(
        &self,
        db: &canban_storage::Db<'_>,
        thread_id: &str,
    ) -> Result<Option<canban_types::SessionTokenUsage>> {
        let Some(latest_sess) = db.latest_acp_session_for_thread(thread_id)? else {
            return Ok(None);
        };
        if latest_sess.state == AcpSessionState::Closed {
            return Ok(None);
        }
        let mut summary = db.session_token_usage(&latest_sess.id)?;
        let live_ctx = self
            .acp_runtime
            .token_usage_state
            .lock()
            .unwrap()
            .get(&latest_sess.id)
            .and_then(|s| s.latest_context);
        if live_ctx.is_some() {
            summary.context = live_ctx;
        }
        Ok((!summary.is_empty() || summary.turns > 0).then_some(summary))
    }

    fn resolve_token_usage_scope(
        db: &canban_storage::Db<'_>,
        thread: &ChatThread,
        backend_kind: AcpBackendKind,
        active_model: Option<&str>,
    ) -> (
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
    ) {
        let mut project_id = thread
            .scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_global_project_id(s))
            .map(str::to_owned);
        let card_id = match &thread.owner {
            ThreadOwner::Resource(r) if r.kind == "card" && !r.id.trim().is_empty() => {
                if project_id.is_none()
                    && let Ok(card) = db.get::<Card>(&r.id)
                {
                    project_id = Some(card.project_id);
                }
                Some(r.id.clone())
            }
            _ => None,
        };
        let bot_id = thread.bot_id.clone();
        let runtime = backend_kind.as_str().to_owned();
        let model = active_model
            .or(thread.acp_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&runtime)
            .to_owned();
        (project_id, card_id, bot_id, runtime, model)
    }

    fn maybe_handle_usage_update_frame(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        backend_kind: AcpBackendKind,
        update_params: &canban_acp::AcpSessionUpdateParams,
    ) -> bool {
        let kind = update_params
            .update
            .get("sessionUpdate")
            .or_else(|| update_params.update.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind != "usage_update" {
            return false;
        }

        let is_subagent = update_params
            .update
            .get("isSubagent")
            .and_then(Value::as_bool)
            == Some(true);
        let is_final = update_params.update.get("final").and_then(Value::as_bool) == Some(true);

        if is_subagent {
            if is_final
                && let Some(usage) = canban_acp::parse_usage_update_turn_usage(
                    &update_params.update,
                    update_params.meta.as_ref(),
                    backend_kind,
                )
            {
                let status = update_params
                    .update
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
                    .to_owned();
                let now_ms = self.now_ms();
                let active_model = self
                    .acp_runtime
                    .live_sessions
                    .lock()
                    .unwrap()
                    .get(thread_id)
                    .and_then(|s| s.active_model.clone());
                let mut store = self.store.lock().unwrap();
                let _ = store.write_silent(|db| {
                    let Some(thread) = db.get_chat_thread(thread_id)? else {
                        return Ok(());
                    };
                    let (project_id, card_id, bot_id, runtime, model) =
                        Self::resolve_token_usage_scope(
                            &db,
                            &thread,
                            backend_kind,
                            active_model.as_deref(),
                        );
                    let sample = canban_types::TokenUsageSample {
                        id: None,
                        thread_id: thread.id,
                        session_id: acp_session_id.to_owned(),
                        message_id: None,
                        project_id,
                        card_id,
                        bot_id,
                        runtime,
                        model,
                        turn_index: 0,
                        is_subagent: true,
                        status,
                        usage,
                        context: None,
                        created_at: now_ms,
                    };
                    let _ = db.insert_token_usage(&sample)?;
                    Ok(())
                });
            }
            return true;
        }

        let ctx_opt = canban_acp::parse_wire_context_usage(&update_params.update);
        let hint_opt = canban_acp::parse_usage_update_turn_usage(
            &update_params.update,
            update_params.meta.as_ref(),
            backend_kind,
        );
        let live_ctx = {
            let mut map = self.acp_runtime.token_usage_state.lock().unwrap();
            let entry = map.entry(acp_session_id.to_owned()).or_default();
            if let Some(ctx) = ctx_opt {
                entry.latest_context = Some(ctx);
            }
            if let Some(hint) = hint_opt {
                entry.latest_turn_hint = Some(hint);
            }
            entry.latest_context
        };

        if let Some(ctx) = live_ctx {
            let summary_opt = {
                let store = self.store.lock().unwrap();
                store
                    .db()
                    .session_token_usage(acp_session_id)
                    .ok()
                    .map(|mut s| {
                        s.context = Some(ctx);
                        s
                    })
            };
            if let Some(summary) = summary_opt.filter(|s| !s.is_empty() || s.turns > 0) {
                self.emit_chat_delta_patch(
                    thread_id,
                    &canban_bots::ChatDeltaPatch::SessionTokenUsage {
                        session_usage: Some(summary),
                    },
                );
            }
        }

        true
    }

    #[allow(clippy::too_many_arguments)]
    fn record_turn_token_usage(
        &self,
        thread: &ChatThread,
        acp_session_id: &str,
        message_id: Option<&str>,
        backend_kind: AcpBackendKind,
        active_model: Option<&str>,
        prompt_usage: Option<canban_types::TokenUsage>,
        status: &str,
    ) {
        let (latest_context, latest_hint) = {
            let mut map = self.acp_runtime.token_usage_state.lock().unwrap();
            let entry = map.entry(acp_session_id.to_owned()).or_default();
            (entry.latest_context, entry.latest_turn_hint.take())
        };
        let effective_usage = prompt_usage.or(latest_hint);
        let Some(usage) = effective_usage.filter(|u| !u.is_empty()) else {
            return;
        };
        let now_ms = self.now_ms();
        let summary_opt = {
            let mut store = self.store.lock().unwrap();
            store
                .write_silent(|db| {
                    let prev_summary = db.session_token_usage(acp_session_id)?;
                    let (project_id, card_id, bot_id, runtime, model) =
                        Self::resolve_token_usage_scope(&db, thread, backend_kind, active_model);
                    let sample = canban_types::TokenUsageSample {
                        id: None,
                        thread_id: thread.id.clone(),
                        session_id: acp_session_id.to_owned(),
                        message_id: message_id.map(str::to_owned),
                        project_id,
                        card_id,
                        bot_id,
                        runtime,
                        model,
                        turn_index: prev_summary.turns,
                        is_subagent: false,
                        status: status.to_owned(),
                        usage,
                        context: latest_context,
                        created_at: now_ms,
                    };
                    let _ = db.insert_token_usage(&sample)?;
                    let mut next_summary = db.session_token_usage(acp_session_id)?;
                    if next_summary.context.is_none() {
                        next_summary.context = latest_context;
                    }
                    Ok(next_summary)
                })
                .ok()
        };
        if let Some(summary) = summary_opt {
            self.emit_chat_delta_patch(
                &thread.id,
                &canban_bots::ChatDeltaPatch::SessionTokenUsage {
                    session_usage: Some(summary),
                },
            );
        }
    }

    pub(crate) fn can_attach_post_turn_git_changes(
        &self,
        thread_id: &str,
        msg_id: &str,
        acp_session_id: &str,
    ) -> bool {
        if self.sim_abrupt_crash.load(Ordering::SeqCst) {
            return false;
        }
        {
            let active = self.acp_runtime.active_turns.lock().unwrap();
            if active.contains_key(thread_id) {
                return false;
            }
        }
        {
            let live = self.acp_runtime.live_sessions.lock().unwrap();
            if live
                .get(thread_id)
                .is_some_and(|e| e.phase.has_active_turn())
            {
                return false;
            }
        }
        let store = self.store.lock().unwrap();
        let db = store.db();
        if let Ok(Some(latest_sess)) = db.latest_acp_session_for_thread(thread_id)
            && latest_sess.id != acp_session_id
        {
            return false;
        }
        let Ok(Some(msg)) = db.get_chat_message(msg_id) else {
            return false;
        };
        if msg.status != ChatMessageStatus::Completed {
            return false;
        }
        if let Ok(recent) = db.list_recent_chat_messages(thread_id, 1)
            && let Some(latest_msg) = recent.last()
            && latest_msg.sequence > msg.sequence
        {
            return false;
        }
        true
    }

    fn update_acp_session_state(
        &self,
        acp_session_id: &str,
        state: AcpSessionState,
        provider_session_id: Option<String>,
        last_error: Option<String>,
        cancel: &TurnCancelToken,
    ) -> Result<bool> {
        let now_ms = self.now_ms();
        self.store.lock().unwrap().write_topic("chat", |db| {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            if let Some(mut sess) = db.get_acp_session(acp_session_id)? {
                if state == AcpSessionState::Running && sess.state != AcpSessionState::Starting {
                    return Ok(false);
                }
                sess.state = state;
                if provider_session_id.is_some() {
                    sess.provider_session_id = provider_session_id;
                }
                sess.last_error = last_error;
                sess.updated_at = now_ms;
                db.save_acp_session(&sess)?;
                return Ok(true);
            }
            Ok(false)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_acp_turn(
        &self,
        msg_id: &str,
        thread_id: &str,
        acp_session_id: &str,
        msg_status: ChatMessageStatus,
        sess_state: AcpSessionState,
        last_error: Option<String>,
        unexpected_exit: bool,
        preserve_merge_batch_running: bool,
    ) {
        let now_ms = self.now_ms();
        self.acp_runtime
            .folded_swarm_tool_calls
            .lock()
            .unwrap()
            .remove(msg_id);
        // Cancel and remove only pending permissions strictly bound to this turn's `msg_id`
        // so a newer turn reusing `acp_session_id` is never disturbed.
        let cancelled_responders: Vec<Arc<PermissionResponder>> = {
            let mut perms = self
                .acp_runtime
                .pending_permissions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            perms.retain(|_, v| {
                if v.message_id == msg_id {
                    out.push(Arc::clone(&v.responder));
                    false
                } else {
                    true
                }
            });
            out
        };
        if !cancelled_responders.is_empty() {
            self.cancel_permission_responders(cancelled_responders);
        }
        let last_error_for_hook = last_error.clone();
        let (final_msg, orch_reconciled, orch_updated_msgs) = {
            let mut store = self.store.lock().unwrap();
            // Re-check turn ownership INSIDE `store.lock()` (strict lock order:
            // `store -> active_turns -> live_sessions`) so a superseded turn can never
            // clobber a newer turn's `AcpSessionRecord` (`Starting`) or orchestration rows.
            let superseded_now = self.is_turn_superseded(thread_id, msg_id);
            store
                .write_topic("chat", |db| {
                    if let Some(mut msg) = db.get_chat_message(msg_id)?
                        && msg.status == ChatMessageStatus::Streaming
                    {
                        if msg_status == ChatMessageStatus::Failed
                            && msg.parts.is_empty()
                            && let Some(ref err_text) = last_error
                        {
                            let trimmed = err_text.trim();
                            msg.parts.push(ChatContentPart::Text {
                                text: if trimmed.is_empty() {
                                    "Turn failed".to_owned()
                                } else {
                                    trimmed.to_owned()
                                },
                            });
                        }
                        msg.status = msg_status;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        if !superseded_now
                            && let Some(mut sess) = db.get_acp_session(acp_session_id)?
                        {
                            sess.state = sess_state;
                            sess.last_error = last_error;
                            sess.updated_at = now_ms;
                            db.save_acp_session(&sess)?;
                        }
                        let (orch_count, orch_msgs) = if superseded_now {
                            (0, Vec::new())
                        } else if sess_state != AcpSessionState::Idle {
                            let reason = match sess_state {
                                AcpSessionState::Failed => "Agent turn failed",
                                _ => "Agent turn interrupted",
                            };
                            db.reconcile_orchestration_for_thread(
                                thread_id,
                                Some(acp_session_id),
                                now_ms,
                                reason,
                            )?
                        } else {
                            db.settle_completed_turn_orchestration(
                                thread_id,
                                msg_id,
                                acp_session_id,
                                now_ms,
                            )?
                        };
                        let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                        let refreshed = db.get_chat_message(msg_id)?.unwrap_or(msg);
                        return Ok((Some(refreshed), orch_count, orch_msgs));
                    }
                    Ok((None, 0, Vec::new()))
                })
                .unwrap_or((None, 0, Vec::new()))
        };
        if let Some(ref msg) = final_msg {
            self.emit_chat_delta(thread_id, msg);
            for extra in &orch_updated_msgs {
                if extra.id != msg.id {
                    self.emit_chat_delta(thread_id, extra);
                }
            }
            if orch_reconciled > 0 || !orch_updated_msgs.is_empty() {
                self.emit_orchestration_delta(thread_id, None, None, None);
            }
            if msg_status == ChatMessageStatus::Completed {
                self.deliver_channel_outbound_reply(thread_id, msg);
            } else {
                self.clear_pending_channel_reply_target(&msg.id);
            }
            if msg_status == ChatMessageStatus::Completed {
                let preview = msg
                    .preview_text(160)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Bot turn completed".to_owned());
                self.dispatch_web_push(WebPushMessage {
                    title: "Bot reply".to_owned(),
                    body: preview,
                    url: crate::web_push::build_deep_link(&[("thread", thread_id)]),
                    tag: Some(format!("thread:{thread_id}")),
                });
            }
        }
        if let Some(hook) = self.acp_runtime.take_delegation_writeback(msg_id) {
            let (status, summary, error) = match msg_status {
                ChatMessageStatus::Completed => (
                    "completed",
                    final_msg.as_ref().and_then(|m| m.preview_text(400)),
                    None,
                ),
                ChatMessageStatus::Interrupted => (
                    "interrupted",
                    final_msg.as_ref().and_then(|m| m.preview_text(400)),
                    Some("Delegated turn interrupted".to_owned()),
                ),
                _ => (
                    "failed",
                    None,
                    last_error_for_hook
                        .clone()
                        .or_else(|| Some("Delegated turn failed".to_owned())),
                ),
            };
            self.apply_delegation_writeback(&hook, status, summary, error);
        }
        if let Some(wf_hook) = self.acp_runtime.take_workflow_hook(msg_id) {
            self.apply_workflow_turn_outcome(
                &wf_hook,
                msg_status,
                final_msg.as_ref().and_then(|m| m.preview_text(2000)),
                last_error_for_hook.clone(),
            );
        }
        if let Some(mb_hook) = self.acp_runtime.take_merge_batch_hook(msg_id)
            && !preserve_merge_batch_running
        {
            self.apply_merge_batch_turn_outcome(
                &mb_hook,
                msg_status,
                last_error_for_hook,
                unexpected_exit,
            );
        }
        self.wake_runtime();
    }

    fn mark_acp_turn_failed(&self, msg_id: &str, acp_session_id: &str, err_text: &str) {
        let thread_id = self
            .store
            .lock()
            .unwrap()
            .db()
            .get_acp_session(acp_session_id)
            .ok()
            .flatten()
            .map(|s| s.thread_id)
            .unwrap_or_default();
        // Route through unified `finalize_acp_turn` with `unexpected_exit = true`.
        // MCP token revocation is strictly bound to `live_process_id` (via state machine or
        // `UninsertedProcTokenGuard`), NEVER revoked by cross-turn `acp_session_id`.
        self.finalize_acp_turn(
            msg_id,
            &thread_id,
            acp_session_id,
            ChatMessageStatus::Failed,
            AcpSessionState::Failed,
            Some(err_text.to_owned()),
            true,
            false,
        );
    }

    /// Advances or fails a `WorkflowRun` `Agent` step when its bound Bot ACP turn finishes.
    pub(crate) fn apply_workflow_turn_outcome(
        &self,
        hook: &WorkflowTurnHook,
        msg_status: ChatMessageStatus,
        summary: Option<String>,
        error: Option<String>,
    ) {
        let now_ms = self.now_ms();
        let config = self.config();
        let outcome = self.store.lock().unwrap().write(|db| {
            let Ok(mut run) = db.get::<WorkflowRun>(&hook.workflow_run_id) else {
                return Ok(None);
            };
            if !run.active()
                || run.state != "waiting_agent"
                || run.step.as_deref() != Some(hook.workflow_step_key.as_str())
                || hook.visit.is_some_and(|v| run.visit != v)
            {
                return Ok(None);
            }
            if let Some(card_id) = run.card_id.clone() {
                let Ok(mut card) = db.get::<Card>(&card_id) else {
                    return Ok(None);
                };
                let actor = format!("agent:{}", hook.bot_id.as_deref().unwrap_or("bot"));
                if msg_status == ChatMessageStatus::Completed {
                    let summary_text = summary
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Bot completed workflow step")
                        .to_owned();
                    let report = Report {
                        id: self.next_id(),
                        terminal_id: None,
                        workflow_run_id: Some(run.id.clone()),
                        actor: actor.clone(),
                        project_id: card.project_id.clone(),
                        card_id: card.id.clone(),
                        state: "completed".into(),
                        message: summary_text.clone(),
                        path: None,
                        request_key: format!(
                            "acp:{}:{}:{}",
                            run.id, hook.workflow_step_key, now_ms
                        ),
                        fingerprint: String::new(),
                        created_at: now_ms,
                    };
                    db.save(&report)?;
                    log(
                        db,
                        &card,
                        "execution.reported",
                        &actor,
                        &summary_text,
                        None,
                        json!({
                            "report_id": report.id,
                            "state": "completed",
                            "workflow_run_id": run.id,
                            "step": hook.workflow_step_key,
                            "bot_id": hook.bot_id,
                            "thread_id": hook.thread_id,
                        }),
                        now_ms,
                    )?;
                    crate::workflow::reported(db, &config, &mut card, None, &report, now_ms)?;
                    db.save(&card)?;
                } else {
                    let event_name = if msg_status == ChatMessageStatus::Interrupted {
                        "interrupted"
                    } else {
                        "failed"
                    };
                    let reason = error
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            if msg_status == ChatMessageStatus::Interrupted {
                                "Workflow bot turn interrupted".to_owned()
                            } else {
                                "Workflow bot turn failed".to_owned()
                            }
                        });
                    let report = Report {
                        id: self.next_id(),
                        terminal_id: None,
                        workflow_run_id: Some(run.id.clone()),
                        actor: actor.clone(),
                        project_id: card.project_id.clone(),
                        card_id: card.id.clone(),
                        state: "failed".into(),
                        message: reason.clone(),
                        path: None,
                        request_key: format!(
                            "acp:{}:{}:failed:{}",
                            run.id, hook.workflow_step_key, now_ms
                        ),
                        fingerprint: String::new(),
                        created_at: now_ms,
                    };
                    db.save(&report)?;
                    log(
                        db,
                        &card,
                        "execution.reported",
                        &actor,
                        &reason,
                        None,
                        json!({
                            "report_id": report.id,
                            "state": "failed",
                            "workflow_run_id": run.id,
                            "step": hook.workflow_step_key,
                            "bot_id": hook.bot_id,
                            "thread_id": hook.thread_id,
                        }),
                        now_ms,
                    )?;
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("bot_dispatch");
                    }
                    run.state = "failed".into();
                    run.error = Some(reason.clone());
                    run.history.push(json!({
                        "step": hook.workflow_step_key,
                        "visit": run.visit,
                        "event": event_name,
                        "error": reason,
                        "bot_id": hook.bot_id,
                        "thread_id": hook.thread_id,
                        "at": now_ms,
                    }));
                    run.updated_at = now_ms;
                    db.save(&run)?;
                    attention(db, &mut card, &reason, now_ms)?;
                    card.revision += 1;
                    db.save(&card)?;
                }
                return Ok(Some(Some(card_id)));
            }

            // Cardless WorkflowRun (`card_id: None`)
            if msg_status == ChatMessageStatus::Completed {
                let summary_text = summary.unwrap_or_default();
                canban_workflow_engine::runtime::complete_cardless_agent_at(
                    db,
                    &mut run,
                    json!({
                        "message": summary_text,
                        "bot_id": hook.bot_id,
                        "thread_id": hook.thread_id,
                    }),
                    "completed",
                    now_ms,
                )?;
            } else {
                let reason = error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if msg_status == ChatMessageStatus::Interrupted {
                            "Workflow bot turn interrupted".to_owned()
                        } else {
                            "Workflow bot turn failed".to_owned()
                        }
                    });
                if let Some(obj) = run.inputs.as_object_mut() {
                    obj.remove("bot_dispatch");
                }
                canban_workflow_engine::runtime::complete_cardless_agent_at(
                    db,
                    &mut run,
                    json!({
                        "error": reason,
                        "message": reason,
                        "bot_id": hook.bot_id,
                        "thread_id": hook.thread_id,
                    }),
                    "failed",
                    now_ms,
                )?;
            }
            Ok(Some(None))
        });

        if let Ok(Some(card_id_opt)) = outcome {
            self.emit("application", card_id_opt);
            let _ = self.pump_workflow_bot_outputs();
            self.request_deliveries();
            self.request_scripts();
            self.wake_runtime();
        }
    }

    /// Updates a caller Bot message's matching `ChatContentPart::Subagent` card when a delegated
    /// target Bot turn finishes (works even if the caller message has already transitioned to
    /// `Completed`), and emits a `chat.delta` event on the caller thread.
    pub(crate) fn apply_delegation_writeback(
        &self,
        hook: &DelegationWriteback,
        status: &str,
        summary: Option<String>,
        error: Option<String>,
    ) {
        let now_ms = self.now_ms();
        let (updated, updated_run_id) = {
            let mut store = self.store.lock().unwrap();
            store
                .write_topic("chat", |db| {
                    let Some(mut msg) = db.get_chat_message(&hook.caller_message_id)? else {
                        return Ok((None, None));
                    };
                    let mut touched = false;
                    for part in &mut msg.parts {
                        if let ChatContentPart::Subagent {
                            id,
                            status: part_status,
                            summary: part_summary,
                            error: part_error,
                            started_at,
                            finished_at,
                            ..
                        } = part
                            && id == &hook.subagent_id
                        {
                            *part_status = status.to_owned();
                            if summary.is_some() {
                                *part_summary = summary.clone();
                            }
                            if error.is_some() {
                                *part_error = error.clone();
                            }
                            *finished_at = Some(started_at.map_or(now_ms, |s| now_ms.max(s)));
                            touched = true;
                            break;
                        }
                    }
                    if touched {
                        let mut run_id_opt = None;
                        if let Some(mut run) = db.get_agent_run_by_message_key(
                            &hook.caller_message_id,
                            &hook.subagent_id,
                        )? {
                            if !run.status.is_terminal() {
                                run.status = canban_bots::AgentRunStatus::from_str_lossy(status);
                            }
                            if summary.is_some() {
                                run.summary = summary.clone();
                            }
                            if error.is_some() {
                                run.error = error.clone();
                            }
                            if run.finished_at.is_none() {
                                run.finished_at = Some(now_ms.max(run.started_at));
                            }
                            run.updated_at = now_ms;
                            db.save_agent_run(&run)?;
                            run_id_opt = Some(run.id);
                        }
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        Ok((Some(msg), run_id_opt))
                    } else {
                        Ok((None, None))
                    }
                })
                .unwrap_or((None, None))
        };
        if let Some(msg) = updated {
            self.emit_chat_delta(&hook.caller_thread_id, &msg);
            if let Some(rid) = updated_run_id {
                self.emit_orchestration_delta(&hook.caller_thread_id, None, Some(rid), None);
            }
        }
    }

    fn append_system_note_to_message(&self, msg_id: &str, thread_id: &str, note: &str) {
        let now_ms = self.now_ms();
        let updated = {
            let mut store = self.store.lock().unwrap();
            store
                .write_silent(|db| {
                    let Some(mut msg) = db.get_chat_message(msg_id)? else {
                        return Ok(None);
                    };
                    if msg.status != ChatMessageStatus::Streaming {
                        return Ok(None);
                    }
                    msg.parts.push(ChatContentPart::Text {
                        text: format!("\n[{note}]"),
                    });
                    msg.updated_at = now_ms;
                    db.update_chat_message(&msg)?;
                    Ok(Some(msg))
                })
                .ok()
                .flatten()
        };
        if let Some(msg) = updated {
            self.emit_chat_delta(thread_id, &msg);
        }
    }
}

/// Extracts a concise, single-line context preview from an ACP permission `tool_call`
/// payload (e.g. shell command, target file path, URL, or compact argument summary).
fn extract_permission_body(tool_call: &Value, title: &str) -> String {
    let inputs: [&Value; 4] = [
        tool_call.get("rawInput").unwrap_or(&Value::Null),
        tool_call.get("input").unwrap_or(&Value::Null),
        tool_call.get("arguments").unwrap_or(&Value::Null),
        tool_call,
    ];

    let extract_cmd = |v: &Value| -> Option<String> {
        let field = v.get("command").or_else(|| v.get("cmd"))?;
        if let Some(s) = field.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(512).collect());
            }
        } else if let Some(arr) = field.as_array() {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !parts.is_empty() {
                return Some(parts.join(" ").chars().take(512).collect());
            }
        }
        None
    };

    let extract_str = |v: &Value, keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(s) = v.get(*key).and_then(Value::as_str) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.chars().take(512).collect());
                }
            }
        }
        None
    };

    let is_sensitive_key = |k: &str| {
        let lower = k.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "token"
                | "secret"
                | "password"
                | "passwd"
                | "api_key"
                | "apikey"
                | "authorization"
                | "cookie"
                | "credential"
                | "private_key"
        ) || lower.contains("token")
            || lower.contains("secret")
            || lower.contains("password")
            || lower.contains("api_key")
            || lower.contains("private_key")
    };

    let candidate = inputs
        .iter()
        .find_map(|v| extract_cmd(v))
        .or_else(|| {
            inputs
                .iter()
                .find_map(|v| extract_str(v, &["path", "file_path", "filePath", "target_file"]))
        })
        .or_else(|| inputs.iter().find_map(|v| extract_str(v, &["url"])))
        .or_else(|| {
            tool_call
                .get("locations")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|loc| loc.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(512).collect())
        })
        .or_else(|| inputs.iter().find_map(|v| extract_str(v, &["cwd"])))
        .or_else(|| {
            inputs
                .iter()
                .find_map(|v| extract_str(v, &["description"]))
                .filter(|s| s != title)
        })
        .or_else(|| {
            inputs.iter().take(3).find_map(|v| {
                let obj = v.as_object()?;
                let mut pairs = Vec::new();
                for (k, val) in obj {
                    if is_sensitive_key(k) {
                        continue;
                    }
                    let rendered = match val {
                        Value::String(s) if !s.trim().is_empty() => {
                            s.trim().chars().take(128).collect::<String>()
                        }
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        _ => continue,
                    };
                    pairs.push(format!("{k}={rendered}"));
                    if pairs.len() >= 3 {
                        break;
                    }
                }
                (!pairs.is_empty()).then(|| pairs.join(" · "))
            })
        });

    let Some(raw) = candidate else {
        return String::new();
    };
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() || compact == title {
        return String::new();
    }
    const MAX_CHARS: usize = 160;
    if compact.chars().count() > MAX_CHARS {
        let truncated: String = compact.chars().take(MAX_CHARS - 1).collect();
        format!("{truncated}…")
    } else {
        compact
    }
}
