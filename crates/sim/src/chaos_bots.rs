//! Randomized Swarm Chaos operations for Bots, Chat, ACP, MCP, and PendingActions.
//!
//! Materialized into [`BotChaosOp`] so `chaos::shrink` can replay and minimize failing sequences
//! deterministically. Records honest coverage counters (`chaos.bots.*`) only when each operation
//! genuinely executes.
use std::{collections::BTreeSet, path::Path, sync::Arc};

use anyhow::{Result, ensure};
use canban_bots::{
    CHIEF_BOT_ID, ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus, ChatSenderKind,
    MAIN_BOT_ID, MAIN_THREAD_ID, MAX_MESSAGES_PER_THREAD, PendingAction, PendingActionStatus,
};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::GLOBAL_PROJECT_ID;
use canban_ui::{
    backend::BackendEvent,
    web_sync::{ReplayOutcome, WebSyncEngine},
};
use rand::{Rng, rngs::StdRng};
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR, FP_ACP_EOF_ON_CONNECT, FP_ACP_EOF_ON_INITIALIZE,
        FP_ACP_EOF_WAITING_PERMISSION, FP_ACP_INFLIGHT_PRE_STEER_CHUNK, FP_ACP_NATIVE_STEER_REJECT,
        FP_ACP_POST_CANCEL_TRAILING_UPDATE, SimAcpPermissionSpec, SimAcpScriptedTurn,
        claude_nested_subagent_turn, claude_teams_turn, gemini_coarse_subagent_turn,
        opencode_task_turn, pi_normal_task_tool_turn, pi_rich_acp_v1_turn,
    },
    exec::SimGitRepo,
    fault_scope::FaultScope,
    oracle_bots,
    scenarios::multi_host_web_payload::{
        MOBILE_FORBIDDEN_SNAPSHOT_FIELDS, assert_mobile_snapshot_stripped,
    },
    web_push_fake::{TEST_AUTH_B64, TEST_P256DH_B64},
    webui_sim::SimWebWsClient,
    wire_telemetry::WireChannel,
    world::{PRIMARY_CLIENT, SIM_WEB_PORT, SimHttpRequest, SimWorld},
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
    AcpFaultChaos {
        thread_pick: usize,
        fault_pick: u8,
        tag: u32,
    },
    AgySwarmSessionLifecycle {
        target_kind: u8,
        followup_flush: bool,
        tag: u32,
    },
    ModelOrchSwitchLifecycle {
        mode_pick: u8,
        tag: u32,
    },
}

