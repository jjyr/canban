//! Randomized Swarm Chaos operations for Bots, Chat, ACP, MCP, and PendingActions.
//!
//! Materialized into [`BotChaosOp`] so `chaos::shrink` can replay and minimize failing sequences
//! deterministically. Records honest coverage counters (`chaos.bots.*`) only when each operation
//! genuinely executes.
use std::{collections::BTreeSet, path::Path};

use anyhow::{Result, ensure};
use canban_bots::{
    CHIEF_BOT_ID, CHIEF_THREAD_ID, ChatCacheMergeOutcome, ChatContentPart, ChatDeltaPatch,
    ChatHistoryCache, ChatMessage, ChatMessageStatus, ChatOutboxQueue, ChatSenderKind,
    ChatSyncPlan, MAIN_BOT_ID, MAIN_THREAD_ID, MAX_MESSAGES_PER_THREAD, PendingAction,
    PendingActionStatus, QueuedChatSend, ReconnectCoalescer,
};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::GLOBAL_PROJECT_ID;
use rand::{Rng, rngs::StdRng};
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        SimAcpPermissionSpec, SimAcpScriptedTurn, claude_nested_subagent_turn, claude_teams_turn,
        gemini_coarse_subagent_turn, opencode_task_turn, pi_normal_task_tool_turn,
    },
    exec::SimGitRepo,
    scenarios::multi_host_web_payload::{
        MOBILE_FORBIDDEN_SNAPSHOT_FIELDS, assert_mobile_snapshot_stripped,
    },
    web_push_fake::{TEST_AUTH_B64, TEST_P256DH_B64},
    wire_telemetry::WireChannel,
    world::SimWorld,
};
use canban_app_server::WebPushSendOutcome;
use canban_bot_connector::{
    DISCORD_MAX_CHARS, FEISHU_MAX_CHARS, InboundEvent, SLACK_MAX_CHARS, TELEGRAM_MAX_UTF16_UNITS,
};
use canban_bots::ChannelPlatform;

/// Materialized deterministic Bot/Chat/ACP/MCP operation for Chaos DST replay & shrinking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BotChaosOp {
    ConversationLifecycleOp {
        op_pick: u8,
        thread_pick: usize,
        project_scoped: bool,
        tag: u32,
    },
    DispatchCardMcp {
        project_scoped: bool,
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
    ProjectBotGitObserve {
        op_pick: u8,
        tag: u32,
    },
    ListBotCommands {
        bot_pick: usize,
    },
    WebGatewayOp {
        op_pick: u8,
        tag: u32,
    },
    WebMobilePayloadProbe {
        host_pick: usize,
        tag: u32,
    },
    ChannelChaosOp {
        op_pick: u8,
        tag: u32,
    },
    SubagentProtocolChaos {
        vendor_pick: u8,
        fault_pick: u8,
        tag: u32,
    },
}

/// Samples a deterministic [`BotChaosOp`] from `rng`.
pub fn sample_bot_chaos_op(rng: &mut StdRng, tag: u32) -> BotChaosOp {
    match rng.random_range(0..22) {
        0 | 15 => BotChaosOp::ConversationLifecycleOp {
            op_pick: rng.random_range(0..3),
            thread_pick: rng.random_range(0..16),
            project_scoped: rng.random_bool(0.50),
            tag,
        },
        1 => BotChaosOp::DispatchCardMcp {
            project_scoped: rng.random_bool(0.50),
            tag,
        },
        2 | 3 => BotChaosOp::ChatSendIdempotent {
            thread_pick: rng.random_range(0..16),
            trigger_turn: rng.random_bool(0.55),
            with_permission: rng.random_bool(0.35),
            tag,
        },
        5 => {
            if rng.random_bool(0.50) {
                BotChaosOp::ChatSteer {
                    thread_pick: rng.random_range(0..16),
                    with_image: rng.random_bool(0.50),
                    tag,
                }
            } else {
                BotChaosOp::ChatCancelOrNewContext {
                    thread_pick: rng.random_range(0..16),
                    new_context: rng.random_bool(0.50),
                }
            }
        }
        6 => BotChaosOp::McpToolCall {
            untrusted: rng.random_bool(0.45),
            tool_pick: rng.random_range(0..4),
            tag,
        },
        8 => BotChaosOp::ResolveOpenActionCas {
            action_pick: rng.random_range(0..16),
            approve: rng.random_bool(0.75),
            tag,
        },
        9 => {
            let pick = rng.random_range(0..16);
            if tag.is_multiple_of(3) {
                BotChaosOp::MarkChatRead { thread_pick: pick }
            } else {
                BotChaosOp::SubagentProtocolChaos {
                    vendor_pick: (pick % 5) as u8,
                    fault_pick: (tag % 4) as u8,
                    tag,
                }
            }
        }
        10 | 17 => BotChaosOp::UpdateBotConfig {
            bot_pick: rng.random_range(0..16),
            preset_auto: rng.random_bool(0.50),
            model_pick: rng.random_range(0..3),
            mode_pick: rng.random_range(0..3),
        },
        11 | 12 => BotChaosOp::BotScheduleOp {
            bot_pick: rng.random_range(0..16),
            op_pick: rng.random_range(0..3),
            tag,
        },
        13 => BotChaosOp::ListBotCommands {
            bot_pick: rng.random_range(0..16),
        },
        14 => BotChaosOp::WebGatewayOp {
            op_pick: rng.random_range(0..4),
            tag,
        },
        16 => BotChaosOp::WebMobilePayloadProbe {
            host_pick: rng.random_range(0..8),
            tag,
        },
        4 | 7 | 19 | 20 => BotChaosOp::ChannelChaosOp {
            op_pick: rng.random_range(0..2),
            tag,
        },
        _ => BotChaosOp::ProjectBotGitObserve {
            op_pick: rng.random_range(0..2),
            tag,
        },
    }
}

fn wait_chaos_open_permission(world: &mut SimWorld, host: &str, thread_id: &str) -> Option<String> {
    let h = host.to_owned();
    let tid = thread_id.to_owned();
    let mut found = None;
    let _ = world.wait_until(2_500, |w| {
        let Some(srv) = w.server(&h) else {
            return Ok(true);
        };
        let Ok(snap) = srv.snapshot() else {
            return Ok(false);
        };
        if let Some(act) = snap
            .pending_actions
            .iter()
            .find(|a| a.kind == "permission" && a.thread_id == tid && a.status.is_open())
        {
            found = Some(act.id.clone());
            return Ok(true);
        }
        Ok(false)
    });
    found
}

fn wait_chaos_msg_completed(
    world: &mut SimWorld,
    host: &str,
    thread_id: &str,
    msg_id: &str,
) -> Option<ChatMessage> {
    let h = host.to_owned();
    let tid = thread_id.to_owned();
    let mid = msg_id.to_owned();
    let mut found = None;
    let _ = world.wait_until(3_000, |w| {
        let Some(srv) = w.server(&h) else {
            return Ok(true);
        };
        let Ok(res) = srv.call(
            "chat.messages.list",
            json!({ "thread_id": tid, "limit": 50 }),
        ) else {
            return Ok(false);
        };
        let Ok(msgs) = serde_json::from_value::<Vec<ChatMessage>>(res["messages"].clone()) else {
            return Ok(false);
        };
        if let Some(msg) = msgs.into_iter().find(|m| m.id == mid)
            && msg.status != ChatMessageStatus::Streaming
        {
            if msg.status == ChatMessageStatus::Completed {
                found = Some(msg);
            }
            return Ok(true);
        }
        Ok(false)
    });
    found
}

fn count_worktree_embeds(msg: &ChatMessage) -> usize {
    msg.parts
        .iter()
        .filter(|p| matches!(p, ChatContentPart::RichEmbed(e) if e.kind == "worktree"))
        .count()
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

/// Picks a target host for chat chaos operations.
/// Returns `(host_id, use_client_call)`. Remote hosts ALWAYS route through
/// `world.client_call(...)` (`MultiHostClient`), even while partitioned or reconnecting,
/// so chaos fuzzes 1-RTT fast-path, offline Outbox queuing, coalescing, and ReadCache.
fn pick_chat_chaos_target(world: &SimWorld, selector: usize) -> Option<(String, bool)> {
    let remote_hosts: Vec<String> = world
        .servers
        .keys()
        .filter(|name| name.as_str() != "local-server")
        .cloned()
        .collect();
    let has_local = world.server("local-server").is_some();
    let has_client = world.client_named(crate::world::PRIMARY_CLIENT).is_some();

    if !remote_hosts.is_empty() && has_client && (!has_local || selector % 2 == 1) {
        let host = remote_hosts[(selector / 2) % remote_hosts.len()].clone();
        return Some((host, true));
    }
    if has_local {
        return Some(("local-server".to_owned(), false));
    }
    if !remote_hosts.is_empty() && has_client {
        let host = remote_hosts[selector % remote_hosts.len()].clone();
        return Some((host, true));
    }
    pick_live_host(world).map(|h| (h, false))
}

fn is_client_exec_timeout(msg: &str) -> bool {
    msg.contains("120000ms") || msg.contains("client_exec") || msg.contains("virtual time")
}

fn is_transient_chaos_err(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    if is_client_exec_timeout(&msg) {
        return false;
    }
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
        "timed out",
        "timeout",
        "disconnected",
        "not connected",
        "unavailable",
        "auth",
        "revoked",
        "key mismatch",
        "reset",
        "broken pipe",
        "unexpected eof",
        "stream closed",
        "command channel closed",
        "already in progress",
    ]
    .iter()
    .any(|needle| msg.contains(needle))
}

/// Narrower transient error filter for remote `world.client_call(...)` chat RPCs.
/// For queueable chat methods (`chat.send`, `chat.steer`, `chat.cancel`, `chat.mark_read`,
/// `chat.thread.create/update/delete`), NEVER swallows `"unavailable"`, `"offline"`,
/// `"not found"`, or `client_exec` `120000ms` hang timeouts so offline-queue and routing
/// regressions fail chaos immediately.
fn is_transient_remote_chat_err(err: &anyhow::Error, queueable: bool) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    if is_client_exec_timeout(&msg) {
        return false;
    }
    if queueable
        && (msg.contains("unavailable") || msg.contains("offline") || msg.contains("not found"))
    {
        return false;
    }
    let common = [
        "busy",
        "locked",
        "io error",
        "disk i/o",
        "crashed",
        "stopped",
        "409 conflict",
        "concurrency budget",
        "timed out",
        "timeout",
        "disconnected",
        "not connected",
        "auth",
        "revoked",
        "key mismatch",
        "reset",
        "broken pipe",
        "unexpected eof",
        "stream closed",
        "command channel closed",
        "already in progress",
    ];
    if common.iter().any(|needle| msg.contains(needle)) {
        return true;
    }
    if !queueable {
        return ["offline", "unavailable", "not found"]
            .iter()
            .any(|needle| msg.contains(needle));
    }
    false
}

/// Deterministic virtual latency budget (ms) for non-blocking interactive server RPCs in chaos.
const INTERACTIVE_SERVER_RPC_BUDGET_MS: u64 = 500;

