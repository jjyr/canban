//! Standard ACP v1 multi-vendor normalization for `tool_call` / `tool_call_update` frames.
//!
//! Covers verified wire conventions without leaking vendor JSON into `app-server` or `ui`:
//! - **Claude Code (`claude-agent-acp`)**: `Agent` / `Task` subagent tool calls,
//!   `_meta.claudeCode.parentToolUseId` + `_meta.claudeCode.toolName` child & nested correlation
//!   (up to `MAX_AGENT_RUN_DEPTH = 8`), `agent_id` / `resume` aliasing, and experimental Agent
//!   Teams wire signals (`TeamCreate`, `TeammateTool`, `TeamDelete`, `SendMessage`,
//!   `TaskCreate`/`TaskUpdate`/`TaskList`).
//! - **OpenCode (`opencode acp`)**: `task` tool calls extracting `sessionID` / `parentID` from
//!   tool metadata/output, binding `child_session_id` while degrading cleanly to
//!   [`SubagentVisibilityTier::Coarse`] when child session events are absent.
//! - **Gemini CLI (`gemini --acp`)**: `Codebase Investigator` / `kind == "subagent"` /
//!   `_meta.gemini*` subagent calls mapped to [`SubagentVisibilityTier::Coarse`] with
//!   `child_session_id = None` (`has_transcript = false`).
//! - **`pi` (`pi-acp`) strict negative-gating**: when `ctx.backend == AcpBackendKind::Pi`,
//!   all `tool_call` and `tool_call_update` frames are unconditionally ignored by subagent and
//!   swarm normalization (`SubagentSupport::None`), producing 0 `AgentRun`s and 0 `SwarmGroup`s.

use std::collections::BTreeSet;

use canban_chat::truncate_bounded_chars;
use serde_json::Value;

use crate::{
    launch::AcpBackendKind,
    normalize::{
        AcpNormalizedEvent, AgentRunOrigin, AgentRunStatus, NormalizeContext,
        SubagentVisibilityTier, SwarmPlanStep, SwarmStatus, extract_parent_correlation,
        is_subagent_tool_name,
    },
    protocol::AcpSessionUpdateParams,
};

const MAX_INLINE_STEP_DETAIL_CHARS: usize = 256;
const MAX_INLINE_SUBAGENT_TASK_CHARS: usize = 256;
const MAX_INLINE_SUBAGENT_SUMMARY_CHARS: usize = 512;
const MAX_INLINE_SUBAGENT_ERROR_CHARS: usize = 256;
const MAX_SWARM_PLAN_STEPS: usize = 64;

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
    let raw = if let Some(err) = error.map(str::trim).filter(|s| !s.is_empty()) {
        Some(err.to_owned())
    } else if let Some(out) = output.and_then(extract_summary) {
        Some(out)
    } else if let Some(s) = arguments.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s.to_owned())
    } else {
        extract_str(
            arguments,
            &[
                "command",
                "path",
                "file",
                "file_path",
                "query",
                "pattern",
                "target",
                "url",
            ],
        )
        .map(str::to_owned)
    };
    raw.map(|s| truncate_bounded_chars(&s, MAX_INLINE_STEP_DETAIL_CHARS))
        .filter(|s| !s.is_empty())
}

/// Returns the `_meta.claudeCode` (or `_meta.claude_code`) sub-object from either top-level
/// params `_meta` or nested `update._meta`.
pub fn extract_claude_meta<'a>(update: &'a Value, meta: Option<&'a Value>) -> Option<&'a Value> {
    let from_meta = meta.and_then(|m| m.get("claudeCode").or_else(|| m.get("claude_code")));
    from_meta.or_else(|| {
        update
            .get("_meta")
            .and_then(|m| m.get("claudeCode").or_else(|| m.get("claude_code")))
    })
}