/// Samples a deterministic [`BotChaosOp`] from `rng`.
pub fn sample_bot_chaos_op(rng: &mut StdRng, tag: u32) -> BotChaosOp {
    match rng.random_range(0..30) {
        0 => {
            let op_pick = rng.random_range(0..3);
            let thread_pick: usize = rng.random_range(0..16);
            let project_scoped = rng.random_bool(0.50);
            if thread_pick.is_multiple_of(3) {
                BotChaosOp::ConversationLifecycleOp {
                    op_pick,
                    thread_pick,
                    project_scoped,
                    tag,
                }
            } else {
                BotChaosOp::AgySwarmSessionLifecycle {
                    target_kind: op_pick,
                    followup_flush: true,
                    tag,
                }
            }
        }
        15 => {
            let mode_pick = rng.random_range(0..3);
            let _preserve_rng_thread = rng.random_range(0..16);
            let _preserve_rng_scoped = rng.random_bool(0.50);
            BotChaosOp::ModelOrchSwitchLifecycle { mode_pick, tag }
        }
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
            if rng.random_bool(0.65) {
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
        10 => BotChaosOp::UpdateBotConfig {
            bot_pick: rng.random_range(0..16),
            preset_auto: rng.random_bool(0.50),
            model_pick: rng.random_range(0..3),
            mode_pick: rng.random_range(0..3),
        },
        17 => {
            let _bot_pick = rng.random_range(0..16);
            let _preset_auto = rng.random_bool(0.50);
            let _model_pick = rng.random_range(0..3);
            let _mode_pick = rng.random_range(0..3);
            BotChaosOp::ProjectBotGitObserve { op_pick: 1, tag }
        }
        11 | 12 => BotChaosOp::BotScheduleOp {
            bot_pick: rng.random_range(0..16),
            op_pick: rng.random_range(0..3),
            tag,
        },
        13 => BotChaosOp::ListBotCommands {
            bot_pick: rng.random_range(0..16),
        },
        14 | 22 => BotChaosOp::WebGatewayOp {
            op_pick: rng.random_range(0..4),
            tag,
        },
        16 | 23 => BotChaosOp::WebMobilePayloadProbe {
            host_pick: rng.random_range(0..8),
            tag,
        },
        4 | 7 | 20 => BotChaosOp::ChannelChaosOp {
            op_pick: rng.random_range(0..2),
            tag,
        },
        18 | 24 | 25 | 26 | 28 => BotChaosOp::AcpFaultChaos {
            thread_pick: rng.random_range(0..16),
            fault_pick: rng.random_range(0..12),
            tag,
        },
        19 | 27 => {
            let pick = rng.random_range(0..6);
            BotChaosOp::AgySwarmSessionLifecycle {
                target_kind: pick % 3,
                followup_flush: pick >= 1,
                tag,
            }
        }
        29 => {
            let thread_pick = rng.random_range(0..16);
            let flag = rng.random_bool(0.50);
            if tag.is_multiple_of(2) {
                BotChaosOp::McpToolCall {
                    untrusted: flag,
                    tool_pick: (thread_pick % 4) as u8,
                    tag,
                }
            } else {
                BotChaosOp::ChatSteer {
                    thread_pick,
                    with_image: flag,
                    tag,
                }
            }
        }
        _ => BotChaosOp::ProjectBotGitObserve {
            op_pick: rng.random_range(0..2),
            tag,
        },
    }
}

fn clear_scripted_turns(acp: &crate::acp_fake::SimAcpTransport) {
    acp.state().lock().unwrap().scripted_turns.clear();
}

fn wait_chaos_open_permission(world: &mut SimWorld, host: &str, thread_id: &str) -> Option<String> {
    let h = host.to_owned();
    let tid = canban_types::unqualified_entity_id(thread_id).to_owned();
    let mut found = None;
    // [B-ORACLE] Read-only poll of server DB snapshot awaiting pending permission action.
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
    let tid = canban_types::unqualified_entity_id(thread_id).to_owned();
    let mid = canban_types::unqualified_entity_id(msg_id).to_owned();
    let mut found = None;
    let _ = world.wait_until(3_000, |w| {
        let Some(srv) = w.server(&h) else {
            return Ok(true);
        };
        // [B-ORACLE] Read-only poll of authoritative server DB awaiting assistant turn completion.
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

/// Routes a user-facing RPC through Desktop `MultiHostClient` (`world.client_call`), mapping
/// `server_host` (`"local-server"`, `"remote-a"`, `"remote-b"`, etc.) to its client `host_id`
/// (`"local"` or remote host ID over Noise_XX + zstd + yamux across `turmoil`).
fn client_rpc_for_host(
    world: &mut SimWorld,
    server_host: &str,
    method: &str,
    mut params: Value,
) -> Result<Value> {
    if world.client_named(PRIMARY_CLIENT).is_none() {
        anyhow::bail!("client offline");
    }
    let client_host_id = world.client_host_id_for_server(server_host).to_owned();
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert(json!(client_host_id));
    }
    world.client_call(method, params, None)
}

fn host_healthy_for_latency(world: &SimWorld, host: &str) -> bool {
    let client_hid = world.client_host_id_for_server(host);
    let stream_cfg = world
        .stream_fault_policy()
        .effective_config(Some(client_hid));
    let connected = client_hid == "local"
        || world
            .client_host_summaries()
            .iter()
            .find(|s| s.id == client_hid)
            .is_some_and(|s| s.is_connected());
    connected
        && !world.link_has_active_net_fault(PRIMARY_CLIENT, host)
        && !stream_cfg.is_half_open_blackhole()
        && stream_cfg.extra_read_latency_ms == 0
        && stream_cfg.extra_write_latency_ms == 0
}

fn assert_wire_chat_messages_no_dups(msgs: &[ChatMessage], ctx: &str) -> Result<()> {
    let mut seen_ids = BTreeSet::new();
    let mut seen_seqs = BTreeSet::new();
    for (idx, msg) in msgs.iter().enumerate() {
        let raw_id = canban_types::unqualified_entity_id(&msg.id);
        ensure!(
            seen_ids.insert(raw_id),
            "[{ctx}] WIRE CHAT DUP VIOLATION: duplicate message id='{}'",
            msg.id
        );
        ensure!(
            seen_seqs.insert(msg.sequence),
            "[{ctx}] WIRE CHAT DUP VIOLATION: duplicate message sequence={}",
            msg.sequence
        );
        if idx > 0 {
            ensure!(
                msg.sequence > msgs[idx - 1].sequence,
                "[{ctx}] WIRE CHAT ORDER VIOLATION: sequences out of order ({} -> {})",
                msgs[idx - 1].sequence,
                msg.sequence
            );
        }
    }
    Ok(())
}

/// Picks a live target server host reachable by `PRIMARY_CLIENT` (`MultiHostClient`).
/// Cycles across connected remote hosts (`remote-a`/`remote-b` over Noise_XX+zstd+yamux) and
/// `"local-server"` (routed via `"local"` on `MultiHostClient`) so user-facing chaos ops
/// exercise real network transports rather than direct `AppServer::call`.
fn pick_live_host(world: &SimWorld, selector: usize) -> Option<String> {
    world.client_named(PRIMARY_CLIENT)?;
    let summaries = world.client_host_summaries();
    let mut healthy_reachable: Vec<String> = Vec::new();
    let mut reachable: Vec<String> = Vec::new();
    for (name, handle) in &world.servers {
        if handle.server().is_none() {
            continue;
        }
        let client_hid = world.client_host_id_for_server(name);
        let is_connected = if client_hid == "local" {
            world.config.desktop_local
        } else {
            summaries
                .iter()
                .any(|s| s.id == client_hid && s.is_connected())
        };
        if is_connected {
            reachable.push(name.clone());
            let stream_cfg = world
                .stream_fault_policy()
                .effective_config(Some(client_hid));
            if !stream_cfg.is_half_open_blackhole() {
                healthy_reachable.push(name.clone());
            }
        }
    }
    if !healthy_reachable.is_empty() {
        return Some(healthy_reachable[selector % healthy_reachable.len()].clone());
    }
    if !reachable.is_empty() {
        return Some(reachable[selector % reachable.len()].clone());
    }
    let live: Vec<String> = world
        .servers
        .iter()
        .filter(|(name, h)| {
            h.server().is_some() && (name.as_str() != "local-server" || world.config.desktop_local)
        })
        .map(|(name, _)| name.clone())
        .collect();
    if live.is_empty() {
        None
    } else {
        Some(live[selector % live.len()].clone())
    }
}

/// Picks a `MultiHostClient` `host_id` target for chat chaos operations.
/// ALWAYS routes through `world.client_call(...)` (`MultiHostClient`), targeting both connected
/// and partitioned/reconnecting remote hosts (`remote-a`/`remote-b` over Noise_XX+zstd+yamux)
/// and `"local"` (when `desktop_local`), so chaos fuzzes 1-RTT fast-path, offline Outbox
/// queuing, coalescing, and ReadCache with zero `server_call` bypasses.
fn pick_chat_chaos_target(world: &SimWorld, selector: usize) -> Option<String> {
    world.client_named(PRIMARY_CLIENT)?;
    let remote_hosts: Vec<String> = world
        .servers
        .keys()
        .filter(|name| name.as_str() != "local-server")
        .cloned()
        .collect();
    let has_local = world.config.desktop_local && world.server("local-server").is_some();

    if !remote_hosts.is_empty() && (!has_local || selector % 2 == 1) {
        return Some(remote_hosts[(selector / 2) % remote_hosts.len()].clone());
    }
    if has_local {
        return Some("local".to_owned());
    }
    if !remote_hosts.is_empty() {
        return Some(remote_hosts[selector % remote_hosts.len()].clone());
    }
    None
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
        "connection is closed",
        "connection closed",
        "connection reset",
        "command channel closed",
        "already in progress",
        "connection refused",
        "turmoil tcp",
        "http 500",
        "http 503",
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
        "connection is closed",
        "connection closed",
        "connection reset",
        "command channel closed",
        "already in progress",
        "connection refused",
        "turmoil tcp",
        "http 500",
        "http 503",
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

/// Deterministic virtual latency budget (ms) for non-blocking interactive client RPCs in chaos.
const INTERACTIVE_CLIENT_RPC_BUDGET_MS: u64 = 5_000;

/// Executes a single materialized [`BotChaosOp`] in `world`.
/// ALL user-facing chat, bot, channel, and WebUI operations route through `world.client_call(...)`
/// (`MultiHostClient` over Noise_XX+zstd+yamux / framed local transport) or real cross-host
/// `turmoil::net::TcpStream` HTTP/WS (`world.web_rpc` / `world.web_http_request` / `SimWebWsClient`).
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
            let Some(host) =
                pick_chat_chaos_target(world, (*tag as usize).wrapping_add(*thread_pick))
            else {
                return Ok(());
            };
            let is_remote = host != "local";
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
                            "title": format!("Chaos Project Conv {tag}"),
                        })
                    } else {
                        json!({
                            "host_id": host,
                            "scope_id": GLOBAL_PROJECT_ID,
                            "title": format!("Chaos General Conv {tag}"),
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
                            "title": format!("Chaos Renamed Conv {tag}"),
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
                        "title": format!("Chaos General Conv {tag}"),
                    }),
                ),
                _ => return Ok(()),
            };
            let healthy = host_healthy_for_latency(world, &host);
            let t0 = world.now_ms();
            match world.client_call(method, params, None) {
                Ok(res) => {
                    let offline_queued = res["offline_queued"] == true;
                    if !offline_queued && healthy {
                        let elapsed = world.now_ms().saturating_sub(t0);
                        oracle.record_interactive_latency(
                            world,
                            method,
                            &host,
                            elapsed,
                            INTERACTIVE_CLIENT_RPC_BUDGET_MS,
                        )?;
                    }
                    world.hit("chaos.bots.conversation_lifecycle");
                    if is_remote {
                        world.hit("chaos.bots.remote_client_chat_op");
                        if offline_queued {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    }
                }
                Err(err)
                    if (is_remote && is_transient_remote_chat_err(&err, true))
                        || (!is_remote && is_transient_chaos_err(&err)) => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        BotChaosOp::ChatSendIdempotent {
            thread_pick,
            trigger_turn,
            with_permission,
            tag,
        } => {
            let Some(host) =
                pick_chat_chaos_target(world, (*tag as usize).wrapping_add(*thread_pick))
            else {
                return Ok(());
            };
            let is_remote = host != "local";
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
            let req_key = format!("chaos-chat-{host}-{tag}");
            if *trigger_turn && let Some(acp) = world.acp(&host) {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("Chaos ACP reply {tag}") }
                    })],
                    permission_request: (*with_permission).then(SimAcpPermissionSpec::default),
                    ..SimAcpScriptedTurn::default()
                });
            }
            let params = json!({
                "host_id": host,
                "thread_id": thread_id,
                "client_request_key": req_key,
                "text": format!("Chaos prompt {tag}"),
                "trigger_turn": *trigger_turn,
            });
            let healthy = host_healthy_for_latency(world, &host);
            let t0 = world.now_ms();
            match world.client_call("chat.send", params.clone(), None) {
                Ok(first) => {
                    let offline_queued = first["offline_queued"] == true;
                    if !offline_queued && healthy {
                        let elapsed = world.now_ms().saturating_sub(t0);
                        oracle.record_interactive_latency(
                            world,
                            "chat.send",
                            &host,
                            elapsed,
                            INTERACTIVE_CLIENT_RPC_BUDGET_MS,
                        )?;
                    }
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
                        if is_remote {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    } else if let Ok(second) = world.client_call("chat.send", params, None)
                        && second["offline_queued"] != true
                    {
                        ensure!(
                            second["idempotent"].as_bool() == Some(true)
                                && second["created"].as_bool() == Some(false),
                            "chat.send replay with same client_request_key must be idempotent: first={first}, second={second}"
                        );
                    }
                    world.hit("chaos.bots.chat_send_idempotent");
                    if is_remote {
                        world.hit("chaos.bots.remote_client_chat_op");
                    }
                }
                Err(err)
                    if (is_remote && is_transient_remote_chat_err(&err, true))
                        || (!is_remote && is_transient_chaos_err(&err)) => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        BotChaosOp::ChatSteer {
            thread_pick,
            with_image,
            tag,
        } => {
            let Some(host) =
                pick_chat_chaos_target(world, (*tag as usize).wrapping_add(*thread_pick))
            else {
                return Ok(());
            };
            let is_remote = host != "local";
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
            let req_key = format!("chaos-steer-{host}-{tag}");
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
                "host_id": host,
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
                                        && second["cancelled_previous"].as_bool() == Some(false),
                                    "remote chat.steer replay after reconnect with same client_request_key must be idempotent without cancelling: first={first}, second={second}"
                                );
                            }
                        }
                        if is_remote {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    } else if let Ok(second) = world.client_call("chat.steer", params, None)
                        && second["offline_queued"] != true
                    {
                        ensure!(
                            second["idempotent"].as_bool() == Some(true)
                                && second["created"].as_bool() == Some(false)
                                && second["cancelled_previous"].as_bool() == Some(false),
                            "chat.steer replay with same client_request_key must be idempotent without cancelling: first={first}, second={second}"
                        );
                    }
                    if first["native_steer"].as_bool() == Some(true) {
                        ensure!(
                            first["cancelled_previous"].as_bool() == Some(false),
                            "CHAOS NATIVE STEER VIOLATION: cancelled_previous must be false when native_steer is true: {first}"
                        );
                        world.hit("chaos.bots.native_steer_verified");
                    }
                    world.hit("chaos.bots.chat_steer");
                    if is_remote {
                        world.hit("chaos.bots.remote_client_chat_op");
                    }
                }
                Err(err)
                    if (is_remote && is_transient_remote_chat_err(&err, true))
                        || (!is_remote && is_transient_chaos_err(&err)) => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        BotChaosOp::ChatCancelOrNewContext {
            thread_pick,
            new_context,
        } => {
            let Some(host) = pick_chat_chaos_target(world, *thread_pick) else {
                return Ok(());
            };
            let is_remote = host != "local";
            let method = if *new_context {
                "chat.new_context"
            } else {
                "chat.cancel"
            };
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
                    if is_remote {
                        world.hit("chaos.bots.remote_client_chat_op");
                        if res["offline_queued"] == true {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    }
                }
                Err(err)
                    if (is_remote && is_transient_remote_chat_err(&err, !*new_context))
                        || (!is_remote && is_transient_chaos_err(&err)) => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        BotChaosOp::MarkChatRead { thread_pick } => {
            let Some(host) = pick_chat_chaos_target(world, *thread_pick) else {
                return Ok(());
            };
            let is_remote = host != "local";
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
                    if is_remote {
                        world.hit("chaos.bots.remote_client_chat_op");
                        if res["offline_queued"] == true {
                            world.hit("chaos.bots.remote_client_chat_offline_queued");
                        }
                    }
                }
                Err(err)
                    if (is_remote && is_transient_remote_chat_err(&err, true))
                        || (!is_remote && is_transient_chaos_err(&err)) => {}
                Err(err) => return Err(err),
            }
            return Ok(());
        }
        _ => {}
    }

    let op_selector = match op {
        BotChaosOp::DispatchCardMcp { tag, .. }
        | BotChaosOp::McpToolCall { tag, .. }
        | BotChaosOp::ResolveOpenActionCas { tag, .. }
        | BotChaosOp::BotScheduleOp { tag, .. }
        | BotChaosOp::ProjectBotGitObserve { tag, .. }
        | BotChaosOp::WebGatewayOp { tag, .. }
        | BotChaosOp::WebMobilePayloadProbe { tag, .. }
        | BotChaosOp::ChannelChaosOp { tag, .. }
        | BotChaosOp::SubagentProtocolChaos { tag, .. }
        | BotChaosOp::AcpFaultChaos { tag, .. }
        | BotChaosOp::AgySwarmSessionLifecycle { tag, .. }
        | BotChaosOp::ModelOrchSwitchLifecycle { tag, .. } => *tag as usize,
        BotChaosOp::UpdateBotConfig { bot_pick, .. } | BotChaosOp::ListBotCommands { bot_pick } => {
            *bot_pick
        }
        _ => 0,
    };
    let Some(host) = pick_live_host(world, op_selector) else {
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
            // so direct `canban_create_task` executes without pending_approval gating.
            if snap
                .bots
                .iter()
                .find(|b| b.id == MAIN_BOT_ID)
                .is_some_and(|b| {
                    b.permission_policy.dispatch != canban_bots::PermissionMode::AutoApprove
                })
            {
                let _ = client_rpc_for_host(
                    world,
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
                    expires_at: None,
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
                    "name": "canban_create_task",
                    "arguments": args,
                }),
            };
            // [B-INTERNAL] In-process server-side MCP bridge invoked by bot runtime token.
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
            // Exercise bot-less (`bot_id: None`) UntrustedExternal MCP task mutations alongside
            // bot-scoped MCP calls so strict fail-closed gating is verified without a bot record.
            let botless_untrusted_task = *untrusted && (tool_pick % 4 == 3);
            let session_id = format!("chaos-mcp-sess-{tag}");
            let Ok(token) = srv.mcp_registry().issue_token(
                &session_id,
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: if botless_untrusted_task {
                        None
                    } else {
                        Some(CHIEF_BOT_ID.to_owned())
                    },
                    scope_id: None,
                    resource_ref: None,
                    source_trust: trust,
                    enabled_toolsets: vec!["core".into(), "kanban".into(), "schedule".into()],
                    issued_at: now_ms,
                    expires_at: None,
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
                _ => {
                    if botless_untrusted_task && tag % 2 == 1 && !snap.cards.is_empty() {
                        let card = &snap.cards[(*tag as usize) % snap.cards.len()];
                        (
                            "canban_update_task",
                            json!({
                                "task_id": card.id,
                                "title": format!("Chaos Untrusted Update {tag}"),
                            }),
                        )
                    } else {
                        (
                            "canban_create_task",
                            json!({
                                "title": format!("Chaos MCP Card {tag}"),
                                "body": format!("Chaos MCP dispatch {tag}"),
                            }),
                        )
                    }
                }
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
            // [B-INTERNAL] In-process server-side MCP bridge invoked by bot runtime token.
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
                } else if botless_untrusted_task {
                    let text = resp
                        .result
                        .as_ref()
                        .and_then(|r| r["content"][0]["text"].as_str())
                        .unwrap_or("");
                    let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
                    ensure!(
                        parsed["status"].as_str() == Some("pending_approval"),
                        "CHAOS SECURITY VIOLATION: bot-less UntrustedExternal {tool_name} must fail-closed with pending_approval! resp={resp:?}"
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
            let healthy = host_healthy_for_latency(world, &host);
            let t0 = world.now_ms();
            match client_rpc_for_host(world, &host, "action.resolve", params.clone()) {
                Ok(res1) => {
                    if res1["offline_queued"] != true {
                        if healthy {
                            let elapsed = world.now_ms().saturating_sub(t0);
                            oracle.record_interactive_latency(
                                world,
                                "action.resolve",
                                &host,
                                elapsed,
                                INTERACTIVE_CLIENT_RPC_BUDGET_MS,
                            )?;
                        }
                        // Replay with same key must be idempotent.
                        if let Ok(res2) =
                            client_rpc_for_host(world, &host, "action.resolve", params)
                            && res2["offline_queued"] != true
                        {
                            ensure!(
                                res2["idempotent"].as_bool() == Some(true),
                                "action.resolve replay with same key must return idempotent=true: res1={res1}, res2={res2}"
                            );
                        }
                        // Different key must fail with 409 Conflict!
                        let conflict = client_rpc_for_host(
                            world,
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
            let healthy = host_healthy_for_latency(world, &host);
            let t0 = world.now_ms();
            match client_rpc_for_host(
                world,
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
                    if healthy {
                        let elapsed = world.now_ms().saturating_sub(t0);
                        oracle.record_interactive_latency(
                            world,
                            "bot.update",
                            &host,
                            elapsed,
                            INTERACTIVE_CLIENT_RPC_BUDGET_MS,
                        )?;
                    }
                    if let Some(thread) = snap
                        .chat_threads
                        .get(*bot_pick % snap.chat_threads.len().max(1))
                    {
                        let _ = client_rpc_for_host(
                            world,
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
                    match client_rpc_for_host(
                        world,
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
                    match client_rpc_for_host(
                        world,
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
                    match client_rpc_for_host(
                        world,
                        &host,
                        "bot.schedule.delete",
                        json!({ "id": sched.id }),
                    ) {
                        Ok(_) => world.hit("chaos.bots.schedule_ops"),
                        Err(err) if is_transient_chaos_err(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                _ => {}
            }
        }
        BotChaosOp::ProjectBotGitObserve { op_pick, tag } => {
            // Prefer a live, reachable host other than `remote-a` (which owns workflow delivery / PR
            // merge batches) so our Bot git mutations never collide with delivery-batch assertions.
            let target_host =
                if world.config.desktop_local && world.server("local-server").is_some() {
                    "local-server".to_owned()
                } else if world.server("remote-b").is_some()
                    && world
                        .client_host_summaries()
                        .iter()
                        .any(|s| s.id == "remote-b" && s.is_connected())
                    && !world
                        .stream_fault_policy()
                        .effective_config(Some("remote-b"))
                        .is_half_open_blackhole()
                {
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
                let Ok(created) = client_rpc_for_host(
                    world,
                    &target_host,
                    "chat.thread.create",
                    json!({
                        "project_id": project_id,
                        "title": format!("Chaos Project Git Conv {tag}"),
                    }),
                ) else {
                    return Ok(());
                };
                if created["offline_queued"] == true {
                    return Ok(());
                }
                let Some(tid) = created["thread"]["id"]
                    .as_str()
                    .map(|s| canban_types::unqualified_entity_id(s).to_owned())
                else {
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
                        expires_at: None,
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
                    // [B-INTERNAL] In-process server-side MCP bridge invoked by bot runtime token.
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
                    if client_rpc_for_host(
                        world,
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
                    let Ok(send1) = client_rpc_for_host(
                        world,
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
                    if send1["offline_queued"] == true {
                        return Ok(());
                    }
                    let Some(asst1) = send1["assistant_message_id"]
                        .as_str()
                        .map(|s| canban_types::unqualified_entity_id(s).to_owned())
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
                        let _ = client_rpc_for_host(
                            world,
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
                    let _ = client_rpc_for_host(
                        world,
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
                    let Ok(send2) = client_rpc_for_host(
                        world,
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
                    if send2["offline_queued"] == true {
                        return Ok(());
                    }
                    let Some(asst2) = send2["assistant_message_id"]
                        .as_str()
                        .map(|s| canban_types::unqualified_entity_id(s).to_owned())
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
                    let _ = client_rpc_for_host(
                        world,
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
                    // Global Bot (main) must skip automatic pre/post-turn Git observation.
                    let main_busy = tsnap.pending_actions.iter().any(|a| {
                        a.thread_id == MAIN_THREAD_ID && a.status == PendingActionStatus::Open
                    });
                    if main_busy {
                        return Ok(());
                    }
                    let global_thread_id = MAIN_THREAD_ID.to_owned();
                    if client_rpc_for_host(
                        world,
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
                    let Ok(send_g) = client_rpc_for_host(
                        world,
                        &target_host,
                        "chat.send",
                        json!({
                            "thread_id": global_thread_id,
                            "client_request_key": format!("chaos-obs-g-{tag}"),
                            "text": format!("Chaos global prompt {tag}"),
                            "trigger_turn": true,
                        }),
                    ) else {
                        return Ok(());
                    };
                    if send_g["offline_queued"] == true {
                        return Ok(());
                    }
                    let Some(asst_g) = send_g["assistant_message_id"]
                        .as_str()
                        .map(|s| canban_types::unqualified_entity_id(s).to_owned())
                    else {
                        return Ok(());
                    };
                    let Some(perm_g) =
                        wait_chaos_open_permission(world, &target_host, &global_thread_id)
                    else {
                        return Ok(());
                    };
                    if let Some(exec) = world.exec_runner(&target_host) {
                        let _ = exec.commit_in_worktree(
                            &project.directory,
                            &format!("chaos global unrelated commit {tag}"),
                        );
                    }
                    let _ = client_rpc_for_host(
                        world,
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
                        wait_chaos_msg_completed(world, &target_host, &global_thread_id, &asst_g)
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
            match client_rpc_for_host(
                world,
                &host,
                "bot.commands.list",
                json!({ "bot_id": bot.id }),
            ) {
                Ok(res) => {
                    ensure!(
                        res["bot_id"]
                            .as_str()
                            .map(canban_types::unqualified_entity_id)
                            == Some(bot.id.as_str()),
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
            // Desktop client creates pairing code via `MultiHostClient` (Noise_XX+zstd+yamux or framed local).
            let created = match client_rpc_for_host(
                world,
                &host,
                "web.pair.create",
                json!({ "ttl_secs": 300 }),
            ) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(code) = created["code"].as_str().map(str::to_owned) else {
                return Ok(());
            };
            // Browser exchanges pairing code over real cross-host `turmoil` TCP (`POST /api/auth/pair`).
            let (session_id, token) =
                match world.web_pair_exchange(&host, &code, &format!("Chaos Web {tag}")) {
                    Ok(v) => v,
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                };
            let endpoint = format!("https://fcm.googleapis.com/fcm/send/chaos-{tag}");
            match world.web_rpc(
                &host,
                &token,
                "web.push.subscribe",
                json!({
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
            match world.web_rpc(&host, &token, "web.push.test", json!({})) {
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
            // Browser updates foreground presence over real cross-host `turmoil` TCP WebSocket (`GET /api/events`).
            let mut ws_opt = SimWebWsClient::connect(world, &host, &token).ok();
            if let Some(ref mut ws) = ws_opt {
                let _ = ws.set_presence((*op_pick % 2) == 0);
                let _ = world.advance(std::time::Duration::from_millis(50));
            }
            if (*op_pick % 2) == 1 {
                // Desktop client revokes web session via `MultiHostClient`.
                match client_rpc_for_host(
                    world,
                    &host,
                    "web.session.revoke",
                    json!({ "id": session_id }),
                ) {
                    Ok(rev) => {
                        ensure!(
                            rev["revoked"].as_bool() == Some(true),
                            "CHAOS WEB GATEWAY: revoke returned false for active session: {rev}"
                        );
                        // Browser verifies revocation over real cross-host `turmoil` TCP (`GET /api/auth/session`).
                        let target_host = world.resolve_server_host_name(&host).to_owned();
                        let authority = format!("{target_host}:{SIM_WEB_PORT}");
                        let verify_req = SimHttpRequest::get("/api/auth/session")
                            .with_header("Host", &authority)
                            .with_header("Origin", format!("http://{authority}"))
                            .with_cookie_token(&token);
                        if let Ok(resp) = world.web_http_request(&host, verify_req) {
                            let ver: Value =
                                serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
                            ensure!(
                                ver["authenticated"].as_bool() == Some(false),
                                "CHAOS WEB GATEWAY: revoked session still verified over HTTP: status={} body={ver}",
                                resp.status
                            );
                        }
                    }
                    Err(err) if is_transient_chaos_err(&err) => {
                        drop(ws_opt);
                        return Ok(());
                    }
                    Err(err) => {
                        drop(ws_opt);
                        return Err(err);
                    }
                }
            }
            drop(ws_opt);
            world.hit("chaos.web.pair_and_push");
        }
        BotChaosOp::WebMobilePayloadProbe { host_pick, tag } => {
            let Some(target_host) = pick_live_host(world, *host_pick) else {
                return Ok(());
            };
            let Some(probe_session) =
                WebProbeSession::pair(world, target_host, &format!("Chaos Probe {tag}"))?
            else {
                return Ok(());
            };
            let target_host = probe_session.host().to_owned();
            let full_req = json!({});
            let full_resp =
                match client_rpc_for_host(world, &target_host, "app.state", full_req.clone()) {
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
            let Some(mobile_resp) =
                probe_session.rpc_optional(world, "app.state", mobile_req.clone())?
            else {
                return Ok(());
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

            // Immediate `if_none_match` unchanged check over real cross-host `turmoil` TCP HTTP.
            let inm_req = json!({ "view": "mobile", "if_none_match": state_hash });
            let Some(inm_resp) = probe_session.rpc_optional(world, "app.state", inm_req.clone())?
            else {
                return Ok(());
            };
            let inm_sample =
                world.record_wire_rpc(WireChannel::WebMobile, "app.state", &inm_req, &inm_resp);
            // Note: because virtual time advances across TCP roundtrips, a concurrent background
            // mutation (e.g. ACP turn or schedule) may legitimately change `state_hash`. When
            // unchanged is returned, enforce the strict <=160B wire payload bound!
            if inm_resp["unchanged"].as_bool() == Some(true) {
                ensure!(
                    inm_sample.resp_raw_bytes <= 160,
                    "CHAOS WEB PAYLOAD: if_none_match unchanged response exceeded 160B on {target_host}: {}B",
                    inm_sample.resp_raw_bytes,
                );
            } else {
                ensure!(
                    inm_resp["state_hash"]
                        .as_str()
                        .is_some_and(|h| h != state_hash),
                    "CHAOS WEB PAYLOAD: if_none_match returned unchanged!=true without updated state_hash on {target_host}: {inm_resp}"
                );
            }

            // Paginated chat history fetch over real cross-host `turmoil` TCP HTTP.
            let chat_req = json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 });
            if let Ok(chat_resp) = probe_session.rpc(world, "chat.messages.list", chat_req.clone())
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
                if let Ok(wire_msgs) =
                    serde_json::from_value::<Vec<ChatMessage>>(chat_resp["messages"].clone())
                {
                    assert_wire_chat_messages_no_dups(
                        &wire_msgs,
                        &format!("chaos probe {target_host} tag={tag}"),
                    )?;
                }
            }

            // Lightweight flaky-outbox + reconnect coalescer + incremental ChatDeltaPatch check.
            let now_ms = world.now_ms();
            let mut engine = WebSyncEngine::new();
            let flaky_sess_id = format!("chaos-flaky-sess-{target_host}-{tag}");
            engine.reset_for_session(Some(flaky_sess_id.clone()));
            let _ = engine.on_ws_open(false, now_ms);
            engine.mark_resynced(now_ms);
            engine.on_ws_disconnect(now_ms);
            ensure!(
                !engine.coalescer.should_show_banner(now_ms + 400),
                "CHAOS WEB FLAKY: brief 400ms blip flashed banner"
            );
            ensure!(
                !engine.on_ws_open(true, now_ms + 400),
                "CHAOS WEB FLAKY: reconnect within cooldown was not coalesced"
            );
            engine.on_ws_disconnect(now_ms + 500);
            ensure!(
                engine.coalescer.should_show_banner(now_ms + 2_500),
                "CHAOS WEB FLAKY: sustained 2000ms outage did not show banner"
            );
            ensure!(
                engine.on_ws_open(true, now_ms + 2_500),
                "CHAOS WEB FLAKY: reconnect after cooldown did not trigger resync"
            );

            let outbox_key = format!("chaos-outbox-{target_host}-{tag}");
            let outbox_text = format!("Chaos outbox flaky msg {tag}");
            let _ = engine
                .try_enqueue_offline(
                    "chat.send",
                    &json!({
                        "thread_id": MAIN_THREAD_ID,
                        "client_request_key": outbox_key,
                        "text": outbox_text,
                        "trigger_turn": false,
                    }),
                    now_ms,
                )
                .expect("chat.send must queue offline")?;
            let serialized = engine
                .export_outbox_json()
                .expect("non-empty WebSyncEngine outbox must export JSON");
            let mut engine = WebSyncEngine::new();
            engine.reset_for_session(Some(flaky_sess_id));
            ensure!(
                engine.import_outbox_json(&serialized),
                "CHAOS WEB FLAKY: import_outbox_json failed"
            );
            let ready = engine
                .next_ready_replay(now_ms)
                .expect("restored chaos WebSyncEngine outbox item must be ready");
            let Some(first_send) =
                probe_session.rpc_optional(world, ready.method, ready.params.clone())?
            else {
                return Ok(());
            };
            // Simulate dropped ACK -> transport failure -> reconnect -> idempotent replay over `turmoil` TCP HTTP.
            let stop_outcome =
                engine.record_replay_err(&ready.mutation_id, "dropped HTTP ACK", true, now_ms);
            ensure!(
                stop_outcome == ReplayOutcome::StoppedConnection,
                "CHAOS WEB FLAKY: dropped ACK transport err must return StoppedConnection"
            );
            engine.on_reconnect(now_ms + 50);
            let retry_item = engine
                .next_ready_replay(now_ms + 50)
                .expect("reconnected WebSyncEngine outbox item must be ready immediately");
            let Some(retry_send) =
                probe_session.rpc_optional(world, retry_item.method, retry_item.params)?
            else {
                return Ok(());
            };
            ensure!(
                retry_send["idempotent"].as_bool() == Some(true)
                    && retry_send["created"].as_bool() == Some(false)
                    && retry_send["message"]["id"] == first_send["message"]["id"],
                "CHAOS WEB FLAKY: dropped-ACK outbox retry was not idempotent on {target_host}: first={first_send}, retry={retry_send}"
            );
            let applied =
                engine.record_replay_ok(&retry_item.mutation_id, &retry_send, now_ms + 50);
            ensure!(
                matches!(applied, ReplayOutcome::Applied { .. }) && engine.pending_count() == 0,
                "CHAOS WEB FLAKY: WebSyncEngine record_replay_ok did not drain outbox"
            );

            // Verify `WebSyncEngine::parse_ws_event_frame` + `ChatDeltaPatch::apply_to` roundtrip.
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
            let patches = [
                (1u64, ChatDeltaPatch::FullMessage { message: base_msg }),
                (
                    2,
                    ChatDeltaPatch::AppendThinking {
                        message_id: synth_id.clone(),
                        part_index: 0,
                        delta: "plan ".to_owned(),
                    },
                ),
                (
                    3,
                    ChatDeltaPatch::AppendText {
                        message_id: synth_id.clone(),
                        part_index: 1,
                        delta: format!("ok-{tag}"),
                    },
                ),
            ];
            for (seq, patch) in patches {
                let ws_frame = json!({
                    "type": "event",
                    "topic": "chat.delta",
                    "id": seq.to_string(),
                    "payload": {
                        "host_id": target_host,
                        "thread_id": MAIN_THREAD_ID,
                        "patch": patch,
                    }
                });
                let parsed_ev = engine.parse_ws_event_frame(&ws_frame, now_ms + seq);
                ensure!(
                    matches!(parsed_ev, Some(BackendEvent::ChatDelta { .. })),
                    "CHAOS WEB FLAKY: WebSyncEngine::parse_ws_event_frame failed on seq={seq}"
                );
                ensure!(
                    patch.apply_to(&mut local_msgs),
                    "CHAOS WEB FLAKY: ChatDeltaPatch::apply_to failed"
                );
            }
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

            let wire_snaps = world.sample_remote_transport_wire_stats();
            for (hid, ws) in &wire_snaps {
                ensure!(
                    ws.stats.wire_bytes <= 32 * 1024 * 1024,
                    "CHAOS WEB MOBILE PAYLOAD BUDGET VIOLATION [{hid}]: remote transport wire_bytes={} exceeded 32 MiB",
                    ws.stats.wire_bytes
                );
            }
            world.hit("chaos.web.mobile_payload_budget");

            probe_session.run_chat_cache_sync_and_outbox(
                world,
                host_pick.wrapping_add(*tag as usize),
                1 + ((*tag % 3) as u8),
                2 + ((*tag % 2) as u8),
                (host_pick.wrapping_add(*tag as usize) % 2) == 0,
                *tag,
            )?;

            // Clean up ephemeral probe session via Desktop `MultiHostClient`.
            probe_session.revoke(world);
        }
        BotChaosOp::ChannelChaosOp { op_pick, tag } => {
            let Some(account_id) = ensure_chaos_channel_account(world, &host)? else {
                return Ok(());
            };
            let raw_account_id = canban_types::unqualified_entity_id(&account_id).to_owned();
            let Some(channel) = world.channel_transport(&host) else {
                return Ok(());
            };
            let Some(acp) = world.acp(&host) else {
                return Ok(());
            };

            // Part A: Custom Bot CRUD + Direct binding + Owner DM -> outbound Telegram reply.
            let healthy_bot = host_healthy_for_latency(world, &host);
            let t0_bot = world.now_ms();
            let custom_bot_res = match client_rpc_for_host(
                world,
                &host,
                "bot.create",
                json!({
                    "name": format!("Chaos Bot {tag}"),
                    "slug": format!("chaos-bot-{tag}"),
                    "scope": "specialist",
                }),
            ) {
                Ok(v) => {
                    if healthy_bot {
                        let elapsed = world.now_ms().saturating_sub(t0_bot);
                        oracle.record_interactive_latency(
                            world,
                            "bot.create",
                            &host,
                            elapsed,
                            INTERACTIVE_CLIENT_RPC_BUDGET_MS,
                        )?;
                    }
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
                let healthy_bind = host_healthy_for_latency(world, &host);
                let t0_bind = world.now_ms();
                let binding_res = match client_rpc_for_host(
                    world,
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
                        if healthy_bind {
                            let elapsed = world.now_ms().saturating_sub(t0_bind);
                            oracle.record_interactive_latency(
                                world,
                                "channel.binding.upsert",
                                &host,
                                elapsed,
                                INTERACTIVE_CLIENT_RPC_BUDGET_MS,
                            )?;
                        }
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
                    let outbound_before = channel.recorded_for(&raw_account_id).len();
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("Chaos Telegram reply {tag} 🦀") }
                        })],
                        ..SimAcpScriptedTurn::default()
                    });
                    channel.push_inbound(InboundEvent {
                        update_id: 0,
                        account_id: raw_account_id.clone(),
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
                        Ok(channel.recorded_for(&raw_account_id).len() > outbound_before)
                    });
                    let ops = channel.recorded_for(&raw_account_id);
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
                        let _ = client_rpc_for_host(
                            world,
                            &host,
                            "channel.binding.delete",
                            json!({ "binding_id": bid }),
                        );
                    }
                    let _ = client_rpc_for_host(
                        world,
                        &host,
                        "bot.delete",
                        json!({ "bot_id": custom_bot_id }),
                    );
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
                account_id: raw_account_id.clone(),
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

            let pairings_val = match client_rpc_for_host(
                world,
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
                match client_rpc_for_host(world, &host, method, json!({ "pairing_id": pid })) {
                    Ok(_) => resolved_pairing = true,
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
            }

            // 2. Unmentioned group chatter + bot-loop message at `max_bot_hops` must NOT trigger ACP.
            let ambient_text = format!("ambient group note {tag}");
            let loop_text = format!("@canban_sim_bot loop guard test {tag}");
            let count_guard_prompts = || -> usize {
                acp.state()
                    .lock()
                    .unwrap()
                    .sessions
                    .values()
                    .flat_map(|s| s.prompt_history.iter())
                    .filter(|p| p.contains(&ambient_text) || p.contains(&loop_text))
                    .count()
            };
            let prompts_before = count_guard_prompts();
            let Some(srv) = world.server(&host) else {
                return Ok(());
            };
            let now_ms = srv.now_ms();
            channel.push_inbound(InboundEvent {
                update_id: 0,
                account_id: raw_account_id.clone(),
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
                text: ambient_text.clone(),
                received_at_ms: now_ms,
            });
            channel.push_inbound(InboundEvent {
                update_id: 0,
                account_id: raw_account_id.clone(),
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
                text: loop_text.clone(),
                received_at_ms: now_ms + 1,
            });
            match srv.poll_channels_once() {
                Ok(_) => {}
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
            let _ = world.advance(std::time::Duration::from_millis(100));
            let prompts_after = count_guard_prompts();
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
            if let Ok(created_mp) =
                client_rpc_for_host(world, &host, "channel.account.create", mp_create)
            {
                let summary_str = created_mp["account"].to_string();
                ensure!(
                    !summary_str.contains(&mp_secret),
                    "CHAOS CHANNELS: raw {mp_name} secret leaked in ChannelAccountSummary!"
                );
                if let Some(mp_acc_id) = created_mp["account"]["id"].as_str().map(str::to_owned) {
                    let raw_mp_acc_id = canban_types::unqualified_entity_id(&mp_acc_id).to_owned();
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
                        let outbound_before = channel.recorded_for(&raw_mp_acc_id).len();
                        acp.enqueue_turn(SimAcpScriptedTurn {
                            updates: vec![json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": long_reply }
                            })],
                            ..SimAcpScriptedTurn::default()
                        });
                        let mp_text = format!("Chaos {mp_name} ping {tag}");
                        let inbound_ev = InboundEvent {
                            update_id: 10_000 + i64::from(*tag),
                            account_id: raw_mp_acc_id.clone(),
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
                            text: mp_text.clone(),
                            received_at_ms: srv.now_ms(),
                        };
                        channel.push_inbound(inbound_ev.clone());
                        if srv.poll_channels_once().is_ok() {
                            let _ = world.wait_until(5_000, |_| {
                                Ok(channel.recorded_for(&raw_mp_acc_id).len()
                                    >= outbound_before + 2)
                            });
                            let recorded_after = channel.recorded_for(&raw_mp_acc_id);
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
                            let count_mp_prompts = || -> usize {
                                acp.state()
                                    .lock()
                                    .unwrap()
                                    .sessions
                                    .values()
                                    .flat_map(|s| s.prompt_history.iter())
                                    .filter(|p| p.contains(&mp_text))
                                    .count()
                            };
                            let prompts_before_dup = count_mp_prompts();
                            let outbound_before_dup = channel.recorded_for(&raw_mp_acc_id).len();
                            channel.push_inbound(InboundEvent {
                                received_at_ms: srv_dup.now_ms(),
                                ..inbound_ev
                            });
                            if srv_dup.poll_channels_once().is_ok() {
                                let _ = world.advance(std::time::Duration::from_millis(500));
                                let prompts_after_dup = count_mp_prompts();
                                let outbound_after_dup = channel.recorded_for(&raw_mp_acc_id).len();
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
                    let _ = client_rpc_for_host(
                        world,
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
                match client_rpc_for_host(
                    world,
                    &host,
                    "chat.thread.create",
                    json!({
                        "scope_id": GLOBAL_PROJECT_ID,
                        "title": thread_title,
                        "acp_agent": desired_agent,
                    }),
                ) {
                    Ok(v) if v["offline_queued"] != true => match v["thread"]["id"].as_str() {
                        Some(id) => canban_types::unqualified_entity_id(id).to_owned(),
                        None => return Ok(()),
                    },
                    Ok(_) => return Ok(()),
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
            clear_scripted_turns(&acp);
            acp.enqueue_turn(turn);

            let send_res = match client_rpc_for_host(
                world,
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
            if send_res["offline_queued"] == true {
                return Ok(());
            }
            let Some(msg_id) = send_res["assistant_message_id"]
                .as_str()
                .map(|s| canban_types::unqualified_entity_id(s).to_owned())
            else {
                return Ok(());
            };

            if with_perm && let Some(act_id) = wait_chaos_open_permission(world, &host, &thread_id)
            {
                let _ = client_rpc_for_host(
                    world,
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
                    if let Ok(runs_val) = client_rpc_for_host(
                        world,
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
        BotChaosOp::AcpFaultChaos {
            thread_pick,
            fault_pick,
            tag,
        } => {
            let Some(host) =
                pick_chat_chaos_target(world, (*tag as usize).wrapping_add(*thread_pick))
            else {
                return Ok(());
            };
            let is_remote = host != "local";
            let Ok(snap) = world.client_merged_snapshot() else {
                return Ok(());
            };
            let host_threads: Vec<_> = snap
                .chat_threads
                .iter()
                .filter(|t| snap.host_of(&t.id) == host && !t.archived)
                .collect();
            let idle_threads: Vec<_> = host_threads
                .iter()
                .copied()
                .filter(|t| t.active_acp_state.is_none_or(|s| !s.is_active()))
                .collect();
            let thread_id = if !idle_threads.is_empty() {
                idle_threads[*thread_pick % idle_threads.len()].id.clone()
            } else if !host_threads.is_empty() {
                host_threads[*thread_pick % host_threads.len()].id.clone()
            } else {
                MAIN_THREAD_ID.to_owned()
            };
            let Some(acp) = world.acp(&host) else {
                return Ok(());
            };
            // Only run when the target server instance is UP; keep running under active network
            // latency/slow-stream chaos so ACP faults are genuinely exercised alongside WAN delay.
            if world.server(&host).is_none() {
                return Ok(());
            }
            let raw_tid = canban_types::unqualified_entity_id(&thread_id).to_owned();
            let host_for_wait = host.clone();
            let fp = world.failpoints(&host);
            let mut executed = false;
            match fault_pick % 12 {
                0 => {
                    // Cancel returns JSON-RPC -32800 error under active chaos network delay
                    // (uses non-native-steer ACP v1 `"pi"` so `session/cancel` fires honestly).
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": format!("Chaos cancel-err pre {tag}") }
                            }),
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": " tail" }
                            }),
                        ],
                        inter_chunk_delay_ms: 4_000,
                        ..SimAcpScriptedTurn::default()
                    });
                    if let Ok(send_res) = world.client_call(
                        "chat.send",
                        json!({
                            "host_id": host,
                            "thread_id": thread_id,
                            "profile_id": "pi",
                            "client_request_key": format!("chaos-acpf-send-{host}-{tag}"),
                            "text": format!("Chaos acp fault send {tag}"),
                        }),
                        None,
                    ) && send_res["offline_queued"] != true
                        && send_res["assistant_message_id"].is_string()
                    {
                        // Wait until the prompt is actually in-flight (`RunningPrompt`) so
                        // `chat.steer` dispatches `session/cancel` on the wire and fires the fault.
                        let in_prompt = world
                            .wait_until(1_500, |w| {
                                Ok(w.server(&host_for_wait)
                                    .and_then(|s| s.live_acp_session_phase(&raw_tid))
                                    .is_some_and(|p| {
                                        matches!(
                                            p,
                                            canban_app_server::agent_state_machine::AgentSessionPhase::RunningPrompt { .. }
                                        )
                                    }))
                            })
                            .is_ok();
                        if in_prompt {
                            clear_scripted_turns(&acp);
                            acp.enqueue_turn(SimAcpScriptedTurn {
                                updates: vec![json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": format!("Chaos cancel-err steered {tag}") }
                                })],
                                ..SimAcpScriptedTurn::default()
                            });
                            let cancel_err_fp = FaultScope::arm(
                                Arc::clone(&fp),
                                FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR,
                                canban_types::FailpointAction::FailOnce(
                                    "chaos cancel jsonrpc err".into(),
                                ),
                            );
                            let competitor_fp = world
                                .server(&host)
                                .and_then(|s| s.failpoints().cloned())
                                .map(|srv_fp| {
                                    FaultScope::arm(
                                        srv_fp,
                                        "acp.steer.concurrent_competitor_after_cancel",
                                        canban_types::FailpointAction::FailOnce(
                                            "chaos steer slot atomicity".into(),
                                        ),
                                    )
                                });
                            let steer_ok = matches!(
                                world.client_call(
                                    "chat.steer",
                                    json!({
                                        "host_id": host,
                                        "thread_id": thread_id,
                                        "profile_id": "pi",
                                        "client_request_key": format!("chaos-acpf-steer-{host}-{tag}"),
                                        "text": format!("Chaos acp fault steer {tag}"),
                                    }),
                                    None,
                                ),
                                Ok(ref r) if r["offline_queued"] != true && r["cancelled_previous"] == true
                            );
                            if steer_ok {
                                cancel_err_fp.commit();
                                if let Some(scope) = competitor_fp {
                                    scope.commit();
                                }
                                executed = true;
                            }
                        }
                    }
                }
                1 => {
                    // Slow upstream cancellation latency (8s < 30s settle budget) under chaos
                    // (uses non-native-steer ACP v1 `"pi"` so cancel settle delay is exercised).
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": format!("Chaos slow-cancel pre {tag}") }
                            }),
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": " tail" }
                            }),
                        ],
                        inter_chunk_delay_ms: 4_000,
                        cancel_settle_delay_ms: 8_000,
                        ..SimAcpScriptedTurn::default()
                    });
                    if let Ok(send_res) = world.client_call(
                        "chat.send",
                        json!({
                            "host_id": host,
                            "thread_id": thread_id,
                            "profile_id": "pi",
                            "client_request_key": format!("chaos-acpf-slow-send-{host}-{tag}"),
                            "text": format!("Chaos slow cancel send {tag}"),
                        }),
                        None,
                    ) && send_res["offline_queued"] != true
                        && send_res["assistant_message_id"].is_string()
                    {
                        let in_prompt = world
                            .wait_until(1_500, |w| {
                                Ok(w.server(&host_for_wait)
                                    .and_then(|s| s.live_acp_session_phase(&raw_tid))
                                    .is_some_and(|p| {
                                        matches!(
                                            p,
                                            canban_app_server::agent_state_machine::AgentSessionPhase::RunningPrompt { .. }
                                        )
                                    }))
                            })
                            .is_ok();
                        if in_prompt {
                            clear_scripted_turns(&acp);
                            acp.enqueue_turn(SimAcpScriptedTurn {
                                updates: vec![json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": format!("Chaos slow-cancel steered {tag}") }
                                })],
                                ..SimAcpScriptedTurn::default()
                            });
                            if let Ok(r) = world.client_call(
                                "chat.steer",
                                json!({
                                    "host_id": host,
                                    "thread_id": thread_id,
                                    "profile_id": "pi",
                                    "client_request_key": format!("chaos-acpf-slow-steer-{host}-{tag}"),
                                    "text": format!("Chaos slow cancel steer {tag}"),
                                }),
                                None,
                            ) && r["offline_queued"] != true
                                && r["steered"] == true
                            {
                                executed = true;
                            }
                        }
                    }
                }
                6 | 7 => {
                    // Arm 6a (6) & Arm 6b (7): `Agy` native non-interrupting prompt-steer under
                    // chaos (Arm 6b combines prior unexpected Agy EOF -> continue -> steer):
                    // verify ZERO `session/cancel` for this session, `native_steer == true`,
                    // strict causal ordering (`send.seq < pre.seq < steer.seq < steered_reply.seq`),
                    // and occasional `FP_ACP_INFLIGHT_PRE_STEER_CHUNK` injection (Bug #1 seam).
                    let mut did_prior_eof = false;
                    if fault_pick % 12 == 7 {
                        clear_scripted_turns(&acp);
                        acp.enqueue_turn(SimAcpScriptedTurn {
                            updates: vec![json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": format!("Chaos agy pre-crash {tag}") }
                            })],
                            inject_mid_stream_eof: true,
                            ..SimAcpScriptedTurn::default()
                        });
                        if let Ok(crash_res) = world.client_call(
                            "chat.send",
                            json!({
                                "host_id": host,
                                "thread_id": thread_id,
                                "profile_id": "agy",
                                "client_request_key": format!("chaos-agy-pre-eof-{host}-{tag}"),
                                "text": format!("Chaos agy task before crash {tag}"),
                            }),
                            None,
                        ) && crash_res["offline_queued"] != true
                            && let Some(crash_aid) = crash_res["assistant_message_id"].as_str()
                        {
                            let raw_crash_aid =
                                canban_types::unqualified_entity_id(crash_aid).to_owned();
                            let _ = world.wait_until(2_500, |w| {
                                let Some(srv) = w.server(&host_for_wait) else {
                                    return Ok(true);
                                };
                                let list = srv.call(
                                    "chat.messages.list",
                                    json!({ "thread_id": raw_tid, "limit": 100 }),
                                )?;
                                let msgs: Vec<canban_bots::ChatMessage> =
                                    serde_json::from_value(list["messages"].clone())?;
                                Ok(msgs.iter().any(|m| {
                                    m.id == raw_crash_aid
                                        && m.status != canban_bots::ChatMessageStatus::Streaming
                                }))
                            });
                            did_prior_eof = true;
                        }
                    }

                    let send_text = if did_prior_eof {
                        "continue".to_owned()
                    } else {
                        format!("Chaos agy prompt-steer send {tag}")
                    };
                    let pre_marker = format!("Chaos agy steer pre {tag}");
                    let steer_marker = format!("Chaos agy native steered {tag}");
                    let inject_inflight = fault_pick % 12 == 6 && tag.is_multiple_of(2);
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": pre_marker.clone() }
                            }),
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": " tail" }
                            }),
                        ],
                        inter_chunk_delay_ms: 4_000,
                        ..SimAcpScriptedTurn::default()
                    });
                    if let Ok(send_res) = world.client_call(
                        "chat.send",
                        json!({
                            "host_id": host,
                            "thread_id": thread_id,
                            "profile_id": "agy",
                            "client_request_key": format!("chaos-agy-steer-send-{host}-{tag}"),
                            "text": send_text,
                        }),
                        None,
                    ) && send_res["offline_queued"] != true
                        && send_res["assistant_message_id"].is_string()
                    {
                        let send_user_id = send_res["message"]["id"]
                            .as_str()
                            .map(|id| canban_types::unqualified_entity_id(id).to_owned());
                        let in_prompt = world
                            .wait_until(1_500, |w| {
                                Ok(w.server(&host_for_wait)
                                    .and_then(|s| s.live_acp_session_phase(&raw_tid))
                                    .is_some_and(|p| p.can_native_steer()))
                            })
                            .is_ok();
                        if in_prompt {
                            let provider_sid = world
                                .server(&host)
                                .and_then(|s| s.snapshot().ok())
                                .and_then(|s| {
                                    s.acp_sessions
                                        .into_iter()
                                        .filter(|rec| rec.thread_id == raw_tid)
                                        .max_by_key(|rec| {
                                            (rec.updated_at, rec.created_at, rec.generation)
                                        })
                                        .and_then(|rec| rec.provider_session_id)
                                });
                            let cancels_before = provider_sid
                                .as_deref()
                                .map_or(0, |sid| acp.cancel_count_for_session(sid));
                            clear_scripted_turns(&acp);
                            acp.enqueue_turn(SimAcpScriptedTurn {
                                updates: vec![json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": steer_marker.clone() }
                                })],
                                ..SimAcpScriptedTurn::default()
                            });
                            let inflight_fp = inject_inflight.then(|| {
                                FaultScope::arm(
                                    Arc::clone(&fp),
                                    FP_ACP_INFLIGHT_PRE_STEER_CHUNK,
                                    canban_types::FailpointAction::FailOnce(
                                        "chaos agy inflight pre-steer chunk".into(),
                                    ),
                                )
                            });
                            let steer_res = world.client_call(
                                "chat.steer",
                                json!({
                                    "host_id": host,
                                    "thread_id": thread_id,
                                    "profile_id": "agy",
                                    "client_request_key": format!("chaos-agy-steer-next-{host}-{tag}"),
                                    "text": format!("Chaos agy prompt-steer next {tag}"),
                                }),
                                None,
                            );
                            if let Ok(r) = steer_res
                                && r["offline_queued"] != true
                                && r["native_steer"] == true
                            {
                                ensure!(
                                    r["cancelled_previous"] == false,
                                    "CHAOS AGY NATIVE STEER VIOLATION: cancelled_previous must be false: {r}"
                                );
                                if let Some(ref sid) = provider_sid {
                                    ensure!(
                                        acp.cancel_count_for_session(sid) == cancels_before,
                                        "CHAOS AGY NATIVE STEER VIOLATION: session/cancel sent during Agy prompt-steer!"
                                    );
                                }
                                let steer_user_id = r["message"]["id"]
                                    .as_str()
                                    .map(|id| canban_types::unqualified_entity_id(id).to_owned());
                                let settled = world
                                    .wait_until(6_000, |w| {
                                        let Some(srv) = w.server(&host_for_wait) else {
                                            return Ok(true);
                                        };
                                        let list = srv.call(
                                            "chat.messages.list",
                                            json!({ "thread_id": raw_tid, "limit": 200 }),
                                        )?;
                                        let msgs: Vec<canban_bots::ChatMessage> =
                                            serde_json::from_value(list["messages"].clone())?;
                                        let any_streaming = msgs.iter().any(|m| {
                                            m.status == canban_bots::ChatMessageStatus::Streaming
                                        });
                                        Ok(!any_streaming)
                                    })
                                    .is_ok();
                                drop(inflight_fp);
                                let healthy_link =
                                    !world.link_has_active_net_fault(PRIMARY_CLIENT, &host);
                                if let (Some(send_uid), Some(steer_uid), Some(srv)) = (
                                    send_user_id.as_ref(),
                                    steer_user_id.as_ref(),
                                    world.server(&host),
                                ) {
                                    if healthy_link {
                                        ensure!(
                                            settled,
                                            "CHAOS AGY NATIVE STEER VIOLATION (host={host}, thread={raw_tid}, prior_eof={did_prior_eof}): steered turn failed to settle within 6000ms"
                                        );
                                    }
                                    if settled {
                                        let list = srv.call(
                                            "chat.messages.list",
                                            json!({ "thread_id": raw_tid, "limit": 200 }),
                                        )?;
                                        let msgs: Vec<canban_bots::ChatMessage> =
                                            serde_json::from_value(list["messages"].clone())?;
                                        let text_of = |m: &canban_bots::ChatMessage| -> String {
                                            m.parts
                                                .iter()
                                                .filter_map(|p| match p {
                                                    canban_bots::ChatContentPart::Text { text } => {
                                                        Some(text.as_str())
                                                    }
                                                    _ => None,
                                                })
                                                .collect::<Vec<_>>()
                                                .join("")
                                        };
                                        let send_m = msgs.iter().find(|m| m.id == *send_uid);
                                        let steer_m = msgs.iter().find(|m| m.id == *steer_uid);
                                        let reply_m = msgs.iter().find(|m| {
                                            m.sender_kind != canban_bots::ChatSenderKind::User
                                                && m.status
                                                    == canban_bots::ChatMessageStatus::Completed
                                                && text_of(m).contains(&steer_marker)
                                        });
                                        if healthy_link {
                                            let send_m = send_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS AGY NATIVE STEER VIOLATION (host={host}, thread={raw_tid}): missing send user msg '{send_uid}'"
                                                )
                                            })?;
                                            let steer_m = steer_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS AGY NATIVE STEER VIOLATION (host={host}, thread={raw_tid}): missing steer user msg '{steer_uid}'"
                                                )
                                            })?;
                                            let reply_m = reply_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS AGY NATIVE STEER VIOLATION (host={host}, thread={raw_tid}, prior_eof={did_prior_eof}): steered reply marker {:?} missing after steer settled",
                                                    steer_marker
                                                )
                                            })?;
                                            ensure!(
                                                send_m.sequence < steer_m.sequence
                                                    && steer_m.sequence < reply_m.sequence,
                                                "CHAOS AGY NATIVE STEER CAUSAL ORDER VIOLATION (host={host}, thread={raw_tid}, prior_eof={did_prior_eof}): send.seq={} steer.seq={} reply.seq={} (reply_id={}, steer_id={})",
                                                send_m.sequence,
                                                steer_m.sequence,
                                                reply_m.sequence,
                                                reply_m.id,
                                                steer_m.id
                                            );
                                            ensure!(
                                                !text_of(reply_m).contains(&pre_marker),
                                                "CHAOS AGY NATIVE STEER PRE-STEER LEAK VIOLATION (host={host}, thread={raw_tid}): pre-steer text leaked into post-steer reply_m '{}'",
                                                reply_m.id
                                            );
                                            world.hit("chaos.bots.agy_native_prompt_steer");
                                            if did_prior_eof {
                                                world.hit("chaos.bots.agy_eof_continue_steer");
                                            }
                                            executed = true;
                                        } else if let (Some(send_m), Some(steer_m), Some(reply_m)) =
                                            (send_m, steer_m, reply_m)
                                        {
                                            ensure!(
                                                send_m.sequence < steer_m.sequence
                                                    && steer_m.sequence < reply_m.sequence,
                                                "CHAOS AGY NATIVE STEER CAUSAL ORDER VIOLATION (host={host}, thread={raw_tid}, prior_eof={did_prior_eof}): send.seq={} steer.seq={} reply.seq={} (reply_id={}, steer_id={})",
                                                send_m.sequence,
                                                steer_m.sequence,
                                                reply_m.sequence,
                                                reply_m.id,
                                                steer_m.id
                                            );
                                            ensure!(
                                                !text_of(reply_m).contains(&pre_marker),
                                                "CHAOS AGY NATIVE STEER PRE-STEER LEAK VIOLATION (host={host}, thread={raw_tid}): pre-steer text leaked into post-steer reply_m '{}'",
                                                reply_m.id
                                            );
                                            world.hit("chaos.bots.agy_native_prompt_steer");
                                            if did_prior_eof {
                                                world.hit("chaos.bots.agy_eof_continue_steer");
                                            }
                                            executed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                4 | 8 | 9 => {
                    // Arm 7a (8) & Arm 7b (9) (+ reassigned 4): **Codex** mid-stream native
                    // `turn/steer` (with reject fallback injecting `FP_ACP_NATIVE_STEER_REJECT`
                    // -> `-32002` warm fallback, and periodic `FP_ACP_INFLIGHT_PRE_STEER_CHUNK`
                    // Bug #1 seam) with strict causal order & content completeness checks.
                    let inject_reject = fault_pick % 12 == 9 || fault_pick % 12 == 4;
                    let inject_inflight = tag.is_multiple_of(2);
                    let pre_marker = format!("Chaos codex pre-steer {tag}");
                    let steer_prompt = format!("Chaos codex native steer {tag}");
                    let fallback_marker = format!("Chaos codex reject fallback {tag}");
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": pre_marker.clone() }
                            }),
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": format!(" codex-tail-{tag}") }
                            }),
                        ],
                        inter_chunk_delay_ms: 4_000,
                        ..SimAcpScriptedTurn::default()
                    });
                    if let Ok(send_res) = world.client_call(
                        "chat.send",
                        json!({
                            "host_id": host,
                            "thread_id": thread_id,
                            "profile_id": "codex",
                            "client_request_key": format!("chaos-codex-steer-send-{host}-{tag}"),
                            "text": format!("Chaos codex initial prompt {tag}"),
                        }),
                        None,
                    ) && send_res["offline_queued"] != true
                        && send_res["assistant_message_id"].is_string()
                    {
                        let send_user_id = send_res["message"]["id"]
                            .as_str()
                            .map(|id| canban_types::unqualified_entity_id(id).to_owned());
                        let in_prompt = world
                            .wait_until(2_000, |w| {
                                Ok(w.server(&host_for_wait)
                                    .and_then(|s| s.live_acp_session_phase(&raw_tid))
                                    .is_some_and(|p| p.can_native_steer()))
                            })
                            .is_ok();
                        if in_prompt {
                            let reject_fp = inject_reject.then(|| {
                                clear_scripted_turns(&acp);
                                acp.enqueue_turn(SimAcpScriptedTurn {
                                    updates: vec![json!({
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": fallback_marker.clone() }
                                    })],
                                    ..SimAcpScriptedTurn::default()
                                });
                                FaultScope::arm(
                                    Arc::clone(&fp),
                                    FP_ACP_NATIVE_STEER_REJECT,
                                    canban_types::FailpointAction::FailOnce(
                                        "chaos codex native steer reject".into(),
                                    ),
                                )
                            });
                            let inflight_fp = inject_inflight.then(|| {
                                FaultScope::arm(
                                    Arc::clone(&fp),
                                    FP_ACP_INFLIGHT_PRE_STEER_CHUNK,
                                    canban_types::FailpointAction::FailOnce(
                                        "chaos codex inflight pre-steer chunk".into(),
                                    ),
                                )
                            });
                            let steer_res = world.client_call(
                                "chat.steer",
                                json!({
                                    "host_id": host,
                                    "thread_id": thread_id,
                                    "profile_id": "codex",
                                    "client_request_key": format!("chaos-codex-steer-next-{host}-{tag}"),
                                    "text": steer_prompt.clone(),
                                }),
                                None,
                            );
                            if let Ok(r) = steer_res
                                && r["offline_queued"] != true
                                && r["steered"] == true
                            {
                                let native_steer = r["native_steer"] == true;
                                let cancelled_previous = r["cancelled_previous"] == true;
                                // `chat.steer` takes native in-turn steer (`native_steer=true,
                                // cancelled_previous=false`) when the live session is still in
                                // `RunningPrompt` with no open pending permissions, and legitimately
                                // falls back to cancel-and-reprompt (`cancelled_previous=true`,
                                // `native_steer` false/omitted) if a pending permission or phase
                                // transition raced while `chat.steer` was in flight.
                                ensure!(
                                    (native_steer && !cancelled_previous)
                                        || (!native_steer && cancelled_previous),
                                    "CHAOS CODEX NATIVE STEER VIOLATION: expected (native_steer=true, cancelled_previous=false) or cancel-and-reprompt fallback (cancelled_previous=true, steered=true): {r}"
                                );
                                let steer_user_id = r["message"]["id"]
                                    .as_str()
                                    .map(|id| canban_types::unqualified_entity_id(id).to_owned());
                                let settled = world
                                    .wait_until(8_000, |w| {
                                        let Some(srv) = w.server(&host_for_wait) else {
                                            return Ok(true);
                                        };
                                        let list = srv.call(
                                            "chat.messages.list",
                                            json!({ "thread_id": raw_tid, "limit": 200 }),
                                        )?;
                                        let msgs: Vec<canban_bots::ChatMessage> =
                                            serde_json::from_value(list["messages"].clone())?;
                                        Ok(!msgs.iter().any(|m| {
                                            m.status == canban_bots::ChatMessageStatus::Streaming
                                        }))
                                    })
                                    .is_ok();
                                drop(reject_fp);
                                drop(inflight_fp);
                                let healthy_link =
                                    !world.link_has_active_net_fault(PRIMARY_CLIENT, &host);
                                if let (Some(send_uid), Some(steer_uid), Some(srv)) = (
                                    send_user_id.as_ref(),
                                    steer_user_id.as_ref(),
                                    world.server(&host),
                                ) {
                                    if healthy_link {
                                        ensure!(
                                            settled,
                                            "CHAOS CODEX NATIVE STEER VIOLATION (host={host}, thread={raw_tid}, reject={inject_reject}): steered turn failed to settle within 8000ms"
                                        );
                                    }
                                    if settled {
                                        let list = srv.call(
                                            "chat.messages.list",
                                            json!({ "thread_id": raw_tid, "limit": 200 }),
                                        )?;
                                        let msgs: Vec<canban_bots::ChatMessage> =
                                            serde_json::from_value(list["messages"].clone())?;
                                        let text_of = |m: &canban_bots::ChatMessage| -> String {
                                            m.parts
                                                .iter()
                                                .filter_map(|p| match p {
                                                    canban_bots::ChatContentPart::Text { text } => {
                                                        Some(text.as_str())
                                                    }
                                                    _ => None,
                                                })
                                                .collect::<Vec<_>>()
                                                .join("")
                                        };
                                        let send_m = msgs.iter().find(|m| m.id == *send_uid);
                                        let steer_m = msgs.iter().find(|m| m.id == *steer_uid);
                                        let expected_reply = if !native_steer {
                                            None
                                        } else if inject_reject {
                                            Some(fallback_marker.clone())
                                        } else {
                                            Some(format!("[steered: {steer_prompt}]"))
                                        };
                                        let reply_m = msgs.iter().find(|m| {
                                            m.sender_kind != canban_bots::ChatSenderKind::User
                                                && m.status
                                                    == canban_bots::ChatMessageStatus::Completed
                                                && steer_m.is_none_or(|sm| m.sequence > sm.sequence)
                                                && expected_reply
                                                    .as_deref()
                                                    .is_none_or(|exp| text_of(m).contains(exp))
                                        });
                                        if healthy_link {
                                            let send_m = send_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS CODEX NATIVE STEER VIOLATION (host={host}, thread={raw_tid}): missing send user msg '{send_uid}'"
                                                )
                                            })?;
                                            let steer_m = steer_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS CODEX NATIVE STEER VIOLATION (host={host}, thread={raw_tid}): missing steer user msg '{steer_uid}'"
                                                )
                                            })?;
                                            let reply_m = reply_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS CODEX NATIVE STEER VIOLATION (host={host}, thread={raw_tid}, native={native_steer}, reject={inject_reject}): expected reply {:?} missing after settle",
                                                    expected_reply
                                                )
                                            })?;
                                            ensure!(
                                                send_m.sequence < steer_m.sequence
                                                    && steer_m.sequence < reply_m.sequence,
                                                "CHAOS CODEX NATIVE STEER CAUSAL ORDER VIOLATION (host={host}, thread={raw_tid}, native={native_steer}, reject={inject_reject}): send.seq={} steer.seq={} reply.seq={}",
                                                send_m.sequence,
                                                steer_m.sequence,
                                                reply_m.sequence
                                            );
                                            if native_steer {
                                                ensure!(
                                                    !text_of(reply_m).contains(&pre_marker),
                                                    "CHAOS CODEX NATIVE STEER PRE-STEER LEAK VIOLATION (host={host}, thread={raw_tid}, reject={inject_reject}): pre-steer text leaked into post-steer reply '{}'",
                                                    reply_m.id
                                                );
                                            }
                                            if native_steer && inject_reject {
                                                world.hit(
                                                    "chaos.bots.codex_native_steer_reject_fallback",
                                                );
                                            }
                                            world.hit("chaos.bots.codex_native_steer");
                                            executed = true;
                                        } else if let (Some(send_m), Some(steer_m), Some(reply_m)) =
                                            (send_m, steer_m, reply_m)
                                        {
                                            ensure!(
                                                send_m.sequence < steer_m.sequence
                                                    && steer_m.sequence < reply_m.sequence,
                                                "CHAOS CODEX NATIVE STEER CAUSAL ORDER VIOLATION (host={host}, thread={raw_tid}, reject={inject_reject}): send.seq={} steer.seq={} reply.seq={}",
                                                send_m.sequence,
                                                steer_m.sequence,
                                                reply_m.sequence
                                            );
                                            ensure!(
                                                !text_of(reply_m).contains(&pre_marker),
                                                "CHAOS CODEX NATIVE STEER PRE-STEER LEAK VIOLATION (host={host}, thread={raw_tid}, reject={inject_reject}): pre-steer text leaked into post-steer reply '{}'",
                                                reply_m.id
                                            );
                                            if inject_reject {
                                                world.hit(
                                                    "chaos.bots.codex_native_steer_reject_fallback",
                                                );
                                            }
                                            world.hit("chaos.bots.codex_native_steer");
                                            executed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                10 | 11 => {
                    // Arm 8 (10 | 11): **Pi** (`pi-acp`) mid-stream steer (cancel-then-prompt
                    // with warm session reuse — NEVER Agy concurrent `session/prompt`), full ACP
                    // v1 rich turn content & causal order verification (exposing BUG-P1/P2), and
                    // on arm 11 also `chat.cancel` + `FP_ACP_POST_CANCEL_TRAILING_UPDATE` (BUG-P3).
                    let pi_tag = format!("chaos-pi-{tag}");
                    let pre_marker = format!("Chaos pi pre-steer {tag}");
                    let expected_reply = format!("Pi rich ACP v1 reply ({pi_tag}).");
                    let expected_thought = format!("Pi thinking through {pi_tag}.");
                    let expected_tool_id = format!("pi_acp_v1_tool_{pi_tag}");
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": pre_marker.clone() }
                            }),
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": " pi-tail" }
                            }),
                        ],
                        inter_chunk_delay_ms: 4_000,
                        ..SimAcpScriptedTurn::default()
                    });
                    if let Ok(send_res) = world.client_call(
                        "chat.send",
                        json!({
                            "host_id": host,
                            "thread_id": thread_id,
                            "profile_id": "pi",
                            "client_request_key": format!("chaos-pi-steer-send-{host}-{tag}"),
                            "text": format!("Chaos pi initial prompt {tag}"),
                        }),
                        None,
                    ) && send_res["offline_queued"] != true
                        && send_res["assistant_message_id"].is_string()
                    {
                        let send_user_id = send_res["message"]["id"]
                            .as_str()
                            .map(|id| canban_types::unqualified_entity_id(id).to_owned());
                        let in_prompt = world
                            .wait_until(2_000, |w| {
                                Ok(w.server(&host_for_wait)
                                    .and_then(|s| s.live_acp_session_phase(&raw_tid))
                                    .is_some_and(|p| {
                                        matches!(
                                            p,
                                            canban_app_server::agent_state_machine::AgentSessionPhase::RunningPrompt { .. }
                                        )
                                    }))
                            })
                            .is_ok();
                        if in_prompt {
                            let proc_id_before = world.server(&host).and_then(|s| {
                                s.live_acp_session_snapshots()
                                    .into_iter()
                                    .find(|(t, _, _, _)| t == &raw_tid)
                                    .map(|(_, pid, _, _)| pid)
                            });
                            clear_scripted_turns(&acp);
                            acp.enqueue_turn(pi_rich_acp_v1_turn(&pi_tag));
                            if let Ok(r) = world.client_call(
                                "chat.steer",
                                json!({
                                    "host_id": host,
                                    "thread_id": thread_id,
                                    "profile_id": "pi",
                                    "client_request_key": format!("chaos-pi-steer-next-{host}-{tag}"),
                                    "text": format!("Chaos pi steer {tag}"),
                                }),
                                None,
                            ) && r["offline_queued"] != true
                                && r["steered"] == true
                            {
                                ensure!(
                                    r["cancelled_previous"] == true
                                        && r["native_steer"].as_bool() != Some(true),
                                    "CHAOS PI STEER PROTOCOL VIOLATION (host={host}, thread={raw_tid}): Pi MUST use cancel-then-prompt (cancelled_previous=true, native_steer!=true), got {r}"
                                );
                                let steer_user_id = r["message"]["id"]
                                    .as_str()
                                    .map(|id| canban_types::unqualified_entity_id(id).to_owned());
                                let settled = world
                                    .wait_until(6_000, |w| {
                                        let Some(srv) = w.server(&host_for_wait) else {
                                            return Ok(true);
                                        };
                                        let list = srv.call(
                                            "chat.messages.list",
                                            json!({ "thread_id": raw_tid, "limit": 200 }),
                                        )?;
                                        let msgs: Vec<canban_bots::ChatMessage> =
                                            serde_json::from_value(list["messages"].clone())?;
                                        Ok(!msgs.iter().any(|m| {
                                            m.status == canban_bots::ChatMessageStatus::Streaming
                                        }))
                                    })
                                    .is_ok();
                                let healthy_link =
                                    !world.link_has_active_net_fault(PRIMARY_CLIENT, &host);
                                if let (Some(send_uid), Some(steer_uid), Some(srv)) = (
                                    send_user_id.as_ref(),
                                    steer_user_id.as_ref(),
                                    world.server(&host),
                                ) {
                                    if healthy_link {
                                        ensure!(
                                            settled,
                                            "CHAOS PI STEER VIOLATION (host={host}, thread={raw_tid}): steered Pi turn failed to settle within 6000ms"
                                        );
                                    }
                                    if settled {
                                        // Warm session reuse check: live process ID on this thread
                                        // stayed identical across cancel-then-prompt steer!
                                        if let Some(ref before_pid) = proc_id_before
                                            && let Some(after_pid) = srv
                                                .live_acp_session_snapshots()
                                                .into_iter()
                                                .find(|(t, _, _, _)| t == &raw_tid)
                                                .map(|(_, pid, _, _)| pid)
                                        {
                                            ensure!(
                                                after_pid == *before_pid,
                                                "CHAOS PI WARM REUSE VIOLATION (host={host}, thread={raw_tid}): Pi steer respawned process ({before_pid} -> {after_pid})"
                                            );
                                        }
                                        let list = srv.call(
                                            "chat.messages.list",
                                            json!({ "thread_id": raw_tid, "limit": 200 }),
                                        )?;
                                        let msgs: Vec<canban_bots::ChatMessage> =
                                            serde_json::from_value(list["messages"].clone())?;
                                        let text_of = |m: &canban_bots::ChatMessage| -> String {
                                            m.parts
                                                .iter()
                                                .filter_map(|p| match p {
                                                    canban_bots::ChatContentPart::Text { text } => {
                                                        Some(text.as_str())
                                                    }
                                                    _ => None,
                                                })
                                                .collect::<Vec<_>>()
                                                .join("")
                                        };
                                        let thinking_of = |m: &canban_bots::ChatMessage| -> String {
                                            m.parts
                                                .iter()
                                                .filter_map(|p| match p {
                                                    canban_bots::ChatContentPart::Thinking {
                                                        text,
                                                    } => Some(text.as_str()),
                                                    _ => None,
                                                })
                                                .collect::<Vec<_>>()
                                                .join("")
                                        };
                                        let send_m = msgs.iter().find(|m| m.id == *send_uid);
                                        let steer_m = msgs.iter().find(|m| m.id == *steer_uid);
                                        let reply_m = msgs.iter().find(|m| {
                                            m.sender_kind != canban_bots::ChatSenderKind::User
                                                && m.status
                                                    == canban_bots::ChatMessageStatus::Completed
                                                && text_of(m).contains(&expected_reply)
                                        });
                                        let verified_pair = if healthy_link {
                                            let send_m = send_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS PI STEER VIOLATION (host={host}, thread={raw_tid}): missing send user msg '{send_uid}'"
                                                )
                                            })?;
                                            let steer_m = steer_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS PI STEER VIOLATION (host={host}, thread={raw_tid}): missing steer user msg '{steer_uid}'"
                                                )
                                            })?;
                                            let reply_m = reply_m.ok_or_else(|| {
                                                anyhow::anyhow!(
                                                    "CHAOS PI STEER VIOLATION (host={host}, thread={raw_tid}): expected Pi reply {:?} missing after settle",
                                                    expected_reply
                                                )
                                            })?;
                                            Some((send_m, steer_m, reply_m))
                                        } else {
                                            send_m.zip(steer_m).zip(reply_m).map(|((a, b), c)| (a, b, c))
                                        };
                                        if let Some((send_m, steer_m, reply_m)) = verified_pair {
                                            ensure!(
                                                send_m.sequence < steer_m.sequence
                                                    && steer_m.sequence < reply_m.sequence,
                                                "CHAOS PI STEER CAUSAL ORDER VIOLATION (host={host}, thread={raw_tid}): send.seq={} steer.seq={} reply.seq={}",
                                                send_m.sequence,
                                                steer_m.sequence,
                                                reply_m.sequence
                                            );
                                            ensure!(
                                                thinking_of(reply_m).contains(&expected_thought),
                                                "CHAOS PI STEER THOUGHT COMPLETENESS VIOLATION (host={host}, thread={raw_tid}): missing thought {:?} in reply '{}'",
                                                expected_thought,
                                                reply_m.id
                                            );
                                            ensure!(
                                                reply_m.parts.iter().any(|p| matches!(
                                                    p,
                                                    canban_bots::ChatContentPart::ToolCall { id, .. }
                                                        if id == &expected_tool_id
                                                )),
                                                "CHAOS PI STEER TOOL CALL COMPLETENESS VIOLATION (host={host}, thread={raw_tid}): missing tool_call '{}' in reply '{}'",
                                                expected_tool_id,
                                                reply_m.id
                                            );
                                            ensure!(
                                                !reply_m.parts.iter().any(|p| matches!(
                                                    p,
                                                    canban_bots::ChatContentPart::Subagent { .. }
                                                        | canban_bots::ChatContentPart::SwarmAnchor { .. }
                                                )),
                                                "CHAOS PI NEGATIVE-GATING VIOLATION (host={host}, thread={raw_tid}): Pi reply '{}' emitted Subagent/SwarmAnchor part",
                                                reply_m.id
                                            );
                                            world.hit("chaos.bots.pi_steer");
                                            executed = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // On arm 11, also exercise `Pi` `chat.cancel` with post-cancel trailing
                    // `session/update` (BUG-P3 seam) on the warm session when the link is healthy
                    // and the thread is idle (avoiding synthetic outbox-vs-busy-thread collisions).
                    let thread_idle_now = world.server(&host).is_some_and(|s| {
                        s.live_acp_session_phase(&raw_tid).is_none_or(|p| {
                            matches!(
                                p,
                                canban_app_server::agent_state_machine::AgentSessionPhase::Idle { .. }
                            )
                        })
                    });
                    if fault_pick % 12 == 11
                        && thread_idle_now
                        && !world.link_has_active_net_fault(PRIMARY_CLIENT, &host)
                    {
                        clear_scripted_turns(&acp);
                        acp.enqueue_turn(SimAcpScriptedTurn {
                            updates: vec![
                                json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": format!("Chaos pi cancel-trail pre {tag}") }
                                }),
                                json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": " tail" }
                                }),
                            ],
                            inter_chunk_delay_ms: 4_000,
                            ..SimAcpScriptedTurn::default()
                        });
                        if let Ok(c_res) = world.client_call(
                            "chat.send",
                            json!({
                                "host_id": host,
                                "thread_id": thread_id,
                                "profile_id": "pi",
                                "client_request_key": format!("chaos-pi-cancel-trail-{host}-{tag}"),
                                "text": format!("Chaos pi cancel trail prompt {tag}"),
                            }),
                            None,
                        ) && c_res["offline_queued"] != true
                            && c_res["assistant_message_id"].is_string()
                        {
                            let in_prompt = world
                                .wait_until(2_000, |w| {
                                    Ok(w.server(&host_for_wait)
                                        .and_then(|s| s.live_acp_session_phase(&raw_tid))
                                        .is_some_and(|p| {
                                            matches!(
                                                p,
                                                canban_app_server::agent_state_machine::AgentSessionPhase::RunningPrompt { .. }
                                            )
                                        }))
                                })
                                .is_ok();
                            if in_prompt {
                                let _post_cancel_fp = FaultScope::arm(
                                    Arc::clone(&fp),
                                    FP_ACP_POST_CANCEL_TRAILING_UPDATE,
                                    canban_types::FailpointAction::FailOnce(
                                        "chaos pi post-cancel trailing update".into(),
                                    ),
                                );
                                let cancel_ok = matches!(
                                    world.client_call(
                                        "chat.cancel",
                                        json!({
                                            "host_id": host,
                                            "thread_id": thread_id,
                                        }),
                                        None,
                                    ),
                                    Ok(ref r) if r["offline_queued"] != true
                                );
                                if cancel_ok {
                                    let _ = world.advance(std::time::Duration::from_millis(300));
                                    world.hit("chaos.bots.pi_cancel_trailing_update");
                                }
                            }
                        }
                    }
                }
                2 => {
                    // Mid-stream EOF crash under chaos.
                    // Guard against offline/unhealthy remote links or thread-blocked outboxes so we
                    // never enqueue an orphaned scripted EOF turn + offline-queued `chat.send`.
                    let thread_blocked_in_outbox = is_remote
                        && world.client_sync_items().iter().any(|i| {
                            i.host_id == host
                                && canban_types::unqualified_entity_id(&i.card_id) == raw_tid
                        });
                    if is_remote
                        && (!host_healthy_for_latency(world, &host) || thread_blocked_in_outbox)
                    {
                        return Ok(());
                    }
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("Chaos mid-eof {tag}") }
                        })],
                        inject_mid_stream_eof: true,
                        ..SimAcpScriptedTurn::default()
                    });
                    if let Ok(r) = world.client_call(
                        "chat.send",
                        json!({
                            "host_id": host,
                            "thread_id": thread_id,
                            "client_request_key": format!("chaos-acpf-eof-{host}-{tag}"),
                            "text": format!("Chaos mid-stream eof {tag}"),
                        }),
                        None,
                    ) && r["offline_queued"] != true
                        && r["assistant_message_id"].is_string()
                    {
                        executed = true;
                    }
                }
                3 => {
                    // Handshake EOF (`connect` or `initialize`) after context reset.
                    let thread_blocked_in_outbox = is_remote
                        && world.client_sync_items().iter().any(|i| {
                            i.host_id == host
                                && canban_types::unqualified_entity_id(&i.card_id) == raw_tid
                        });
                    if is_remote
                        && (!host_healthy_for_latency(world, &host) || thread_blocked_in_outbox)
                    {
                        return Ok(());
                    }
                    let fp_name = if tag.is_multiple_of(2) {
                        FP_ACP_EOF_ON_CONNECT
                    } else {
                        FP_ACP_EOF_ON_INITIALIZE
                    };
                    if let Ok(reset_res) = world.client_call(
                        "chat.new_context",
                        json!({
                            "host_id": host,
                            "thread_id": thread_id,
                        }),
                        None,
                    ) && reset_res["offline_queued"] != true
                    {
                        let handshake_fp = FaultScope::arm(
                            Arc::clone(&fp),
                            fp_name,
                            canban_types::FailpointAction::FailOnce("chaos handshake eof".into()),
                        );
                        let send_ok = matches!(
                            world.client_call(
                                "chat.send",
                                json!({
                                    "host_id": host,
                                    "thread_id": thread_id,
                                    "client_request_key": format!("chaos-acpf-hs-eof-{host}-{tag}"),
                                    "text": format!("Chaos handshake eof {tag}"),
                                }),
                                None,
                            ),
                            Ok(ref r) if r["offline_queued"] != true && r["assistant_message_id"].is_string()
                        );
                        if send_ok {
                            handshake_fp.commit();
                            executed = true;
                        }
                    }
                }
                _ => {
                    // EOF while waiting for permission approval under chaos.
                    // Guard against offline/unhealthy remote links or thread-blocked outboxes so
                    // `chat.send` does not queue offline while disarming `FP_ACP_EOF_WAITING_PERMISSION`
                    // and leaving an orphaned `permission_request` turn in `SimAcpRuntime`.
                    let thread_blocked_in_outbox = is_remote
                        && world.client_sync_items().iter().any(|i| {
                            i.host_id == host
                                && canban_types::unqualified_entity_id(&i.card_id) == raw_tid
                        });
                    if is_remote
                        && (!host_healthy_for_latency(world, &host) || thread_blocked_in_outbox)
                    {
                        return Ok(());
                    }
                    // Arm BEFORE `chat.send` so fast local/remote turns never race past the check;
                    // disarm immediately if `chat.send` fails or queues offline.
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("Chaos perm-eof {tag}") }
                        })],
                        permission_request: Some(SimAcpPermissionSpec::default()),
                        ..SimAcpScriptedTurn::default()
                    });
                    let perm_eof_fp = FaultScope::arm(
                        Arc::clone(&fp),
                        FP_ACP_EOF_WAITING_PERMISSION,
                        canban_types::FailpointAction::FailOnce("chaos perm eof".into()),
                    );
                    let send_ok = matches!(
                        world.client_call(
                            "chat.send",
                            json!({
                                "host_id": host,
                                "thread_id": thread_id,
                                "client_request_key": format!("chaos-acpf-perm-eof-{host}-{tag}"),
                                "text": format!("Chaos perm eof {tag}"),
                            }),
                            None,
                        ),
                        Ok(ref r) if r["offline_queued"] != true && r["assistant_message_id"].is_string()
                    );
                    if send_ok {
                        perm_eof_fp.commit();
                        executed = true;
                    }
                }
            }
            if executed {
                world.hit("chaos.bots.acp_fault_chaos");
                if is_remote {
                    world.hit("chaos.bots.remote_client_chat_op");
                }
            }
        }
        BotChaosOp::AgySwarmSessionLifecycle {
            target_kind,
            followup_flush,
            tag,
        } => {
            let Some(acp) = world.acp(&host) else {
                return Ok(());
            };
            let Some(swarm_source) = world.swarm_source(&host) else {
                return Ok(());
            };
            // Select across all 3 session classes: Conversation (0), Task/Card (1), and Bot (2).
            let (raw_tid, profile_override, kind_label): (String, Option<&str>, &'static str) =
                match target_kind % 3 {
                    0 => {
                        let existing_conv = snap.chat_threads.iter().find(|t| {
                            t.owner.is_conversation()
                                && !t.archived
                                && t.acp_agent.as_deref() == Some("agy")
                                && t.active_acp_state.is_none_or(|s| !s.is_active())
                        });
                        if let Some(th) = existing_conv {
                            (th.id.clone(), None, "conversation")
                        } else {
                            let created = match client_rpc_for_host(
                                world,
                                &host,
                                "chat.thread.create",
                                json!({
                                    "scope_id": GLOBAL_PROJECT_ID,
                                    "title": format!("Chaos Swarm Conv {tag}"),
                                    "acp_agent": "agy",
                                }),
                            ) {
                                Ok(v) => v,
                                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                                Err(err) => return Err(err),
                            };
                            let Some(tid) = created["thread"]["id"].as_str() else {
                                return Ok(());
                            };
                            (
                                canban_types::unqualified_entity_id(tid).to_owned(),
                                None,
                                "conversation",
                            )
                        }
                    }
                    1 => {
                        let card_opt = snap.cards.iter().find(|c| {
                            c.archive.is_none()
                                && !snap.chat_threads.iter().any(|t| {
                                    t.id == format!("thread:card:{}", c.id)
                                        && t.active_acp_state.is_some_and(|s| s.is_active())
                                })
                        });
                        let Some(card) = card_opt else {
                            return Ok(());
                        };
                        (format!("thread:card:{}", card.id), Some("agy"), "task")
                    }
                    _ => {
                        let existing_bot = snap.bots.iter().find(|b| {
                            b.enabled
                                && b.acp_agent == "agy"
                                && !snap.chat_threads.iter().any(|t| {
                                    t.id == canban_bots::bot_thread_id(&b.id)
                                        && t.active_acp_state.is_some_and(|s| s.is_active())
                                })
                        });
                        if let Some(bot) = existing_bot {
                            (canban_bots::bot_thread_id(&bot.id), None, "bot")
                        } else {
                            let created = match client_rpc_for_host(
                                world,
                                &host,
                                "bot.create",
                                json!({
                                    "name": format!("Chaos Swarm Bot {tag}"),
                                    "acp_agent": "agy",
                                    "permission_preset": "strict",
                                    "role_instruction": "Coordinate swarm tasks deterministically.",
                                }),
                            ) {
                                Ok(v) => v,
                                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                                Err(err) => return Err(err),
                            };
                            let Some(tid) = created["thread"]["id"].as_str() else {
                                return Ok(());
                            };
                            (
                                canban_types::unqualified_entity_id(tid).to_owned(),
                                None,
                                "bot",
                            )
                        }
                    }
                };

            let start_marker = format!("Chaos {kind_label} swarm started ({tag}).");
            let final_marker = format!("Chaos {kind_label} swarm final reply ({tag}).");
            let worker_name = format!("worker-{tag}");
            let worker_conv = format!("worker-conv-chaos-{tag}");

            clear_scripted_turns(&acp);
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": format!("tc-chaos-sw-title-{tag}"),
                        "title": "swarm",
                        "status": "completed",
                        "rawInput": { "action": "title", "title": format!("Chaos Swarm {tag}") }
                    }),
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": format!("tc-chaos-sw-add-{tag}"),
                        "title": "swarm",
                        "status": "completed",
                        "rawInput": {
                            "action": "add",
                            "name": worker_name,
                            "brief": format!("Execute chaos swarm {tag}")
                        },
                        "rawOutput": { "conversation_id": worker_conv, "seq": 1 }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": start_marker }
                    }),
                ],
                ..SimAcpScriptedTurn::default()
            });

            let mut send_params = json!({
                "thread_id": raw_tid,
                "client_request_key": format!("chaos-agy-swarm-start-{tag}"),
                "text": format!("/swarm run chaos task {tag}"),
            });
            if let Some(pid) = profile_override {
                send_params["profile_id"] = json!(pid);
            }
            let send_res = match client_rpc_for_host(world, &host, "chat.send", send_params) {
                Ok(v) => v,
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            if send_res["offline_queued"] == true {
                return Ok(());
            }
            let Some(aid) = send_res["assistant_message_id"].as_str() else {
                return Ok(());
            };
            if wait_chaos_msg_completed(world, &host, &raw_tid, aid).is_none() {
                return Ok(());
            }

            // Discover the thread's live provider_session_id and populate real-format `agy`
            // `members.json` where `coordinator.conversation_id == provider_sid`.
            let provider_sid_opt = world.server(&host).and_then(|s| {
                s.snapshot().ok().and_then(|sn| {
                    sn.acp_sessions
                        .iter()
                        .filter(|rec| rec.thread_id == raw_tid)
                        .max_by_key(|rec| (rec.updated_at, rec.generation))
                        .and_then(|rec| rec.provider_session_id.clone())
                })
            });
            let Some(provider_sid) = provider_sid_opt else {
                return Ok(());
            };
            if !world
                .server(&host)
                .is_some_and(|s| s.has_live_acp_session(&raw_tid))
            {
                return Ok(());
            }

            // Active swarm sidecar with coordinator self-session ID == provider_sid.
            swarm_source.set_agy_raw_files(
                &provider_sid,
                Some(
                    json!({
                        "version": 1,
                        "backend": "local",
                        "swarm_id": provider_sid,
                        "created_at": "2026-12-20T00:00:00Z"
                    })
                    .to_string(),
                ),
                Some(
                    json!({
                        "title": format!("Chaos Swarm {tag}"),
                        "members": {
                            "coordinator": {
                                "conversation_id": provider_sid,
                                "role": "coordinator",
                                "desired_state": "RUNNING",
                                "phase": "RUNNING",
                                "wake_mode": "working",
                                "killed": false
                            },
                            worker_name.clone(): {
                                "conversation_id": worker_conv,
                                "role": "worker",
                                "desired_state": "KILLED",
                                "phase": "COMPLETED",
                                "wake_mode": "mentions",
                                "killed": true
                            }
                        }
                    })
                    .to_string(),
                ),
                Some(
                    json!({"seq":1,"agent":"coordinator","text":format!("@{worker_name} Execute chaos swarm {tag}"),"kind":"brief"})
                        .to_string(),
                ),
                None,
            );
            if let Some(s) = world.server(&host) {
                let _ = s.poll_swarm_observations(&raw_tid);
            }

            // Inject trailing swarm(kill) after terminal SwarmGroup + coordinator's final reply.
            let _ = acp.inject_unsolicited_action(
                &provider_sid,
                crate::acp_fake::SimAcpUnsolicitedAction::SessionUpdate(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("tc-chaos-sw-kill-{tag}"),
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": { "action": "kill", "name": worker_name }
                })),
            );
            let _ = acp.inject_unsolicited_action(
                &provider_sid,
                crate::acp_fake::SimAcpUnsolicitedAction::SessionUpdate(json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": format!("Summarizing chaos swarm {tag}.") }
                })),
            );
            if acp
                .inject_unsolicited_action(
                    &provider_sid,
                    crate::acp_fake::SimAcpUnsolicitedAction::SessionUpdate(json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": final_marker }
                    })),
                )
                .is_err()
            {
                return Ok(());
            }

            if *followup_flush {
                // Exercise warm-reuse `FlushAndPark` right behind the idle final reply:
                // - On even tags, wait just until `acp_fake` writes `final_marker` onto the wire
                //   (so `biased;` `inbound_rx` in `run_sim_acp_agent` cannot preempt
                //   `unsolicited_rx`), then invoke `chat.send` immediately before the idle
                //   finalize timer elapses (exercising `FlushAndPark` ordering, Bug #2).
                // - On odd tags, advance 60ms so the idle reply starts persisting and exercise
                //   mid-stream Agy native `chat.steer` with strict causal order checks.
                if tag % 2 == 1 {
                    let host_for_emit = host.clone();
                    let _ = world.wait_until(200, |w| {
                        Ok(w.acp(&host_for_emit).is_some_and(|a| {
                            a.untainted_emitted_parent_replies()
                                .iter()
                                .any(|r| r.session_id == provider_sid && r.text == final_marker)
                        }))
                    });
                    let _ = world.advance(std::time::Duration::from_millis(60));
                    let pre_marker = format!("Chaos {kind_label} swarm followup pre ({tag}) ");
                    let steer_marker = format!("Chaos {kind_label} swarm steered reply ({tag}).");
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": pre_marker.clone() }
                            }),
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": "tail" }
                            }),
                        ],
                        inter_chunk_delay_ms: 2_500,
                        ..SimAcpScriptedTurn::default()
                    });
                    let mut fparams = json!({
                        "thread_id": raw_tid,
                        "client_request_key": format!("chaos-agy-swarm-followup-{tag}"),
                        "text": format!("Confirm swarm {tag} summary"),
                    });
                    if let Some(pid) = profile_override {
                        fparams["profile_id"] = json!(pid);
                    }
                    if let Ok(fres) = client_rpc_for_host(world, &host, "chat.send", fparams)
                        && fres["offline_queued"] != true
                        && let Some(fuid_raw) = fres["message"]["id"].as_str()
                    {
                        let send_uid = canban_types::unqualified_entity_id(fuid_raw).to_owned();
                        let host_for_wait = host.clone();
                        let in_prompt = world
                            .wait_until(2_000, |w| {
                                Ok(w.server(&host_for_wait)
                                    .and_then(|s| s.live_acp_session_phase(&raw_tid))
                                    .is_some_and(|p| p.can_native_steer()))
                            })
                            .is_ok();
                        if in_prompt {
                            clear_scripted_turns(&acp);
                            acp.enqueue_turn(SimAcpScriptedTurn {
                                updates: vec![json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": steer_marker.clone() }
                                })],
                                ..SimAcpScriptedTurn::default()
                            });
                            let mut sparams = json!({
                                "thread_id": raw_tid,
                                "client_request_key": format!("chaos-agy-swarm-steer-{tag}"),
                                "text": format!("Steer swarm {tag} summary"),
                            });
                            if let Some(pid) = profile_override {
                                sparams["profile_id"] = json!(pid);
                            }
                            if let Ok(sres) =
                                client_rpc_for_host(world, &host, "chat.steer", sparams)
                                && sres["offline_queued"] != true
                                && sres["native_steer"] == true
                                && let Some(suid_raw) = sres["message"]["id"].as_str()
                            {
                                ensure!(
                                    sres["cancelled_previous"] == false,
                                    "CHAOS AGY SWARM STEER VIOLATION: cancelled_previous must be false when native_steer is true: {sres}"
                                );
                                let steer_uid =
                                    canban_types::unqualified_entity_id(suid_raw).to_owned();
                                let settled = world
                                    .wait_until(6_000, |w| {
                                        let Some(srv) = w.server(&host_for_wait) else {
                                            return Ok(true);
                                        };
                                        let list = srv.call(
                                            "chat.messages.list",
                                            json!({ "thread_id": raw_tid, "limit": 200 }),
                                        )?;
                                        let msgs: Vec<canban_bots::ChatMessage> =
                                            serde_json::from_value(list["messages"].clone())?;
                                        Ok(!msgs.iter().any(|m| {
                                            m.status == canban_bots::ChatMessageStatus::Streaming
                                        }))
                                    })
                                    .is_ok();
                                if let Some(srv) = world.server(&host) {
                                    ensure!(
                                        settled,
                                        "CHAOS AGY SWARM STEER VIOLATION (host={host}, thread={raw_tid}): steered turn failed to settle within 6000ms"
                                    );
                                    let list = srv.call(
                                        "chat.messages.list",
                                        json!({ "thread_id": raw_tid, "limit": 200 }),
                                    )?;
                                    let msgs: Vec<canban_bots::ChatMessage> =
                                        serde_json::from_value(list["messages"].clone())?;
                                    let text_of = |m: &canban_bots::ChatMessage| -> String {
                                        m.parts
                                            .iter()
                                            .filter_map(|p| match p {
                                                canban_bots::ChatContentPart::Text { text } => {
                                                    Some(text.as_str())
                                                }
                                                _ => None,
                                            })
                                            .collect::<Vec<_>>()
                                            .join("")
                                    };
                                    let send_m = msgs
                                        .iter()
                                        .find(|m| m.id == send_uid)
                                        .ok_or_else(|| {
                                            anyhow::anyhow!(
                                                "CHAOS AGY SWARM STEER VIOLATION (host={host}, thread={raw_tid}): missing send user msg '{send_uid}'"
                                            )
                                        })?;
                                    let steer_m = msgs
                                        .iter()
                                        .find(|m| m.id == steer_uid)
                                        .ok_or_else(|| {
                                            anyhow::anyhow!(
                                                "CHAOS AGY SWARM STEER VIOLATION (host={host}, thread={raw_tid}): missing steer user msg '{steer_uid}'"
                                            )
                                        })?;
                                    let reply_m = msgs
                                        .iter()
                                        .find(|m| {
                                            m.sender_kind != canban_bots::ChatSenderKind::User
                                                && m.status
                                                    == canban_bots::ChatMessageStatus::Completed
                                                && text_of(m).contains(&steer_marker)
                                        })
                                        .ok_or_else(|| {
                                            anyhow::anyhow!(
                                                "CHAOS AGY SWARM STEER VIOLATION (host={host}, thread={raw_tid}): steered reply marker {:?} missing after steer succeeded",
                                                steer_marker
                                            )
                                        })?;
                                    ensure!(
                                        send_m.sequence < steer_m.sequence
                                            && steer_m.sequence < reply_m.sequence,
                                        "CHAOS AGY SWARM STEER CAUSAL ORDER VIOLATION (host={host}, thread={raw_tid}): send.seq={} steer.seq={} reply.seq={} (reply_id={}, steer_id={})",
                                        send_m.sequence,
                                        steer_m.sequence,
                                        reply_m.sequence,
                                        reply_m.id,
                                        steer_m.id
                                    );
                                    ensure!(
                                        !text_of(reply_m).contains(&pre_marker),
                                        "CHAOS AGY SWARM STEER PRE-STEER LEAK VIOLATION (host={host}, thread={raw_tid}): pre-steer text leaked into steered reply '{}'",
                                        reply_m.id
                                    );
                                    world.hit("chaos.bots.agy_swarm_native_steer");
                                }
                            }
                        } else if let Some(faid) = fres["assistant_message_id"].as_str() {
                            let _ = wait_chaos_msg_completed(world, &host, &raw_tid, faid);
                        }
                    }
                } else {
                    // Wait just until `acp_fake` writes `final_marker` onto the wire (preventing
                    // `biased;` `inbound_rx` from preempting `unsolicited_rx`) before invoking
                    // `chat.send` while the idle reply is still in-flight/unfinalized.
                    let host_for_emit = host.clone();
                    let _ = world.wait_until(200, |w| {
                        Ok(w.acp(&host_for_emit).is_some_and(|a| {
                            a.untainted_emitted_parent_replies()
                                .iter()
                                .any(|r| r.session_id == provider_sid && r.text == final_marker)
                        }))
                    });
                    let followup_marker = format!("Chaos {kind_label} followup ({tag}).");
                    clear_scripted_turns(&acp);
                    acp.enqueue_turn(SimAcpScriptedTurn {
                        updates: vec![json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": followup_marker }
                        })],
                        ..SimAcpScriptedTurn::default()
                    });
                    let mut fparams = json!({
                        "thread_id": raw_tid,
                        "client_request_key": format!("chaos-agy-swarm-followup-{tag}"),
                        "text": format!("Confirm swarm {tag} summary"),
                    });
                    if let Some(pid) = profile_override {
                        fparams["profile_id"] = json!(pid);
                    }
                    if let Ok(fres) = client_rpc_for_host(world, &host, "chat.send", fparams)
                        && let Some(faid) = fres["assistant_message_id"].as_str()
                    {
                        let _ = wait_chaos_msg_completed(world, &host, &raw_tid, faid);
                    }
                }
            } else {
                // Settle the idle async final reply cleanly via SimClock advance + tick.
                let _ = world.advance(std::time::Duration::from_millis(2_500));
            }

            world.hit("chaos.bots.agy_swarm_session_lifecycle");
            match kind_label {
                "conversation" => world.hit("chaos.bots.agy_swarm_conversation"),
                "task" => world.hit("chaos.bots.agy_swarm_task"),
                _ => world.hit("chaos.bots.agy_swarm_bot"),
            }
        }
        BotChaosOp::ModelOrchSwitchLifecycle { mode_pick, tag } => {
            let Some(acp) = world.acp(&host) else {
                return Ok(());
            };
            if world.server(&host).is_none() {
                return Ok(());
            }
            let live_proc_for_thread = |w: &SimWorld, h: &str, tid: &str| -> Option<String> {
                w.server(h).and_then(|s| {
                    s.live_acp_session_snapshots()
                        .into_iter()
                        .find(|(t, _, _, _)| t == tid)
                        .map(|(_, proc_id, _, _)| proc_id)
                })
            };
            let provider_sid_for_thread = |w: &SimWorld, h: &str, tid: &str| -> Option<String> {
                w.server(h).and_then(|s| {
                    let live_acp_sid = s
                        .live_acp_session_snapshots()
                        .into_iter()
                        .find(|(t, _, _, _)| t == tid)
                        .map(|(_, _, sid, _)| sid);
                    s.snapshot().ok().and_then(|sn| {
                        if let Some(ref sid) = live_acp_sid
                            && let Some(rec) = sn.acp_sessions.iter().find(|r| r.id == *sid)
                            && let Some(psid) = rec.provider_session_id.clone()
                        {
                            return Some(psid);
                        }
                        sn.acp_sessions
                            .iter()
                            .filter(|rec| rec.thread_id == tid)
                            .max_by_key(|rec| (rec.updated_at, rec.created_at, rec.generation))
                            .and_then(|rec| rec.provider_session_id.clone())
                    })
                })
            };

            // Create a dedicated conversation thread so concurrent bot config updates on
            // `MAIN_BOT_ID` do not interfere with thread-level overrides.
            let created = match client_rpc_for_host(
                world,
                &host,
                "chat.thread.create",
                json!({
                    "scope_id": GLOBAL_PROJECT_ID,
                    "title": format!("Chaos ModelOrch {tag}"),
                    "acp_agent": "agy",
                }),
            ) {
                Ok(v) if v["offline_queued"] != true => v,
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(tid_str) = created["thread"]["id"].as_str() else {
                return Ok(());
            };
            let raw_tid = canban_types::unqualified_entity_id(tid_str).to_owned();

            let orch_a = json!({
                "planner_model": "gemini-4-neon",
                "planner_effort": "high",
                "worker_model": "gemini-helium",
                "worker_effort": "high",
            });
            let orch_b = json!({
                "planner_model": "gemini-4-carbon",
                "planner_effort": "medium",
                "worker_model": "gemini-4-hydrogen",
                "worker_effort": "low",
            });

            // Initialize thread overrides cleanly before warm Turn 1.
            match client_rpc_for_host(
                world,
                &host,
                "chat.thread.update",
                json!({
                    "thread_id": &raw_tid,
                    "acp_agent": "agy",
                    "acp_model": "gemini-4-neon",
                    "reasoning_effort": "high",
                    "orchestrator": Value::Null,
                }),
            ) {
                Ok(v) if v["offline_queued"] != true => {}
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }

            // Warm Turn 1 establishes the baseline live ACP process for `raw_tid`.
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("Chaos model/orch warm {tag}.") }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let t1_res = match client_rpc_for_host(
                world,
                &host,
                "chat.send",
                json!({
                    "thread_id": &raw_tid,
                    "client_request_key": format!("chaos-mo-t1-{tag}"),
                    "text": format!("Warm model/orch baseline {tag}"),
                    "trigger_turn": true,
                }),
            ) {
                Ok(v) if v["offline_queued"] != true => v,
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(t1_aid) = t1_res["assistant_message_id"].as_str() else {
                return Ok(());
            };
            if wait_chaos_msg_completed(world, &host, &raw_tid, t1_aid).is_none() {
                return Ok(());
            }
            let Some(proc_before) = live_proc_for_thread(world, &host, &raw_tid) else {
                return Ok(());
            };
            let Some(sid_before) = provider_sid_for_thread(world, &host, &raw_tid) else {
                return Ok(());
            };

            // Phase A: Per-thread model & effort switch -> ZERO ACP rebuild.
            match client_rpc_for_host(
                world,
                &host,
                "chat.thread.update",
                json!({
                    "thread_id": &raw_tid,
                    "acp_model": "gemini-helium",
                    "reasoning_effort": "medium",
                }),
            ) {
                Ok(v) if v["offline_queued"] != true => {}
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("Chaos helium switch {tag}.") }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let t2_res = match client_rpc_for_host(
                world,
                &host,
                "chat.send",
                json!({
                    "thread_id": &raw_tid,
                    "client_request_key": format!("chaos-mo-t2-model-{tag}"),
                    "text": format!("Switch model/effort without rebuild {tag}"),
                    "trigger_turn": true,
                }),
            ) {
                Ok(v) if v["offline_queued"] != true => v,
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(t2_aid) = t2_res["assistant_message_id"].as_str() else {
                return Ok(());
            };
            if wait_chaos_msg_completed(world, &host, &raw_tid, t2_aid).is_none() {
                return Ok(());
            }
            let proc_after_model = live_proc_for_thread(world, &host, &raw_tid);
            let sid_after_model = provider_sid_for_thread(world, &host, &raw_tid);
            ensure!(
                proc_after_model.as_deref() == Some(proc_before.as_str())
                    && sid_after_model.as_deref() == Some(sid_before.as_str()),
                "[{host}] CHAOS MODEL/EFFORT REBUILD VIOLATION: thread '{raw_tid}' rebuilt ACP process on model/effort switch (proc {proc_before} -> {proc_after_model:?}, sid {sid_before} -> {sid_after_model:?})"
            );
            world.hit("chaos.bots.model_effort_switch_zero_rebuild");

            // Phase B: Toggle-away & toggle-back before turn -> ZERO rebuild.
            //   - mode_pick 0 or 1: `acp_agent` `agy -> codex -> agy` toggle-back on warm session.
            //   - mode_pick 2: promote to `orchestrator` Some(A), then `Some(A) -> Some(B) -> Some(A)` toggle-back.
            let mut active_proc = proc_before;
            let mut active_sid = sid_before;
            if *mode_pick % 3 == 2 {
                // Lazy transition into Orchestrator Some(A) first, verifying valid `--settings` pre-args.
                match client_rpc_for_host(
                    world,
                    &host,
                    "chat.thread.update",
                    json!({
                        "thread_id": &raw_tid,
                        "acp_model": "orchestrator",
                        "orchestrator": &orch_a,
                    }),
                ) {
                    Ok(v) if v["offline_queued"] != true => {}
                    Ok(_) => return Ok(()),
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
                ensure!(
                    live_proc_for_thread(world, &host, &raw_tid).as_deref()
                        == Some(active_proc.as_str()),
                    "[{host}] CHAOS EAGER EVICTION VIOLATION: thread '{raw_tid}' eagerly evicted warm session on orchestrator update"
                );
                let launches_before_orch = acp.state().lock().unwrap().launched_configs.len();
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("Chaos orch A {tag}.") }
                    })],
                    ..SimAcpScriptedTurn::default()
                });
                let ta_res = match client_rpc_for_host(
                    world,
                    &host,
                    "chat.send",
                    json!({
                        "thread_id": &raw_tid,
                        "client_request_key": format!("chaos-mo-orch-a-{tag}"),
                        "text": format!("Lazy rebuild onto orchestrator A {tag}"),
                        "trigger_turn": true,
                    }),
                ) {
                    Ok(v) if v["offline_queued"] != true => v,
                    Ok(_) => return Ok(()),
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                };
                let Some(ta_aid) = ta_res["assistant_message_id"].as_str() else {
                    return Ok(());
                };
                if wait_chaos_msg_completed(world, &host, &raw_tid, ta_aid).is_none() {
                    return Ok(());
                }
                let Some(proc_a) = live_proc_for_thread(world, &host, &raw_tid) else {
                    return Ok(());
                };
                let Some(sid_a) = provider_sid_for_thread(world, &host, &raw_tid) else {
                    return Ok(());
                };
                ensure!(
                    proc_a != active_proc,
                    "[{host}] CHAOS ORCHESTRATOR LAZY REBUILD MISSING: thread '{raw_tid}' did not rebuild for Orchestrator Some(A)"
                );
                {
                    let st = acp.state().lock().unwrap();
                    let orch_launch = st.launched_configs[launches_before_orch..]
                        .iter()
                        .find(|c| {
                            c.backend == canban_acp::AcpBackendKind::Agy
                                && c.pre_args.len() == 2
                                && c.pre_args[0] == "--settings"
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "[{host}] CHAOS ORCHESTRATOR PRE_ARGS MISSING for Some(A)"
                            )
                        })?;
                    let parsed: Value = serde_json::from_str(&orch_launch.pre_args[1])?;
                    ensure!(
                        parsed
                            == json!({
                                "orchestrator": {
                                    "planner": "Gemini Neon (High)",
                                    "executor": "Gemini Helium (High)"
                                }
                            }),
                        "[{host}] CHAOS ORCHESTRATOR Some(A) JSON MISMATCH: {parsed}"
                    );
                    let spec = orch_launch.to_command_spec();
                    ensure!(
                        spec.args.len() >= 4
                            && spec.args[0] == "--settings"
                            && spec.args[2] == "acp"
                            && spec.args[3] == "--stdio",
                        "[{host}] CHAOS ORCHESTRATOR CLI ORDERING VIOLATION: {:?}",
                        spec.args
                    );
                }
                active_proc = proc_a;
                active_sid = sid_a;

                // Toggle Orchestrator `Some(A) -> Some(B) -> Some(A)` before next turn -> ZERO rebuild.
                for upd in [
                    json!({ "thread_id": &raw_tid, "orchestrator": &orch_b }),
                    json!({ "thread_id": &raw_tid, "orchestrator": &orch_a }),
                ] {
                    match client_rpc_for_host(world, &host, "chat.thread.update", upd) {
                        Ok(v) if v["offline_queued"] != true => {}
                        Ok(_) => return Ok(()),
                        Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                        Err(err) => return Err(err),
                    }
                    ensure!(
                        live_proc_for_thread(world, &host, &raw_tid).as_deref()
                            == Some(active_proc.as_str()),
                        "[{host}] CHAOS EAGER EVICTION VIOLATION during orchestrator toggle-back"
                    );
                }
            } else {
                // Toggle `acp_agent` `agy -> codex -> agy` before next turn -> ZERO rebuild.
                match client_rpc_for_host(
                    world,
                    &host,
                    "chat.thread.update",
                    json!({ "thread_id": &raw_tid, "acp_agent": "codex" }),
                ) {
                    Ok(v) if v["offline_queued"] != true => {}
                    Ok(_) => return Ok(()),
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
                ensure!(
                    live_proc_for_thread(world, &host, &raw_tid).as_deref()
                        == Some(active_proc.as_str()),
                    "[{host}] CHAOS EAGER EVICTION VIOLATION: thread '{raw_tid}' evicted warm session eagerly on acp_agent toggle-away"
                );
                match client_rpc_for_host(
                    world,
                    &host,
                    "chat.thread.update",
                    json!({
                        "thread_id": &raw_tid,
                        "acp_agent": "agy",
                        "acp_model": "gemini-helium",
                        "reasoning_effort": "medium",
                    }),
                ) {
                    Ok(v) if v["offline_queued"] != true => {}
                    Ok(_) => return Ok(()),
                    Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                    Err(err) => return Err(err),
                }
            }

            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("Chaos toggle-back {tag}.") }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let t3_res = match client_rpc_for_host(
                world,
                &host,
                "chat.send",
                json!({
                    "thread_id": &raw_tid,
                    "client_request_key": format!("chaos-mo-t3-toggle-back-{tag}"),
                    "text": format!("Turn after toggle-back {tag}"),
                    "trigger_turn": true,
                }),
            ) {
                Ok(v) if v["offline_queued"] != true => v,
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(t3_aid) = t3_res["assistant_message_id"].as_str() else {
                return Ok(());
            };
            if wait_chaos_msg_completed(world, &host, &raw_tid, t3_aid).is_none() {
                return Ok(());
            }
            let proc_after_toggle = live_proc_for_thread(world, &host, &raw_tid);
            let sid_after_toggle = provider_sid_for_thread(world, &host, &raw_tid);
            ensure!(
                proc_after_toggle.as_deref() == Some(active_proc.as_str())
                    && sid_after_toggle.as_deref() == Some(active_sid.as_str()),
                "[{host}] CHAOS TOGGLE-BACK REBUILD VIOLATION: thread '{raw_tid}' rebuilt ACP process after toggle-away & toggle-back (proc {active_proc} -> {proc_after_toggle:?}, sid {active_sid} -> {sid_after_toggle:?})"
            );
            world.hit("chaos.bots.toggle_back_zero_rebuild");

            // Phase C: Lazy rebuild on `agy -> codex` (mode 0), `normal -> orchestrator Some(A)`
            // (mode 1), or `orchestrator Some(A) -> Some(B)` (mode 2).
            let mode = *mode_pick % 3;
            let switch_update = match mode {
                0 => json!({ "thread_id": &raw_tid, "acp_agent": "codex" }),
                1 => json!({
                    "thread_id": &raw_tid,
                    "acp_model": "orchestrator",
                    "orchestrator": &orch_a,
                }),
                _ => json!({
                    "thread_id": &raw_tid,
                    "orchestrator": &orch_b,
                }),
            };
            match client_rpc_for_host(world, &host, "chat.thread.update", switch_update) {
                Ok(v) if v["offline_queued"] != true => {}
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
            ensure!(
                live_proc_for_thread(world, &host, &raw_tid).as_deref()
                    == Some(active_proc.as_str()),
                "[{host}] CHAOS LAZY REBUILD VIOLATION: thread '{raw_tid}' eagerly evicted warm session before turn start"
            );
            let launches_before_lazy = acp.state().lock().unwrap().launched_configs.len();
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("Chaos lazy rebuild {tag}.") }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let t4_res = match client_rpc_for_host(
                world,
                &host,
                "chat.send",
                json!({
                    "thread_id": &raw_tid,
                    "client_request_key": format!("chaos-mo-t4-lazy-{tag}"),
                    "text": format!("Trigger lazy rebuild {tag}"),
                    "trigger_turn": true,
                }),
            ) {
                Ok(v) if v["offline_queued"] != true => v,
                Ok(_) => return Ok(()),
                Err(err) if is_transient_chaos_err(&err) => return Ok(()),
                Err(err) => return Err(err),
            };
            let Some(t4_aid) = t4_res["assistant_message_id"].as_str() else {
                return Ok(());
            };
            if wait_chaos_msg_completed(world, &host, &raw_tid, t4_aid).is_none() {
                return Ok(());
            }
            let proc_after_lazy = live_proc_for_thread(world, &host, &raw_tid);
            ensure!(
                proc_after_lazy.is_some()
                    && proc_after_lazy.as_deref() != Some(active_proc.as_str()),
                "[{host}] CHAOS LAZY REBUILD MISSING: thread '{raw_tid}' did not spawn a fresh ACP process on turn start (proc stayed {proc_after_lazy:?})"
            );
            let st = acp.state().lock().unwrap();
            let new_launches = &st.launched_configs[launches_before_lazy..];
            if mode == 0 {
                let sid_after_codex = provider_sid_for_thread(world, &host, &raw_tid);
                ensure!(
                    sid_after_codex.as_deref() != Some(active_sid.as_str())
                        && new_launches
                            .iter()
                            .any(|c| c.backend == canban_acp::AcpBackendKind::Codex),
                    "[{host}] CHAOS CODEX LAZY REBUILD VIOLATION: expected fresh Codex launch & session id (old={active_sid}, new={sid_after_codex:?})"
                );
            } else {
                let expected_json = if mode == 1 {
                    json!({
                        "orchestrator": {
                            "planner": "Gemini Neon (High)",
                            "executor": "Gemini Helium (High)"
                        }
                    })
                } else {
                    json!({
                        "orchestrator": {
                            "planner": "Gemini Carbon (Medium)",
                            "executor": "Gemini Hydrogen (Low)"
                        }
                    })
                };
                let orch_launch = new_launches
                    .iter()
                    .find(|c| {
                        c.backend == canban_acp::AcpBackendKind::Agy
                            && c.pre_args.len() == 2
                            && c.pre_args[0] == "--settings"
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "[{host}] CHAOS ORCHESTRATOR PRE_ARGS MISSING: expected Agy launch with --settings pre_args, got {new_launches:?}"
                        )
                    })?;
                let parsed: Value = serde_json::from_str(&orch_launch.pre_args[1])?;
                ensure!(
                    parsed == expected_json,
                    "[{host}] CHAOS ORCHESTRATOR JSON MISMATCH: got {parsed}, expected {expected_json}"
                );
                let spec = orch_launch.to_command_spec();
                ensure!(
                    spec.args.len() >= 4
                        && spec.args[0] == "--settings"
                        && spec.args[2] == "acp"
                        && spec.args[3] == "--stdio",
                    "[{host}] CHAOS ORCHESTRATOR CLI ORDERING VIOLATION: {:?}",
                    spec.args
                );
            }
            world.hit("chaos.bots.agent_and_orchestrator_lazy_rebuild");
        }
    }

    Ok(())
}

