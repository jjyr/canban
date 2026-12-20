//! Named DST scenario: `acp_persistent_pump`.
//!
//! Verifies the persistent per-session ACP event pump over real `AcpStdioClient` +
//! `tokio::io::duplex` + `AppServer` + `SimClock` (zero wall-clock sleeps):
//! 1. Unsolicited post-`end_turn` `tool_call` + `agent_message_chunk` while idle lazily creates
//!    and streams an async `Bot` message, defers settlement while a tool call is still `running`,
//!    and settles cleanly to `Completed` + `AcpSessionState::Idle` via `SimClock` advance +
//!    `AppServer::tick()` once completed.
//! 2. Unsolicited post-`end_turn` `PermissionRequest` while idle creates an open `PendingAction`
//!    and `ActionCard` (`AcpSessionState::WaitingPermission`), never prematurely finalizes while
//!    open, resolves cleanly via `action.resolve`, appends post-approval updates to the same
//!    async message, and settles to `Completed` + `Idle`.
//! 3. Follow-up user `session/prompt` arriving while an async wakeup message is still streaming
//!    flushes all buffered idle updates into the async message, finalizes it cleanly BEFORE the
//!    new turn, preserves 100% of async report text, and maintains zero cross-bleed on warm reuse.
//! 4. High-volume unsolicited burst (`600` frames > `EVENT_CHANNEL_CAPACITY = 512`) while idle is
//!    continuously drained with zero backpressure deadlock on `AcpStdioClient::run_reader`, and
//!    a subsequent `session/prompt` succeeds cleanly on the same warm session.
//! 5. Idle `AcpEvent::Closed` (EOF) finalizes any open async message as `Completed`, evicts the
//!    dead warm session cleanly, and the next user prompt spawns a fresh ACP connection.
//! 6. Idle `available_commands_update`, empty `agent_message_chunk`, empty `agent_thought_chunk`,
//!    and metadata-only updates refresh command caches without creating any ghost assistant message.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bot_connector::InboundEvent;
use canban_bots::{
    AcpSessionRecord, AcpSessionState, ChannelPlatform, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, PendingAction, PendingActionStatus,
};
use canban_types::unqualified_entity_id;
use serde_json::{Value, json};

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn, SimAcpUnsolicitedAction},
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const REMOTE_HOST: &str = "remote-a";

pub const ACP_PERSISTENT_PUMP_REQUIRED_COVERAGE: &[&str] = &[
    "acp_pump.idle_async_wakeup_and_settle_verified",
    "acp_pump.idle_permission_request_verified",
    "acp_pump.followup_prompt_flush_no_crossbleed_verified",
    "acp_pump.idle_burst_no_backpressure_deadlock_verified",
    "acp_pump.idle_closed_evict_and_respawn_verified",
    "acp_pump.idle_commands_and_empty_noop_verified",
    "acp_pump.idle_swarm_updates_zero_ghost_message_verified",
    "acp_pump.swarm_coordinator_self_session_final_reply_verified",
    "acp_pump.swarm_channel_async_final_reply_delivered_verified",
    "oracle.zero_coordinator_hijack_checked",
    "oracle.acp_wire_reply_completeness_checked",
    "oracle.channel_reply_completeness_checked",
    "oracle.bots_invariants_checked",
    "oracle.quiescent_invariants_checked",
];

fn remote_call(world: &mut SimWorld, method: &str, mut params: Value) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert_with(|| Value::String(REMOTE_HOST.to_owned()));
    }
    world.client_call(method, params, None)
}

fn wait_remote_connected(world: &mut SimWorld) -> Result<()> {
    world.wait_until(15_000, |w| {
        Ok(w.client_host_summaries()
            .iter()
            .any(|s| s.id == REMOTE_HOST && s.is_connected()))
    })
}

fn list_thread_messages(world: &SimWorld, thread_id: &str) -> Result<Vec<ChatMessage>> {
    let raw_tid = unqualified_entity_id(thread_id);
    let val = world
        .server(REMOTE_HOST)
        .context("remote host missing")?
        .call(
            "chat.messages.list",
            json!({ "thread_id": raw_tid, "limit": 200 }),
        )?;
    Ok(serde_json::from_value(val["messages"].clone())?)
}

fn combined_text(msg: &ChatMessage) -> String {
    let mut out = String::new();
    for part in &msg.parts {
        if let ChatContentPart::Text { text } = part {
            out.push_str(text);
        }
    }
    out
}

