//! Named DST scenario: `acp_lifecycle_recovery`.
//!
//! Exercises wire-level [`SimAcpTransport`] over `tokio::io::duplex` driving real
//! `canban_acp::AcpStdioClient` + `AppServer` ACP runtime:
//! 1. Partial-byte chunk framing (`acp.partial_chunks`) + structured `tool_call` / `tool_call_update`
//!    and `agent_message_chunk` streaming into `ChatMessage.parts`.
//! 2. Racing `session/cancel` (`acp.cancel_race`) via `chat.cancel`.
//! 3. Mid-stream EOF crash (`acp.mid_stream_eof`) + abrupt server crash/bounce with
//!    `reconcile_startup_state` + `session/load` continuity recovery on the next turn.
//! 4. `New Context` (`chat.new_context`) forcing a fresh `session/new` with `BotMemory` injection
//!    verified in `AcpLaunchConfig.system_prompt_append`.
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{
    AcpSessionState, CHIEF_BOT_ID, CHIEF_THREAD_ID, ChatContentPart, ChatMessage, ChatMessageStatus,
};
use canban_types::FailpointAction;
use serde_json::json;

use crate::{
    acp_fake::{
        FP_ACP_CANCEL_RACE, FP_ACP_MID_STREAM_EOF, FP_ACP_PARTIAL_CHUNKS, SimAcpScriptedTurn,
    },
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "acp_lifecycle_recovery");
    cfg.remote_hosts = vec![];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let acp = world
            .acp("local-server")
            .context("local-server SimAcpTransport missing")?;

        // 1. Partial-chunk wire framing (`acp.partial_chunks`) + tool call & text streaming.
        world.failpoints("local-server").arm(
            FP_ACP_PARTIAL_CHUNKS,
            FailpointAction::FailAlways("split wire frames into 11-byte chunks".into()),
        );
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-build-1",
                    "title": "cargo check",
                    "kind": "execute",
                    "status": "running",
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-build-1",
                    "status": "completed",
                    "output": "Finished dev profile cleanly",
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Build checks passed over chunked duplex." }
                }),
            ],
            partial_chunk_bytes: Some(9),
            ..SimAcpScriptedTurn::default()
        });

        let send1 = world.client_call(
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-1-{seed}"),
                "text": "Run workspace checks",
            }),
            None,
        )?;
        let aid1 = send1["assistant_message_id"]
            .as_str()
            .context("chat.send must return assistant_message_id")?
            .to_owned();

        // Idempotent retry with the same client_request_key must not create a duplicate turn.
        let send1_dup = world.client_call(
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-1-{seed}"),
                "text": "Run workspace checks",
            }),
            None,
        )?;
        ensure!(
            send1_dup["idempotent"].as_bool() == Some(true)
                && send1_dup["created"].as_bool() == Some(false),
            "duplicate chat.send key must return idempotent=true, got: {send1_dup}"
        );

        let wait_res = world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            if let Some(m) = msgs.iter().find(|m| m.id == aid1) {
                if m.status == ChatMessageStatus::Completed {
                    return Ok(true);
                }
                if m.status != ChatMessageStatus::Streaming {
                    anyhow::bail!(
                        "aid1 ended in unexpected status {:?}: parts={:?}, acp_sessions={:?}",
                        m.status,
                        m.parts,
                        srv.snapshot()?.acp_sessions
                    );
                }
            }
            Ok(false)
        });
        if let Err(err) = wait_res {
            let srv = world.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let acp_state = acp.state().lock().unwrap();
            anyhow::bail!(
                "{err:#} | aid1={aid1} | send1={send1} | local_msgs={list} | acp_reqs={:?} | acp_conns={}",
                acp_state.received_requests,
                acp_state.connections
            );
        }

        let msgs1: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let assistant1 = msgs1
            .iter()
            .find(|m| m.id == aid1)
            .context("assistant1 message missing")?;
        ensure!(
            assistant1
                .parts
                .iter()
                .any(|p| matches!(p, ChatContentPart::ToolCall { .. })),
            "expected ToolCall part in assistant1 message: {:?}",
            assistant1.parts
        );
        ensure!(
            assistant1.parts.iter().any(|p| match p {
                ChatContentPart::Text { text } => text.contains("chunked duplex"),
                _ => false,
            }),
            "expected streamed text in assistant1 message: {:?}",
            assistant1.parts
        );
        world.failpoints("local-server").clear();
        world.hit("acp.partial_chunks_and_tool_call");

        // Record the provider_session_id established by turn 1 for session/load verification later.
        let provider_sid_1 = {
            let snap = world.server("local-server").unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == CHIEF_THREAD_ID)
                .and_then(|s| s.provider_session_id.clone())
                .context("expected provider_session_id after turn 1")?
        };
        oracle.check_step_invariants(world)?;

        // 2. Racing `session/cancel` (`acp.cancel_race`).
        world.failpoints("local-server").arm(
            FP_ACP_CANCEL_RACE,
            FailpointAction::FailOnce("yield to let session/cancel race".into()),
        );
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Starting cancellable turn..." }
            })],
            ..SimAcpScriptedTurn::default()
        });

        let send2 = world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-2-cancel-{seed}"),
                "text": "Long running task to cancel",
            }),
        )?;
        let aid2 = send2["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for cancel turn")?
            .to_owned();
        // Step briefly so the ACP prompt is in-flight, then cancel.
        world.step_once()?;
        let cancel_res = world.server_call(
            "local-server",
            "chat.cancel",
            json!({ "thread_id": CHIEF_THREAD_ID }),
        )?;
        ensure!(
            cancel_res["thread_id"].as_str() == Some(CHIEF_THREAD_ID),
            "unexpected chat.cancel response: {cancel_res}"
        );
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == aid2 && m.status != ChatMessageStatus::Streaming))
        })?;
        world.failpoints("local-server").clear();
        world.hit("acp.cancel_race_handled");
        oracle.check_step_invariants(world)?;

        // 3. Mid-stream EOF crash (`acp.mid_stream_eof`) + abrupt server crash/bounce +
        //    `reconcile_startup_state` + `session/load` recovery.
        world.failpoints("local-server").arm(
            FP_ACP_MID_STREAM_EOF,
            FailpointAction::FailOnce("drop duplex mid-stream".into()),
        );
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Partial chunk before crash..." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let send3 = world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-3-eof-{seed}"),
                "text": "Trigger mid-stream EOF",
            }),
        )?;
        let aid3 = send3["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for EOF turn")?
            .to_owned();
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == aid3 && m.status != ChatMessageStatus::Streaming))
        })?;
        world.failpoints("local-server").clear();
        world.hit("acp.mid_stream_eof_handled");

        // Abruptly crash and bounce local-server; startup runs `reconcile_startup_state`.
        world.crash_server("local-server")?;
        world.advance(Duration::from_millis(150))?;
        world.bounce_server("local-server")?;
        let reconcile_report = world
            .server("local-server")
            .unwrap()
            .reconcile_startup_state()?;
        let _ = reconcile_report;
        let post_crash_snap = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            post_crash_snap
                .acp_sessions
                .iter()
                .all(|s| !s.state.is_active()),
            "no ACP session should remain active immediately after crash/bounce reconciliation"
        );
        world.hit("acp.reconcile_startup_recovered");

        // Next turn on the same thread must recover via `session/load` using `provider_sid_1`.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Recovered seamlessly via session/load." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let send4 = world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-4-load-{seed}"),
                "text": "Continue after crash",
            }),
        )?;
        let aid4 = send4["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for session/load turn")?
            .to_owned();
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == aid4 && m.status == ChatMessageStatus::Completed))
        })?;

        let rec_after_load = acp
            .session_record(&provider_sid_1)
            .context("expected SimAcpSessionRecord for provider_sid_1")?;
        ensure!(
            rec_after_load.load_count >= 1,
            "expected session/load to be called on provider_sid_1 (load_count={})",
            rec_after_load.load_count
        );
        world.hit("acp.session_load_recovered");
        oracle.check_step_invariants(world)?;

        // 4. `New Context` (`chat.new_context`) + `BotMemory` injection into fresh `session/new`.
        let memory_marker = format!("CHIEF-MEMORY-SEED-{seed}: Always verify invariants.");
        world.server_call(
            "local-server",
            "bot.memory.update",
            json!({
                "bot_id": CHIEF_BOT_ID,
                "content": memory_marker,
            }),
        )?;
        let reset_res = world.server_call(
            "local-server",
            "chat.new_context",
            json!({ "thread_id": CHIEF_THREAD_ID }),
        )?;
        let new_gen = reset_res["generation"].as_u64().unwrap_or(0);
        ensure!(
            new_gen >= 2,
            "chat.new_context must increment generation (got {new_gen})"
        );

        let configs_before = acp.state().lock().unwrap().launched_configs.len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Fresh context initialized with memory." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let send5 = world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-5-newctx-{seed}"),
                "text": "Start fresh context",
            }),
        )?;
        let aid5 = send5["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for new_context turn")?
            .to_owned();
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == aid5 && m.status == ChatMessageStatus::Completed))
        })?;

        let launched_after = acp.state().lock().unwrap().launched_configs.clone();
        ensure!(
            launched_after.len() > configs_before,
            "expected a fresh ACP launch after chat.new_context"
        );
        let latest_cfg = launched_after
            .last()
            .context("missing latest AcpLaunchConfig")?;
        ensure!(
            latest_cfg
                .system_prompt_append
                .as_deref()
                .is_some_and(|s| s.contains(&memory_marker)),
            "expected BotMemory marker in system_prompt_append after chat.new_context, got: {:?}",
            latest_cfg.system_prompt_append
        );
        let final_snap = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            final_snap
                .acp_sessions
                .iter()
                .filter(|s| s.thread_id == CHIEF_THREAD_ID)
                .any(|s| s.state == AcpSessionState::Idle
                    && s.provider_session_id.as_deref() != Some(provider_sid_1.as_str())),
            "expected fresh provider_session_id after chat.new_context"
        );
        world.hit("acp.new_context_memory_injected");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