fn ensure_chaos_channel_account(world: &mut SimWorld, host: &str) -> Result<Option<String>> {
    let list_val = match client_rpc_for_host(world, host, "channel.account.list", json!({})) {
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
    let created = match client_rpc_for_host(
        world,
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

/// Authenticated ephemeral WebUI session paired against a simulated host for chaos
/// mobile-payload, ReadCache, and offline-outbox probes.
struct WebProbeSession {
    host: String,
    session_id: String,
    session_token: String,
}

impl WebProbeSession {
    fn pair(world: &mut SimWorld, host: String, label: &str) -> Result<Option<Self>> {
        match world.web_pair_via_desktop(&host, label) {
            Ok((session_id, session_token)) => Ok(Some(Self {
                host,
                session_id,
                session_token,
            })),
            Err(err) if is_transient_chaos_err(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn host(&self) -> &str {
        &self.host
    }

    fn rpc(&self, world: &mut SimWorld, method: &str, params: Value) -> Result<Value> {
        world.web_rpc(&self.host, &self.session_token, method, params)
    }

    fn rpc_optional(
        &self,
        world: &mut SimWorld,
        method: &str,
        params: Value,
    ) -> Result<Option<Value>> {
        match self.rpc(world, method, params) {
            Ok(v) => Ok(Some(v)),
            Err(err) if is_transient_chaos_err(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn revoke(self, world: &mut SimWorld) {
        let _ = client_rpc_for_host(
            world,
            &self.host,
            "web.session.revoke",
            json!({ "id": self.session_id }),
        );
    }

    fn run_chat_cache_sync_and_outbox(
        &self,
        world: &mut SimWorld,
        thread_pick: usize,
        delta_count: u8,
        offline_count: u8,
        inject_remote_gap: bool,
        tag: u32,
    ) -> Result<()> {
        let host = self.host.as_str();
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

        // Phase 1: Unified `WebSyncEngine` Zero-Duplicate-Bandwidth Incremental ReadCache Sync
        // over real cross-host `turmoil` TCP HTTP (`POST /api/rpc`).
        let list_params = json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD });
        let Some(mut init_resp) =
            self.rpc_optional(world, "chat.messages.list", list_params.clone())?
        else {
            return Ok(());
        };
        let mut initial_msgs: Vec<ChatMessage> =
            serde_json::from_value(init_resp["messages"].clone())?;
        assert_wire_chat_messages_no_dups(
            &initial_msgs,
            &format!("web_cache_init {host}/{thread_id} tag={tag}"),
        )?;

        if initial_msgs.is_empty() {
            if self
                .rpc_optional(
                    world,
                    "chat.send",
                    json!({
                        "thread_id": thread_id,
                        "client_request_key": format!("chaos-cache-seed-{tag}"),
                        "text": format!("Chaos cache seed {tag}"),
                        "trigger_turn": false,
                    }),
                )?
                .is_none()
            {
                return Ok(());
            }
            let Some(seeded_resp) =
                self.rpc_optional(world, "chat.messages.list", list_params.clone())?
            else {
                return Ok(());
            };
            init_resp = seeded_resp;
            initial_msgs = serde_json::from_value(init_resp["messages"].clone())?;
            assert_wire_chat_messages_no_dups(
                &initial_msgs,
                &format!("web_cache_seed_init {host}/{thread_id} tag={tag}"),
            )?;
            if initial_msgs.is_empty() {
                return Ok(());
            }
        }

        if initial_msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming)
        {
            return Ok(());
        }

        let mut engine = WebSyncEngine::new();
        engine.reset_for_session(Some(self.session_id.clone()));
        engine.update_server_snapshot(snap);
        ensure!(
            engine.record_online_read(
                "chat.messages.list",
                &list_params,
                &init_resp,
                world.now_ms()
            ),
            "CHAOS WEB SYNC: record_online_read failed for initial full page on {host}/{thread_id}"
        );
        let persisted_blob = engine
            .export_cache_json()
            .expect("WebSyncEngine ReadCache must export JSON after caching thread");
        let mut engine = WebSyncEngine::new();
        engine.reset_for_session(Some(self.session_id.clone()));
        ensure!(
            engine.import_cache_json(&persisted_blob),
            "CHAOS WEB SYNC: import_cache_json failed on {host}/{thread_id}"
        );
        let reloaded_val = engine
            .cached_read("chat.messages.list", &list_params, world.now_ms())
            .expect("reloaded WebSyncEngine ReadCache missed cached thread");
        let reloaded_msgs: Vec<ChatMessage> =
            serde_json::from_value(reloaded_val["messages"].clone())?;
        ensure!(
            reloaded_msgs == initial_msgs,
            "CHAOS WEB SYNC: reloaded ReadCache diverged from initial full page on {host}/{thread_id}"
        );

        let cached_max_seq_0 = reloaded_msgs.last().map(|m| m.sequence).unwrap_or(0);
        let pre_sync_ids: BTreeSet<String> = reloaded_msgs.into_iter().map(|m| m.id).collect();

        // Append `k` (1..=3) new messages over real cross-host `turmoil` TCP HTTP.
        let k = delta_count.clamp(1, 3);
        for i in 0..k {
            if self
                .rpc_optional(
                    world,
                    "chat.send",
                    json!({
                        "thread_id": thread_id,
                        "client_request_key": format!("chaos-cache-inc-{tag}-{i}"),
                        "text": format!("Chaos incremental msg {tag}-{i}"),
                        "trigger_turn": false,
                    }),
                )?
                .is_none()
            {
                return Ok(());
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
            "CHAOS WEB SYNC: server_last_seq did not advance by at least {k} on {host}/{thread_id}"
        );

        let seq_delta = server_last_seq_1.saturating_sub(cached_max_seq_0);
        if seq_delta <= MAX_MESSAGES_PER_THREAD as u64 {
            let inc_params = json!({
                "thread_id": thread_id,
                "after_sequence": cached_max_seq_0,
                "limit": MAX_MESSAGES_PER_THREAD,
            });
            let Some(inc_resp) =
                self.rpc_optional(world, "chat.messages.list", inc_params.clone())?
            else {
                return Ok(());
            };
            let fetched: Vec<ChatMessage> = serde_json::from_value(inc_resp["messages"].clone())?;
            assert_wire_chat_messages_no_dups(
                &fetched,
                &format!("web_cache_inc {host}/{thread_id} tag={tag}"),
            )?;

            // Zero-Duplicate-Bandwidth Assertions: 0 already-cached messages re-transmitted.
            ensure!(
                fetched.len() == seq_delta as usize && fetched.len() >= k as usize,
                "CHAOS WEB SYNC: incremental fetch returned {} msgs, expected exact delta {seq_delta} on {host}/{thread_id}",
                fetched.len()
            );
            for (idx, msg) in fetched.iter().enumerate() {
                let expected_seq = cached_max_seq_0 + 1 + idx as u64;
                ensure!(
                    msg.sequence > cached_max_seq_0 && msg.sequence == expected_seq,
                    "CHAOS WEB SYNC: incremental page out-of-order at idx={idx}: expected seq {expected_seq}, got {}",
                    msg.sequence
                );
                ensure!(
                    !pre_sync_ids.contains(&msg.id),
                    "CHAOS WEB SYNC: zero-duplicate-bandwidth violation! already-cached msg '{}' was re-transmitted",
                    msg.id
                );
            }

            ensure!(
                engine.record_online_read(
                    "chat.messages.list",
                    &inc_params,
                    &inc_resp,
                    world.now_ms()
                ),
                "CHAOS WEB SYNC: record_online_read failed for incremental tail page"
            );

            let Some(web_auth_resp_1) =
                self.rpc_optional(world, "chat.messages.list", list_params.clone())?
            else {
                return Ok(());
            };
            let web_tail_1: Vec<ChatMessage> =
                serde_json::from_value(web_auth_resp_1["messages"].clone())?;
            assert_wire_chat_messages_no_dups(
                &web_tail_1,
                &format!("web_cache_auth1 {host}/{thread_id} tag={tag}"),
            )?;
            // [B-ORACLE] Read authoritative Server DB tail directly to verify ReadCache content completeness.
            let Some(srv_db_1) = world.server(host) else {
                return Ok(());
            };
            let Ok(db_resp_1) = srv_db_1.call("chat.messages.list", list_params.clone()) else {
                return Ok(());
            };
            let db_tail_1: Vec<ChatMessage> =
                serde_json::from_value(db_resp_1["messages"].clone())?;
            let cached_after_inc = engine
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .expect("WebSyncEngine ReadCache missing after incremental merge");
            let cached_tail_1: Vec<ChatMessage> =
                serde_json::from_value(cached_after_inc["messages"].clone())?;
            // Only assert exact parity if no concurrent background ACP message landed between the two reads.
            if db_tail_1.last().map(|m| m.sequence) == cached_tail_1.last().map(|m| m.sequence) {
                oracle_bots::assert_chat_messages_content_complete(
                    &db_tail_1,
                    &cached_tail_1,
                    &format!("chaos web inc cache vs DB {host}/{thread_id} tag={tag}"),
                )?;
            }
            world.hit("chaos.web.chat_cache_zero_dup_sync");
        }

        // Phase 2: Offline Multi-Send + Reload + Contiguous & Gap-Recovery Outbox Flush via REAL
        // `WebSyncEngine` over real cross-host `turmoil` TCP HTTP (`POST /api/rpc`).
        // Exercise both transition orders (`[gap, contiguous]` vs `[contiguous, gap]`) on the same
        // persisted `WebSyncEngine` and thread so sequential reload + flush composition is verified.
        let m = offline_count.clamp(2, 3);
        for (phase_idx, with_remote_gap) in [inject_remote_gap, !inject_remote_gap]
            .into_iter()
            .enumerate()
        {
            let pre_offline_max_seq = engine
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .and_then(|v| {
                    serde_json::from_value::<Vec<ChatMessage>>(v["messages"].clone()).ok()
                })
                .and_then(|msgs| msgs.last().map(|m| m.sequence))
                .unwrap_or(0);
            let offline_now = world.now_ms();
            let key_prefix = format!("chaos-offline-fifo-{tag}-p{phase_idx}-");
            let mut offline_keys = Vec::with_capacity(m as usize);
            for i in 0..m {
                let key = format!("{key_prefix}{i}");
                let _ = engine
                    .try_enqueue_offline(
                        "chat.send",
                        &json!({
                            "thread_id": thread_id,
                            "client_request_key": key,
                            "text": format!("Chaos offline multi msg {tag}-p{phase_idx}-{i}"),
                            "trigger_turn": false,
                        }),
                        offline_now + u64::from(i),
                    )
                    .expect("chat.send must queue offline")?;
                offline_keys.push(key);
            }
            // Simulate a transient offline send failure on head item before browser reload.
            let head = engine
                .next_ready_replay(offline_now)
                .expect("head offline item must be ready");
            let _ = engine.record_replay_err(&head.mutation_id, "offline", true, offline_now);
            ensure!(
                engine.sync_items().len() == m as usize,
                "CHAOS WEB SYNC: sync_items() count mismatch before reload"
            );

            // Persist & reload both outbox and ReadCache (browser reload while offline).
            let outbox_blob = engine
                .export_outbox_json()
                .expect("WebSyncEngine outbox JSON missing");
            let cache_blob = engine
                .export_cache_json()
                .expect("WebSyncEngine ReadCache JSON missing");
            engine = WebSyncEngine::new();
            engine.reset_for_session(Some(self.session_id.clone()));
            ensure!(engine.import_outbox_json(&outbox_blob));
            ensure!(engine.import_cache_json(&cache_blob));
            ensure!(
                engine.pending_count() == m as usize,
                "CHAOS WEB SYNC: reloaded outbox lost items (expected {m}, got {})",
                engine.pending_count()
            );

            if with_remote_gap
                && self
                    .rpc_optional(
                        world,
                        "chat.send",
                        json!({
                            "thread_id": thread_id,
                            "client_request_key": format!("chaos-offline-remote-gap-{tag}-p{phase_idx}"),
                            "text": format!("Chaos remote offline gap msg {tag}-p{phase_idx}"),
                            "trigger_turn": false,
                        }),
                    )?
                    .is_none()
            {
                return Ok(());
            }

            let rec_now = world.now_ms().saturating_add(100);
            engine.on_reconnect(rec_now);
            let mut flushed_count = 0usize;
            while let Some(replay) = engine.next_ready_replay(rec_now) {
                let Some(send_resp) =
                    self.rpc_optional(world, replay.method, replay.params.clone())?
                else {
                    return Ok(());
                };
                let outcome = engine.record_replay_ok(&replay.mutation_id, &send_resp, rec_now);
                ensure!(
                    matches!(outcome, ReplayOutcome::Applied { .. }),
                    "CHAOS WEB SYNC: record_replay_ok unexpected outcome {outcome:?}"
                );
                flushed_count += 1;
            }
            ensure!(
                engine.pending_count() == 0 && flushed_count == m as usize,
                "CHAOS WEB SYNC: outbox did not flush all {m} items cleanly (flushed={flushed_count}, remaining={})",
                engine.pending_count()
            );

            if with_remote_gap {
                let gap_params = json!({
                    "thread_id": thread_id,
                    "after_sequence": pre_offline_max_seq,
                    "limit": MAX_MESSAGES_PER_THREAD,
                });
                let Some(gap_resp) =
                    self.rpc_optional(world, "chat.messages.list", gap_params.clone())?
                else {
                    return Ok(());
                };
                let gap_fetched: Vec<ChatMessage> =
                    serde_json::from_value(gap_resp["messages"].clone())?;
                assert_wire_chat_messages_no_dups(
                    &gap_fetched,
                    &format!("web_cache_gap {host}/{thread_id} tag={tag} p{phase_idx}"),
                )?;
                let expected_gap_len = 1usize + m as usize;
                ensure!(
                    gap_fetched.len() >= expected_gap_len,
                    "CHAOS WEB SYNC: gap incremental fetch expected at least {expected_gap_len} msgs (1 remote + {m} outbox), got {}",
                    gap_fetched.len()
                );
                ensure!(
                    engine.record_online_read(
                        "chat.messages.list",
                        &gap_params,
                        &gap_resp,
                        world.now_ms()
                    ),
                    "CHAOS WEB SYNC: record_online_read failed for gap recovery"
                );
            }

            let Some(web_auth_resp_2) =
                self.rpc_optional(world, "chat.messages.list", list_params.clone())?
            else {
                return Ok(());
            };
            let web_tail_2: Vec<ChatMessage> =
                serde_json::from_value(web_auth_resp_2["messages"].clone())?;
            assert_wire_chat_messages_no_dups(
                &web_tail_2,
                &format!("web_cache_auth2 {host}/{thread_id} tag={tag} p{phase_idx}"),
            )?;
            // [B-ORACLE] Read authoritative Server DB tail directly to verify ReadCache content completeness.
            let Some(srv_db_2) = world.server(host) else {
                return Ok(());
            };
            let Ok(db_resp_2) = srv_db_2.call("chat.messages.list", list_params.clone()) else {
                return Ok(());
            };
            let db_tail_2: Vec<ChatMessage> =
                serde_json::from_value(db_resp_2["messages"].clone())?;
            let cached_final = engine
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .expect("WebSyncEngine ReadCache missing final cached thread");
            let cached_tail_2: Vec<ChatMessage> =
                serde_json::from_value(cached_final["messages"].clone())?;
            if db_tail_2.last().map(|m| m.sequence) == cached_tail_2.last().map(|m| m.sequence) {
                oracle_bots::assert_chat_messages_content_complete(
                    &db_tail_2,
                    &cached_tail_2,
                    &format!(
                        "chaos web final cache vs DB {host}/{thread_id} tag={tag} p{phase_idx}"
                    ),
                )?;
            }
            let flushed_keys: Vec<&str> = db_tail_2
                .iter()
                .filter_map(|m| m.client_request_key.as_deref())
                .filter(|k| k.starts_with(&key_prefix))
                .collect();
            ensure!(
                flushed_keys == offline_keys.iter().map(String::as_str).collect::<Vec<_>>(),
                "CHAOS WEB SYNC: FIFO order/uniqueness mismatch on {host}/{thread_id}: expected {offline_keys:?}, got {flushed_keys:?}"
            );

            world.hit("chaos.web.offline_outbox_fifo_parity");
            if with_remote_gap {
                world.hit("chaos.web.offline_outbox_gap_recovery");
            } else {
                world.hit("chaos.web.offline_outbox_contiguous_flush");
            }
        }
        Ok(())
    }
}
