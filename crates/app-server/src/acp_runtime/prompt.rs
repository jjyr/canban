//! ACP backend/model/mode/effort resolution, launch/prompt assembly, and wire-to-chat projection.
//!
//! # Module Boundary & Ownership Invariants
//!
//! - **Pure wire projection (`apply_session_update_to_parts_with_options`)**: Translates ACP v1
//!   and backend-normalized `session/update` JSON payloads (`agent_message_chunk`,
//!   `agent_thought_chunk`, `plan`, `subagent_*`, `tool_call` / `tool_call_update`,
//!   `diff_summary`) into `ChatContentPart` mutations and incremental `ChatDeltaPatch` diffs
//!   without holding any locks or touching SQLite. Tool-call content output is bounded to
//!   [`MAX_TOOL_CALL_CONTENT_OUTPUT_BYTES`] on valid UTF-8 boundaries, and subagent / tool-call
//!   terminal statuses are monotonic (in-progress updates never regress terminal states).
//! - **Session configuration & launch assembly**: Unifies Bot, Thread, Runtime, and CLI-default
//!   config layers (`resolve_session_target`, `resolve_runtime_defaults`,
//!   `resolve_thread_live_session_target`, `build_acp_launch_config`, `resolve_thread_cwd`),
//!   enforcing the hard `SourceTrust::UntrustedExternal -> AcpExecutionMode::Strict` boundary and
//!   isolated `<home>/bots/<sanitized_bot_id>/` workspace policy for Layer-1 Bot threads.
//! - **Prompt & context compaction**: Assembles `ContextCompactionBuilder` system context (with
//!   Bot workspace guidance and `extra_system_prompt`) and constructs `AcpSessionPromptParams`
//!   (injecting leading `[System Context]` blocks for fresh non-Agy sessions and `canban` turn
//!   metadata).
//! - **Lock ordering**: Pure helpers take zero locks; `AppServer` resolution helpers briefly read
//!   `config` / `acp_runtime.discovery` / `store` independently without nesting runtime mutexes.

use crate::acp_runtime::SessionTurnRequest;
use crate::{AppServer, bots};
use anyhow::{Context, Result};
use canban_acp::{
    AcpAgentCapabilities, AcpBackendKind, AcpContentBlock, AcpExecutionMode, AcpLaunchConfig,
    AcpModeOption, AcpSessionPromptParams, McpBridgeConfig, ModeResolution,
    normalize_reasoning_effort, resolve_backend_mode,
};
use canban_bots::{
    Bot, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatSenderKind, ChatThread,
    ContextCompactionBuilder, DiffFileStat, PlanStep, SourceTrust, SubagentStep,
};
use canban_storage::Db;
use canban_types::{Card, Config, Project, RuntimeConfig, is_global_project_id};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

const MAX_TOOL_CALL_CONTENT_OUTPUT_BYTES: usize = 256 * 1024;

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

pub(crate) fn map_profile_backend(kind: canban_runtimes::AcpBackendKind) -> AcpBackendKind {
    match kind {
        canban_runtimes::AcpBackendKind::Agy => AcpBackendKind::Agy,
        canban_runtimes::AcpBackendKind::Codex => AcpBackendKind::Codex,
        canban_runtimes::AcpBackendKind::Pi => AcpBackendKind::Pi,
    }
}

pub(crate) fn normalize_backend_kind(raw_agent: &str) -> Option<AcpBackendKind> {
    canban_runtimes::AcpBackendKind::parse(raw_agent.trim()).map(map_profile_backend)
}

fn map_acp_to_profile_backend(kind: AcpBackendKind) -> canban_runtimes::AcpBackendKind {
    match kind {
        AcpBackendKind::Agy => canban_runtimes::AcpBackendKind::Agy,
        AcpBackendKind::Codex => canban_runtimes::AcpBackendKind::Codex,
        AcpBackendKind::Pi => canban_runtimes::AcpBackendKind::Pi,
    }
}