/// Executes a single materialized [`BotChaosOp`] in `world`.
/// Remote chat operations route through `world.client_call(...)` (`MultiHostClient`), including
/// while remote hosts are partitioned or reconnecting.
pub fn execute_bot_chaos_op(
    world: &mut SimWorld,
    oracle: &mut crate::oracle::InvariantOracle,
    op: &BotChaosOp,
) -> Result<()> {
    match op {
        BotChaosOp::ConversationLifecycleOp {
            op_pick,
            thread_pick,
            project_scoped,
            tag,
        } => {
            let Some((host, use_client)) =
                pick_chat_chaos_target(world, (*tag as usize).wrapping_add(*thread_pick))
            else {
                return Ok(());
            };
            if use_client {
                let Ok(snap) = world.client_merged_snapshot() else {
                    return Ok(());
                };
                let host_threads: Vec<_> = snap
                    .chat_threads
                    .iter()
                    .filter(|t| snap.host_of(&t.id) == host)
                    .collect();
                let convs: Vec<_> = host_threads
                    .iter()
                    .copied()
                    .filter(|t| t.owner.is_conversation())
                    .collect();
                let (method, params) = match op_pick % 3 {
                    0 if host_threads.len() < 16 => {
                        let params = if *project_scoped
                            && let Some(proj) = snap.projects.iter().find(|p| {
                                snap.host_of(&p.id) == host
                                    && p.id != GLOBAL_PROJECT_ID
                                    && !p.id.is_empty()
                            }) {
                            json!({
                                "host_id": host,
                                "project_id": proj.id,
                                "title": format!("Chaos Remote Project Conv {tag}"),
                            })
                        } else {
                            json!({
                                "host_id": host,
                                "scope_id": GLOBAL_PROJECT_ID,
                                "title": format!("Chaos Remote General Conv {tag}"),
                            })
                        };
                        ("chat.thread.create", params)
                    }
                    1 if !convs.is_empty() => {
                        let conv = convs[*thread_pick % convs.len()];
                        (
                            "chat.thread.update",
                            json!({
                                "host_id": host,
                                "thread_id": conv.id,
                                "title": format!("Chaos Remote Renamed Conv {tag}"),
                                "archived": tag % 4 == 0,
                            }),
                        )
                    }
                    _ if convs.len() > 1 => {
                        let conv = convs[*thread_pick % convs.len()];
                        (
                            "chat.thread.delete",
                            json!({
                                "host_id": host,
                                "thread_id": conv.id,
                            }),
                        )
                    }
                    _ if host_threads.len() < 16 => (
                        "chat.thread.create",
                        json!({
                            "host_id": host,
                            "scope_id": GLOBAL_PROJECT_ID,
                            "title": format!("Chaos Remote General Conv {tag}"),
                        }),
                    ),
                    _ => return Ok(()),
                };
                match world.client_call(method, params, None) {
                    Ok(res) => {
                        world.hit("chaos.bots.conversation_lifecycle");
                        world.hit("chaos.bots.remote_client_chat_op");
                        if res["offline_queued"] == true {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    }
                    Err(err) if is_transient_remote_chat_err(&err, true) => {}
                    Err(err) => return Err(err),
                }
                return Ok(());
            }
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let Ok(snap) = srv.snapshot() else {
                return Ok(());
            };
            let convs: Vec<_> = snap
                .chat_threads
                .iter()
                .filter(|t| t.owner.is_conversation())
                .collect();
            match op_pick % 3 {
                0 if snap.chat_threads.len() < 16 => {
                    let params = if *project_scoped
                        && let Some(proj) = snap
                            .projects
                            .iter()
                            .find(|p| p.id != GLOBAL_PROJECT_ID && !p.id.is_empty())
                    {
                        json!({
                            "project_id": proj.id,
                            "title": format!("Chaos Project Conv {tag}"),
                        })
                    } else {
                        json!({
                            "scope_id": GLOBAL_PROJECT_ID,
                            "title": format!("Chaos General Conv {tag}"),
                        })
                    };
                    let t0 = world.now_ms();
                    match world.server_call(&host, "chat.thread.create", params) {
                        Ok(_) => {
                            let elapsed = world.now_ms().saturating_sub(t0);
                            oracle.record_interactive_latency(
                                world,
                                "chat.thread.create",
                                &host,
                                elapsed,
                                INTERACTIVE_SERVER_RPC_BUDGET_MS,
                            )?;
                            world.hit("chaos.bots.conversation_lifecycle");
                        }
                        Err(err) if is_transient_chaos_err(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                1 if !convs.is_empty() => {
                    let conv = convs[*thread_pick % convs.len()];
                    let t0 = world.now_ms();
                    match world.server_call(
                        &host,
                        "chat.thread.update",
                        json!({
                            "thread_id": conv.id,
                            "title": format!("Chaos Renamed Conv {tag}"),
                            "archived": tag % 4 == 0,
                        }),
                    ) {
                        Ok(_) => {
                            let elapsed = world.now_ms().saturating_sub(t0);
                            oracle.record_interactive_latency(
                                world,
                                "chat.thread.update",
                                &host,
                                elapsed,
                                INTERACTIVE_SERVER_RPC_BUDGET_MS,
                            )?;
                            world.hit("chaos.bots.conversation_lifecycle");
                        }
                        Err(err) if is_transient_chaos_err(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                _ if convs.len() > 1 => {
                    let conv = convs[*thread_pick % convs.len()];
                    let t0 = world.now_ms();
                    match world.server_call(
                        &host,
                        "chat.thread.delete",
                        json!({ "thread_id": conv.id }),
                    ) {
                        Ok(_) => {
                            let elapsed = world.now_ms().saturating_sub(t0);
                            oracle.record_interactive_latency(
                                world,
                                "chat.thread.delete",
                                &host,
                                elapsed,
                                INTERACTIVE_SERVER_RPC_BUDGET_MS,
                            )?;
                            world.hit("chaos.bots.conversation_lifecycle");
                        }
                        Err(err) if is_transient_chaos_err(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                _ => {
                    // Fallback to creating a General conversation so the op always exercises lifecycle.
                    if snap.chat_threads.len() < 16 {
                        let t0 = world.now_ms();
                        match world.server_call(
                            &host,
                            "chat.thread.create",
                            json!({
                                "scope_id": GLOBAL_PROJECT_ID,
                                "title": format!("Chaos General Conv {tag}"),
                            }),
                        ) {
                            Ok(_) => {
                                let elapsed = world.now_ms().saturating_sub(t0);
                                oracle.record_interactive_latency(
                                    world,
                                    "chat.thread.create",
                                    &host,
                                    elapsed,
                                    INTERACTIVE_SERVER_RPC_BUDGET_MS,
                                )?;
                                world.hit("chaos.bots.conversation_lifecycle");
                            }
                            Err(err) if is_transient_chaos_err(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                }
            }
            return Ok(());
        }
        BotChaosOp::ChatSendIdempotent {
            thread_pick,
            trigger_turn,
            with_permission,
            tag,
        } => {
            let Some((host, use_client)) =
                pick_chat_chaos_target(world, (*tag as usize).wrapping_add(*thread_pick))
            else {
                return Ok(());
            };
            if use_client {
                let Ok(snap) = world.client_merged_snapshot() else {
                    return Ok(());
                };
                let host_threads: Vec<_> = snap
                    .chat_threads
                    .iter()
                    .filter(|t| snap.host_of(&t.id) == host && !t.archived)
                    .collect();
                let thread_id = if host_threads.is_empty() {
                    MAIN_THREAD_ID.to_owned()
                } else {
                    host_threads[*thread_pick % host_threads.len()].id.clone()
                };
                let req_key = format!("chaos-remote-chat-{tag}");
                if *trigger_turn && let Some(acp) = world.acp(&host) {
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("Chaos remote ACP reply {tag}") }
                        })],
                        permission_request: (*with_permission).then(SimAcpPermissionSpec::default),
                        ..SimAcpScriptedTurn::default()
                    });
                }
                let params = json!({
                    "host_id": host,
                    "thread_id": thread_id,
                    "client_request_key": req_key,
                    "text": format!("Chaos remote prompt {tag}"),
                    "trigger_turn": *trigger_turn,
                });
                match world.client_call("chat.send", params.clone(), None) {
                    Ok(first) => {
                        let offline_queued = first["offline_queued"] == true;
                        if offline_queued {
                            ensure!(
                                first["message"]["id"].is_string(),
                                "offline-queued remote chat.send must return synthetic message.id: {first}"
                            );
                            // Replay identical `client_request_key` while offline to verify outbox dedup.
                            if let Ok(second) = world.client_call("chat.send", params, None) {
                                if second["offline_queued"] == true {
                                    ensure!(
                                        second["mutation_id"] == first["mutation_id"]
                                            && second["message"]["id"] == first["message"]["id"],
                                        "offline-queued remote chat.send replay with same client_request_key must dedup in outbox: first={first}, second={second}"
                                    );
                                } else {
                                    ensure!(
                                        second["idempotent"].as_bool() == Some(true)
                                            && second["created"].as_bool() == Some(false),
                                        "remote chat.send replay after reconnect with same client_request_key must be idempotent: first={first}, second={second}"
                                    );
                                }
                            }
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        } else if let Ok(second) = world.client_call("chat.send", params, None)
                            && second["offline_queued"] != true
                        {
                            ensure!(
                                second["idempotent"].as_bool() == Some(true)
                                    && second["created"].as_bool() == Some(false),
                                "remote chat.send replay with same client_request_key must be idempotent: first={first}, second={second}"
                            );
                        }
                        world.hit("chaos.bots.chat_send_idempotent");
                        world.hit("chaos.bots.remote_client_chat_op");
                    }
                    Err(err) if is_transient_remote_chat_err(&err, true) => {}
                    Err(err) => return Err(err),
                }
                return Ok(());
            }
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let Ok(snap) = srv.snapshot() else {
                return Ok(());
            };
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
            let t0 = world.now_ms();
            match world.server_call(&host, "chat.send", params.clone()) {
                Ok(first) => {
                    let elapsed = world.now_ms().saturating_sub(t0);
                    oracle.record_interactive_latency(
                        world,
                        "chat.send",
                        &host,
                        elapsed,
                        INTERACTIVE_SERVER_RPC_BUDGET_MS,
                    )?;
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
            return Ok(());
        }
        BotChaosOp::ChatSteer {
            thread_pick,
            with_image,
            tag,
        } => {
            let Some((host, use_client)) =
                pick_chat_chaos_target(world, (*tag as usize).wrapping_add(*thread_pick))
            else {
                return Ok(());
            };
            if use_client {
                let Ok(snap) = world.client_merged_snapshot() else {
                    return Ok(());
                };
                let host_threads: Vec<_> = snap
                    .chat_threads
                    .iter()
                    .filter(|t| snap.host_of(&t.id) == host && !t.archived)
                    .collect();
                let thread_id = if host_threads.is_empty() {
                    MAIN_THREAD_ID.to_owned()
                } else {
                    host_threads[*thread_pick % host_threads.len()].id.clone()
                };
                let req_key = format!("chaos-remote-steer-{tag}");
                if let Some(acp) = world.acp(&host) {
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("Chaos remote steered reply {tag}") }
                        })],
                        ..SimAcpScriptedTurn::default()
                    });
                }
                let mut params = json!({
                    "host_id": host,
                    "thread_id": thread_id,
                    "client_request_key": req_key,
                    "text": format!("Chaos remote steer {tag}"),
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
                match world.client_call("chat.steer", params.clone(), None) {
                    Ok(first) => {
                        let offline_queued = first["offline_queued"] == true;
                        if offline_queued {
                            ensure!(
                                first["message"]["id"].is_string(),
                                "offline-queued remote chat.steer must return synthetic message.id: {first}"
                            );
                            // Replay identical `client_request_key` while offline to verify outbox dedup.
                            if let Ok(second) = world.client_call("chat.steer", params, None) {
                                if second["offline_queued"] == true {
                                    ensure!(
                                        second["mutation_id"] == first["mutation_id"]
                                            && second["message"]["id"] == first["message"]["id"],
                                        "offline-queued remote chat.steer replay with same client_request_key must dedup in outbox: first={first}, second={second}"
                                    );
                                } else {
                                    ensure!(
                                        second["idempotent"].as_bool() == Some(true)
                                            && second["created"].as_bool() == Some(false)
                                            && second["cancelled_previous"].as_bool()
                                                == Some(false),
                                        "remote chat.steer replay after reconnect with same client_request_key must be idempotent without cancelling: first={first}, second={second}"
                                    );
                                }
                            }
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        } else if let Ok(second) = world.client_call("chat.steer", params, None)
                            && second["offline_queued"] != true
                        {
                            ensure!(
                                second["idempotent"].as_bool() == Some(true)
                                    && second["created"].as_bool() == Some(false)
                                    && second["cancelled_previous"].as_bool() == Some(false),
                                "remote chat.steer replay with same client_request_key must be idempotent without cancelling: first={first}, second={second}"
                            );
                        }
                        world.hit("chaos.bots.chat_steer");
                        world.hit("chaos.bots.remote_client_chat_op");
                    }
                    Err(err) if is_transient_remote_chat_err(&err, true) => {}
                    Err(err) => return Err(err),
                }
                return Ok(());
            }
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let Ok(snap) = srv.snapshot() else {
                return Ok(());
            };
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
            return Ok(());
        }
        BotChaosOp::ChatCancelOrNewContext {
            thread_pick,
            new_context,
        } => {
            let Some((host, use_client)) = pick_chat_chaos_target(world, *thread_pick) else {
                return Ok(());
            };
            let method = if *new_context {
                "chat.new_context"
            } else {
                "chat.cancel"
            };
            if use_client {
                let Ok(snap) = world.client_merged_snapshot() else {
                    return Ok(());
                };
                let host_threads: Vec<_> = snap
                    .chat_threads
                    .iter()
                    .filter(|t| snap.host_of(&t.id) == host && !t.archived)
                    .collect();
                let thread_id = if host_threads.is_empty() {
                    MAIN_THREAD_ID.to_owned()
                } else {
                    host_threads[*thread_pick % host_threads.len()].id.clone()
                };
                match world.client_call(
                    method,
                    json!({ "host_id": host, "thread_id": thread_id }),
                    None,
                ) {
                    Ok(res) => {
                        world.hit("chaos.bots.chat_cancel_or_new_context");
                        world.hit("chaos.bots.remote_client_chat_op");
                        if res["offline_queued"] == true {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    }
                    Err(err) if is_transient_remote_chat_err(&err, !*new_context) => {}
                    Err(err) => return Err(err),
                }
                return Ok(());
            }
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let Ok(snap) = srv.snapshot() else {
                return Ok(());
            };
            let thread_id = if snap.chat_threads.is_empty() {
                CHIEF_THREAD_ID.to_owned()
            } else {
                snap.chat_threads[*thread_pick % snap.chat_threads.len()]
                    .id
                    .clone()
            };
            match world.server_call(&host, method, json!({ "thread_id": thread_id })) {
                Ok(_) => world.hit("chaos.bots.chat_cancel_or_new_context"),
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        BotChaosOp::MarkChatRead { thread_pick } => {
            let Some((host, use_client)) = pick_chat_chaos_target(world, *thread_pick) else {
                return Ok(());
            };
            if use_client {
                let Ok(snap) = world.client_merged_snapshot() else {
                    return Ok(());
                };
                let host_threads: Vec<_> = snap
                    .chat_threads
                    .iter()
                    .filter(|t| snap.host_of(&t.id) == host)
                    .collect();
                if host_threads.is_empty() {
                    return Ok(());
                }
                let thread = host_threads[*thread_pick % host_threads.len()];
                match world.client_call(
                    "chat.mark_read",
                    json!({
                        "host_id": host,
                        "thread_id": thread.id,
                        "sequence": thread.last_sequence,
                    }),
                    None,
                ) {
                    Ok(res) => {
                        world.hit("chaos.bots.chat_mark_read");
                        world.hit("chaos.bots.remote_client_chat_op");
                        if res["offline_queued"] == true {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    }
                    Err(err) if is_transient_remote_chat_err(&err, true) => {}
                    Err(err) => return Err(err),
                }
                return Ok(());
            }
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let Ok(snap) = srv.snapshot() else {
                return Ok(());
            };
            if snap.chat_threads.is_empty() {
                return Ok(());
            }
            let thread = &snap.chat_threads[*thread_pick % snap.chat_threads.len()];
            match world.server_call(&host, "chat.mark_read", json!({ "thread_id": thread.id })) {
                Ok(_) => world.hit("chaos.bots.chat_mark_read"),
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        _ => {}
    }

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
        BotChaosOp::ConversationLifecycleOp { .. }
        | BotChaosOp::ChatSendIdempotent { .. }
        | BotChaosOp::ChatSteer { .. }
        | BotChaosOp::ChatCancelOrNewContext { .. }
        | BotChaosOp::MarkChatRead { .. } => unreachable!(),
        BotChaosOp::DispatchCardMcp {
            project_scoped,
            tag,
        } => {
            // Cap total cards to keep snapshot bounded under long chaos runs.
            if snap.cards.len() >= 32 {
                return Ok(());
            }
            // Ensure MAIN_BOT_ID is not left in "strict" mode by an earlier chaos op
            // so direct `canban_dispatch_card` executes without pending_approval gating.
            if snap
                .bots
                .iter()
                .find(|b| b.id == MAIN_BOT_ID)
                .is_some_and(|b| {
                    b.permission_policy.dispatch != canban_bots::PermissionMode::AutoApprove
                })
            {
                let _ = world.server_call(
                    &host,
                    "bot.update",
                    json!({ "bot_id": MAIN_BOT_ID, "permission_mode": "auto" }),
                );
            }
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let target_pid = if *project_scoped {
                snap.projects
                    .iter()
                    .find(|p| p.id != GLOBAL_PROJECT_ID && !p.id.is_empty())
                    .map(|p| p.id.clone())
            } else {
                None
            };
            let now_ms = srv.now_ms() as i64;
            let session_id = format!("chaos-dispatch-mcp-{tag}");
            let Ok(token) = srv.mcp_registry().issue_token(
                &session_id,
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(MAIN_BOT_ID.to_owned()),
                    scope_id: target_pid.clone(),
                    resource_ref: None,
                    source_trust: McpSourceTrust::TrustedOwner,
                    enabled_toolsets: vec!["core".into(), "kanban".into()],
                    issued_at: now_ms,
                    expires_at: now_ms + 60_000,
                },
            ) else {
                return Ok(());
            };
            let mut args = json!({
                "title": format!("Chaos Dispatched Card {tag}"),
                "body": format!("Direct chaos dispatch tag={tag}"),
            });
            if let Some(ref pid) = target_pid {
                args["project_id"] = json!(pid);
            }
            let req = JsonRpcRequest {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id: Some(JsonRpcId::Number(i64::from(*tag) + 10)),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": "canban_dispatch_card",
                    "arguments": args,
                }),
            };
            if let Some(resp) = srv.mcp_call_in_process(&token, req)
                && resp.error.is_none()
                && resp.result.as_ref().and_then(|r| r["isError"].as_bool()) != Some(true)
            {
                let text = resp
                    .result
                    .as_ref()
                    .and_then(|r| r["content"][0]["text"].as_str())
                    .unwrap_or("");
                if let Ok(parsed) = serde_json::from_str::<Value>(text)
                    && let Some(cid) = parsed.get("id").and_then(Value::as_str)
                {
                    let expected_pid = target_pid.as_deref().unwrap_or(GLOBAL_PROJECT_ID);
                    if let Ok(post_snap) = srv.snapshot() {
                        ensure!(
                            post_snap
                                .cards
                                .iter()
                                .any(|c| c.id == cid && c.project_id == expected_pid),
                            "CHAOS DISPATCH CARD: card '{cid}' expected in project_id={expected_pid} (receipt={parsed})"
                        );
                        world.hit("chaos.bots.dispatch_card_mcp");
                    }
                }
            }
            let _ = srv.mcp_registry().revoke_session(&session_id);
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
                    enabled_toolsets: vec!["core".into(), "kanban".into(), "schedule".into()],
                    issued_at: now_ms,
                    expires_at: now_ms + 60_000,
                },
            ) else {
                return Ok(());
            };

            let (tool_name, args) = match tool_pick % 4 {
                0 => ("canban_list_needs_you", json!({})),
                1 => (
                    "canban_bot_schedule_create",
                    json!({
                        "name": format!("Chaos MCP Sched {tag}"),
                        "cron": "0 9 * * *",
                        "prompt": format!("Chaos MCP schedule {tag}"),
                    }),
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
                    "canban_dispatch_card",
                    json!({
                        "title": format!("Chaos MCP Card {tag}"),
                        "body": format!("Chaos MCP dispatch {tag}"),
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
                if *untrusted && tool_name == "canban_bot_schedule_create" {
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
                        "CHAOS SECURITY VIOLATION: UntrustedExternal canban_bot_schedule_create auto-executed! resp={resp:?}"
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
            let t0 = world.now_ms();
            match world.server_call(&host, "action.resolve", params.clone()) {
                Ok(res1) => {
                    let elapsed = world.now_ms().saturating_sub(t0);
                    oracle.record_interactive_latency(
                        world,
                        "action.resolve",
                        &host,
                        elapsed,
                        INTERACTIVE_SERVER_RPC_BUDGET_MS,
                    )?;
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
            let mode = match mode_pick % 4 {
                0 => json!(null),
                1 => json!("strict"),
                2 => json!("balanced"),
                _ => json!("auto"),
            };
            let effort = match (bot_pick.wrapping_add(usize::from(*model_pick))) % 6 {
                0 => json!(null),
                1 => json!(""),
                2 => json!("low"),
                3 => json!("medium"),
                4 => json!("high"),
                _ => json!("max"),
            };
            let t0 = world.now_ms();
            match world.server_call(
                &host,
                "bot.update",
                json!({
                    "bot_id": bot.id,
                    "permission_mode": if *preset_auto { "auto" } else { "strict" },
                    "model": model,
                    "mode": mode,
                    "reasoning_effort": effort,
                }),
            ) {
                Ok(_) => {
                    let elapsed = world.now_ms().saturating_sub(t0);
                    oracle.record_interactive_latency(
                        world,
                        "bot.update",
                        &host,
                        elapsed,
                        INTERACTIVE_SERVER_RPC_BUDGET_MS,
                    )?;
                    if let Some(thread) = snap
                        .chat_threads
                        .get(*bot_pick % snap.chat_threads.len().max(1))
                    {
                        let _ = world.server_call(
                            &host,
                            "chat.thread.update",
                            json!({
                                "thread_id": thread.id,
                                "reasoning_effort": effort,
                            }),
                        );
                    }
                    world.hit("chaos.bots.config_updated");
                    world.hit("chaos.bots.mode_and_effort_updated");
                }
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::BotScheduleOp {
            bot_pick,
            op_pick,
            tag,
        } => {
            let scope_id = if tag % 2 == 0 {
                snap.projects
                    .iter()
                    .find(|p| p.id != GLOBAL_PROJECT_ID && !p.id.is_empty())
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| GLOBAL_PROJECT_ID.to_owned())
            } else {
                GLOBAL_PROJECT_ID.to_owned()
            };
            match op_pick % 3 {
                0 if snap.bot_schedules.len() < 6 => {
                    match world.server_call(
                        &host,
                        "bot.schedule.create",
                        json!({
                            "scope_id": scope_id,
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
        BotChaosOp::ProjectBotGitObserve { op_pick, tag } => {
            // Prefer a live host other than `remote-a` (which owns workflow delivery / PR merge
            // batches) so our Bot git mutations never collide with delivery-batch assertions.
            let target_host = if world.server("local-server").is_some() {
                "local-server".to_owned()
            } else if world.server("remote-b").is_some() {
                "remote-b".to_owned()
            } else {
                host.clone()
            };
            let Some(tsrv) = world.server(&target_host) else {
                return Ok(());
            };
            let Ok(tsnap) = tsrv.snapshot() else {
                return Ok(());
            };
            let Some(project) = tsnap
                .projects
                .iter()
                .find(|p| !p.directory.trim().is_empty() && Path::new(&p.directory).exists())
                .cloned()
            else {
                return Ok(());
            };
            let proj_bot_id = MAIN_BOT_ID.to_owned();
            let project_id = project.id.clone();
            let proj_thread_id = if let Some(conv) = tsnap.chat_threads.iter().find(|t| {
                t.owner.is_conversation()
                    && !t.archived
                    && t.scope_id.as_deref() == Some(project_id.as_str())
            }) {
                conv.id.clone()
            } else {
                let Ok(created) = world.server_call(
                    &target_host,
                    "chat.thread.create",
                    json!({
                        "project_id": project_id,
                        "title": format!("Chaos Project Git Conv {tag}"),
                    }),
                ) else {
                    return Ok(());
                };
                let Some(tid) = created["thread"]["id"].as_str().map(str::to_owned) else {
                    return Ok(());
                };
                tid
            };
            // Lazily ensure this non-workflow host project has a registered SimGitRepo.
            if let Some(exec) = world.exec_runner(&target_host)
                && exec.head_sha(&project.directory).is_none()
            {
                exec.register_git_repo(&project.directory, SimGitRepo::default());
            }

            // Always exercise fast in-process Project Bot `canban_worktree_list` + `canban_worktree_status` MCP.
            if let Some(tsrv) = world.server(&target_host) {
                let now_ms = tsrv.now_ms() as i64;
                let session_id = format!("chaos-wt-mcp-{tag}");
                if let Ok(token) = tsrv.mcp_registry().issue_token(
                    &session_id,
                    McpTokenClaims {
                        actor_kind: McpActorKind::Bot,
                        bot_id: Some(proj_bot_id.clone()),
                        scope_id: Some(project_id.clone()),
                        resource_ref: None,
                        source_trust: McpSourceTrust::TrustedOwner,
                        enabled_toolsets: vec!["core".into(), "git".into()],
                        issued_at: now_ms,
                        expires_at: now_ms + 60_000,
                    },
                ) {
                    let list_req = JsonRpcRequest {
                        jsonrpc: JSONRPC_VERSION.to_owned(),
                        id: Some(JsonRpcId::Number(i64::from(*tag) + 100)),
                        method: "tools/call".to_owned(),
                        params: json!({
                            "name": "canban_worktree_list",
                            "arguments": {},
                        }),
                    };
                    let status_req = JsonRpcRequest {
                        jsonrpc: JSONRPC_VERSION.to_owned(),
                        id: Some(JsonRpcId::Number(i64::from(*tag) + 101)),
                        method: "tools/call".to_owned(),
                        params: json!({
                            "name": "canban_worktree_status",
                            "arguments": { "path": project.directory },
                        }),
                    };
                    if let Some(list_resp) = tsrv.mcp_call_in_process(&token, list_req)
                        && list_resp.error.is_none()
                        && let Some(status_resp) = tsrv.mcp_call_in_process(&token, status_req)
                        && status_resp.error.is_none()
                    {
                        let text = status_resp
                            .result
                            .as_ref()
                            .and_then(|r| r["content"][0]["text"].as_str())
                            .unwrap_or("");
                        let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
                        if parsed["branch"].as_str().is_some() {
                            world.hit("chaos.bots.worktree_mcp");
                        }
                    }
                    let _ = tsrv.mcp_registry().revoke_session(&session_id);
                }
            }

            match op_pick % 2 {
                0 => {
                    // End-to-end Project Bot pre/post-turn Git observation:
                    // Turn 1 (milestone commit) -> must auto-attach worktree RichEmbed.
                    // Turn 2 (dirty-only edit on same active branch) -> must NOT duplicate card.
                    let has_open_action = tsnap.pending_actions.iter().any(|a| {
                        a.thread_id == proj_thread_id && a.status == PendingActionStatus::Open
                    });
                    if has_open_action {
                        return Ok(());
                    }
                    if world
                        .server_call(
                            &target_host,
                            "bot.update",
                            json!({ "bot_id": proj_bot_id, "permission_mode": "strict" }),
                        )
                        .is_err()
                    {
                        return Ok(());
                    }
                    if let Some(acp) = world.acp(&target_host) {
                        acp.enqueue_turn(SimAcpScriptedTurn {
                            updates: vec![json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": format!("Chaos commit {tag}") }
                            })],
                            permission_request: Some(SimAcpPermissionSpec::default()),
                            ..SimAcpScriptedTurn::default()
                        });
                    } else {
                        return Ok(());
                    }
                    let Ok(send1) = world.server_call(
                        &target_host,
                        "chat.send",
                        json!({
                            "thread_id": proj_thread_id,
                            "client_request_key": format!("chaos-obs-m-{tag}"),
                            "text": format!("Chaos git commit {tag}"),
                            "trigger_turn": true,
                        }),
                    ) else {
                        return Ok(());
                    };
                    let Some(asst1) = send1["assistant_message_id"].as_str().map(str::to_owned)
                    else {
                        return Ok(());
                    };
                    let Some(perm1) =
                        wait_chaos_open_permission(world, &target_host, &proj_thread_id)
                    else {
                        return Ok(());
                    };
                    if let Some(exec) = world.exec_runner(&target_host)
                        && exec
                            .commit_in_worktree(&project.directory, &format!("chaos commit {tag}"))
                            .is_err()
                    {
                        let _ = world.server_call(
                            &target_host,
                            "action.resolve",
                            json!({
                                "action_id": perm1,
                                "resolution_request_key": format!("chaos-obs-m-allow-{tag}"),
                                "decision": "approve",
                                "option_id": "allow_once",
                                "choice": "approve",
                            }),
                        );
                        return Ok(());
                    }
                    let _ = world.server_call(
                        &target_host,
                        "action.resolve",
                        json!({
                            "action_id": perm1,
                            "resolution_request_key": format!("chaos-obs-m-allow-{tag}"),
                            "decision": "approve",
                            "option_id": "allow_once",
                            "choice": "approve",
                        }),
                    );
                    let Some(msg1) =
                        wait_chaos_msg_completed(world, &target_host, &proj_thread_id, &asst1)
                    else {
                        return Ok(());
                    };
                    let c1 = count_worktree_embeds(&msg1);
                    ensure!(
                        c1 >= 1,
                        "CHAOS GIT OBSERVE VIOLATION: Project Bot milestone commit did not attach worktree RichEmbed! parts={:?}",
                        msg1.parts
                    );
                    world.hit("chaos.bots.git_observe_milestone");

                    // Turn 2: iterative dirty-only edit on the SAME active branch/HEAD -> 0 embeds.
                    if let Some(acp) = world.acp(&target_host) {
                        acp.enqueue_turn(SimAcpScriptedTurn {
                            updates: vec![json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": format!("Chaos dirty edit {tag}") }
                            })],
                            permission_request: Some(SimAcpPermissionSpec::default()),
                            ..SimAcpScriptedTurn::default()
                        });
                    } else {
                        return Ok(());
                    }
                    let Ok(send2) = world.server_call(
                        &target_host,
                        "chat.send",
                        json!({
                            "thread_id": proj_thread_id,
                            "client_request_key": format!("chaos-obs-d-{tag}"),
                            "text": format!("Chaos dirty edit {tag}"),
                            "trigger_turn": true,
                        }),
                    ) else {
                        return Ok(());
                    };
                    let Some(asst2) = send2["assistant_message_id"].as_str().map(str::to_owned)
                    else {
                        return Ok(());
                    };
                    let Some(perm2) =
                        wait_chaos_open_permission(world, &target_host, &proj_thread_id)
                    else {
                        return Ok(());
                    };
                    if let Some(exec) = world.exec_runner(&target_host) {
                        let _ = exec.write_worktree_file(
                            &project.directory,
                            &format!("chaos_dirty_{tag}.txt"),
                            &format!("dirty {tag}"),
                        );
                    }
                    let _ = world.server_call(
                        &target_host,
                        "action.resolve",
                        json!({
                            "action_id": perm2,
                            "resolution_request_key": format!("chaos-obs-d-allow-{tag}"),
                            "decision": "approve",
                            "option_id": "allow_once",
                            "choice": "approve",
                        }),
                    );
                    let Some(msg2) =
                        wait_chaos_msg_completed(world, &target_host, &proj_thread_id, &asst2)
                    else {
                        return Ok(());
                    };
                    let c2 = count_worktree_embeds(&msg2);
                    ensure!(
                        c2 == 0,
                        "CHAOS GIT OBSERVE VIOLATION: iterative dirty-only edit duplicated worktree RichEmbed! parts={:?}",
                        msg2.parts
                    );
                    world.hit("chaos.bots.git_observe_dedup");
                }
                _ => {
                    // Global Bot (Mentat / main) must skip automatic pre/post-turn Git observation.
                    let has_open_action = tsnap.pending_actions.iter().any(|a| {
                        a.thread_id == MAIN_THREAD_ID && a.status == PendingActionStatus::Open
                    });
                    if has_open_action {
                        return Ok(());
                    }
                    if world
                        .server_call(
                            &target_host,
                            "bot.update",
                            json!({ "bot_id": MAIN_BOT_ID, "permission_mode": "strict" }),
                        )
                        .is_err()
                    {
                        return Ok(());
                    }
                    if let Some(acp) = world.acp(&target_host) {
                        acp.enqueue_turn(SimAcpScriptedTurn {
                            updates: vec![json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": format!("Chaos global reply {tag}") }
                            })],
                            permission_request: Some(SimAcpPermissionSpec::default()),
                            ..SimAcpScriptedTurn::default()
                        });
                    } else {
                        return Ok(());
                    }
                    let Ok(send_g) = world.server_call(
                        &target_host,
                        "chat.send",
                        json!({
                            "thread_id": MAIN_THREAD_ID,
                            "client_request_key": format!("chaos-obs-g-{tag}"),
                            "text": format!("Chaos global prompt {tag}"),
                            "trigger_turn": true,
                        }),
                    ) else {
                        return Ok(());
                    };
                    let Some(asst_g) = send_g["assistant_message_id"].as_str().map(str::to_owned)
                    else {
                        return Ok(());
                    };
                    let Some(perm_g) =
                        wait_chaos_open_permission(world, &target_host, MAIN_THREAD_ID)
                    else {
                        return Ok(());
                    };
                    if let Some(exec) = world.exec_runner(&target_host) {
                        let _ = exec.commit_in_worktree(
                            &project.directory,
                            &format!("chaos global unrelated commit {tag}"),
                        );
                    }
                    let _ = world.server_call(
                        &target_host,
                        "action.resolve",
                        json!({
                            "action_id": perm_g,
                            "resolution_request_key": format!("chaos-obs-g-allow-{tag}"),
                            "decision": "approve",
                            "option_id": "allow_once",
                            "choice": "approve",
                        }),
                    );
                    let Some(msg_g) =
                        wait_chaos_msg_completed(world, &target_host, MAIN_THREAD_ID, &asst_g)
                    else {
                        return Ok(());
                    };
                    let cg = count_worktree_embeds(&msg_g);
                    ensure!(
                        cg == 0,
                        "CHAOS GIT OBSERVE VIOLATION: Global Bot attached worktree RichEmbed despite skip rule! parts={:?}",
                        msg_g.parts
                    );
                    world.hit("chaos.bots.global_observe_skipped");
                }
            }
        }
        BotChaosOp::ListBotCommands { bot_pick } => {
            if snap.bots.is_empty() {
                return Ok(());
            }
            let bot = &snap.bots[*bot_pick % snap.bots.len()];
            match world.server_call(&host, "bot.commands.list", json!({ "bot_id": bot.id })) {
                Ok(res) => {
                    ensure!(
                        res["bot_id"].as_str() == Some(bot.id.as_str()),
                        "bot.commands.list bot_id mismatch: expected {}, got {res}",
                        bot.id
                    );
                    let source = res["source"].as_str().unwrap_or("");
                    ensure!(
                        matches!(source, "session" | "runtime_cache" | "empty"),
                        "bot.commands.list unexpected source '{source}': {res}"
                    );
                    ensure!(
                        res["commands"].is_array(),
                        "bot.commands.list commands must be an array: {res}"
                    );
                    world.hit("chaos.bots.commands_listed");
                }
                Err(err) if is_transient_chaos_err(&err) => {}
                Err(err) => return Err(err),
            }
        }
        BotChaosOp::WebGatewayOp { op_pick, tag } => {
            let created =
                match world.server_call(&host, "web.pair.create", json!({ "ttl_secs": 300 })) {
                    Ok(v) => v,
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                };
            let Some(code) = created["code"].as_str().map(str::to_owned) else {
                return Ok(());
            };
            let exchanged = match world.server_call(
                &host,
                "web.pair.exchange",
                json!({
                    "code": code,
                    "device_label": format!("Chaos Web {tag}"),
                }),
            ) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(session_id) = exchanged["session"]["id"].as_str().map(str::to_owned) else {
                return Ok(());
            };
            let Some(token) = exchanged["token"].as_str().map(str::to_owned) else {
                return Ok(());
            };
            let endpoint = format!("https://fcm.googleapis.com/fcm/send/chaos-{tag}");
            match world.server_call(
                &host,
                "web.push.subscribe",
                json!({
                    "session_id": session_id,
                    "endpoint": endpoint,
                    "p256dh": TEST_P256DH_B64,
                    "auth": TEST_AUTH_B64,
                    "user_agent": format!("ChaosSim/{tag}"),
                }),
            ) {
                Ok(_) => {}
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
            let inject_gone = (*op_pick % 4) == 0;
            if inject_gone && let Some(wp) = world.web_push(&host) {
                wp.queue_outcome_for(&endpoint, WebPushSendOutcome::Gone);
            }
            match world.server_call(&host, "web.push.test", json!({ "session_id": session_id })) {
                Ok(stats) => {
                    if inject_gone {
                        ensure!(
                            stats["pruned"].as_u64().unwrap_or(0) >= 1,
                            "CHAOS WEB GATEWAY: Gone outcome did not prune subscription: {stats}"
                        );
                    } else {
                        ensure!(
                            stats["delivered"].as_u64().unwrap_or(0) >= 1,
                            "CHAOS WEB GATEWAY: web.push.test did not deliver: {stats}"
                        );
                    }
                }
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
            let _ = world.server_call(
                &host,
                "web.presence.set",
                json!({ "session_id": session_id, "foreground": (*op_pick % 2) == 0 }),
            );
            if (*op_pick % 2) == 1 {
                match world.server_call(&host, "web.session.revoke", json!({ "id": session_id })) {
                    Ok(rev) => {
                        ensure!(
                            rev["revoked"].as_bool() == Some(true),
                            "CHAOS WEB GATEWAY: revoke returned false for active session: {rev}"
                        );
                        if let Ok(ver) = world.server_call(
                            &host,
                            "web.session.verify",
                            json!({ "token": token }),
                        ) {
                            ensure!(
                                ver["authenticated"].as_bool() == Some(false),
                                "CHAOS WEB GATEWAY: revoked session still verified: {ver}"
                            );
                        }
                    }
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
            }
            world.hit("chaos.web.pair_and_push");
        }
        BotChaosOp::WebMobilePayloadProbe { host_pick, tag } => {
            let live_hosts: Vec<String> = world
                .servers
                .iter()
                .filter(|(_, h)| h.server().is_some())
                .map(|(name, _)| name.clone())
                .collect();
            if live_hosts.is_empty() {
                return Ok(());
            }
            let target_host = live_hosts[*host_pick % live_hosts.len()].clone();
            let full_req = json!({});
            let full_resp = match world.server_call(&target_host, "app.state", full_req.clone()) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let full_channel = if target_host == "local-server" {
                WireChannel::WebMobile
            } else {
                WireChannel::NodeSync
            };
            let full_sample =
                world.record_wire_rpc(full_channel, "app.state", &full_req, &full_resp);

            let mobile_req = json!({ "view": "mobile" });
            let mobile_resp = match world.server_call(&target_host, "app.state", mobile_req.clone())
            {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let mobile_sample = world.record_wire_rpc(
                WireChannel::WebMobile,
                "app.state",
                &mobile_req,
                &mobile_resp,
            );

            assert_mobile_snapshot_stripped(
                &mobile_resp,
                &format!("chaos {target_host} tag={tag}"),
            )?;
            ensure!(
                mobile_sample.resp_raw_bytes < 512 * 1024,
                "CHAOS WEB PAYLOAD: mobile app.state exceeded 512KB bound on {target_host}: {}B",
                mobile_sample.resp_raw_bytes,
            );
            if mobile_sample.resp_raw_bytes >= 512 {
                ensure!(
                    mobile_sample.resp_gzip_bytes < mobile_sample.resp_raw_bytes,
                    "CHAOS WEB PAYLOAD: gzip failed to compress mobile app.state on {target_host} (raw={}B, gzip={}B)",
                    mobile_sample.resp_raw_bytes,
                    mobile_sample.resp_gzip_bytes,
                );
                ensure!(
                    mobile_sample.resp_zstd_bytes < mobile_sample.resp_raw_bytes,
                    "CHAOS WEB PAYLOAD: zstd failed to compress mobile app.state on {target_host} (raw={}B, zstd={}B)",
                    mobile_sample.resp_raw_bytes,
                    mobile_sample.resp_zstd_bytes,
                );
            }

            // Compute bytes removed by mobile stripping; when desktop-only fields exceed the
            // ~180B `state_hash` metadata overhead, mobile MUST be strictly smaller than full.
            let stripped_bytes: usize = full_resp
                .get("snapshot")
                .and_then(Value::as_object)
                .map(|m| {
                    MOBILE_FORBIDDEN_SNAPSHOT_FIELDS
                        .iter()
                        .filter_map(|&k| m.get(k))
                        .map(|v| serde_json::to_vec(v).map(|b| b.len()).unwrap_or(0))
                        .sum()
                })
                .unwrap_or(0);
            if stripped_bytes > 200 {
                ensure!(
                    mobile_sample.resp_raw_bytes < full_sample.resp_raw_bytes,
                    "CHAOS WEB PAYLOAD: mobile ({}B) not smaller than full ({}B) despite {stripped_bytes}B stripped on {target_host}",
                    mobile_sample.resp_raw_bytes,
                    full_sample.resp_raw_bytes,
                );
            } else {
                ensure!(
                    mobile_sample.resp_raw_bytes <= full_sample.resp_raw_bytes + 220,
                    "CHAOS WEB PAYLOAD: mobile ({}B) unexpectedly inflated over full ({}B) on {target_host}",
                    mobile_sample.resp_raw_bytes,
                    full_sample.resp_raw_bytes,
                );
            }

            let state_hash = mobile_resp["state_hash"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            ensure!(
                !state_hash.is_empty(),
                "CHAOS WEB PAYLOAD: mobile app.state missing state_hash on {target_host}"
            );

            // Immediate `if_none_match` unchanged check (zero virtual time elapsed).
            let inm_req = json!({ "view": "mobile", "if_none_match": state_hash });
            let inm_resp = match world.server_call(&target_host, "app.state", inm_req.clone()) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let inm_sample =
                world.record_wire_rpc(WireChannel::WebMobile, "app.state", &inm_req, &inm_resp);
            ensure!(
                inm_resp["unchanged"].as_bool() == Some(true),
                "CHAOS WEB PAYLOAD: if_none_match did not return unchanged=true on {target_host}: {inm_resp}"
            );
            ensure!(
                inm_sample.resp_raw_bytes <= 160,
                "CHAOS WEB PAYLOAD: if_none_match unchanged response exceeded 160B on {target_host}: {}B",
                inm_sample.resp_raw_bytes,
            );

            // Paginated chat history fetch.
            let chat_req = json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 });
            if let Ok(chat_resp) =
                world.server_call(&target_host, "chat.messages.list", chat_req.clone())
            {
                let _ = world.record_wire_rpc(
                    WireChannel::WebMobile,
                    "chat.messages.list",
                    &chat_req,
                    &chat_resp,
                );
                ensure!(
                    chat_resp["messages"].is_array(),
                    "CHAOS WEB PAYLOAD: chat.messages.list missing messages array on {target_host}"
                );
            }

            // Lightweight flaky-outbox + reconnect coalescer + incremental ChatDeltaPatch check.
            let now_ms = world.now_ms();
            let mut coalescer = ReconnectCoalescer::default();
            coalescer.on_connected(now_ms);
            coalescer.mark_resynced(now_ms);
            coalescer.on_disconnect(now_ms);
            ensure!(
                !coalescer.should_show_banner(now_ms + 400),
                "CHAOS WEB FLAKY: brief 400ms blip flashed banner"
            );
            coalescer.on_connected(now_ms + 400);
            ensure!(
                !coalescer.should_resync_on_reconnect(now_ms + 400, false),
                "CHAOS WEB FLAKY: reconnect within cooldown was not coalesced"
            );
            coalescer.on_disconnect(now_ms + 500);
            ensure!(
                coalescer.should_show_banner(now_ms + 2_500),
                "CHAOS WEB FLAKY: sustained 2000ms outage did not show banner"
            );
            coalescer.on_connected(now_ms + 2_500);
            ensure!(
                coalescer.should_resync_on_reconnect(now_ms + 2_500, false),
                "CHAOS WEB FLAKY: reconnect after cooldown did not trigger resync"
            );

            let outbox_key = format!("chaos-outbox-{target_host}-{tag}");
            let outbox_text = format!("Chaos outbox flaky msg {tag}");
            let mut outbox = ChatOutboxQueue::new();
            ensure!(outbox.enqueue(QueuedChatSend {
                client_request_key: outbox_key.clone(),
                thread_id: MAIN_THREAD_ID.to_owned(),
                content: outbox_text.clone(),
                steer: false,
                queued_at_ms: now_ms,
                attempts: 0,
                next_retry_at_ms: now_ms,
                last_error: None,
            }));
            let serialized = outbox.to_json()?;
            let mut outbox = ChatOutboxQueue::from_json(&serialized)?;
            let ready = outbox
                .peek_ready(now_ms)
                .expect("restored chaos outbox item must be ready")
                .clone();
            ensure!(outbox.mark_in_flight(&ready.client_request_key));
            let send_params = json!({
                "thread_id": ready.thread_id,
                "client_request_key": ready.client_request_key,
                "text": ready.content,
                "trigger_turn": false,
            });
            let first_send = match world.server_call(&target_host, "chat.send", send_params.clone())
            {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            // Simulate dropped ACK -> transient failure -> reconnect -> idempotent replay.
            let _ = outbox.mark_transient_failure(&ready.client_request_key, now_ms, "dropped ACK");
            outbox.on_reconnect(now_ms + 50);
            ensure!(outbox.mark_in_flight(&ready.client_request_key));
            let retry_send = match world.server_call(&target_host, "chat.send", send_params) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            ensure!(
                retry_send["idempotent"].as_bool() == Some(true)
                    && retry_send["created"].as_bool() == Some(false)
                    && retry_send["message"]["id"] == first_send["message"]["id"],
                "CHAOS WEB FLAKY: dropped-ACK outbox retry was not idempotent on {target_host}: first={first_send}, retry={retry_send}"
            );
            ensure!(outbox.ack_sent(&ready.client_request_key).is_some() && outbox.is_empty());

            // Verify ChatDeltaPatch incremental apply_to roundtrip on a synthetic assistant message.
            let synth_id = format!("chaos-delta-msg-{tag}");
            let mut local_msgs = Vec::new();
            let base_msg = ChatMessage {
                id: synth_id.clone(),
                thread_id: MAIN_THREAD_ID.to_owned(),
                sequence: 1,
                client_request_key: None,
                sender_kind: ChatSenderKind::Bot,
                sender_id: MAIN_BOT_ID.to_owned(),
                profile_id: None,
                external_sender: None,
                parts: Vec::new(),
                status: ChatMessageStatus::Streaming,
                created_at: now_ms,
                updated_at: now_ms,
            };
            ensure!(
                ChatDeltaPatch::FullMessage { message: base_msg }.apply_to(&mut local_msgs)
                    && ChatDeltaPatch::AppendThinking {
                        message_id: synth_id.clone(),
                        part_index: 0,
                        delta: "plan ".to_owned(),
                    }
                    .apply_to(&mut local_msgs)
                    && ChatDeltaPatch::AppendText {
                        message_id: synth_id.clone(),
                        part_index: 1,
                        delta: format!("ok-{tag}"),
                    }
                    .apply_to(&mut local_msgs),
                "CHAOS WEB FLAKY: ChatDeltaPatch::apply_to failed"
            );
            let reconstructed_text: String = local_msgs[0]
                .parts
                .iter()
                .filter_map(|p| match p {
                    ChatContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            ensure!(
                local_msgs.len() == 1 && reconstructed_text == format!("ok-{tag}"),
                "CHAOS WEB FLAKY: ChatDeltaPatch reconstructed text mismatch"
            );
            world.hit("chaos.web.flaky_queue_and_delta");

            let _ = world.sample_remote_transport_wire_stats();
            world.hit("chaos.web.mobile_payload_budget");

            run_web_chat_cache_sync_and_outbox(
                world,
                &target_host,
                host_pick.wrapping_add(*tag as usize),
                1 + ((*tag % 3) as u8),
                2 + ((*tag % 2) as u8),
                (host_pick.wrapping_add(*tag as usize) % 2) == 0,
                *tag,
            )?;
        }
        BotChaosOp::ChannelChaosOp { op_pick, tag } => {
            let Some(account_id) = ensure_chaos_channel_account(world, &host)? else {
                return Ok(());
            };
            let Some(channel) = world.channel_transport(&host) else {
                return Ok(());
            };
            let Some(acp) = world.acp(&host) else {
                return Ok(());
            };

            // Part A: Custom Bot CRUD + Direct binding + Owner DM -> outbound Telegram reply.
            let t0_bot = world.now_ms();
            let custom_bot_res = match world.server_call(
                &host,
                "bot.create",
                json!({
                    "name": format!("Chaos Bot {tag}"),
                    "slug": format!("chaos-bot-{tag}"),
                    "scope": "specialist",
                }),
            ) {
                Ok(v) => {
                    let elapsed = world.now_ms().saturating_sub(t0_bot);
                    oracle.record_interactive_latency(
                        world,
                        "bot.create",
                        &host,
                        elapsed,
                        INTERACTIVE_SERVER_RPC_BUDGET_MS,
                    )?;
                    v
                }
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            ensure!(
                custom_bot_res["bot"]["builtin"].as_bool() == Some(false),
                "CHAOS CHANNELS: custom bot must have builtin=false: {custom_bot_res}"
            );
            if let Some(custom_bot_id) = custom_bot_res["bot"]["id"].as_str().map(str::to_owned) {
                let dm_chat_id = format!("chaos-dm-{tag}");
                let t0_bind = world.now_ms();
                let binding_res = match world.server_call(
                    &host,
                    "channel.binding.upsert",
                    json!({
                        "account_id": account_id,
                        "bot_id": custom_bot_id,
                        "kind": "direct",
                        "chat_id": dm_chat_id,
                    }),
                ) {
                    Ok(v) => {
                        let elapsed = world.now_ms().saturating_sub(t0_bind);
                        oracle.record_interactive_latency(
                            world,
                            "channel.binding.upsert",
                            &host,
                            elapsed,
                            INTERACTIVE_SERVER_RPC_BUDGET_MS,
                        )?;
                        Some(v)
                    }
                    Err(err) if is_transient_chaos_err(&err) => None,
                    Err(err) => return Err(err),
                };
                let binding_id = binding_res
                    .as_ref()
                    .and_then(|v| v["binding"]["id"].as_str())
                    .map(str::to_owned);

                if let Some(srv) = world.server(&host) {
                    let now_ms = srv.now_ms();
                    let outbound_before = channel.recorded_for(&account_id).len();
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("Chaos Telegram reply {tag} 🦀") }
                        })],
                        ..SimAcpScriptedTurn::default()
                    });
                    channel.push_inbound(InboundEvent {
                        update_id: 0,
                        account_id: account_id.clone(),
                        platform: ChannelPlatform::Telegram,
                        chat_id: dm_chat_id.clone(),
                        topic_id: None,
                        chat_title: None,
                        is_group: false,
                        message_id: format!("chaos-in-{tag}"),
                        sender_user_id: "chaos-owner".to_owned(),
                        sender_username: Some("chaos_owner".to_owned()),
                        sender_display_name: "Chaos Owner".to_owned(),
                        sender_is_bot: false,
                        bot_hop_count: 0,
                        mentions_bot: false,
                        reply_to_bot: false,
                        text: format!("Chaos owner ping {tag}"),
                        received_at_ms: now_ms,
                    });
                    match srv.poll_channels_once() {
                        Ok(_) => {}
                        Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                        Err(err) => return Err(err),
                    }
                    let _ = world.wait_until(5_000, |_| {
                        Ok(channel.recorded_for(&account_id).len() > outbound_before)
                    });
                    let ops = channel.recorded_for(&account_id);
                    let delivered_for_chat = ops.iter().any(|op| {
                        op.chat_id == dm_chat_id
                            && op.utf16_len <= TELEGRAM_MAX_UTF16_UNITS
                            && !op.text.is_empty()
                    });
                    if delivered_for_chat {
                        world.hit("chaos.channels.telegram_lifecycle");
                    }
                }

                if (*op_pick % 2) == 0 {
                    if let Some(bid) = binding_id {
                        let _ = world.server_call(
                            &host,
                            "channel.binding.delete",
                            json!({ "binding_id": bid }),
                        );
                    }
                    let _ =
                        world.server_call(&host, "bot.delete", json!({ "bot_id": custom_bot_id }));
                }
            }

            // Part B: Unknown DM pairing + approve/reject + unmentioned group ambient + bot-loop guard.
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };

            // 1. Unknown DM -> creates pairing request + `PendingAction(kind: channel_pairing)`,
            //    then approve or reject cleanly.
            let peer_id = format!("chaos-peer-{tag}");
            let peer_chat_id = format!("chaos-peer-chat-{tag}");
            let now_ms = srv.now_ms();
            channel.push_inbound(InboundEvent {
                update_id: 0,
                account_id: account_id.clone(),
                platform: ChannelPlatform::Telegram,
                chat_id: peer_chat_id,
                topic_id: None,
                chat_title: None,
                is_group: false,
                message_id: format!("pair-in-{tag}"),
                sender_user_id: peer_id.clone(),
                sender_username: Some(format!("peer_{tag}")),
                sender_display_name: format!("Peer {tag}"),
                sender_is_bot: false,
                bot_hop_count: 0,
                mentions_bot: false,
                reply_to_bot: false,
                text: format!("Request pairing {tag}"),
                received_at_ms: now_ms,
            });
            match srv.poll_channels_once() {
                Ok(_) => {}
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }

            let pairings_val = match world.server_call(
                &host,
                "channel.pairing.list",
                json!({ "account_id": account_id, "status": "pending" }),
            ) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let mut resolved_pairing = false;
            if let Some(arr) = pairings_val["pairings"].as_array()
                && let Some(p) = arr
                    .iter()
                    .find(|p| p["peer_user_id"].as_str() == Some(peer_id.as_str()))
                && let Some(pid) = p["id"].as_str()
            {
                let method = if (*op_pick % 2) == 0 {
                    "channel.pairing.approve"
                } else {
                    "channel.pairing.reject"
                };
                match world.server_call(&host, method, json!({ "pairing_id": pid })) {
                    Ok(_) => resolved_pairing = true,
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
            }

            // 2. Unmentioned group chatter + bot-loop message at `max_bot_hops` must NOT trigger ACP.
            let prompts_before: usize = acp
                .state()
                .lock()
                .unwrap()
                .sessions
                .values()
                .map(|s| s.prompt_history.len())
                .sum();
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let now_ms = srv.now_ms();
            channel.push_inbound(InboundEvent {
                update_id: 0,
                account_id: account_id.clone(),
                platform: ChannelPlatform::Telegram,
                chat_id: "chaos-group-ops".to_owned(),
                topic_id: None,
                chat_title: Some("Chaos Ops".to_owned()),
                is_group: true,
                message_id: format!("grp-amb-{tag}"),
                sender_user_id: format!("member-{tag}"),
                sender_username: None,
                sender_display_name: format!("Member {tag}"),
                sender_is_bot: false,
                bot_hop_count: 0,
                mentions_bot: false,
                reply_to_bot: false,
                text: format!("ambient group note {tag}"),
                received_at_ms: now_ms,
            });
            channel.push_inbound(InboundEvent {
                update_id: 0,
                account_id: account_id.clone(),
                platform: ChannelPlatform::Telegram,
                chat_id: "chaos-group-ops".to_owned(),
                topic_id: None,
                chat_title: Some("Chaos Ops".to_owned()),
                is_group: true,
                message_id: format!("grp-loop-{tag}"),
                sender_user_id: "other-bot".to_owned(),
                sender_username: Some("other_bot".to_owned()),
                sender_display_name: "Other Bot".to_owned(),
                sender_is_bot: true,
                bot_hop_count: 2,
                mentions_bot: true,
                reply_to_bot: true,
                text: "@canban_sim_bot loop guard test".to_owned(),
                received_at_ms: now_ms + 1,
            });
            match srv.poll_channels_once() {
                Ok(_) => {}
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
            let _ = world.advance(std::time::Duration::from_millis(100));
            let prompts_after: usize = acp
                .state()
                .lock()
                .unwrap()
                .sessions
                .values()
                .map(|s| s.prompt_history.len())
                .sum();
            ensure!(
                prompts_after == prompts_before,
                "CHAOS CHANNELS: unmentioned group or bot-loop message must trigger 0 ACP turns"
            );

            if resolved_pairing {
                world.hit("chaos.channels.pairing_and_group_guard");
            }

            // Part C: Multi-platform channel (Discord / Slack / Feishu) create -> inbound -> outbound -> delete.
            let (mp_platform, mp_name, mp_create, mp_secret, mp_chat_id) = match tag % 3 {
                0 => (
                    ChannelPlatform::Discord,
                    "discord",
                    json!({
                        "platform": "discord",
                        "name": format!("Chaos Discord {tag}"),
                        "token": format!("dc-chaos-secret-{tag}"),
                        "default_bot_id": MAIN_BOT_ID,
                        "policy": {
                            "dm_policy": "pairing",
                            "dm_scope": "per_peer",
                            "owner_user_ids": ["chaos-mp-owner"],
                        },
                    }),
                    format!("dc-chaos-secret-{tag}"),
                    format!("dc-chaos-chat-{tag}"),
                ),
                1 => (
                    ChannelPlatform::Slack,
                    "slack",
                    json!({
                        "platform": "slack",
                        "name": format!("Chaos Slack {tag}"),
                        "bot_token": format!("xoxb-chaos-secret-{tag}"),
                        "app_token": format!("xapp-chaos-secret-{tag}"),
                        "default_bot_id": MAIN_BOT_ID,
                        "policy": {
                            "dm_policy": "pairing",
                            "dm_scope": "per_peer",
                            "owner_user_ids": ["chaos-mp-owner"],
                        },
                    }),
                    format!("xapp-chaos-secret-{tag}"),
                    format!("C-chaos-{tag}"),
                ),
                _ => (
                    ChannelPlatform::Feishu,
                    "feishu",
                    json!({
                        "platform": "feishu",
                        "name": format!("Chaos Feishu {tag}"),
                        "app_id": format!("cli_chaos_{tag}"),
                        "app_secret": format!("fs-chaos-secret-{tag}"),
                        "default_bot_id": MAIN_BOT_ID,
                        "policy": {
                            "dm_policy": "pairing",
                            "dm_scope": "per_peer",
                            "owner_user_ids": ["chaos-mp-owner"],
                        },
                    }),
                    format!("fs-chaos-secret-{tag}"),
                    format!("oc_chaos_{tag}"),
                ),
            };
            if let Ok(created_mp) = world.server_call(&host, "channel.account.create", mp_create) {
                let summary_str = created_mp["account"].to_string();
                ensure!(
                    !summary_str.contains(&mp_secret),
                    "CHAOS CHANNELS: raw {mp_name} secret leaked in ChannelAccountSummary!"
                );
                if let Some(mp_acc_id) = created_mp["account"]["id"].as_str().map(str::to_owned) {
                    let mp_limit = match mp_platform {
                        ChannelPlatform::Discord => DISCORD_MAX_CHARS,
                        ChannelPlatform::Slack => SLACK_MAX_CHARS,
                        ChannelPlatform::Feishu => FEISHU_MAX_CHARS,
                        ChannelPlatform::Telegram => TELEGRAM_MAX_UTF16_UNITS,
                    };
                    let mut long_reply = format!("Chaos {mp_name} long reply {tag}: ");
                    while long_reply.chars().count() <= mp_limit + 220 {
                        long_reply.push_str("chunk-payload-segment-0123456789 ");
                    }
                    let mp_msg_id = format!("mp-in-{tag}");
                    let mut delivered_mp = false;
                    if let Some(srv) = world.server(&host) {
                        let outbound_before = channel.recorded_for(&mp_acc_id).len();
                        acp.enqueue_turn(SimAcpScriptedTurn {
                            updates: vec![json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": long_reply }
                            })],
                            ..SimAcpScriptedTurn::default()
                        });
                        let inbound_ev = InboundEvent {
                            update_id: 10_000 + i64::from(*tag),
                            account_id: mp_acc_id.clone(),
                            platform: mp_platform,
                            chat_id: mp_chat_id.clone(),
                            topic_id: None,
                            chat_title: None,
                            is_group: false,
                            message_id: mp_msg_id.clone(),
                            sender_user_id: "chaos-mp-owner".to_owned(),
                            sender_username: Some("chaos_mp_owner".to_owned()),
                            sender_display_name: "Chaos MP Owner".to_owned(),
                            sender_is_bot: false,
                            bot_hop_count: 0,
                            mentions_bot: false,
                            reply_to_bot: false,
                            text: format!("Chaos {mp_name} ping {tag}"),
                            received_at_ms: srv.now_ms(),
                        };
                        channel.push_inbound(inbound_ev.clone());
                        if srv.poll_channels_once().is_ok() {
                            let _ = world.wait_until(5_000, |_| {
                                Ok(channel.recorded_for(&mp_acc_id).len() >= outbound_before + 2)
                            });
                            let recorded_after = channel.recorded_for(&mp_acc_id);
                            let new_ops: Vec<_> = recorded_after
                                .iter()
                                .skip(outbound_before)
                                .filter(|op| op.platform == mp_platform && op.chat_id == mp_chat_id)
                                .collect();
                            if !new_ops.is_empty() {
                                for op in &new_ops {
                                    ensure!(
                                        !op.text.is_empty() && op.text.chars().count() <= mp_limit,
                                        "CHAOS CHANNELS: {mp_name} outbound chunk len={} exceeded limit {mp_limit}",
                                        op.text.chars().count()
                                    );
                                }
                                world.hit("chaos.channels.multiplatform_lifecycle");
                                world.hit(&format!("chaos.channels.{mp_name}_turn"));
                                if new_ops.len() >= 2 {
                                    world.hit("chaos.channels.chunked_reply");
                                }
                                delivered_mp = true;
                            }
                        }

                        // Duplicate inbound `message_id` replay must be deduplicated (0 extra ACP turns / outbound sends).
                        if delivered_mp && let Some(srv_dup) = world.server(&host) {
                            let prompts_before_dup: usize = acp
                                .state()
                                .lock()
                                .unwrap()
                                .sessions
                                .values()
                                .map(|s| s.prompt_history.len())
                                .sum();
                            let outbound_before_dup = channel.recorded_for(&mp_acc_id).len();
                            channel.push_inbound(InboundEvent {
                                received_at_ms: srv_dup.now_ms(),
                                ..inbound_ev
                            });
                            if srv_dup.poll_channels_once().is_ok() {
                                let _ = world.advance(std::time::Duration::from_millis(500));
                                let prompts_after_dup: usize = acp
                                    .state()
                                    .lock()
                                    .unwrap()
                                    .sessions
                                    .values()
                                    .map(|s| s.prompt_history.len())
                                    .sum();
                                let outbound_after_dup = channel.recorded_for(&mp_acc_id).len();
                                ensure!(
                                    prompts_after_dup == prompts_before_dup,
                                    "CHAOS CHANNELS: duplicate {mp_name} message_id '{mp_msg_id}' triggered extra ACP turn ({prompts_before_dup} -> {prompts_after_dup})"
                                );
                                ensure!(
                                    outbound_after_dup == outbound_before_dup,
                                    "CHAOS CHANNELS: duplicate {mp_name} message_id '{mp_msg_id}' triggered extra outbound send ({outbound_before_dup} -> {outbound_after_dup})"
                                );
                                world.hit("chaos.channels.duplicate_replay_deduped");
                            }
                        }
                    }
                    let _ = world.server_call(
                        &host,
                        "channel.account.delete",
                        json!({ "account_id": mp_acc_id }),
                    );
                }
            }
        }
        BotChaosOp::SubagentProtocolChaos {
            vendor_pick,
            fault_pick,
            tag,
        } => {
            let Some(acp) = world.acp(&host) else {
                return Ok(());
            };
            let is_pi = (*vendor_pick % 5) == 4;
            let (thread_title, desired_agent) = if is_pi {
                ("Chaos Pi Negative", "pi")
            } else {
                ("Chaos ACP Subagent", "agy")
            };

            let thread_id = if let Some(existing) = snap
                .chat_threads
                .iter()
                .find(|t| t.title == thread_title && !t.archived)
            {
                existing.id.clone()
            } else {
                match world.server_call(
                    &host,
                    "chat.thread.create",
                    json!({
                        "scope_id": GLOBAL_PROJECT_ID,
                        "title": thread_title,
                        "acp_agent": desired_agent,
                    }),
                ) {
                    Ok(v) => match v["thread"]["id"].as_str() {
                        Some(id) => id.to_owned(),
                        None => return Ok(()),
                    },
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
            };

            let tag_str = format!("c{tag}");
            let with_perm = (*vendor_pick % 5) == 0 && (*fault_pick % 2) == 0;
            let mut turn = match vendor_pick % 5 {
                0 => {
                    claude_nested_subagent_turn(&tag_str, &format!("chaos-agent-{tag}"), with_perm)
                }
                1 => claude_teams_turn(&tag_str),
                2 => opencode_task_turn(&tag_str, &format!("ses_chaos_oc_{tag}")),
                3 => gemini_coarse_subagent_turn(&tag_str),
                _ => pi_normal_task_tool_turn(&tag_str),
            };
            // Deterministic orphan-child-first & duplicate/out-of-order perturbation on Claude turns.
            if (*vendor_pick % 5) == 0 && (*fault_pick % 4) == 1 && turn.updates.len() >= 3 {
                turn.updates.swap(0, 1);
                let replay_first = turn.updates[1].clone();
                turn.updates.push(replay_first);
            }
            acp.enqueue_turn(turn);

            let send_res = match world.server_call(
                &host,
                "chat.send",
                json!({
                    "thread_id": thread_id,
                    "client_request_key": format!("chaos-subagent-proto-{tag}"),
                    "text": format!("Chaos subagent protocol probe {tag}"),
                }),
            ) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(msg_id) = send_res["assistant_message_id"].as_str().map(str::to_owned) else {
                return Ok(());
            };

            if with_perm && let Some(act_id) = wait_chaos_open_permission(world, &host, &thread_id)
            {
                let _ = world.server_call(
                    &host,
                    "action.resolve",
                    json!({
                        "action_id": act_id,
                        "resolution_request_key": format!("chaos-sub-perm-res-{tag}"),
                        "decision": "approve",
                        "option_id": "allow_once",
                    }),
                );
            }

            if let Some(completed_msg) = wait_chaos_msg_completed(world, &host, &thread_id, &msg_id)
            {
                if is_pi {
                    ensure!(
                        !completed_msg.parts.iter().any(|p| matches!(
                            p,
                            ChatContentPart::Subagent { .. } | ChatContentPart::SwarmAnchor { .. }
                        )),
                        "CHAOS PI NEGATIVE GATE VIOLATION: pi message contained Subagent/SwarmAnchor parts: {:?}",
                        completed_msg.parts
                    );
                    if let Ok(runs_val) = world.server_call(
                        &host,
                        "agent.runs.list",
                        json!({ "thread_id": thread_id, "include_nested": true }),
                    ) && let Some(arr) = runs_val["runs"].as_array()
                    {
                        ensure!(
                            arr.is_empty(),
                            "CHAOS PI NEGATIVE GATE VIOLATION: pi thread produced {} agent_runs",
                            arr.len()
                        );
                    }
                    world.hit("chaos.bots.subagent_pi_negative_gated");
                }
                world.hit("chaos.bots.subagent_protocols");
            }
        }
    }

    Ok(())
}

fn ensure_chaos_channel_account(world: &mut SimWorld, host: &str) -> Result<Option<String>> {
    let list_val = match world.server_call(host, "channel.account.list", json!({})) {
        Ok(v) => v,
        Err(err) if is_transient_chaos_err(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    if let Some(existing) = list_val["accounts"]
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|a| a["platform"].as_str() == Some("telegram"))
        })
        .and_then(|a| a["id"].as_str())
    {
        return Ok(Some(existing.to_owned()));
    }
    let created = match world.server_call(
        host,
        "channel.account.create",
        json!({
            "platform": "telegram",
            "name": "Chaos Telegram",
            "token": "7555555:AAH-chaos-sim-secret-token",
            "default_bot_id": MAIN_BOT_ID,
            "policy": {
                "dm_policy": "pairing",
                "dm_scope": "unified_main",
                "group_policy": "open",
                "group_sender_policy": "everyone_untrusted",
                "group_trigger": "mention_only",
                "owner_user_ids": ["chaos-owner"],
                "allowlisted_user_ids": [],
                "ambient_buffer_limit": 20,
                "max_bot_hops": 2,
            },
        }),
    ) {
        Ok(v) => v,
        Err(err) if is_transient_chaos_err(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(created["account"]["id"].as_str().map(str::to_owned))
}

fn run_web_chat_cache_sync_and_outbox(
    world: &mut SimWorld,
    host: &str,
    thread_pick: usize,
    delta_count: u8,
    offline_count: u8,
    inject_remote_gap: bool,
    tag: u32,
) -> Result<()> {
    let Some(srv) = world.server(host) else {
        return Ok(());
    };
    let Ok(snap) = srv.snapshot() else {
        return Ok(());
    };
    let active_threads: Vec<&str> = snap
        .chat_threads
        .iter()
        .filter(|t| !t.archived)
        .map(|t| t.id.as_str())
        .collect();
    let thread_id = if active_threads.is_empty() {
        MAIN_THREAD_ID.to_owned()
    } else {
        active_threads[thread_pick % active_threads.len()].to_owned()
    };

    // Phase 1: Zero-Duplicate-Bandwidth Incremental Cache Sync (`chaos.web.chat_cache_zero_dup_sync`).
    let init_resp = match world.server_call(
        host,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD }),
    ) {
        Ok(v) => v,
        Err(err) if is_transient_chaos_err(&err) => return Ok(()),
        Err(err) => return Err(err),
    };
    let mut initial_msgs: Vec<ChatMessage> = serde_json::from_value(init_resp["messages"].clone())?;

    // If the picked thread is empty, seed 1 message so `plan_sync` exercises warm UpToDate + Incremental.
    if initial_msgs.is_empty() {
        match world.server_call(
            host,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("chaos-cache-seed-{tag}"),
                "text": format!("Chaos cache seed {tag}"),
                "trigger_turn": false,
            }),
        ) {
            Ok(_) => {}
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        }
        let seeded_resp = match world.server_call(
            host,
            "chat.messages.list",
            json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD }),
        ) {
            Ok(v) => v,
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        };
        initial_msgs = serde_json::from_value(seeded_resp["messages"].clone())?;
        if initial_msgs.is_empty() {
            return Ok(());
        }
    }

    // Skip threads with an active streaming message (streaming forces re-fetch from earliest_mutable_seq - 1).
    if initial_msgs
        .iter()
        .any(|m| m.status == ChatMessageStatus::Streaming)
    {
        return Ok(());
    }

    let session_id = format!("chaos-cache-sess-{tag}");
    let mut cache = ChatHistoryCache::new(Some(session_id.clone()));
    cache.store_full_page(&thread_id, initial_msgs.clone(), world.now_ms());
    let persisted_blob = cache.to_json_bounded();
    let mut cache = ChatHistoryCache::from_json_lossy(&persisted_blob, Some(session_id.as_str()));
    ensure!(
        cache.messages(&thread_id) == initial_msgs,
        "CHAOS CHAT CACHE: reloaded cache diverged from initial full page on {host}/{thread_id}"
    );

    let Some(srv) = world.server(host) else {
        return Ok(());
    };
    let Ok(snap0) = srv.snapshot() else {
        return Ok(());
    };
    let Some(server_last_seq_0) = snap0
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .map(|t| t.last_sequence)
    else {
        return Ok(());
    };
    let cached_max_seq_0 = cache
        .messages(&thread_id)
        .last()
        .map(|m| m.sequence)
        .unwrap_or(0);
    if server_last_seq_0 != cached_max_seq_0 {
        // Concurrent activity mutated the thread between list and snapshot; bail cleanly.
        return Ok(());
    }

    // Warm reopen with no new server messages MUST plan UpToDate (0 RPCs, 0 bytes).
    let warm_plan = cache.plan_sync(&thread_id, server_last_seq_0, false, false);
    ensure!(
        warm_plan == ChatSyncPlan::UpToDate,
        "CHAOS CHAT CACHE: warm reopen with unchanged server_last_seq={server_last_seq_0} must plan UpToDate (0 RPCs), got {warm_plan:?}"
    );

    let pre_sync_ids: BTreeSet<String> = cache
        .messages(&thread_id)
        .into_iter()
        .map(|m| m.id)
        .collect();

    // Append `k` (1..=3) new messages on the live AppServer.
    let k = delta_count.clamp(1, 3);
    for i in 0..k {
        match world.server_call(
            host,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("chaos-cache-inc-{tag}-{i}"),
                "text": format!("Chaos incremental msg {tag}-{i}"),
                "trigger_turn": false,
            }),
        ) {
            Ok(_) => {}
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        }
    }

    let Some(srv) = world.server(host) else {
        return Ok(());
    };
    let Ok(snap1) = srv.snapshot() else {
        return Ok(());
    };
    let Some(server_last_seq_1) = snap1
        .chat_threads
        .iter()
        .find(|t| t.id == thread_id)
        .map(|t| t.last_sequence)
    else {
        return Ok(());
    };
    ensure!(
        server_last_seq_1 >= cached_max_seq_0.saturating_add(u64::from(k)),
        "CHAOS CHAT CACHE: server_last_seq did not advance by at least {k} on {host}/{thread_id} (before={cached_max_seq_0}, after={server_last_seq_1})"
    );

    let seq_delta = server_last_seq_1.saturating_sub(cached_max_seq_0);
    if seq_delta <= MAX_MESSAGES_PER_THREAD as u64 {
        let inc_plan = cache.plan_sync(&thread_id, server_last_seq_1, false, false);
        let ChatSyncPlan::Incremental {
            after_sequence,
            limit,
        } = inc_plan
        else {
            anyhow::bail!(
                "CHAOS CHAT CACHE: expected ChatSyncPlan::Incremental for delta={seq_delta} on {host}/{thread_id}, got {inc_plan:?}"
            );
        };
        ensure!(
            after_sequence == cached_max_seq_0,
            "CHAOS CHAT CACHE: expected after_sequence={cached_max_seq_0}, got {after_sequence}"
        );

        let inc_resp = match world.server_call(
            host,
            "chat.messages.list",
            json!({
                "thread_id": thread_id,
                "after_sequence": after_sequence,
                "limit": limit,
            }),
        ) {
            Ok(v) => v,
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        };
        let fetched: Vec<ChatMessage> = serde_json::from_value(inc_resp["messages"].clone())?;

        // Zero-Duplicate-Bandwidth Assertions: 0 already-cached messages re-transmitted.
        ensure!(
            fetched.len() == seq_delta as usize && fetched.len() >= k as usize,
            "CHAOS CHAT CACHE: incremental fetch returned {} msgs, expected exact delta {seq_delta} (k={k}) on {host}/{thread_id}",
            fetched.len()
        );
        for (idx, msg) in fetched.iter().enumerate() {
            let expected_seq = after_sequence + 1 + idx as u64;
            ensure!(
                msg.sequence > after_sequence && msg.sequence == expected_seq,
                "CHAOS CHAT CACHE: incremental page out-of-order or below after_sequence={after_sequence} at idx={idx}: expected seq {expected_seq}, got {}",
                msg.sequence
            );
            ensure!(
                !pre_sync_ids.contains(&msg.id),
                "CHAOS CHAT CACHE: zero-duplicate-bandwidth violation! already-cached msg '{}' (seq={}) was re-transmitted",
                msg.id,
                msg.sequence
            );
        }

        let fetched_len = fetched.len();
        let merge_outcome =
            cache.merge_incremental_page(&thread_id, after_sequence, fetched, world.now_ms());
        ensure!(
            merge_outcome
                == ChatCacheMergeOutcome::Merged {
                    added: fetched_len,
                    updated: 0,
                },
            "CHAOS CHAT CACHE: unexpected merge_incremental_page outcome: {merge_outcome:?} (expected added={fetched_len}, updated=0)"
        );

        // Completeness Assertion: exact 100% parity with authoritative AppServer DB tail.
        let auth_resp_1 = match world.server_call(
            host,
            "chat.messages.list",
            json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD }),
        ) {
            Ok(v) => v,
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        };
        let auth_tail_1: Vec<ChatMessage> =
            serde_json::from_value(auth_resp_1["messages"].clone())?;
        ensure!(
            cache.messages(&thread_id) == auth_tail_1,
            "CHAOS CHAT CACHE: cache diverged from authoritative AppServer DB tail after incremental sync on {host}/{thread_id}"
        );
        world.hit("chaos.web.chat_cache_zero_dup_sync");
    }

    // Phase 2: Offline Multi-Send + Gap-Safe Outbox Flush (`chaos.web.offline_outbox_fifo_parity`).
    let pre_offline_max_seq = cache
        .messages(&thread_id)
        .last()
        .map(|m| m.sequence)
        .unwrap_or(0);
    let m = offline_count.clamp(2, 3);
    let mut outbox = ChatOutboxQueue::new();
    let offline_now = world.now_ms();
    let mut offline_keys = Vec::with_capacity(m as usize);
    for i in 0..m {
        let key = format!("chaos-offline-fifo-{tag}-{i}");
        ensure!(
            outbox.enqueue(QueuedChatSend {
                client_request_key: key.clone(),
                thread_id: thread_id.clone(),
                content: format!("Chaos offline multi msg {tag}-{i}"),
                steer: false,
                queued_at_ms: offline_now + u64::from(i),
                attempts: 0,
                next_retry_at_ms: offline_now,
                last_error: None,
            }),
            "CHAOS OFFLINE OUTBOX: failed to enqueue {key}"
        );
        offline_keys.push(key);
    }
    // Simulate an offline send failure on head item before browser reload.
    ensure!(outbox.mark_in_flight(&offline_keys[0]));
    ensure!(
        outbox
            .mark_transient_failure(&offline_keys[0], offline_now, "offline")
            .is_some()
    );

    // Persist & reload both outbox and cache (simulating browser reload while offline).
    let outbox_blob = outbox.to_json()?;
    let cache_blob = cache.to_json_bounded();
    let mut outbox = ChatOutboxQueue::from_json(&outbox_blob)?;
    let mut cache = ChatHistoryCache::from_json_lossy(&cache_blob, Some(session_id.as_str()));
    ensure!(
        outbox.len() == m as usize,
        "CHAOS OFFLINE OUTBOX: reloaded outbox lost items (expected {m}, got {})",
        outbox.len()
    );

    // Optionally inject a remote/background message while client is offline, creating a sequence gap.
    if inject_remote_gap {
        match world.server_call(
            host,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("chaos-offline-remote-gap-{tag}"),
                "text": format!("Chaos remote offline gap msg {tag}"),
                "trigger_turn": false,
            }),
        ) {
            Ok(_) => {}
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        }
    }

    // Reconnect and flush all queued messages in strict FIFO order.
    let rec_now = world.now_ms().saturating_add(100);
    outbox.on_reconnect(rec_now);
    let mut flushed_count = 0usize;
    while let Some(item) = outbox.peek_ready(rec_now).cloned() {
        ensure!(outbox.mark_in_flight(&item.client_request_key));
        let send_resp = match world.server_call(
            host,
            "chat.send",
            json!({
                "thread_id": item.thread_id,
                "client_request_key": item.client_request_key,
                "text": item.content,
                "steer": item.steer,
                "trigger_turn": false,
            }),
        ) {
            Ok(v) => v,
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        };
        let msg: ChatMessage = serde_json::from_value(send_resp["message"].clone())?;
        let applied = cache.apply_delta_patch(
            &thread_id,
            &ChatDeltaPatch::FullMessage { message: msg },
            rec_now,
        );
        if inject_remote_gap {
            ensure!(
                !applied,
                "CHAOS OFFLINE OUTBOX: apply_delta_patch must return false across remote offline gap on {host}/{thread_id}"
            );
        } else {
            ensure!(
                applied,
                "CHAOS OFFLINE OUTBOX: apply_delta_patch must return true when contiguous on {host}/{thread_id}"
            );
        }
        ensure!(outbox.ack_sent(&item.client_request_key).is_some());
        flushed_count += 1;
    }
    ensure!(
        outbox.is_empty() && flushed_count == m as usize,
        "CHAOS OFFLINE OUTBOX: outbox did not flush all {m} items cleanly (flushed={flushed_count}, remaining={})",
        outbox.len()
    );

    // If a remote offline message created a gap, run incremental recovery and verify zero-duplicate-bandwidth.
    if inject_remote_gap {
        let Some(srv) = world.server(host) else {
            return Ok(());
        };
        let Ok(snap2) = srv.snapshot() else {
            return Ok(());
        };
        let Some(server_last_seq_2) = snap2
            .chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(|t| t.last_sequence)
        else {
            return Ok(());
        };
        let pre_gap_ids: BTreeSet<String> = cache
            .messages(&thread_id)
            .into_iter()
            .map(|m| m.id)
            .collect();
        let gap_plan = cache.plan_sync(&thread_id, server_last_seq_2, false, false);
        let ChatSyncPlan::Incremental {
            after_sequence,
            limit,
        } = gap_plan
        else {
            anyhow::bail!(
                "CHAOS OFFLINE OUTBOX: expected Incremental recovery after remote gap on {host}/{thread_id}, got {gap_plan:?}"
            );
        };
        ensure!(
            after_sequence == pre_offline_max_seq,
            "CHAOS OFFLINE OUTBOX: cache max_sequence drifted across rejected gap delta (expected {pre_offline_max_seq}, got {after_sequence})"
        );
        let gap_resp = match world.server_call(
            host,
            "chat.messages.list",
            json!({
                "thread_id": thread_id,
                "after_sequence": after_sequence,
                "limit": limit,
            }),
        ) {
            Ok(v) => v,
            Err(err) if is_transient_chaos_err(&err) => return Ok(()),
            Err(err) => return Err(err),
        };
        let gap_fetched: Vec<ChatMessage> = serde_json::from_value(gap_resp["messages"].clone())?;
        let expected_gap_len = 1usize + m as usize;
        ensure!(
            gap_fetched.len() == expected_gap_len,
            "CHAOS OFFLINE OUTBOX: gap incremental fetch expected {expected_gap_len} msgs (1 remote + {m} outbox), got {}",
            gap_fetched.len()
        );
        ensure!(
            gap_fetched.iter().enumerate().all(|(idx, msg)| {
                msg.sequence == after_sequence + 1 + idx as u64 && !pre_gap_ids.contains(&msg.id)
            }),
            "CHAOS OFFLINE OUTBOX: gap incremental fetch violated contiguous ascending wire order or zero-duplicate-bandwidth on {host}/{thread_id}"
        );
        let gap_merge =
            cache.merge_incremental_page(&thread_id, after_sequence, gap_fetched, world.now_ms());
        ensure!(
            gap_merge
                == ChatCacheMergeOutcome::Merged {
                    added: expected_gap_len,
                    updated: 0,
                },
            "CHAOS OFFLINE OUTBOX: unexpected gap merge outcome: {gap_merge:?}"
        );
    }

    // Final completeness & FIFO parity assertion against authoritative AppServer DB tail.
    let auth_resp_2 = match world.server_call(
        host,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD }),
    ) {
        Ok(v) => v,
        Err(err) if is_transient_chaos_err(&err) => return Ok(()),
        Err(err) => return Err(err),
    };
    let auth_tail_2: Vec<ChatMessage> = serde_json::from_value(auth_resp_2["messages"].clone())?;
    ensure!(
        cache.messages(&thread_id) == auth_tail_2,
        "CHAOS OFFLINE OUTBOX: cache diverged from authoritative AppServer DB tail on {host}/{thread_id}"
    );
    let flushed_keys: Vec<&str> = auth_tail_2
        .iter()
        .filter_map(|m| m.client_request_key.as_deref())
        .filter(|k| k.starts_with(&format!("chaos-offline-fifo-{tag}-")))
        .collect();
    ensure!(
        flushed_keys == offline_keys.iter().map(String::as_str).collect::<Vec<_>>(),
        "CHAOS OFFLINE OUTBOX: FIFO order/uniqueness mismatch on {host}/{thread_id}: expected {offline_keys:?}, got {flushed_keys:?}"
    );
    // Boundary probes on live cache state: > MAX_MESSAGES_PER_THREAD backlog and server reset
    // must both plan FullPage (never ascending-truncate newest messages).
    let final_max_seq = auth_tail_2.last().map(|m| m.sequence).unwrap_or(0);
    if final_max_seq > 0 {
        let overflow_plan = cache.plan_sync(
            &thread_id,
            final_max_seq + (MAX_MESSAGES_PER_THREAD as u64) + 1,
            false,
            false,
        );
        ensure!(
            matches!(
                overflow_plan,
                ChatSyncPlan::FullPage { limit } if limit == MAX_MESSAGES_PER_THREAD
            ),
            "CHAOS OFFLINE OUTBOX: > MAX_MESSAGES_PER_THREAD jump must plan FullPage, got {overflow_plan:?}"
        );
        let reset_plan = cache.plan_sync(&thread_id, final_max_seq - 1, false, false);
        ensure!(
            matches!(
                reset_plan,
                ChatSyncPlan::FullPage { limit } if limit == MAX_MESSAGES_PER_THREAD
            ),
            "CHAOS OFFLINE OUTBOX: server_last_seq < max_sequence must plan FullPage, got {reset_plan:?}"
        );
    }

    world.hit("chaos.web.offline_outbox_fifo_parity");
    if inject_remote_gap {
        world.hit("chaos.web.offline_outbox_gap_recovery");
    } else {
        world.hit("chaos.web.offline_outbox_contiguous_flush");
    }
    Ok(())
}