/// Returns the `_meta.gemini` / `_meta.geminiCli` / `_meta.gemini_cli` sub-object when present.
fn extract_gemini_meta<'a>(update: &'a Value, meta: Option<&'a Value>) -> Option<&'a Value> {
    let lookup = |m: &'a Value| {
        m.get("gemini")
            .or_else(|| m.get("geminiCli"))
            .or_else(|| m.get("gemini_cli"))
    };
    meta.and_then(lookup)
        .or_else(|| update.get("_meta").and_then(lookup))
}

/// Returns the `_meta.opencode` / `update.metadata` / `output.metadata` object when present.
fn extract_opencode_meta<'a>(
    update: &'a Value,
    output: Option<&'a Value>,
    meta: Option<&'a Value>,
) -> Option<&'a Value> {
    meta.and_then(|m| m.get("opencode").or_else(|| m.get("openCode")))
        .or_else(|| {
            update
                .get("_meta")
                .and_then(|m| m.get("opencode").or_else(|| m.get("openCode")))
        })
        .or_else(|| update.get("metadata").filter(|v| v.is_object()))
        .or_else(|| output.and_then(|o| o.get("metadata").filter(|v| v.is_object())))
}

/// Extracts Claude Code's `_meta.claudeCode.parentToolUseId` (or snake_case alias).
pub fn extract_claude_parent_tool_use_id(update: &Value, meta: Option<&Value>) -> Option<String> {
    extract_claude_meta(update, meta)
        .and_then(|cc| extract_str(cc, &["parentToolUseId", "parent_tool_use_id"]))
        .or_else(|| meta.and_then(|m| extract_str(m, &["parentToolUseId", "parent_tool_use_id"])))
        .or_else(|| {
            update
                .get("_meta")
                .and_then(|m| extract_str(m, &["parentToolUseId", "parent_tool_use_id"]))
        })
        .map(str::to_owned)
}

/// Extracts Claude Code's `_meta.claudeCode.toolName` (or snake_case alias).
pub fn extract_claude_tool_name<'a>(update: &'a Value, meta: Option<&'a Value>) -> Option<&'a str> {
    extract_claude_meta(update, meta).and_then(|cc| extract_str(cc, &["toolName", "tool_name"]))
}

/// Extracts OpenCode's `parentID` strictly from explicit OpenCode wire locations
/// (`update.parentID`, `_meta.opencode.{parentID,parent_id}`, or `metadata.{parentID,parent_id}`
/// when paired with OpenCode `sessionID`/`task` markers). Never reads arbitrary `rawInput.parent_id`
/// or `rawOutput.parent_id` so ordinary MCP tools (Linear/Jira/Notion/Drive) cannot fabricate
/// phantom `AgentRun`s.
pub fn extract_opencode_parent_id(update: &Value, meta: Option<&Value>) -> Option<String> {
    let output = update.get("rawOutput").or_else(|| update.get("output"));
    let explicit_opencode_meta = meta
        .and_then(|m| m.get("opencode").or_else(|| m.get("openCode")))
        .or_else(|| {
            update
                .get("_meta")
                .and_then(|m| m.get("opencode").or_else(|| m.get("openCode")))
        });
    if let Some(id) = explicit_opencode_meta
        .and_then(|m| extract_str(m, &["parentID", "parent_id", "parentSessionId"]))
    {
        return Some(id.to_owned());
    }
    // Strictly camelCase `parentID` at top-level of `update` (OpenCode ACP schema).
    if let Some(id) = extract_str(update, &["parentID"]) {
        return Some(id.to_owned());
    }
    let is_task_tool =
        extract_str(update, &["title", "name"]).is_some_and(|n| n.eq_ignore_ascii_case("task"));
    for md in [
        update.get("metadata").filter(|v| v.is_object()),
        output.and_then(|o| o.get("metadata").filter(|v| v.is_object())),
    ]
    .into_iter()
    .flatten()
    {
        let has_opencode_session =
            extract_str(md, &["sessionID", "sessionId", "session_id"]).is_some();
        if (has_opencode_session || is_task_tool)
            && let Some(id) = extract_str(md, &["parentID", "parent_id", "parentSessionId"])
        {
            return Some(id.to_owned());
        }
    }
    None
}

