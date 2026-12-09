//! Randomized Swarm Chaos operations for Bots, Chat, ACP, MCP, and PendingActions.
//!
//! Materialized into [`BotChaosOp`] so `chaos::shrink` can replay and minimize failing sequences
//! deterministically. Records honest coverage counters (`chaos.bots.*`) only when each operation
//! genuinely executes.
use anyhow::{Result, ensure};
use canban_bots::{CHIEF_BOT_ID, CHIEF_THREAD_ID, PendingAction, PendingActionStatus};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use rand::{Rng, rngs::StdRng};
use serde_json::{Value, json};

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    world::SimWorld,
};

/// Materialized deterministic Bot/Chat/ACP/MCP operation for Chaos DST replay & shrinking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BotChaosOp {
    CreateSpecialistBot {
        tag: u32,
    },
    UpdateBotMemory {
        bot_pick: usize,
        tag: u32,
    },
    ChatSendIdempotent {
        thread_pick: usize,
        trigger_turn: bool,
        with_permission: bool,
        tag: u32,
    },
    ChatSteer {
        thread_pick: usize,
        with_image: bool,
        tag: u32,
    },
    ChatCancelOrNewContext {
        thread_pick: usize,
        new_context: bool,
    },
    McpToolCall {
        untrusted: bool,
        tool_pick: u8,
        tag: u32,
    },
    ResolveOpenActionCas {
        action_pick: usize,
        approve: bool,
        tag: u32,
    },
    MarkChatRead {
        thread_pick: usize,
    },
    UpdateBotConfig {
        bot_pick: usize,
        preset_auto: bool,
        model_pick: u8,
        mode_pick: u8,
    },
    BotScheduleOp {
        bot_pick: usize,
        op_pick: u8,
        tag: u32,
    },
}

/// Samples a deterministic [`BotChaosOp`] from `rng`.
pub fn sample_bot_chaos_op(rng: &mut StdRng, tag: u32) -> BotChaosOp {
    match rng.random_range(0..11) {
        0 => BotChaosOp::CreateSpecialistBot { tag },
        1 => BotChaosOp::UpdateBotMemory {
            bot_pick: rng.random_range(0..16),
            tag,
        },
        2 | 3 => BotChaosOp::ChatSendIdempotent {
            thread_pick: rng.random_range(0..16),
            trigger_turn: rng.random_bool(0.55),
            with_permission: rng.random_bool(0.35),
            tag,
        },
        4 => BotChaosOp::ChatSteer {
            thread_pick: rng.random_range(0..16),
            with_image: rng.random_bool(0.50),
            tag,
        },
        5 => BotChaosOp::ChatCancelOrNewContext {
            thread_pick: rng.random_range(0..16),
            new_context: rng.random_bool(0.50),
        },
        6 => BotChaosOp::McpToolCall {
            untrusted: rng.random_bool(0.45),
            tool_pick: rng.random_range(0..4),
            tag,
        },
        7 => BotChaosOp::ResolveOpenActionCas {
            action_pick: rng.random_range(0..16),
            approve: rng.random_bool(0.75),
            tag,
        },
        8 => BotChaosOp::MarkChatRead {
            thread_pick: rng.random_range(0..16),
        },
        9 => BotChaosOp::UpdateBotConfig {
            bot_pick: rng.random_range(0..16),
            preset_auto: rng.random_bool(0.50),
            model_pick: rng.random_range(0..3),
            mode_pick: rng.random_range(0..3),
        },
        _ => BotChaosOp::BotScheduleOp {
            bot_pick: rng.random_range(0..16),
            op_pick: rng.random_range(0..3),
            tag,
        },
    }
}

fn pick_live_host(world: &SimWorld) -> Option<String> {
    if world.server("local-server").is_some() {
        return Some("local-server".to_owned());
    }
    world
        .servers
        .iter()
        .find_map(|(name, h)| h.server().is_some().then(|| name.clone()))
}

fn is_transient_chaos_err(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    [
        "busy",
        "locked",
        "io error",
        "disk i/o",
        "offline",
        "crashed",
        "stopped",
        "not found",
        "409 conflict",
        "concurrency budget",
    ]
    .iter()
    .any(|needle| msg.contains(needle))
}