pub(super) fn resolve_effective_mode(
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

pub(super) fn clamp_desired_effort(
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

pub(super) fn resolve_effective_wire_model_id(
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

pub(super) fn build_agy_orchestrator_pre_args(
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

/// Assembles compacted turn system context from Bot role instructions, memory, recent thread
/// messages, Bot workspace policy (for Layer-1 Bot threads), and optional caller prompt extras.
pub(super) fn build_compacted_turn_context(
    thread: &ChatThread,
    cwd: &str,
    req: &SessionTurnRequest,
    role_instruction: String,
    memory: Option<canban_bots::BotMemory>,
    recent_messages: Vec<ChatMessage>,
) -> String {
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
                        && m.preview_text(4000).as_deref().map(str::trim) == Some(prompt_trimmed)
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
             - Never edit project repository files directly from this Bot thread. Any project repository code change MUST be performed by creating a task via `canban_create_task`: start it in `develop` for automated workflow delivery, or keep it in `backlog` for interactive work in its isolated worktree.\n\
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
    compacted
}

/// Builds `session/prompt` parameters for a turn, prepending `[System Context]` for fresh
/// non-Agy sessions that do not accept system-prompt metadata at launch time.
pub(super) fn build_session_prompt_params(
    req: &SessionTurnRequest,
    thread_id: &str,
    provider_session_id: String,
    backend_kind: AcpBackendKind,
    started_fresh: bool,
    compacted_ctx: &str,
) -> AcpSessionPromptParams {
    let mut prompt_blocks = Vec::new();
    if started_fresh && !backend_kind.supports_system_prompt_meta() && !compacted_ctx.is_empty() {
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
    canban_meta.insert("thread_id".to_owned(), json!(thread_id));
    if let Some(ref trigger_id) = req.trigger_message_id {
        canban_meta.insert("trigger_message_id".to_owned(), json!(trigger_id));
    }
    if let Some(ref req_key) = req.client_request_key {
        canban_meta.insert("client_request_key".to_owned(), json!(req_key));
    }
    AcpSessionPromptParams {
        session_id: provider_session_id,
        prompt: prompt_blocks,
        meta: Some(json!({ "canban": Value::Object(canban_meta) })),
    }
}

pub(crate) fn is_tool_call_in_progress(status: &str) -> bool {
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

/// Partial update patch applied to a `ChatContentPart::Subagent` entry in a message's
/// content parts (inserting a new subagent card if absent, or monotonically advancing
/// status and metadata if already present).
struct SubagentPartPatch {
    subagent_id: String,
    role: Option<String>,
    model: Option<String>,
    status: Option<String>,
    task: Option<String>,
    latest_activity: Option<String>,
    summary: Option<String>,
    error: Option<String>,
    target_thread_id: Option<String>,
}

impl SubagentPartPatch {
    fn apply(self, parts: &mut Vec<ChatContentPart>, now_ms: u64) -> usize {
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
        )) = parts.iter_mut().enumerate().find(
            |(_, p)| matches!(p, ChatContentPart::Subagent { id, .. } if id == &self.subagent_id),
        ) {
            if let Some(r) = self.role.filter(|s| !s.is_empty()) {
                *existing_role = r;
            }
            if self.model.is_some() {
                *existing_model = self.model;
            }
            if let Some(next_status) = self.status
                && !(is_terminal_subagent_status(existing_status)
                    && !is_terminal_subagent_status(&next_status))
            {
                *existing_status = next_status;
            }
            let terminal = is_terminal_subagent_status(existing_status);
            if let Some(t) = self.task.filter(|s| !s.is_empty()) {
                *existing_task = t;
            }
            if self.latest_activity.is_some() {
                *existing_activity = self.latest_activity.as_deref().map(|s| {
                    canban_bots::truncate_bounded_chars(s, canban_bots::MAX_SWARM_ACTIVITY_CHARS)
                });
            }
            if self.summary.is_some() {
                *existing_summary = self.summary;
            }
            if self.error.is_some() {
                *existing_error = self.error;
            }
            if started_at.is_none() {
                *started_at = Some(now_ms);
            }
            if terminal && finished_at.is_none() {
                *finished_at = Some(now_ms);
            }
            if self.target_thread_id.is_some() {
                *existing_target_thread_id = self.target_thread_id;
            }
            idx
        } else {
            let initial_status = self.status.unwrap_or_else(|| "running".to_owned());
            let terminal = is_terminal_subagent_status(&initial_status);
            let idx = parts.len();
            parts.push(ChatContentPart::Subagent {
                id: self.subagent_id,
                role: self
                    .role
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "subagent".to_owned()),
                model: self.model,
                status: initial_status,
                task: self.task.unwrap_or_default(),
                latest_activity: self.latest_activity.as_deref().map(|s| {
                    canban_bots::truncate_bounded_chars(s, canban_bots::MAX_SWARM_ACTIVITY_CHARS)
                }),
                steps: Vec::new(),
                summary: self.summary,
                error: self.error,
                started_at: Some(now_ms),
                finished_at: terminal.then_some(now_ms),
                target_thread_id: self.target_thread_id,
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
}

/// Apply an incoming ACP `session/update` JSON payload onto `parts`, returning the incremental
/// [`ChatDeltaPatch`] describing the mutation if modified.
pub(crate) fn apply_session_update_to_parts_with_options(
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
            let part_index = SubagentPartPatch {
                subagent_id,
                role,
                model,
                status: Some(status),
                task,
                latest_activity,
                summary,
                error,
                target_thread_id,
            }
            .apply(parts, now_ms);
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
                let part_index = SubagentPartPatch {
                    subagent_id: call_id,
                    role,
                    model,
                    status: raw_status.map(str::to_owned),
                    task,
                    latest_activity,
                    summary,
                    error,
                    target_thread_id,
                }
                .apply(parts, now_ms);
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
    /// Resolves a runtime ID strictly against configured direct runtimes and
    /// `canban_runtimes::resolve_engine`, never returning legacy role identities or
    /// silently falling back to `config.default_agent` or `config.runtimes.first()`.
    pub(crate) fn resolve_acp_runtime(
        &self,
        config: &Config,
        runtime_id: &str,
    ) -> Result<RuntimeConfig> {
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
    pub(crate) fn build_acp_launch_config(
        &self,
        profile: &RuntimeConfig,
        cwd: &str,
        mcp_bridge: McpBridgeConfig,
        compacted_context: Option<String>,
    ) -> Result<(AcpBackendKind, AcpLaunchConfig)> {
        let profile_backend =
            canban_runtimes::acp_backend_for_runtime(profile).with_context(|| {
                format!(
                    "Runtime '{}' is not backed by a supported agent backend",
                    profile.id
                )
            })?;
        let backend = map_profile_backend(profile_backend);
        let mut launch = AcpLaunchConfig::new(backend, PathBuf::from(cwd));
        launch.mcp_bridge = Some(mcp_bridge);
        launch.system_prompt_append = compacted_context;
        if (backend == AcpBackendKind::Codex
            && profile.command_name().eq_ignore_ascii_case("codex-acp"))
            || (backend == AcpBackendKind::Pi
                && profile.command_name().eq_ignore_ascii_case("pi-acp"))
        {
            launch.program_override = Some(profile.command_name());
        } else if let Some(acp_cfg) = canban_runtimes::resolve_acp_runtime_config(profile)
            && !acp_cfg.binary.trim().is_empty()
            && acp_cfg.binary != backend.default_program()
        {
            launch.program_override = Some(acp_cfg.binary);
        }
        let empty_env = BTreeMap::new();
        if let Some(explicit) = launch.program_override.clone() {
            if let Some(found) = canban_runtimes::find_local_executable_with_runner(
                &explicit,
                &empty_env,
                self.platform.exec_runner.as_ref(),
            ) {
                launch.program_override = Some(found.to_string_lossy().into_owned());
            }
        } else if let Some(found) = canban_runtimes::find_acp_executable_with_runner(
            profile_backend,
            &empty_env,
            self.platform.exec_runner.as_ref(),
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
    pub(super) fn resolve_thread_cwd(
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
            self.platform.exec_runner.is_system() && !self.acp_runtime.is_custom_transport();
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
    pub(super) fn resolve_session_target(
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

    /// Resolves the effective `(backend_kind, profile_id, effective_orchestrator)` configured for
    /// `thread_id` under current DB/config state without mutating or tainting any live session.
    pub(super) fn resolve_thread_live_session_target(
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
}