/// Parses inline `session_id: ...` / `sessionID: ...` / `task_id: ...` / `agent_id: ...`
/// markers emitted in plain-text tool outputs by OpenCode or Claude.
fn extract_inline_session_id_from_text(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        for prefix in [
            "session_id:",
            "sessionID:",
            "task_id:",
            "agent_id:",
            "agentId:",
        ] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let candidate = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | ']'));
                if !candidate.is_empty() {
                    return Some(candidate.to_owned());
                }
            }
        }
    }
    None
}

/// Extracts a child session / agent alias ID from Claude `rawInput.resume`/`agent_id`,
/// OpenCode `sessionID`/`task_id`, or ACP `childSessionId`.
///
/// Plain-text output scraping (`session_id:` / `task_id:` / `agent_id:`) is gated behind
/// `allow_text_scrape` so Gemini coarse follow-up updates cannot accidentally scrape arbitrary
/// prose and flip `has_transcript = true`.
pub fn extract_child_session_id(
    update: &Value,
    arguments: &Value,
    output: Option<&Value>,
    meta: Option<&Value>,
    allow_text_scrape: bool,
) -> Option<String> {
    const INPUT_KEYS: &[&str] = &[
        "resume",
        "agent_id",
        "agentId",
        "childSessionId",
        "child_session_id",
        "sessionID",
        "session_id",
        "task_id",
        "taskId",
    ];
    const OUTPUT_KEYS: &[&str] = &[
        "childSessionId",
        "child_session_id",
        "sessionID",
        "session_id",
        "agent_id",
        "agentId",
        "task_id",
        "taskId",
    ];

    let structured = extract_str(arguments, INPUT_KEYS)
        .or_else(|| extract_str(update, OUTPUT_KEYS))
        .or_else(|| output.and_then(|o| extract_str(o, OUTPUT_KEYS)))
        .or_else(|| extract_claude_meta(update, meta).and_then(|cc| extract_str(cc, OUTPUT_KEYS)))
        .or_else(|| {
            extract_opencode_meta(update, output, meta).and_then(|om| extract_str(om, OUTPUT_KEYS))
        })
        .map(str::to_owned);
    if structured.is_some() || !allow_text_scrape {
        return structured;
    }
    output
        .and_then(Value::as_str)
        .and_then(extract_inline_session_id_from_text)
        .or_else(|| {
            output
                .and_then(|o| extract_str(o, &["text", "output", "result"]))
                .and_then(extract_inline_session_id_from_text)
        })
}

fn is_claude_subagent_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "agent" | "task")
        || lower.starts_with("agent:")
        || lower.starts_with("task:")
}

fn is_gemini_subagent_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "codebase investigator" | "codebase_investigator" | "codebase-investigator"
    ) || lower.starts_with("codebase investigator:")
}

fn is_gemini_subagent_meta(update: &Value, meta: Option<&Value>) -> bool {
    let Some(gm) = extract_gemini_meta(update, meta) else {
        return false;
    };
    gm.get("isSubagent")
        .or_else(|| gm.get("is_subagent"))
        .and_then(Value::as_bool)
        == Some(true)
        || gm.get("subagent").is_some()
        || extract_str(gm, &["agentName", "subagentName", "subagent_name"]).is_some()
}

fn extract_mentions_from_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        if let Some(rest) = token.strip_prefix('@') {
            let clean =
                rest.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
            if !clean.is_empty() && !out.iter().any(|m| m == clean) {
                out.push(clean.to_owned());
            }
        }
    }
    out
}

/// Derives a deterministic, strictly positive sequence number for idempotent `SwarmBoardPost`
/// persistence when a Claude `SendMessage` tool call does not carry an explicit integer `seq`.
fn deterministic_board_seq(call_id: &str) -> u64 {
    let digits: String = call_id
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if let Ok(num) = digits.parse::<u64>()
        && num > 0
    {
        return num;
    }
    // 32-bit FNV-1a masked to 1..=u32::MAX (deterministic across runs & platforms).
    let mut hash: u32 = 0x811c_9dc5;
    for b in call_id.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    u64::from(hash.max(1))
}