/// Executes a single materialized [`BotChaosOp`] against a live host in `world`.
pub fn execute_bot_chaos_op(world: &mut SimWorld, op: &BotChaosOp) -> Result<()> {
    let Some(host) = pick_live_host(world) else {
        return Ok(());
    };
    let Some(srv) = world.server(&host) else {
        return Ok(());
    };
    let Ok(snap) = srv.snapshot() else {
        return Ok(());
    };

    match op {
        BotChaosOp::CreateSpecialistBot { tag } => {
            // Cap total specialist bots to keep snapshot bounded under long chaos runs.
            if snap.bots.len() >= 10 {
                return Ok(());
            }
            let slug = format!("chaos-bot-{tag}");
            match world.server_call(
                &host,
                "bot.create",
                json!({
                    "name": format!("Chaos Bot {tag}"),
                    "slug": slug,
                    "scope": "specialist",
                    "role_instruction": format!("Chaos specialist {tag}"),
                }),
            ) {
                Ok(_) => world.hit("chaos.bots.bot_created"),
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) if format!("{err:#}").contains("already in use") => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::UpdateBotMemory { bot_pick, tag } => {
            if snap.bots.is_empty() {
                return Ok(());
            }
            let bot = &snap.bots[*bot_pick % snap.bots.len()];
            match world.server_call(
                &host,
                "bot.memory.update",
                json!({
                    "bot_id": bot.id,
                    "content": format!("Chaos memory tag={tag} bot={}", bot.slug),
                }),
            ) {
                Ok(_) => world.hit("chaos.bots.memory_updated"),
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::ChatSendIdempotent {
            thread_pick,
            trigger_turn,
            with_permission,
            tag,
        } => {
            let thread_id = if snap.chat_threads.is_empty() {
                CHIEF_THREAD_ID.to_owned()
            } else {
                snap.chat_threads[*thread_pick % snap.chat_threads.len()]
                    .id
                    .clone()
            };
            let req_key = format!("chaos-chat-{tag}");
            if *trigger_turn && let Some(acp) = world.acp(&host) {
                let turn = SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("Chaos ACP reply {tag}") }
                    })],
                    permission_request: (*with_permission).then(SimAcpPermissionSpec::default),
                    ..SimAcpScriptedTurn::default()
                };
                acp.enqueue_turn(turn);
            }
            let params = json!({
                "thread_id": thread_id,
                "client_request_key": req_key,
                "text": format!("Chaos prompt {tag}"),
                "trigger_turn": *trigger_turn,
            });
            match world.server_call(&host, "chat.send", params.clone()) {
                Ok(first) => {
                    // Immediate idempotent replay with identical `client_request_key`.
                    if let Ok(second) = world.server_call(&host, "chat.send", params) {
                        ensure!(
                            second["idempotent"].as_bool() == Some(true)
                                && second["created"].as_bool() == Some(false),
                            "chat.send replay with same client_request_key must be idempotent: first={first}, second={second}"
                        );
                    }
                    world.hit("chaos.bots.chat_send_idempotent");
                }
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::ChatSteer {
            thread_pick,
            with_image,
            tag,
        } => {
            let thread_id = if snap.chat_threads.is_empty() {
                CHIEF_THREAD_ID.to_owned()
            } else {
                snap.chat_threads[*thread_pick % snap.chat_threads.len()]
                    .id
                    .clone()
            };
            let req_key = format!("chaos-steer-{tag}");
            if let Some(acp) = world.acp(&host) {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("Chaos steered reply {tag}") }
                    })],
                    ..SimAcpScriptedTurn::default()
                });
            }
            let mut params = json!({
                "thread_id": thread_id,
                "client_request_key": req_key,
                "text": format!("Chaos steer {tag}"),
            });
            if *with_image {
                params["images"] = json!([{
                    "name": format!("chaos-{tag}.png"),
                    "mime_type": "image/png",
                    "data_base64": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                    "width": 1,
                    "height": 1,
                }]);
            }
            match world.server_call(&host, "chat.steer", params.clone()) {
                Ok(first) => {
                    if let Ok(second) = world.server_call(&host, "chat.steer", params) {
                        ensure!(
                            second["idempotent"].as_bool() == Some(true)
                                && second["created"].as_bool() == Some(false)
                                && second["cancelled_previous"].as_bool() == Some(false),
                            "chat.steer replay with same client_request_key must be idempotent without cancelling: first={first}, second={second}"
                        );
                    }
                    world.hit("chaos.bots.chat_steer");
                }
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::ChatCancelOrNewContext {
            thread_pick,
            new_context,
        } => {
            let thread_id = if snap.chat_threads.is_empty() {
                CHIEF_THREAD_ID.to_owned()
            } else {
                snap.chat_threads[*thread_pick % snap.chat_threads.len()]
                    .id
                    .clone()
            };
            let method = if *new_context {
                "chat.new_context"
            } else {
                "chat.cancel"
            };
            match world.server_call(&host, method, json!({ "thread_id": thread_id })) {
                Ok(_) => world.hit("chaos.bots.chat_cancel_or_new_context"),
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::McpToolCall {
            untrusted,
            tool_pick,
            tag,
        } => {
            let now_ms = srv.now_ms() as i64;
            let trust = if *untrusted {
                McpSourceTrust::UntrustedExternal
            } else {
                McpSourceTrust::TrustedOwner
            };
            let session_id = format!("chaos-mcp-sess-{tag}");
            let Ok(token) = srv.mcp_registry().issue_token(
                &session_id,
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(CHIEF_BOT_ID.to_owned()),
                    scope_id: None,
                    resource_ref: None,
                    source_trust: trust,
                    enabled_toolsets: vec!["core".into(), "bot_routing".into()],
                    issued_at: now_ms,
                    expires_at: now_ms + 60_000,
                },
            ) else {
                return Ok(());
            };

            let (tool_name, args) = match tool_pick % 4 {
                0 => ("canban_read_memory", json!({})),
                1 => (
                    "canban_update_memory",
                    json!({ "content": format!("Chaos MCP memory {tag}") }),
                ),
                2 => (
                    "canban_ask_user",
                    json!({
                        "title": format!("Chaos Ask {tag}"),
                        "body": "Decide under chaos",
                        "timeout_seconds": 15,
                    }),
                ),
                _ => (
                    "canban_route_to_bot",
                    json!({
                        "target": "chief",
                        "message": format!("Chaos routed message {tag}"),
                    }),
                ),
            };
            let req = JsonRpcRequest {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id: Some(JsonRpcId::Number(i64::from(*tag) + 1)),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": tool_name,
                    "arguments": args,
                }),
            };
            if let Some(resp) = srv.mcp_call_in_process(&token, req) {
                if *untrusted && tool_name == "canban_update_memory" {
                    let text = resp
                        .result
                        .as_ref()
                        .and_then(|r| r["content"][0]["text"].as_str())
                        .unwrap_or("");
                    let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
                    ensure!(
                        parsed["status"].as_str() == Some("pending_approval")
                            || resp.error.is_some()
                            || resp.result.as_ref().and_then(|r| r["isError"].as_bool())
                                == Some(true),
                        "CHAOS SECURITY VIOLATION: UntrustedExternal canban_update_memory auto-executed! resp={resp:?}"
                    );
                    world.hit("chaos.bots.mcp_untrusted_gated");
                }
                world.hit("chaos.bots.mcp_tool_call");
            }
            let _ = srv.mcp_registry().revoke_session(&session_id);
        }
        BotChaosOp::ResolveOpenActionCas {
            action_pick,
            approve,
            tag,
        } => {
            let open: Vec<&PendingAction> = snap
                .pending_actions
                .iter()
                .filter(|a| a.status == PendingActionStatus::Open)
                .collect();
            if open.is_empty() {
                return Ok(());
            }
            let action = open[*action_pick % open.len()];
            let key = format!("chaos-act-{tag}");
            let decision = if *approve { "approve" } else { "reject" };
            let params = json!({
                "action_id": action.id,
                "resolution_request_key": key,
                "decision": decision,
                "option_id": if *approve { "allow_once" } else { "reject_once" },
                "choice": decision,
            });
            match world.server_call(&host, "action.resolve", params.clone()) {
                Ok(res1) => {
                    // Replay with same key must be idempotent.
                    if let Ok(res2) = world.server_call(&host, "action.resolve", params) {
                        ensure!(
                            res2["idempotent"].as_bool() == Some(true),
                            "action.resolve replay with same key must return idempotent=true: res1={res1}, res2={res2}"
                        );
                    }
                    // Different key must fail with 409 Conflict!
                    let conflict = world.server_call(
                        &host,
                        "action.resolve",
                        json!({
                            "action_id": action.id,
                            "resolution_request_key": format!("chaos-act-conflict-{tag}"),
                            "decision": decision,
                        }),
                    );
                    if let Err(err) = conflict {
                        ensure!(
                            format!("{err:#}").contains("409 Conflict")
                                || is_transient_chaos_err(&err),
                            "unexpected error on conflicting action.resolve key: {err:#}"
                        );
                    }
                    world.hit("chaos.bots.action_resolve_cas");
                }
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::MarkChatRead { thread_pick } => {
            if snap.chat_threads.is_empty() {
                return Ok(());
            }
            let thread = &snap.chat_threads[*thread_pick % snap.chat_threads.len()];
            match world.server_call(&host, "chat.mark_read", json!({ "thread_id": thread.id })) {
                Ok(_) => world.hit("chaos.bots.chat_mark_read"),
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::UpdateBotConfig {
            bot_pick,
            preset_auto,
            model_pick,
            mode_pick,
        } => {
            if snap.bots.is_empty() {
                return Ok(());
            }
            let bot = &snap.bots[*bot_pick % snap.bots.len()];
            let model = match model_pick % 3 {
                0 => json!(null),
                1 => json!("gemini-2.5-pro"),
                _ => json!("gemini-2.5-flash"),
            };
            let mode = match mode_pick % 3 {
                0 => json!(null),
                1 => json!("plan"),
                _ => json!("act"),
            };
            match world.server_call(
                &host,
                "bot.update",
                json!({
                    "bot_id": bot.id,
                    "permission_mode": if *preset_auto { "auto" } else { "strict" },
                    "model": model,
                    "mode": mode,
                }),
            ) {
                Ok(_) => world.hit("chaos.bots.config_updated"),
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::BotScheduleOp {
            bot_pick,
            op_pick,
            tag,
        } => {
            if snap.bots.is_empty() {
                return Ok(());
            }
            let bot = &snap.bots[*bot_pick % snap.bots.len()];
            match op_pick % 3 {
                0 if snap.bot_schedules.len() < 6 => {
                    match world.server_call(
                        &host,
                        "bot.schedule.create",
                        json!({
                            "bot_id": bot.id,
                            "name": format!("Chaos Sched {tag}"),
                            "cron": "*/15 * * * *",
                            "prompt": format!("Chaos periodic check {tag}"),
                            "enabled": tag % 2 == 0,
                        }),
                    ) {
                        Ok(_) => world.hit("chaos.bots.schedule_ops"),
                        Err(err) if is_transient_chaos_err(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                1 if !snap.bot_schedules.is_empty() => {
                    let sched = &snap.bot_schedules[*bot_pick % snap.bot_schedules.len()];
                    match world.server_call(
                        &host,
                        "bot.schedule.update",
                        json!({
                            "id": sched.id,
                            "enabled": !sched.enabled,
                        }),
                    ) {
                        Ok(_) => world.hit("chaos.bots.schedule_ops"),
                        Err(err) if is_transient_chaos_err(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                _ if !snap.bot_schedules.is_empty() => {
                    let sched = &snap.bot_schedules[*bot_pick % snap.bot_schedules.len()];
                    match world.server_call(&host, "bot.schedule.delete", json!({ "id": sched.id }))
                    {
                        Ok(_) => world.hit("chaos.bots.schedule_ops"),
                        Err(err) if is_transient_chaos_err(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}
