//! Antigravity (`agy`) coordinator swarm tool folding and ACP v2 forward-compatible
//! `subagent_update` / `session_message` / `session_message_chunk` normalization.
//!
//! Keeps vendor-specific `agy` tool schemas (`swarm`, `post_message`, `read_board`,
//! `swarm_wait`) and ACP v2 subagent/session-message layouts encapsulated inside `crates/acp`
//! so `app-server` and `ui` consume only canonical [`AcpNormalizedEvent`] variants.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::{
    launch::AcpBackendKind,
    normalize::{
        AcpNormalizedEvent, AgentRunOrigin, AgentRunStatus, NormalizeContext,
        SubagentVisibilityTier, SwarmStatus, extract_parent_correlation,
    },
    protocol::AcpSessionUpdateParams,
};

const MAX_WIRE_SWARM_FANOUT: usize = 32;
const MAX_TASK_CHARS: usize = 512;
const MAX_SUMMARY_CHARS: usize = 1024;
const MAX_ERROR_CHARS: usize = 512;
const MAX_STEP_DETAIL_CHARS: usize = 256;

fn fnv1a_64(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for &b in part.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn bound_opt(val: Option<String>, max_chars: usize) -> Option<String> {
    val.map(|s| canban_chat::truncate_bounded_chars(&s, max_chars))
        .filter(|s| !s.is_empty())
}

fn extract_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        val.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

fn extract_text_block(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    if let Some(arr) = val.as_array() {
        let joined: Vec<String> = arr.iter().filter_map(extract_text_block).collect();
        if !joined.is_empty() {
            return Some(joined.join("\n"));
        }
    }
    extract_str(
        val,
        &["text", "summary", "result", "output", "message", "content"],
    )
    .map(str::to_owned)
}

fn extract_mentions(text: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'-'
                        || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end > start {
                    set.insert(text[start..end].to_owned());
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    set.into_iter().collect()
}

/// Strips ONLY explicitly allowlisted `agy` tool namespace prefixes (`default_api:`, `agy:`,
/// `swarm:`) and returns the canonical `agy` swarm coordinator tool name if the tool is one of
/// `swarm`, `post_message`, `read_board`, or `swarm_wait`.
///
/// Legitimate third-party namespaced tools (e.g. `slack:post_message`, `discord:post_message`,
/// `trello:read_board`, `docker:swarm`) return `None` so they render as normal `ToolCall`s.
pub fn canonical_agy_swarm_tool_name(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    let base = if let Some((prefix, tail)) = lower.split_once(':') {
        match prefix {
            "default_api" | "agy" | "swarm" => tail,
            _ => return None,
        }
    } else {
        lower.as_str()
    };
    match base {
        "swarm" => Some("swarm"),
        "post_message" => Some("post_message"),
        "read_board" => Some("read_board"),
        "swarm_wait" => Some("swarm_wait"),
        _ => None,
    }
}

/// Returns `true` when `name` is one of `agy`'s coordinator swarm tools.
pub fn is_agy_swarm_tool_name(name: &str) -> bool {
    canonical_agy_swarm_tool_name(name).is_some()
}

/// Attempts to parse a JSON-encoded string payload inside `rawOutput` / `output` into a `Value`.
fn parse_structured_output(output: Option<&Value>) -> Option<Value> {
    let val = output?;
    if val.is_object() || val.is_array() {
        // Also unwrap `{ "output": "{\"messages\":...}" }` style wrappers.
        if let Some(inner_str) = val.get("output").and_then(Value::as_str)
            && let Ok(parsed) = serde_json::from_str::<Value>(inner_str.trim())
            && (parsed.is_object() || parsed.is_array())
        {
            return Some(parsed);
        }
        return Some(val.clone());
    }
    if let Some(s) = val.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(s.trim())
        && (parsed.is_object() || parsed.is_array())
    {
        return Some(parsed);
    }
    None
}

fn resolve_swarm_ref(
    params: &AcpSessionUpdateParams,
    arguments: &Value,
    parsed_output: Option<&Value>,
) -> String {
    extract_str(
        &params.update,
        &["swarmId", "swarm_id", "swarmRef", "swarm_ref"],
    )
    .or_else(|| extract_str(arguments, &["swarmId", "swarm_id", "swarmRef", "swarm_ref"]))
    .or_else(|| {
        parsed_output
            .and_then(|o| extract_str(o, &["swarmId", "swarm_id", "swarmRef", "swarm_ref"]))
    })
    .or_else(|| {
        let sid = params.session_id.trim();
        (!sid.is_empty()).then_some(sid)
    })
    .unwrap_or("swarm")
    .to_owned()
}

fn map_wire_member_status(member: &Value) -> AgentRunStatus {
    if member.get("killed").and_then(Value::as_bool) == Some(true) {
        return AgentRunStatus::Cancelled;
    }
    let phase = extract_str(member, &["phase", "state", "status"])
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match phase.as_str() {
        "killed" | "cancelled" | "canceled" => return AgentRunStatus::Cancelled,
        "stopped" => return AgentRunStatus::Stopped,
        "failed" | "error" | "errored" => return AgentRunStatus::Failed,
        "completed" | "done" => return AgentRunStatus::Completed,
        "waiting" | "mentions" | "all" | "idle" | "parked" => return AgentRunStatus::Waiting,
        "working" | "running" | "" => {}
        other => return AgentRunStatus::from_str_lossy(other),
    }
    if let Some(wake) = extract_str(member, &["wake_mode", "wakeMode"]) {
        match wake.trim().to_ascii_lowercase().as_str() {
            "working" => return AgentRunStatus::Running,
            "mentions" | "all" | "waiting" | "idle" | "parked" => return AgentRunStatus::Waiting,
            _ => {}
        }
    }
    if phase == "working" {
        AgentRunStatus::Running
    } else {
        // `phase == "running"` indicates the member session is alive, not necessarily
        // actively executing a turn unless `wake_mode == "working"`.
        AgentRunStatus::Waiting
    }
}

fn emit_board_messages_from_value(
    swarm_ref: &str,
    arr: &[Value],
    now_ms: u64,
    out: &mut Vec<AcpNormalizedEvent>,
) {
    let mut by_seq: BTreeMap<u64, AcpNormalizedEvent> = BTreeMap::new();
    for item in arr {
        let Some(seq) = item
            .get("seq")
            .or_else(|| item.get("sequence"))
            .and_then(Value::as_u64)
            .filter(|s| *s > 0)
        else {
            continue;
        };
        let Some(text) = item
            .get("text")
            .or_else(|| item.get("content"))
            .and_then(extract_text_block)
        else {
            continue;
        };
        let sender = extract_str(item, &["agent", "sender", "from"])
            .unwrap_or("agent")
            .to_owned();
        let kind = extract_str(item, &["kind", "messageKind"])
            .unwrap_or("post")
            .to_owned();
        let mentions = item
            .get("mentions")
            .and_then(Value::as_array)
            .map(|m_arr| {
                m_arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| extract_mentions(&text));
        let timestamp_ms = item
            .get("timestampMs")
            .or_else(|| item.get("timestamp_ms"))
            .or_else(|| item.get("createdAt"))
            .and_then(Value::as_u64)
            .unwrap_or(now_ms);
        by_seq
            .entry(seq)
            .or_insert(AcpNormalizedEvent::SwarmBoardPost {
                swarm_ref: swarm_ref.to_owned(),
                seq,
                sender,
                kind,
                mentions,
                text,
                timestamp_ms,
            });
    }
    out.extend(by_seq.into_values());
}

/// Folds `agy` coordinator swarm tool calls (`swarm`, `post_message`, `read_board`, `swarm_wait`)
/// into normalized `SwarmUpsert` / `AgentRunUpsert` / `SwarmBoardPost` events so the coordinator's
/// main chat renders one clean `SwarmAnchor` instead of raw swarm tool rows, and degrades
/// gracefully even when `.system_generated/swarm/` is unreachable.
pub fn normalize_agy_swarm_tool_call(
    ctx: &NormalizeContext,
    params: &AcpSessionUpdateParams,
    call: &crate::normalize::ToolCallSnapshot<'_>,
    now_ms: u64,
) -> Vec<AcpNormalizedEvent> {
    let crate::normalize::ToolCallSnapshot {
        call_id,
        raw_name,
        status_str,
        arguments,
        output,
        error,
    } = *call;
    if ctx.backend != AcpBackendKind::Agy {
        return Vec::new();
    }
    let tool = raw_name
        .and_then(canonical_agy_swarm_tool_name)
        .or_else(|| {
            ctx.folded_tool_names
                .get(call_id)
                .and_then(|n| canonical_agy_swarm_tool_name(n))
        });
    let Some(tool) = tool else {
        return Vec::new();
    };

    let parsed_output = parse_structured_output(output);
    let swarm_ref = resolve_swarm_ref(params, arguments, parsed_output.as_ref());
    let mut events: Vec<AcpNormalizedEvent> = Vec::new();

    match tool {
        "swarm" => {
            let action = extract_str(arguments, &["action"])
                .unwrap_or("")
                .to_ascii_lowercase();
            match action.as_str() {
                "title" => {
                    let title = extract_str(arguments, &["title"])
                        .or_else(|| {
                            parsed_output
                                .as_ref()
                                .and_then(|o| extract_str(o, &["title"]))
                        })
                        .map(str::to_owned);
                    events.push(AcpNormalizedEvent::SwarmUpsert {
                        swarm_ref,
                        title,
                        status: SwarmStatus::Active,
                        plan_steps: Vec::new(),
                    });
                }
                "add" => {
                    events.push(AcpNormalizedEvent::SwarmUpsert {
                        swarm_ref: swarm_ref.clone(),
                        title: None,
                        status: SwarmStatus::Active,
                        plan_steps: Vec::new(),
                    });
                    let base_name = extract_str(arguments, &["name"]).or_else(|| {
                        parsed_output
                            .as_ref()
                            .and_then(|o| extract_str(o, &["name"]))
                    });
                    let brief =
                        extract_str(arguments, &["brief", "task", "prompt"]).map(str::to_owned);
                    let model = extract_str(arguments, &["model"])
                        .or_else(|| {
                            parsed_output
                                .as_ref()
                                .and_then(|o| extract_str(o, &["model"]))
                        })
                        .map(str::to_owned);
                    let workspace = extract_str(arguments, &["workspace", "workspace_mode"]);
                    let failed = error.is_some()
                        || matches!(
                            status_str.trim().to_ascii_lowercase().as_str(),
                            "failed" | "error"
                        );
                    let worker_status = if failed {
                        AgentRunStatus::Failed
                    } else {
                        AgentRunStatus::Running
                    };
                    let activity = match workspace {
                        Some(ws) if !ws.eq_ignore_ascii_case("inherit") => Some(format!("ws:{ws}")),
                        _ => Some("spawned".to_owned()),
                    };

                    let mut targets: Vec<(String, Option<String>)> = Vec::new();
                    if let Some(base) = base_name {
                        if let Some(tasks) = arguments.get("tasks").and_then(Value::as_array)
                            && !tasks.is_empty()
                        {
                            for (idx, task_val) in
                                tasks.iter().take(MAX_WIRE_SWARM_FANOUT).enumerate()
                            {
                                let slice =
                                    task_val.as_str().map(str::trim).filter(|s| !s.is_empty());
                                let full_task = match (brief.as_deref(), slice) {
                                    (Some(b), Some(s)) => Some(format!("{s}: {b}")),
                                    (None, Some(s)) => Some(s.to_owned()),
                                    (Some(b), None) => Some(b.to_owned()),
                                    (None, None) => None,
                                };
                                targets.push((format!("{base}-{}", idx + 1), full_task));
                            }
                        } else if let Some(n) = arguments.get("n").and_then(Value::as_u64)
                            && n > 1
                        {
                            let count = (n as usize).min(MAX_WIRE_SWARM_FANOUT);
                            for idx in 1..=count {
                                targets.push((format!("{base}-{idx}"), brief.clone()));
                            }
                        } else {
                            targets.push((base.to_owned(), brief.clone()));
                        }
                    }

                    let single_child_sid = if targets.len() == 1 {
                        parsed_output.as_ref().and_then(|o| {
                            extract_str(
                                o,
                                &[
                                    "conversation_id",
                                    "conversationId",
                                    "childSessionId",
                                    "child_session_id",
                                ],
                            )
                            .map(str::to_owned)
                        })
                    } else {
                        None
                    };

                    let mut mentions = Vec::new();
                    for (worker_name, worker_task) in targets {
                        mentions.push(worker_name.clone());
                        let child_sid = single_child_sid.clone();
                        let visibility_tier = if child_sid.is_some() {
                            SubagentVisibilityTier::FullTranscript
                        } else {
                            SubagentVisibilityTier::Coarse
                        };
                        let workspace_mode =
                            extract_str(arguments, &["workspace", "workspace_mode"])
                                .map(str::to_owned);
                        let workspace_path = parsed_output.as_ref().and_then(|o| {
                            extract_str(o, &["workspace_path", "worktree_path"]).map(str::to_owned)
                        });
                        events.push(AcpNormalizedEvent::AgentRunUpsert {
                            key: format!("{swarm_ref}:{worker_name}"),
                            parent_key: None,
                            swarm_ref: Some(swarm_ref.clone()),
                            origin: AgentRunOrigin::SwarmWorker,
                            role: Some("worker".to_owned()),
                            roster_name: Some(worker_name),
                            model: model.clone(),
                            status: worker_status,
                            task: bound_opt(worker_task, MAX_TASK_CHARS),
                            latest_activity: activity.clone(),
                            summary: None,
                            error: bound_opt(error.map(str::to_owned), MAX_ERROR_CHARS),
                            child_session_id: child_sid,
                            target_thread_id: None,
                            workspace_path,
                            workspace_mode,
                            depth: Some(1),
                            visibility_tier,
                        });
                    }

                    if let Some(seq) = parsed_output
                        .as_ref()
                        .and_then(|o| {
                            o.get("seq")
                                .or_else(|| o.get("board_seq"))
                                .and_then(Value::as_u64)
                        })
                        .filter(|s| *s > 0)
                        && let Some(brief_text) = brief.filter(|s| !s.is_empty())
                    {
                        events.push(AcpNormalizedEvent::SwarmBoardPost {
                            swarm_ref,
                            seq,
                            sender: "coordinator".to_owned(),
                            kind: "brief".to_owned(),
                            mentions,
                            text: brief_text,
                            timestamp_ms: now_ms,
                        });
                    }
                }
                "kill" => {
                    events.push(AcpNormalizedEvent::SwarmUpsert {
                        swarm_ref: swarm_ref.clone(),
                        title: None,
                        status: SwarmStatus::Active,
                        plan_steps: Vec::new(),
                    });
                    if let Some(name) = extract_str(arguments, &["name"]) {
                        events.push(AcpNormalizedEvent::AgentRunUpsert {
                            key: format!("{swarm_ref}:{name}"),
                            parent_key: None,
                            swarm_ref: Some(swarm_ref),
                            origin: AgentRunOrigin::SwarmWorker,
                            role: Some("worker".to_owned()),
                            roster_name: Some(name.to_owned()),
                            model: None,
                            status: AgentRunStatus::Cancelled,
                            task: None,
                            latest_activity: Some("killed".to_owned()),
                            summary: None,
                            error: None,
                            child_session_id: None,
                            target_thread_id: None,
                            workspace_path: None,
                            workspace_mode: None,
                            depth: Some(1),
                            visibility_tier: SubagentVisibilityTier::Coarse,
                        });
                    }
                }
                "model" => {
                    events.push(AcpNormalizedEvent::SwarmUpsert {
                        swarm_ref: swarm_ref.clone(),
                        title: None,
                        status: SwarmStatus::Active,
                        plan_steps: Vec::new(),
                    });
                    if let Some(name) =
                        extract_str(arguments, &["name"]).filter(|n| !n.eq_ignore_ascii_case("all"))
                    {
                        let model = extract_str(arguments, &["model"]).map(str::to_owned);
                        events.push(AcpNormalizedEvent::AgentRunUpsert {
                            key: format!("{swarm_ref}:{name}"),
                            parent_key: None,
                            swarm_ref: Some(swarm_ref),
                            origin: AgentRunOrigin::SwarmWorker,
                            role: Some("worker".to_owned()),
                            roster_name: Some(name.to_owned()),
                            model,
                            status: AgentRunStatus::Running,
                            task: None,
                            latest_activity: Some("model updated".to_owned()),
                            summary: None,
                            error: None,
                            child_session_id: None,
                            target_thread_id: None,
                            workspace_path: None,
                            workspace_mode: None,
                            depth: Some(1),
                            visibility_tier: SubagentVisibilityTier::Coarse,
                        });
                    }
                }
                _ => {
                    let title = parsed_output
                        .as_ref()
                        .and_then(|o| extract_str(o, &["title"]))
                        .map(str::to_owned);
                    events.push(AcpNormalizedEvent::SwarmUpsert {
                        swarm_ref: swarm_ref.clone(),
                        title,
                        status: SwarmStatus::Active,
                        plan_steps: Vec::new(),
                    });
                    if let Some(members_obj) = parsed_output
                        .as_ref()
                        .and_then(|o| o.get("members"))
                        .and_then(Value::as_object)
                    {
                        let sorted: BTreeMap<&str, &Value> =
                            members_obj.iter().map(|(k, v)| (k.as_str(), v)).collect();
                        for (name, m) in sorted {
                            let child_sid = extract_str(
                                m,
                                &["conversation_id", "conversationId", "childSessionId"],
                            )
                            .map(str::to_owned);
                            let visibility_tier = if child_sid.is_some() {
                                SubagentVisibilityTier::FullTranscript
                            } else {
                                SubagentVisibilityTier::Coarse
                            };
                            events.push(AcpNormalizedEvent::AgentRunUpsert {
                                key: format!("{swarm_ref}:{name}"),
                                parent_key: None,
                                swarm_ref: Some(swarm_ref.clone()),
                                origin: AgentRunOrigin::SwarmWorker,
                                role: extract_str(m, &["role"])
                                    .map(str::to_owned)
                                    .or_else(|| Some("worker".to_owned())),
                                roster_name: Some(name.to_owned()),
                                model: extract_str(m, &["applied_model", "model", "desired_model"])
                                    .map(str::to_owned),
                                status: map_wire_member_status(m),
                                task: None,
                                latest_activity: None,
                                summary: None,
                                error: None,
                                child_session_id: child_sid,
                                target_thread_id: None,
                                workspace_path: extract_str(
                                    m,
                                    &["workspace_path", "worktree_path"],
                                )
                                .map(str::to_owned),
                                workspace_mode: extract_str(m, &["workspace_mode", "workspace"])
                                    .map(str::to_owned),
                                depth: Some(1),
                                visibility_tier,
                            });
                        }
                    }
                }
            }
        }
        "post_message" => {
            events.push(AcpNormalizedEvent::SwarmUpsert {
                swarm_ref: swarm_ref.clone(),
                title: None,
                status: SwarmStatus::Active,
                plan_steps: Vec::new(),
            });
            let text = extract_str(arguments, &["text", "message", "content"])
                .or_else(|| {
                    parsed_output
                        .as_ref()
                        .and_then(|o| extract_str(o, &["text", "message"]))
                })
                .map(str::to_owned);
            let seq = parsed_output
                .as_ref()
                .and_then(|o| {
                    o.get("seq")
                        .or_else(|| o.get("sequence"))
                        .and_then(Value::as_u64)
                })
                .unwrap_or(0);
            if seq > 0
                && let Some(text) = text
            {
                let mentions = extract_mentions(&text);
                events.push(AcpNormalizedEvent::SwarmBoardPost {
                    swarm_ref,
                    seq,
                    sender: "coordinator".to_owned(),
                    kind: "post".to_owned(),
                    mentions,
                    text,
                    timestamp_ms: now_ms,
                });
            }
        }
        "read_board" => {
            events.push(AcpNormalizedEvent::SwarmUpsert {
                swarm_ref: swarm_ref.clone(),
                title: None,
                status: SwarmStatus::Active,
                plan_steps: Vec::new(),
            });
            if let Some(arr) = parsed_output
                .as_ref()
                .and_then(|o| o.get("messages").and_then(Value::as_array))
            {
                emit_board_messages_from_value(&swarm_ref, arr, now_ms, &mut events);
            }
        }
        "swarm_wait" => {
            let status = if matches!(
                status_str.trim().to_ascii_lowercase().as_str(),
                "running" | "in_progress" | "pending"
            ) {
                SwarmStatus::Waiting
            } else {
                SwarmStatus::Active
            };
            events.push(AcpNormalizedEvent::SwarmUpsert {
                swarm_ref: swarm_ref.clone(),
                title: None,
                status,
                plan_steps: Vec::new(),
            });
            if let Some(arr) = parsed_output
                .as_ref()
                .and_then(|o| o.get("messages").and_then(Value::as_array))
            {
                emit_board_messages_from_value(&swarm_ref, arr, now_ms, &mut events);
            }
        }
        _ => {}
    }

    events
}

/// Forward-compatible ACP v2 `subagent_update` normalizer supporting `childSessionId`, nested
/// enclosing `sessionId`, `parentRunId`, and optional nested child `update` steps.
pub fn normalize_acp_v2_subagent_update(
    ctx: &NormalizeContext,
    params: &AcpSessionUpdateParams,
    known_run_keys: &BTreeSet<String>,
    kind: &str,
) -> Vec<AcpNormalizedEvent> {
    let update = &params.update;
    let meta = params.effective_meta();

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

    let is_acp_v2 = update
        .get("childSessionId")
        .or_else(|| update.get("child_session_id"))
        .is_some();

    let origin = if is_acp_v2 {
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

    // Parent correlation priority:
    // 1. Explicit `parentRunId` / `parentSessionId` / `parentToolCallId` / `_meta`
    // 2. Nested enclosing `update.sessionId` or `params.session_id` when it matches a known child run
    let parent_key = extract_parent_correlation(update, meta).or_else(|| {
        let nested_sid = extract_str(update, &["sessionId", "session_id"]).or_else(|| {
            let s = params.session_id.trim();
            (!s.is_empty()).then_some(s)
        })?;
        (nested_sid != key
            && ctx.parent_session_id.as_deref() != Some(nested_sid)
            && known_run_keys.contains(nested_sid))
        .then(|| nested_sid.to_owned())
    });

    let visibility_tier = extract_str(update, &["visibilityTier", "visibility_tier"])
        .map(SubagentVisibilityTier::from_str_lossy)
        .unwrap_or(if child_session_id.is_some() {
            SubagentVisibilityTier::FullTranscript
        } else {
            ctx.default_visibility_tier
        });

    let mut events = vec![AcpNormalizedEvent::AgentRunUpsert {
        key: key.clone(),
        parent_key,
        swarm_ref: extract_str(update, &["swarmId", "swarm_id", "swarmRef", "swarm_ref"])
            .map(str::to_owned),
        origin,
        role: extract_str(update, &["role", "agentRole", "agent", "title", "name"])
            .map(str::to_owned),
        roster_name: extract_str(update, &["rosterName", "roster_name", "nickname"])
            .map(str::to_owned),
        model: extract_str(update, &["model"]).map(str::to_owned),
        status,
        task: bound_opt(
            extract_str(update, &["task", "prompt", "description"]).map(str::to_owned),
            MAX_TASK_CHARS,
        ),
        latest_activity: extract_str(update, &["latestActivity", "latest_activity", "activity"])
            .map(str::to_owned),
        summary: bound_opt(
            update
                .get("summary")
                .or_else(|| update.get("rawOutput"))
                .or_else(|| update.get("output"))
                .and_then(extract_text_block),
            MAX_SUMMARY_CHARS,
        ),
        error: bound_opt(
            update.get("error").and_then(extract_text_block),
            MAX_ERROR_CHARS,
        ),
        child_session_id,
        target_thread_id: extract_str(update, &["targetThreadId", "target_thread_id"])
            .map(str::to_owned),
        workspace_path: extract_str(
            update,
            &[
                "workspacePath",
                "workspace_path",
                "worktreePath",
                "worktree_path",
            ],
        )
        .map(str::to_owned),
        workspace_mode: extract_str(update, &["workspaceMode", "workspace_mode"])
            .map(str::to_owned),
        depth: update
            .get("depth")
            .and_then(Value::as_u64)
            .and_then(|d| u8::try_from(d).ok()),
        visibility_tier,
    }];

    // Optional nested child activity / tool step embedded inside an ACP v2 `subagent_update`.
    if let Some(nested) = update.get("update").or_else(|| update.get("step"))
        && nested.is_object()
    {
        let step_id = extract_str(nested, &["toolCallId", "tool_call_id", "id", "stepId"])
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let raw_s = nested.to_string();
                let h = fnv1a_64(&[&key, &raw_s]);
                format!("nested-step-{h:016x}")
            });
        let step_kind = extract_str(nested, &["sessionUpdate", "kind", "type"])
            .unwrap_or("step")
            .to_owned();
        let step_name = extract_str(nested, &["title", "name"])
            .unwrap_or(&step_kind)
            .to_owned();
        let step_status = extract_str(nested, &["status"])
            .unwrap_or("running")
            .to_owned();
        let detail = bound_opt(
            nested
                .get("detail")
                .or_else(|| nested.get("content"))
                .or_else(|| nested.get("rawOutput"))
                .or_else(|| nested.get("output"))
                .and_then(extract_text_block),
            MAX_STEP_DETAIL_CHARS,
        );
        events.push(AcpNormalizedEvent::AgentRunStep {
            run_key: key,
            step_id,
            kind: step_kind,
            name: step_name,
            status: step_status,
            detail,
            raw_payload: nested.clone(),
        });
    }

    events
}

/// Forward-compatible ACP v2 `session_message` / `session_message_chunk` (and `swarm_board_message`)
/// normalizer.
///
/// - When scoped to a swarm (`swarmId` or monotonic board `seq > 0`), emits `SwarmBoardPost`.
/// - When representing inter-session subagent communication without a swarm board sequence
///   (`fromSessionId` / `toSessionId` / `childSessionId`), emits `AgentRunStep` attributed to the
///   child run so inter-session messages are persisted in its on-demand transcript.
pub fn normalize_acp_v2_session_message(
    ctx: &NormalizeContext,
    params: &AcpSessionUpdateParams,
    known_run_keys: &BTreeSet<String>,
    kind: &str,
    now_ms: u64,
) -> Vec<AcpNormalizedEvent> {
    let update = &params.update;
    let is_chunk = kind == "session_message_chunk";

    let text = update
        .get("text")
        .or_else(|| update.get("content"))
        .or_else(|| update.get("delta"))
        .and_then(extract_text_block)
        .unwrap_or_default();
    if text.is_empty() {
        return Vec::new();
    }

    let sender = extract_str(
        update,
        &[
            "sender",
            "agent",
            "from",
            "fromSessionId",
            "from_session_id",
        ],
    )
    .unwrap_or("agent")
    .to_owned();
    let seq = update
        .get("seq")
        .or_else(|| update.get("sequence"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let explicit_swarm_ref = extract_str(update, &["swarmId", "swarm_id", "swarmRef", "swarm_ref"]);

    if explicit_swarm_ref.is_some() || seq > 0 {
        let swarm_ref = explicit_swarm_ref
            .or_else(|| {
                let s = params.session_id.trim();
                (!s.is_empty()).then_some(s)
            })
            .unwrap_or("swarm")
            .to_owned();
        if seq == 0 {
            return Vec::new();
        }
        let msg_kind = extract_str(update, &["kind", "messageKind"])
            .unwrap_or(if is_chunk { "chunk" } else { "post" })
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
            .unwrap_or_else(|| extract_mentions(&text));
        let timestamp_ms = update
            .get("timestampMs")
            .or_else(|| update.get("timestamp_ms"))
            .or_else(|| update.get("createdAt"))
            .and_then(Value::as_u64)
            .unwrap_or(now_ms);
        return vec![AcpNormalizedEvent::SwarmBoardPost {
            swarm_ref,
            seq,
            sender,
            kind: msg_kind,
            mentions,
            text,
            timestamp_ms,
        }];
    }

    // Inter-session ACP v2 `session_message` / `session_message_chunk` between parent & child runs.
    let run_key = extract_str(
        update,
        &[
            "childSessionId",
            "child_session_id",
            "parentRunId",
            "parent_run_id",
            "runId",
            "run_id",
        ],
    )
    .or_else(|| {
        let from = extract_str(update, &["fromSessionId", "from_session_id"]);
        let to = extract_str(update, &["toSessionId", "to_session_id", "targetSessionId"]);
        if let Some(f) = from
            && known_run_keys.contains(f)
        {
            return Some(f);
        }
        if let Some(t) = to
            && known_run_keys.contains(t)
        {
            return Some(t);
        }
        from.or(to)
    })
    .or_else(|| {
        let sid = params.session_id.trim();
        (!sid.is_empty()
            && ctx.parent_session_id.as_deref() != Some(sid)
            && known_run_keys.contains(sid))
        .then_some(sid)
    });

    let Some(run_key) = run_key else {
        return Vec::new();
    };
    let step_id = extract_str(update, &["messageId", "message_id", "id"])
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let h = fnv1a_64(&[kind, run_key, &sender, &text]);
            format!("{kind}-{run_key}-{now_ms}-{h:016x}")
        });

    vec![AcpNormalizedEvent::AgentRunStep {
        run_key: run_key.to_owned(),
        step_id,
        kind: kind.to_owned(),
        name: sender,
        status: if is_chunk {
            "streaming".to_owned()
        } else {
            "completed".to_owned()
        },
        detail: Some(canban_chat::truncate_bounded_chars(
            &text,
            MAX_STEP_DETAIL_CHARS,
        )),
        raw_payload: update.clone(),
    }]
}