fn parse_claude_task_step(val: &Value, fallback_id: Option<&str>) -> Option<SwarmPlanStep> {
    let id = extract_str(val, &["taskId", "task_id", "id"])
        .or(fallback_id)
        .map(str::to_owned);
    let label = extract_str(
        val,
        &["subject", "title", "label", "content", "description"],
    )
    .map(|s| truncate_bounded_chars(s, MAX_INLINE_STEP_DETAIL_CHARS))
    .unwrap_or_default();
    let status = extract_str(val, &["status"])
        .unwrap_or("pending")
        .to_owned();
    let owner = extract_str(val, &["owner", "assignee", "agent"]).map(str::to_owned);
    if id.is_none() && label.is_empty() {
        return None;
    }
    Some(SwarmPlanStep {
        id,
        label,
        status,
        owner,
    })
}

/// Normalizes Claude Code experimental Agent Teams tool calls (`TeamCreate`, `TeammateTool`,
/// `TeamDelete`, `SendMessage`, `TaskCreate`, `TaskUpdate`, `TaskList`).
fn try_normalize_claude_teams_tool(
    tool_name: &str,
    call: &crate::normalize::ToolCallSnapshot<'_>,
    update: &Value,
    meta: Option<&Value>,
    active_swarm_ref: Option<&str>,
    now_ms: u64,
) -> Option<Vec<AcpNormalizedEvent>> {
    let crate::normalize::ToolCallSnapshot {
        call_id,
        status_str,
        arguments,
        output,
        ..
    } = *call;
    let lower = tool_name.trim().to_ascii_lowercase();
    let claude_meta = extract_claude_meta(update, meta);
    let explicit_team_ref = extract_str(
        arguments,
        &["team_name", "teamName", "team", "swarm_id", "swarmId"],
    )
    .or_else(|| {
        output.and_then(|o| {
            extract_str(
                o,
                &["team_name", "teamName", "team_id", "teamId", "swarm_id"],
            )
        })
    })
    .or_else(|| claude_meta.and_then(|cc| extract_str(cc, &["teamName", "team_name"])))
    .or_else(|| extract_str(update, &["team_name", "teamName", "swarmId", "swarm_id"]));
    let scoped_team_ref = explicit_team_ref.or_else(|| claude_meta.and(active_swarm_ref));

    match lower.as_str() {
        "teamcreate" | "team_create" => {
            let swarm_ref = explicit_team_ref
                .or_else(|| extract_str(arguments, &["name"]))?
                .to_owned();
            let title = extract_str(arguments, &["description", "title", "team_name", "name"])
                .or(Some(swarm_ref.as_str()))
                .map(str::to_owned);
            let status = if matches!(
                status_str.trim().to_ascii_lowercase().as_str(),
                "failed" | "error"
            ) {
                SwarmStatus::Failed
            } else {
                SwarmStatus::Active
            };
            Some(vec![AcpNormalizedEvent::SwarmUpsert {
                swarm_ref,
                title,
                status,
                plan_steps: Vec::new(),
            }])
        }
        "teamdelete" | "team_delete" => {
            let swarm_ref = scoped_team_ref?.to_owned();
            Some(vec![AcpNormalizedEvent::SwarmUpsert {
                swarm_ref,
                title: None,
                status: SwarmStatus::Completed,
                plan_steps: Vec::new(),
            }])
        }
        "teammatetool" | "teammate_tool" => {
            let op = extract_str(arguments, &["operation", "action", "op"])
                .unwrap_or("spawn")
                .to_ascii_lowercase();
            let swarm_ref = scoped_team_ref?.to_owned();
            let mut events = Vec::new();
            match op.as_str() {
                "cleanup" | "delete" | "shutdown" | "complete" => {
                    events.push(AcpNormalizedEvent::SwarmUpsert {
                        swarm_ref,
                        title: None,
                        status: SwarmStatus::Completed,
                        plan_steps: Vec::new(),
                    });
                }
                "write" | "broadcast" | "message" => {
                    let text = extract_str(arguments, &["content", "message", "text", "summary"])
                        .unwrap_or("");
                    if !text.is_empty() {
                        let seq = arguments
                            .get("seq")
                            .or_else(|| output.and_then(|o| o.get("seq")))
                            .and_then(Value::as_u64)
                            .filter(|&n| n > 0)
                            .unwrap_or_else(|| deterministic_board_seq(call_id));
                        let sender = extract_str(arguments, &["from", "sender"])
                            .or_else(|| {
                                claude_meta.and_then(|cc| extract_str(cc, &["agentName", "sender"]))
                            })
                            .unwrap_or("team-lead")
                            .to_owned();
                        let mut mentions = extract_mentions_from_text(text);
                        if let Some(target) = extract_str(arguments, &["recipient", "to", "target"])
                            && target != "*"
                            && !mentions.iter().any(|m| m == target)
                        {
                            mentions.push(target.to_owned());
                        }
                        events.push(AcpNormalizedEvent::SwarmBoardPost {
                            swarm_ref,
                            seq,
                            sender,
                            kind: op,
                            mentions,
                            text: text.to_owned(),
                            timestamp_ms: now_ms,
                        });
                    }
                }
                _ => {
                    let title = extract_str(arguments, &["description", "title"])
                        .map(str::to_owned)
                        .or_else(|| Some(swarm_ref.clone()));
                    events.push(AcpNormalizedEvent::SwarmUpsert {
                        swarm_ref: swarm_ref.clone(),
                        title,
                        status: SwarmStatus::Active,
                        plan_steps: Vec::new(),
                    });
                    if let Some(member_name) =
                        extract_str(arguments, &["name", "teammate", "member"])
                    {
                        let role = extract_str(arguments, &["subagent_type", "role", "agent"])
                            .unwrap_or(member_name)
                            .to_owned();
                        let model = extract_str(arguments, &["model"]).map(str::to_owned);
                        let task = extract_str(arguments, &["prompt", "task", "description"])
                            .map(|s| truncate_bounded_chars(s, MAX_INLINE_SUBAGENT_TASK_CHARS));
                        let run_status = AgentRunStatus::from_str_lossy(status_str);
                        // Use `call_id` as canonical run key when present so child steps tagged
                        // with `_meta.claudeCode.parentToolUseId = <call_id>` correlate directly.
                        let worker_key = if !call_id.is_empty() && call_id != "tool-call" {
                            call_id.to_owned()
                        } else {
                            format!("{swarm_ref}:{member_name}")
                        };
                        let child_session_id =
                            extract_child_session_id(update, arguments, output, meta, true);
                        events.push(AcpNormalizedEvent::AgentRunUpsert {
                            key: worker_key,
                            parent_key: None,
                            swarm_ref: Some(swarm_ref),
                            origin: AgentRunOrigin::SwarmWorker,
                            role: Some(role),
                            roster_name: Some(member_name.to_owned()),
                            model,
                            status: run_status,
                            task,
                            latest_activity: None,
                            summary: output.and_then(extract_summary).map(|s| {
                                truncate_bounded_chars(&s, MAX_INLINE_SUBAGENT_SUMMARY_CHARS)
                            }),
                            error: update.get("error").and_then(extract_summary).map(|s| {
                                truncate_bounded_chars(&s, MAX_INLINE_SUBAGENT_ERROR_CHARS)
                            }),
                            child_session_id,
                            target_thread_id: None,
                            workspace_path: None,
                            workspace_mode: None,
                            depth: Some(1),
                            visibility_tier: SubagentVisibilityTier::StreamingSteps,
                        });
                    }
                }
            }
            Some(events)
        }
        "sendmessage" | "send_message" => {
            // Require explicit `team_ref` OR an already-active Claude team in the thread so
            // generic Slack/Email MCP `send_message` tools are never hijacked.
            let swarm_ref = scoped_team_ref?.to_owned();
            let text = extract_str(arguments, &["content", "message", "text", "summary"])
                .unwrap_or_default();
            if text.is_empty() {
                return Some(Vec::new());
            }
            let seq = arguments
                .get("seq")
                .or_else(|| arguments.get("sequence"))
                .or_else(|| output.and_then(|o| o.get("seq").or_else(|| o.get("sequence"))))
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .unwrap_or_else(|| deterministic_board_seq(call_id));
            let sender = extract_str(arguments, &["from", "sender"])
                .or_else(|| claude_meta.and_then(|cc| extract_str(cc, &["agentName", "sender"])))
                .unwrap_or("team-lead")
                .to_owned();
            let msg_kind = extract_str(arguments, &["type", "kind"])
                .unwrap_or("message")
                .to_owned();
            let mut mentions = extract_mentions_from_text(text);
            if let Some(recipient) = extract_str(arguments, &["recipient", "to", "target"])
                && recipient != "*"
                && !mentions.iter().any(|m| m == recipient)
            {
                mentions.push(recipient.to_owned());
            }
            Some(vec![AcpNormalizedEvent::SwarmBoardPost {
                swarm_ref,
                seq,
                sender,
                kind: msg_kind,
                mentions,
                text: text.to_owned(),
                timestamp_ms: now_ms,
            }])
        }
        "taskcreate" | "task_create" | "taskupdate" | "task_update" => {
            // Require explicit `team_ref` OR an already-active Claude team in the thread so
            // standalone Claude single-agent todo tools and generic task MCP tools are not hijacked.
            let swarm_ref = scoped_team_ref?.to_owned();
            let output_task_id = output.and_then(|o| extract_str(o, &["taskId", "task_id", "id"]));
            let step = parse_claude_task_step(arguments, output_task_id.or(Some(call_id)))?;
            Some(vec![AcpNormalizedEvent::SwarmUpsert {
                swarm_ref,
                title: None,
                status: SwarmStatus::Active,
                plan_steps: vec![step],
            }])
        }
        "tasklist" | "task_list" => {
            let swarm_ref = scoped_team_ref?.to_owned();
            let tasks_arr = output.and_then(|o| {
                o.get("tasks")
                    .and_then(Value::as_array)
                    .or_else(|| o.as_array())
            })?;
            let plan_steps: Vec<SwarmPlanStep> = tasks_arr
                .iter()
                .take(MAX_SWARM_PLAN_STEPS)
                .filter_map(|item| parse_claude_task_step(item, None))
                .collect();
            if plan_steps.is_empty() {
                return Some(Vec::new());
            }
            Some(vec![AcpNormalizedEvent::SwarmUpsert {
                swarm_ref,
                title: None,
                status: SwarmStatus::Active,
                plan_steps,
            }])
        }
        _ => None,
    }
}