fn latest_acp_session_state(world: &SimWorld, raw_thread_id: &str) -> Option<AcpSessionState> {
    let srv = world.server(REMOTE_HOST)?;
    let snap = srv.snapshot().ok()?;
    snap.acp_sessions
        .iter()
        .filter(|s| s.thread_id == raw_thread_id)
        .max_by_key(|s| (s.updated_at, s.generation))
        .map(|s| s.state)
}

fn open_permission_actions(world: &SimWorld) -> Result<Vec<PendingAction>> {
    let val = world
        .server(REMOTE_HOST)
        .context("remote host missing")?
        .call("action.list", json!({ "status": "open", "limit": 100 }))?;
    let all: Vec<PendingAction> = serde_json::from_value(val["actions"].clone())?;
    Ok(all.into_iter().filter(|a| a.kind == "permission").collect())
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "acp_persistent_pump");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;

        // Create an `agy` Bot so every warm session runs through real `AcpStdioClient`.
        let bot_val = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Pump Coordinator",
                "acp_agent": "agy",
                "permission_preset": "strict",
                "role_instruction": "Coordinate async background tasks cleanly.",
            }),
        )?;
        let bot_id = bot_val["bot"]["id"]
            .as_str()
            .context("bot.create missing bot.id")?
            .to_owned();
        let raw_bot_id = unqualified_entity_id(&bot_id).to_owned();
        let thread_id = bot_val["thread"]["id"]
            .as_str()
            .context("bot.create missing thread.id")?
            .to_owned();
        let raw_thread_id = unqualified_entity_id(&thread_id).to_owned();

        let acp = world.servers[REMOTE_HOST].acp.clone();

        // ---------------------------------------------------------------------
        // Turn 1: establish warm idle ACP session with an active agy swarm anchor.
        // ---------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-pump-swarm-title",
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": {
                        "action": "title",
                        "title": "Async Pump Swarm"
                    }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-pump-swarm-add",
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": {
                        "action": "add",
                        "name": "worker-1",
                        "brief": "Run background audit"
                    },
                    "rawOutput": {
                        "conversation_id": "worker-conv-pump-1",
                        "seq": 1
                    }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Swarm workers spawned; waiting asynchronously." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let send1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("pump-turn-1-{seed}"),
                "text": "Start background swarm and wait for workers",
            }),
        )?;
        let aid1 = unqualified_entity_id(
            send1["assistant_message_id"]
                .as_str()
                .context("turn 1 missing assistant_message_id")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == aid1 && m.status == ChatMessageStatus::Completed
            }))
        })?;
        let provider_sid_1 = acp
            .latest_live_session_id()
            .context("expected warm live session id after turn 1")?;
        let conn_count_1 = acp.state().lock().unwrap().connections;
        ensure!(
            world
                .server(REMOTE_HOST)
                .unwrap()
                .has_live_acp_session(&raw_thread_id),
            "expected warm live ACP session after turn 1"
        );
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 0 (Red-Team regression): Idle agy swarm updates on an existing active
        // SwarmGroup anchored on Turn 1 must update the existing SwarmGroup & Turn 1
        // SwarmAnchor with ZERO ghost empty assistant message (including folded
        // tool_call_update omitting `title`).
        // ---------------------------------------------------------------------
        let msg_count_before_swarm_idle = list_thread_messages(world, &thread_id)?.len();
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-idle-swarm-post",
                "title": "post_message",
                "status": "completed",
                "rawInput": { "text": "@worker-1 Idle board ping" },
                "rawOutput": { "seq": 2 }
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-idle-swarm-wait",
                "title": "swarm_wait",
                "status": "running",
                "rawInput": { "since": 2 }
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-idle-swarm-wait",
                "status": "completed"
            })),
        )?;
        world.advance(Duration::from_millis(2_500))?;
        let msgs_after_swarm_idle = list_thread_messages(world, &thread_id)?;
        ensure!(
            msgs_after_swarm_idle.len() == msg_count_before_swarm_idle,
            "idle swarm updates on active swarm must NOT create ghost assistant messages (before={msg_count_before_swarm_idle}, after={}): {msgs_after_swarm_idle:?}",
            msgs_after_swarm_idle.len()
        );
        let swarms_val = remote_call(world, "swarm.list", json!({ "thread_id": thread_id }))?;
        let swarms_arr = swarms_val["swarms"]
            .as_array()
            .context("swarm.list missing swarms array")?;
        ensure!(
            swarms_arr.len() == 1 && swarms_arr[0]["board_head_seq"].as_u64().unwrap_or(0) >= 2,
            "expected idle swarm post_message to advance existing SwarmGroup board_head_seq >= 2: {swarms_val}"
        );
        let swarm_id_1 = swarms_arr[0]["id"]
            .as_str()
            .context("swarm.list missing swarm id")?
            .to_owned();
        world.hit("acp_pump.idle_swarm_updates_zero_ghost_message_verified");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 0b (Regression: real `agy` swarm coordinator self-session ID):
        // In real `agy`, `members.json["coordinator"]["conversation_id"]` equals the parent
        // coordinator's own `provider_session_id` (`provider_sid_1`). After sidecar polling
        // inserts `coordinator` into `agent_runs` with `provider_session_id == provider_sid_1`:
        // 1. Coordinator's idle `agent_message_chunk` (while swarm is active) MUST NOT be
        //    swallowed into `agent_run_items` as a child `AgentRunStep`.
        // 2. After all workers finish and `SwarmGroup` reaches terminal status, trailing idle
        //    swarm tool calls (`swarm(kill)` / `read_board`) MUST NOT create empty ghost messages.
        // 3. Coordinator's post-swarm final reply (`agent_thought_chunk` + `agent_message_chunk`)
        //    MUST materialize as a real completed Bot message with 100% of text preserved.
        // ---------------------------------------------------------------------
        let swarm_source = world
            .swarm_source(REMOTE_HOST)
            .context("remote-a SimSwarmSource missing")?;
        swarm_source.set_agy_raw_files(
            &provider_sid_1,
            Some(
                json!({
                    "version": 1,
                    "backend": "local",
                    "swarm_id": provider_sid_1,
                    "created_at": "2026-12-20T00:00:00Z"
                })
                .to_string(),
            ),
            Some(
                json!({
                    "title": "Async Pump Swarm",
                    "members": {
                        "coordinator": {
                            "conversation_id": provider_sid_1,
                            "role": "coordinator",
                            "desired_state": "RUNNING",
                            "phase": "RUNNING",
                            "wake_mode": "working",
                            "killed": false
                        },
                        "worker-1": {
                            "conversation_id": "worker-conv-pump-1",
                            "role": "worker",
                            "desired_state": "RUNNING",
                            "phase": "RUNNING",
                            "wake_mode": "working",
                            "killed": false
                        }
                    }
                })
                .to_string(),
            ),
            Some(
                json!({"seq":1,"agent":"coordinator","text":"@worker-1 Run background audit","kind":"brief"})
                    .to_string(),
            ),
            None,
        );
        // Poll sidecar via `swarm.get` so `coordinator` is persisted into `agent_runs` with
        // `provider_session_id == Some(provider_sid_1)`.
        let swarm_get_active = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_id, "swarm_id": swarm_id_1 }),
        )?;
        ensure!(
            swarm_get_active["roster"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|r| {
                    r["roster_name"].as_str() == Some("coordinator")
                        && r["provider_session_id"].as_str() == Some(provider_sid_1.as_str())
                })),
            "expected coordinator run with provider_session_id == provider_sid_1 in roster: {swarm_get_active}"
        );

        // Emit an idle progress reply from the coordinator while the swarm is still active.
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Worker-1 reported back; wrapping up swarm." }
            })),
        )?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.sender_kind == ChatSenderKind::Bot
                    && combined_text(m).contains("Worker-1 reported back; wrapping up swarm.")
            }))
        })?;
        world.advance(Duration::from_millis(2_500))?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Worker-1 reported back; wrapping up swarm.")
            }))
        })?;

        // Transition all swarm workers to terminal (`COMPLETED`/`KILLED`) and poll so `SwarmGroup`
        // reaches terminal status before trailing swarm cleanup tool calls + final reply arrive.
        swarm_source.set_agy_raw_members(
            &provider_sid_1,
            json!({
                "title": "Async Pump Swarm",
                "members": {
                    "coordinator": {
                        "conversation_id": provider_sid_1,
                        "role": "coordinator",
                        "desired_state": "RUNNING",
                        "phase": "RUNNING",
                        "wake_mode": "working",
                        "killed": false
                    },
                    "worker-1": {
                        "conversation_id": "worker-conv-pump-1",
                        "role": "worker",
                        "desired_state": "KILLED",
                        "phase": "COMPLETED",
                        "wake_mode": "mentions",
                        "killed": true
                    }
                }
            })
            .to_string(),
        );
        let _ = remote_call(
            world,
            "swarm.get",
            json!({ "thread_id": thread_id, "swarm_id": swarm_id_1 }),
        )?;
        let msg_count_before_terminal_swarm_tool = list_thread_messages(world, &thread_id)?.len();
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-idle-swarm-kill-after-done",
                "title": "swarm",
                "status": "completed",
                "rawInput": { "action": "kill", "name": "worker-1" }
            })),
        )?;
        world.advance(Duration::from_millis(500))?;
        let msgs_after_terminal_swarm_tool = list_thread_messages(world, &thread_id)?;
        ensure!(
            msgs_after_terminal_swarm_tool.len() == msg_count_before_terminal_swarm_tool,
            "trailing swarm(kill) after terminal SwarmGroup must NOT create a ghost empty message (before={msg_count_before_terminal_swarm_tool}, after={})",
            msgs_after_terminal_swarm_tool.len()
        );

        // Now emit the coordinator's post-swarm final reply (thought + text).
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "Synthesizing final swarm summary." }
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Swarm finished cleanly: all audit checks passed." }
            })),
        )?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.sender_kind == ChatSenderKind::Bot
                    && combined_text(m).contains("Swarm finished cleanly: all audit checks passed.")
            }))
        })?;
        world.advance(Duration::from_millis(2_500))?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Swarm finished cleanly: all audit checks passed.")
            }))
        })?;
        let final_swarm_msg = list_thread_messages(world, &thread_id)?
            .into_iter()
            .find(|m| combined_text(m).contains("Swarm finished cleanly: all audit checks passed."))
            .context("final swarm reply message missing")?;
        ensure!(
            final_swarm_msg.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Thinking { text } if text.contains("Synthesizing final swarm summary.")
            )),
            "expected coordinator thinking preserved on final swarm reply: {:?}",
            final_swarm_msg.parts
        );
        // Verify remote client RPC (`chat.messages.list`) observes the completed final reply.
        let remote_msgs: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": thread_id, "limit": 200 }),
            )?["messages"]
                .clone(),
        )?;
        ensure!(
            remote_msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Swarm finished cleanly: all audit checks passed.")
            }),
            "remote client chat.messages.list missing completed final swarm reply"
        );
        world.hit("acp_pump.swarm_coordinator_self_session_final_reply_verified");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 1: Post-end_turn unsolicited tool_call + agent_message_chunk while idle
        //         -> async Bot message streams live, waits while tool is running, then settles
        //         deterministically via SimClock advance + AppServer::tick().
        // ---------------------------------------------------------------------
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-idle-report-1",
                "title": "run_command",
                "status": "running",
                "rawInput": { "command": "cargo test --workspace" }
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Async wakeup started: " }
            })),
        )?;

        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.sender_kind == ChatSenderKind::Bot
                    && m.status == ChatMessageStatus::Streaming
                    && combined_text(m).contains("Async wakeup started:")
            }))
        })?;
        let async_msg_1_id = {
            let msgs = list_thread_messages(world, &thread_id)?;
            let m = msgs
                .iter()
                .find(|m| {
                    m.sender_kind == ChatSenderKind::Bot && m.status == ChatMessageStatus::Streaming
                })
                .context("expected streaming async wakeup message")?;
            unqualified_entity_id(&m.id).to_owned()
        };

        // While `tc-idle-report-1` is still `running`, advancing past IDLE_ASYNC_MSG_SETTLE_MS (2s)
        // must NOT prematurely finalize the async message.
        world.advance(Duration::from_millis(2_500))?;
        let mid_check_1 = list_thread_messages(world, &thread_id)?;
        let still_streaming = mid_check_1
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == async_msg_1_id)
            .context("async_msg_1 missing")?;
        ensure!(
            still_streaming.status == ChatMessageStatus::Streaming,
            "async message with running tool_call must NOT prematurely settle at 2.5s: {:?}",
            still_streaming.status
        );

        // Complete the tool call and emit final async text chunk.
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-idle-report-1",
                "status": "completed",
                "rawOutput": { "head": 4 }
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "swarm report ready." }
            })),
        )?;

        // Wait for chunk arrival, then advance virtual SimClock > 2s so `AppServer::tick()`
        // settles the async message deterministically without any wall-clock sleep.
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == async_msg_1_id
                    && combined_text(m).contains("swarm report ready.")
            }))
        })?;
        world.advance(Duration::from_millis(2_500))?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == async_msg_1_id
                    && m.status == ChatMessageStatus::Completed
            }))
        })?;
        let settled_1 = list_thread_messages(world, &thread_id)?
            .into_iter()
            .find(|m| unqualified_entity_id(&m.id) == async_msg_1_id)
            .context("settled async_msg_1 missing")?;
        ensure!(
            combined_text(&settled_1) == "Async wakeup started: swarm report ready.",
            "unexpected async_msg_1 text: {:?}",
            combined_text(&settled_1)
        );
        ensure!(
            settled_1.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::ToolCall { id, status, .. }
                    if id == "tc-idle-report-1" && status == "completed"
            )),
            "expected completed tool_call on async_msg_1: {:?}",
            settled_1.parts
        );
        ensure!(
            latest_acp_session_state(world, &raw_thread_id) == Some(AcpSessionState::Idle),
            "expected AcpSessionState::Idle after async_msg_1 settlement"
        );
        world.hit("acp_pump.idle_async_wakeup_and_settle_verified");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 2: Unsolicited post-end_turn PermissionRequest while idle
        //         -> creates open PendingAction, does NOT settle while open, resolves cleanly,
        //         streams post-approval update onto same async message, then settles.
        // ---------------------------------------------------------------------
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::PermissionRequest {
                spec: SimAcpPermissionSpec {
                    tool_call: json!({
                        "toolCallId": "tc-idle-perm-1",
                        "title": "Deploy verified build",
                        "kind": "execute",
                        "rawInput": { "command": "deploy --prod" }
                    }),
                    ..SimAcpPermissionSpec::default()
                },
                after_response_updates: vec![
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-idle-perm-1",
                        "status": "completed",
                        "rawOutput": { "deployed": true }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Approved idle task finished." }
                    }),
                ],
            },
        )?;

        world.wait_until(5_000, |w| Ok(!open_permission_actions(w)?.is_empty()))?;
        let idle_perm = open_permission_actions(world)?
            .into_iter()
            .next()
            .context("expected open idle permission action")?;
        let idle_perm_msg_id = unqualified_entity_id(
            idle_perm
                .message_id
                .as_deref()
                .context("idle permission missing message_id")?,
        )
        .to_owned();
        ensure!(
            latest_acp_session_state(world, &raw_thread_id)
                == Some(AcpSessionState::WaitingPermission),
            "expected AcpSessionState::WaitingPermission while idle permission is open"
        );

        // Advance virtual clock by 5s (> IDLE_ASYNC_MSG_SETTLE_MS): must NOT settle while open!
        world.advance(Duration::from_millis(5_000))?;
        let still_open_perms = open_permission_actions(world)?;
        ensure!(
            still_open_perms.iter().any(|a| unqualified_entity_id(&a.id)
                == unqualified_entity_id(&idle_perm.id)
                && a.status == PendingActionStatus::Open),
            "idle permission must stay open before user resolution"
        );
        let perm_msg_before = list_thread_messages(world, &thread_id)?
            .into_iter()
            .find(|m| unqualified_entity_id(&m.id) == idle_perm_msg_id)
            .context("idle permission async message missing")?;
        ensure!(
            perm_msg_before.status == ChatMessageStatus::Streaming,
            "idle async message with open permission must stay Streaming: {:?}",
            perm_msg_before.status
        );
        oracle.check_step_invariants(world)?;

        // Approve the idle permission via `action.resolve`.
        let perm_resp_count_before = acp
            .state()
            .lock()
            .unwrap()
            .received_permission_responses
            .len();
        let _ = remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": unqualified_entity_id(&idle_perm.id),
                "resolution": { "option_id": "allow_once", "approved": true },
                "request_key": format!("resolve-idle-perm-{seed}"),
            }),
        )?;

        // Verify ACP fake received the response, emitted the post-approval update onto the SAME
        // async message, and the message settles to Completed + Idle after virtual quiet window.
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == idle_perm_msg_id
                    && combined_text(m).contains("Approved idle task finished.")
            }))
        })?;
        ensure!(
            acp.state()
                .lock()
                .unwrap()
                .received_permission_responses
                .len()
                > perm_resp_count_before,
            "expected SimAcpTransport to receive idle permission response on wire"
        );
        world.advance(Duration::from_millis(2_500))?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == idle_perm_msg_id
                    && m.status == ChatMessageStatus::Completed
            }))
        })?;
        ensure!(
            latest_acp_session_state(world, &raw_thread_id) == Some(AcpSessionState::Idle),
            "expected AcpSessionState::Idle after resolved idle permission settles"
        );
        world.hit("acp_pump.idle_permission_request_verified");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 3: Follow-up user prompt arrives while async wakeup message is still streaming
        //         -> flushes buffered idle events, finalizes async message BEFORE new turn,
        //         preserves 100% of async text, and zero cross-bleed into Turn 2!
        // ---------------------------------------------------------------------
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Async report part 1. " }
            })),
        )?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.sender_kind == ChatSenderKind::Bot
                    && m.status == ChatMessageStatus::Streaming
                    && combined_text(m).contains("Async report part 1.")
            }))
        })?;
        let async_msg_3_id = list_thread_messages(world, &thread_id)?
            .into_iter()
            .find(|m| {
                m.sender_kind == ChatSenderKind::Bot && m.status == ChatMessageStatus::Streaming
            })
            .map(|m| unqualified_entity_id(&m.id).to_owned())
            .context("expected streaming async_msg_3")?;

        // Inject a trailing idle chunk right before dispatching follow-up Turn 2.
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Async report part 2." }
            })),
        )?;
        // Advance 1 step so the trailing chunk lands in the client's wire channel ahead of prompt.
        world.advance(Duration::from_millis(50))?;
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Turn 2 reply only." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let send2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("pump-turn-2-{seed}"),
                "text": "Follow-up prompt while async message is streaming",
            }),
        )?;
        let aid2 = unqualified_entity_id(
            send2["assistant_message_id"]
                .as_str()
                .context("turn 2 missing assistant_message_id")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == aid2 && m.status == ChatMessageStatus::Completed
            }))
        })?;

        let msgs_after_turn2 = list_thread_messages(world, &thread_id)?;
        let async_3 = msgs_after_turn2
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == async_msg_3_id)
            .context("async_msg_3 missing after turn 2")?;
        let turn_2_msg = msgs_after_turn2
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == aid2)
            .context("turn 2 assistant message missing")?;
        ensure!(
            async_3.status == ChatMessageStatus::Completed,
            "async_msg_3 must be finalized to Completed before turn 2: {:?}",
            async_3.status
        );
        ensure!(
            combined_text(async_3) == "Async report part 1. Async report part 2.",
            "async_msg_3 lost idle text on follow-up flush: {:?}",
            combined_text(async_3)
        );
        ensure!(
            combined_text(turn_2_msg) == "Turn 2 reply only.",
            "cross-bleed detected into turn 2 assistant message: {:?}",
            combined_text(turn_2_msg)
        );
        ensure!(
            async_3.sequence < turn_2_msg.sequence,
            "async_msg_3 (seq={}) must precede turn 2 (seq={})",
            async_3.sequence,
            turn_2_msg.sequence
        );
        ensure!(
            acp.state().lock().unwrap().connections == conn_count_1,
            "expected warm session reuse on follow-up turn 2"
        );
        world.hit("acp_pump.followup_prompt_flush_no_crossbleed_verified");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 4: High-volume unsolicited burst (600 > EVENT_CHANNEL_CAPACITY=512) while idle
        //         -> continuously drained without backpressure deadlock; next prompt succeeds!
        // ---------------------------------------------------------------------
        const BURST_COUNT: usize = 600;
        for idx in 0..BURST_COUNT {
            let text = if idx + 1 == BURST_COUNT {
                "BURST-TAIL-600".to_owned()
            } else {
                ".".to_owned()
            };
            acp.inject_unsolicited_action(
                &provider_sid_1,
                SimAcpUnsolicitedAction::SessionUpdate(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text }
                })),
            )?;
        }
        world.wait_until(10_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| combined_text(m).contains("BURST-TAIL-600")))
        })?;

        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Post-burst follow-up OK." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let send3 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("pump-turn-3-{seed}"),
                "text": "Verify warm session responsiveness after 600-frame idle burst",
            }),
        )?;
        let aid3 = unqualified_entity_id(
            send3["assistant_message_id"]
                .as_str()
                .context("turn 3 missing assistant_message_id")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == aid3 && m.status == ChatMessageStatus::Completed
            }))
        })?;
        let msgs_after_turn3 = list_thread_messages(world, &thread_id)?;
        let burst_msg = msgs_after_turn3
            .iter()
            .find(|m| combined_text(m).contains("BURST-TAIL-600"))
            .context("burst async message missing")?;
        let turn_3_msg = msgs_after_turn3
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == aid3)
            .context("turn 3 message missing")?;
        ensure!(
            burst_msg.status == ChatMessageStatus::Completed
                && combined_text(burst_msg).len() == (BURST_COUNT - 1) + "BURST-TAIL-600".len(),
            "burst async message incomplete or not finalized: status={:?}, len={}",
            burst_msg.status,
            combined_text(burst_msg).len()
        );
        ensure!(
            combined_text(turn_3_msg) == "Post-burst follow-up OK.",
            "unexpected turn 3 text after burst: {:?}",
            combined_text(turn_3_msg)
        );
        ensure!(
            acp.state().lock().unwrap().connections == conn_count_1,
            "expected warm session reuse after 600-frame idle burst"
        );
        world.hit("acp_pump.idle_burst_no_backpressure_deadlock_verified");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 5: Idle AcpEvent::Closed (EOF) -> finalizes open async message, evicts dead
        //         warm session cleanly; next user prompt spawns fresh ACP connection.
        // ---------------------------------------------------------------------
        acp.inject_unsolicited_action(
            &provider_sid_1,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Final report before EOF." }
            })),
        )?;
        world.wait_until(5_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Streaming
                    && combined_text(m).contains("Final report before EOF.")
            }))
        })?;
        let eof_async_id = list_thread_messages(world, &thread_id)?
            .into_iter()
            .find(|m| combined_text(m).contains("Final report before EOF."))
            .map(|m| unqualified_entity_id(&m.id).to_owned())
            .context("expected streaming eof async message")?;

        acp.inject_unsolicited_action(&provider_sid_1, SimAcpUnsolicitedAction::CloseStream)?;
        world.wait_until(5_000, |w| {
            Ok(!w
                .server(REMOTE_HOST)
                .unwrap()
                .has_live_acp_session(&raw_thread_id))
        })?;
        let eof_msg = list_thread_messages(world, &thread_id)?
            .into_iter()
            .find(|m| unqualified_entity_id(&m.id) == eof_async_id)
            .context("eof async message missing after close")?;
        ensure!(
            eof_msg.status == ChatMessageStatus::Failed
                && combined_text(&eof_msg) == "Final report before EOF.",
            "unexpected idle EOF must finalize open async message as Failed (never Completed): status={:?}, text={:?}",
            eof_msg.status,
            combined_text(&eof_msg)
        );
        let closed_sess: Option<(AcpSessionState, Option<String>)> = {
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            let rec: Option<&AcpSessionRecord> = snap
                .acp_sessions
                .iter()
                .filter(|s| s.thread_id == raw_thread_id)
                .max_by_key(|s| (s.updated_at, s.generation));
            rec.map(|s| (s.state, s.last_error.clone()))
        };
        ensure!(
            matches!(
                closed_sess,
                Some((AcpSessionState::Failed, Some(ref err))) if !err.trim().is_empty()
            ),
            "expected AcpSessionState::Failed with non-empty last_error after unexpected idle EOF, got {closed_sess:?}"
        );

        // Next user prompt spawns a fresh ACP connection and completes cleanly.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Fresh process respawned cleanly." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let send4 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": thread_id,
                "client_request_key": format!("pump-turn-4-{seed}"),
                "text": "Prompt after idle EOF eviction",
            }),
        )?;
        let aid4 = unqualified_entity_id(
            send4["assistant_message_id"]
                .as_str()
                .context("turn 4 missing assistant_message_id")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let msgs = list_thread_messages(w, &thread_id)?;
            Ok(msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == aid4 && m.status == ChatMessageStatus::Completed
            }))
        })?;
        let conn_count_2 = acp.state().lock().unwrap().connections;
        ensure!(
            conn_count_2 > conn_count_1,
            "expected fresh ACP connection after idle EOF eviction (before={conn_count_1}, after={conn_count_2})"
        );
        world.hit("acp_pump.idle_closed_evict_and_respawn_verified");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // Case 6: Idle available_commands_update + empty/metadata-only no-ops
        //         -> updates command cache with ZERO ghost empty assistant messages!
        // ---------------------------------------------------------------------
        let provider_sid_2 = acp
            .latest_live_session_id()
            .context("expected live session id after respawn")?;
        let msg_count_before_noop = list_thread_messages(world, &thread_id)?.len();

        acp.inject_unsolicited_action(
            &provider_sid_2,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    {
                        "name": "/async_probe",
                        "description": "Idle command update verification",
                        "kind": "command"
                    },
                    {
                        "name": "plan",
                        "description": "Create a step-by-step plan before execution",
                        "kind": "command"
                    }
                ]
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_2,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "" }
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_2,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "" }
            })),
        )?;
        acp.inject_unsolicited_action(
            &provider_sid_2,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "session_loaded",
                "timestampMs": 12345
            })),
        )?;

        world.wait_until(5_000, |w| {
            let cmds_val = w
                .server(REMOTE_HOST)
                .context("remote host missing")?
                .call("bot.commands.list", json!({ "bot_id": raw_bot_id }))?;
            let has_probe = cmds_val["commands"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|c| c["name"].as_str() == Some("async_probe"))
            });
            Ok(has_probe)
        })?;
        // Verify over remote client RPC as well.
        let remote_cmds = remote_call(world, "bot.commands.list", json!({ "bot_id": bot_id }))?;
        ensure!(
            remote_cmds["commands"].as_array().is_some_and(|arr| arr
                .iter()
                .any(|c| c["name"].as_str() == Some("async_probe"))),
            "remote bot.commands.list missing idle-updated async_probe command: {remote_cmds}"
        );
        world.advance(Duration::from_millis(3_000))?;
        let msg_count_after_noop = list_thread_messages(world, &thread_id)?.len();
        ensure!(
            msg_count_after_noop == msg_count_before_noop,
            "idle commands/empty/metadata updates must NOT create ghost messages (before={msg_count_before_noop}, after={msg_count_after_noop})"
        );
        world.hit("acp_pump.idle_commands_and_empty_noop_verified");

        // ---------------------------------------------------------------------
        // Case 7 (Regression: External channel post-swarm final async reply):
        // When a Telegram channel thread runs an `agy` swarm and Turn 1 ends before
        // workers finish, the coordinator's post-swarm final async reply MUST settle
        // to Completed AND be delivered outbound to the Telegram channel.
        // ---------------------------------------------------------------------
        let channel = world
            .channel_transport(REMOTE_HOST)
            .context("remote-a SimChannelTransport missing")?;
        let created_acc = remote_call(
            world,
            "channel.account.create",
            json!({
                "platform": "telegram",
                "name": "Swarm Pump Telegram",
                "token": "7999999:AAH-sim-swarm-pump-token",
                "default_bot_id": raw_bot_id,
                "policy": {
                    "dm_policy": "pairing",
                    "dm_scope": "per_peer",
                    "group_policy": "open",
                    "group_sender_policy": "everyone_untrusted",
                    "group_trigger": "always",
                    "owner_user_ids": ["owner-swarm"],
                    "allowlisted_user_ids": [],
                    "ambient_buffer_limit": 20,
                    "max_bot_hops": 2,
                },
            }),
        )?;
        let account_id = unqualified_entity_id(
            created_acc["account"]["id"]
                .as_str()
                .context("channel.account.create missing account.id")?,
        )
        .to_owned();

        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-ch-swarm-title",
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": { "action": "title", "title": "Channel Swarm" }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-ch-swarm-add",
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": { "action": "add", "name": "worker-ch", "brief": "Audit channel" },
                    "rawOutput": { "conversation_id": "worker-conv-ch", "seq": 1 }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Channel swarm started." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let now_ch_ms = world.server(REMOTE_HOST).unwrap().now_ms();
        channel.push_inbound(InboundEvent {
            update_id: 701,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "dm-owner-swarm".to_owned(),
            topic_id: None,
            chat_title: None,
            is_group: false,
            message_id: "tg-swarm-701".to_owned(),
            sender_user_id: "owner-swarm".to_owned(),
            sender_username: Some("owner".to_owned()),
            sender_display_name: "Owner".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: true,
            reply_to_bot: false,
            text: "/swarm run channel audit".to_owned(),
            received_at_ms: now_ch_ms,
        });
        world.server(REMOTE_HOST).unwrap().poll_channels_once()?;
        world.wait_until(10_000, |_w| {
            Ok(channel
                .recorded_for(&account_id)
                .iter()
                .any(|op| op.text.contains("Channel swarm started.")))
        })?;
        let ch_provider_sid = acp
            .latest_live_session_id()
            .context("expected live provider session for channel swarm")?;
        swarm_source.set_agy_raw_files(
            &ch_provider_sid,
            Some(
                json!({
                    "version": 1,
                    "backend": "local",
                    "swarm_id": ch_provider_sid,
                    "created_at": "2026-12-20T00:01:00Z"
                })
                .to_string(),
            ),
            Some(
                json!({
                    "title": "Channel Swarm",
                    "members": {
                        "coordinator": {
                            "conversation_id": ch_provider_sid,
                            "role": "coordinator",
                            "desired_state": "RUNNING",
                            "phase": "RUNNING",
                            "wake_mode": "working",
                            "killed": false
                        },
                        "worker-ch": {
                            "conversation_id": "worker-conv-ch",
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
                json!({"seq":1,"agent":"coordinator","text":"@worker-ch Audit channel","kind":"brief"})
                    .to_string(),
            ),
            None,
        );
        let ch_thread_id = format!("thread:channel:{account_id}:{raw_bot_id}:dm-owner-swarm");
        let _ = world
            .server(REMOTE_HOST)
            .unwrap()
            .poll_swarm_observations(&ch_thread_id)?;

        // Coordinator emits the post-swarm final reply asynchronously while idle.
        acp.inject_unsolicited_action(
            &ch_provider_sid,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Channel swarm final report: zero issues." }
            })),
        )?;
        world.advance(Duration::from_millis(2_500))?;
        world.wait_until(5_000, |w| {
            let _ = w;
            Ok(channel
                .recorded_for(&account_id)
                .iter()
                .any(|op| op.text.contains("Channel swarm final report: zero issues.")))
        })?;
        world.hit("acp_pump.swarm_channel_async_final_reply_delivered_verified");

        oracle.check_step_invariants(world)?;
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