/// Normalizes a Standard ACP v1 `tool_call` or `tool_call_update` notification across
/// Claude Code, OpenCode, Gemini CLI, `agy`, and strictly negative-gated `pi`.
pub fn normalize_acp_v1_tool_update(
    ctx: &NormalizeContext,
    params: &AcpSessionUpdateParams,
    known_run_keys: &BTreeSet<String>,
    now_ms: u64,
) -> Vec<AcpNormalizedEvent> {
    // Strict unconditional negative-gating for `pi` (`SubagentSupport::None`):
    // NEVER classify any `tool_call` or `tool_call_update` as a subagent or swarm on `Pi`.
    if ctx.backend == AcpBackendKind::Pi {
        return Vec::new();
    }

    let update = &params.update;
    let meta = params.effective_meta();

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
    let error = update
        .get("error")
        .and_then(extract_summary)
        .map(|s| truncate_bounded_chars(&s, MAX_INLINE_SUBAGENT_ERROR_CHARS));

    if !ctx.allow_tool_name_heuristics {
        let is_explicit_subagent_kind = update
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k.eq_ignore_ascii_case("subagent"));
        if !known_run_keys.contains(&call_id) && !is_explicit_subagent_kind {
            return Vec::new();
        }
    }

    let claude_meta = extract_claude_meta(update, meta);
    let claude_tool_name = extract_claude_tool_name(update, meta);
    let effective_tool_name = claude_tool_name.or(raw_name);

    // 1. Check Claude experimental Agent Teams wire signals (`TeamCreate`, `TeammateTool`,
    //    `TeamDelete`, `SendMessage`, `TaskCreate`, `TaskUpdate`, `TaskList`).
    let tool_call = crate::normalize::ToolCallSnapshot {
        call_id: &call_id,
        raw_name: effective_tool_name,
        status_str: &status_str,
        arguments: &arguments,
        output: output.as_ref(),
        error: None,
    };
    if ctx.allow_tool_name_heuristics
        && let Some(tname) = effective_tool_name
        && let Some(team_events) = try_normalize_claude_teams_tool(
            tname,
            &tool_call,
            update,
            meta,
            ctx.active_swarm_ref.as_deref(),
            now_ms,
        )
    {
        return team_events;
    }

    // 2. Check whether this tool call itself spawns or updates a subagent (`AgentRunUpsert`).
    let is_subagent_kind = update
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|k| k.eq_ignore_ascii_case("subagent"));
    let is_known_run = known_run_keys.contains(&call_id);
    let is_claude_subagent = claude_tool_name.is_some_and(is_claude_subagent_tool_name)
        || (ctx.allow_tool_name_heuristics && raw_name.is_some_and(is_claude_subagent_tool_name));
    let is_gemini_subagent = is_gemini_subagent_meta(update, meta)
        || (ctx.allow_tool_name_heuristics && raw_name.is_some_and(is_gemini_subagent_tool_name));
    let is_generic_subagent =
        ctx.allow_tool_name_heuristics && raw_name.is_some_and(is_subagent_tool_name);
    let is_subagent_call = is_known_run
        || is_subagent_kind
        || is_claude_subagent
        || is_gemini_subagent
        || is_generic_subagent;

    let parent_key = extract_parent_correlation(update, meta)
        .or_else(|| extract_opencode_parent_id(update, meta));

    if is_subagent_call {
        let is_opencode_task = !is_gemini_subagent
            && claude_meta.is_none()
            && (raw_name.is_some_and(|n| n.eq_ignore_ascii_case("task"))
                || extract_opencode_meta(update, output.as_ref(), meta).is_some()
                || extract_opencode_parent_id(update, meta).is_some())
            && arguments.get("resume").is_none()
            && arguments.get("agent_id").is_none()
            && arguments.get("agentId").is_none();

        let has_claude_signal = claude_meta.is_some()
            || claude_tool_name.is_some()
            || arguments.get("resume").is_some()
            || arguments.get("agent_id").is_some()
            || arguments.get("agentId").is_some()
            || raw_name.is_some_and(|n| {
                let lower = n.trim().to_ascii_lowercase();
                lower == "agent" || lower.starts_with("agent:")
            });

        let swarm_ref = extract_str(
            &arguments,
            &["team_name", "teamName", "swarmId", "swarm_id"],
        )
        .or_else(|| extract_str(update, &["team_name", "teamName", "swarmId", "swarm_id"]))
        .or_else(|| claude_meta.and_then(|cc| extract_str(cc, &["teamName", "team_name"])))
        .map(str::to_owned);

        let roster_name = if swarm_ref.is_some() {
            extract_str(
                &arguments,
                &["name", "teammate", "roster_name", "rosterName"],
            )
            .map(str::to_owned)
        } else {
            None
        };

        let gemini_meta = extract_gemini_meta(update, meta);
        let role = extract_str(
            &arguments,
            &[
                "subagent_type",
                "role",
                "agent",
                "subagent",
                "agentRole",
                "name",
            ],
        )
        .or_else(|| {
            gemini_meta.and_then(|gm| extract_str(gm, &["agentName", "subagentName", "role"]))
        })
        .or_else(|| extract_str(update, &["role", "agentRole", "agent"]))
        .or_else(|| {
            raw_name.filter(|n| !is_subagent_tool_name(n) && !is_claude_subagent_tool_name(n))
        })
        .map(str::to_owned);

        let model = extract_str(&arguments, &["model"])
            .or_else(|| extract_str(update, &["model"]))
            .or_else(|| gemini_meta.and_then(|gm| extract_str(gm, &["model"])))
            .map(str::to_owned);

        let task = extract_str(
            &arguments,
            &[
                "description",
                "task",
                "objective",
                "prompt",
                "query",
                "instruction",
            ],
        )
        .or_else(|| extract_str(update, &["task", "description", "objective", "prompt"]))
        .map(|s| truncate_bounded_chars(s, MAX_INLINE_SUBAGENT_TASK_CHARS));

        let latest_activity =
            extract_str(update, &["latestActivity", "latest_activity"]).map(str::to_owned);
        let summary = update
            .get("summary")
            .or(output.as_ref())
            .and_then(extract_summary)
            .map(|s| truncate_bounded_chars(&s, MAX_INLINE_SUBAGENT_SUMMARY_CHARS));

        // Gemini coarse subagents do not expose an addressable child session transcript;
        // also disable plain-text output scraping unless explicit OpenCode/Claude markers exist.
        let child_session_id = if is_gemini_subagent {
            None
        } else {
            extract_child_session_id(
                update,
                &arguments,
                output.as_ref(),
                meta,
                is_opencode_task || has_claude_signal,
            )
        };

        let target_thread_id = extract_str(update, &["targetThreadId", "target_thread_id"])
            .or_else(|| extract_str(&arguments, &["targetThreadId", "target_thread_id"]))
            .map(str::to_owned);

        let origin = if swarm_ref.is_some() {
            AgentRunOrigin::SwarmWorker
        } else {
            AgentRunOrigin::SubagentTool
        };

        let has_explicit_acp_v2_child_session =
            extract_str(update, &["childSessionId", "child_session_id"]).is_some()
                || output
                    .as_ref()
                    .and_then(|o| extract_str(o, &["childSessionId", "child_session_id"]))
                    .is_some();

        let visibility_tier = if is_gemini_subagent || is_opencode_task {
            SubagentVisibilityTier::Coarse
        } else if ctx.backend == AcpBackendKind::Codex || has_explicit_acp_v2_child_session {
            SubagentVisibilityTier::FullTranscript
        } else if has_claude_signal {
            SubagentVisibilityTier::StreamingSteps
        } else {
            ctx.default_visibility_tier
        };

        return vec![AcpNormalizedEvent::AgentRunUpsert {
            key: call_id,
            parent_key,
            swarm_ref,
            origin,
            role,
            roster_name,
            model,
            status: AgentRunStatus::from_str_lossy(&status_str),
            task,
            latest_activity,
            summary,
            error,
            child_session_id,
            target_thread_id,
            workspace_path: None,
            workspace_mode: None,
            depth: None,
            visibility_tier,
        }];
    }

    // 3. Otherwise, if correlated to a parent AgentRun, emit an AgentRunStep.
    if let Some(run_key) = parent_key {
        let detail = extract_step_detail(&arguments, output.as_ref(), error.as_deref());
        let step_kind = update
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("tool_call")
            .to_owned();
        let step_name = raw_name.or(claude_tool_name).unwrap_or_default().to_owned();
        return vec![AcpNormalizedEvent::AgentRunStep {
            run_key,
            step_id: call_id,
            kind: step_kind,
            name: step_name,
            status: status_str,
            detail,
            raw_payload: update.clone(),
        }];
    }

    Vec::new()
}
