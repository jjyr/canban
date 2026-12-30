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
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use canban_acp::{AcpBackendKind, STRIPPED_ACP_ENV_KEYS};
use canban_bots::{
    AcpSessionState, CHIEF_BOT_ID, CHIEF_THREAD_ID, ChatContentPart, ChatDeltaPatch, ChatMessage,
    ChatMessageStatus,
};
use canban_client::push::{PushFrame, open_async_subscribe};
use canban_mcp::{JSONRPC_VERSION, JsonRpcId, JsonRpcRequest};
use canban_transport::TcpAuthMode;
use canban_types::{AppEvent, FailpointAction, unqualified_entity_id};
use canban_ui::{BackendRefreshAction, backend::BackendEvent, plan_backend_events};
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        FP_ACP_CANCEL_RACE, FP_ACP_MID_STREAM_EOF, FP_ACP_PARTIAL_CHUNKS, SimAcpPermissionSpec,
        SimAcpScriptedTurn,
    },
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const REMOTE_HOST: &str = "remote-a";

fn mcp_tool_call(id: i64, name: &str, arguments: Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Some(JsonRpcId::Number(id)),
        method: "tools/call".to_owned(),
        params: json!({
            "name": name,
            "arguments": arguments,
        }),
    }
}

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

/// Verifies that streamed messages fetched over `MultiHostClient` (turmoil TCP + Noise_XX +
/// zstd + yamux) match the authoritative Server DB completely: same count, strictly increasing
/// unique sequence numbers, identical status, and identical ordered parts/chunks.
fn assert_thread_network_matches_server_db(
    world: &mut SimWorld,
    thread_id: &str,
) -> Result<Vec<ChatMessage>> {
    let raw_tid = unqualified_entity_id(thread_id).to_owned();
    let net_val = remote_call(
        world,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": 100 }),
    )?;
    let net_msgs: Vec<ChatMessage> = serde_json::from_value(net_val["messages"].clone())?;

    // [B-ORACLE] fetch authoritative server DB messages for completeness comparison
    let db_val = world.server(REMOTE_HOST).unwrap().call(
        "chat.messages.list",
        json!({ "thread_id": raw_tid, "limit": 100 }),
    )?;
    let db_msgs: Vec<ChatMessage> = serde_json::from_value(db_val["messages"].clone())?;

    ensure!(
        net_msgs.len() == db_msgs.len(),
        "network message count ({}) != server DB count ({}) for thread {raw_tid}",
        net_msgs.len(),
        db_msgs.len()
    );

    let mut seen_seqs = BTreeSet::new();
    let mut prev_seq: Option<u64> = None;
    for (net, db) in net_msgs.iter().zip(db_msgs.iter()) {
        ensure!(
            seen_seqs.insert(net.sequence),
            "duplicate message sequence {} over network for thread {raw_tid}",
            net.sequence
        );
        if let Some(prev) = prev_seq {
            ensure!(
                net.sequence > prev,
                "non-monotonic message sequence ({} after {}) over network for thread {raw_tid}",
                net.sequence,
                prev
            );
        }
        prev_seq = Some(net.sequence);
        ensure!(
            unqualified_entity_id(&net.id) == db.id
                && net.sequence == db.sequence
                && net.status == db.status
                && net.parts.len() == db.parts.len(),
            "message mismatch over network vs DB for thread {raw_tid}: net={net:?} db={db:?}"
        );
        for (np, dp) in net.parts.iter().zip(db.parts.iter()) {
            ensure!(
                serde_json::to_value(np)? == serde_json::to_value(dp)?,
                "streamed part mismatch over network vs DB in msg {}: net={np:?} db={dp:?}",
                db.id
            );
        }
    }
    Ok(net_msgs)
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "acp_lifecycle_recovery");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;
        // [B-SETUP] attach scripted ACP transport on remote-a
        let acp = world
            .acp(REMOTE_HOST)
            .context("remote-a SimAcpTransport missing")?;

        // 1. Partial-chunk wire framing (`acp.partial_chunks`) + tool call & text streaming.
        // [B-SETUP] arm partial-chunks failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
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

        let send1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-1-{seed}"),
                "text": "Run workspace checks",
            }),
        )?;
        let aid1 = send1["assistant_message_id"]
            .as_str()
            .context("chat.send must return assistant_message_id")?
            .to_owned();
        let raw_aid1 = unqualified_entity_id(&aid1).to_owned();

        // Idempotent retry with the same client_request_key must not create a duplicate turn.
        let send1_dup = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-turn-1-{seed}"),
                "text": "Run workspace checks",
            }),
        )?;
        ensure!(
            send1_dup["idempotent"].as_bool() == Some(true)
                && send1_dup["created"].as_bool() == Some(false),
            "duplicate chat.send key must return idempotent=true, got: {send1_dup}"
        );

        let wait_res = world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for turn 1 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            if let Some(m) = msgs.iter().find(|m| m.id == raw_aid1) {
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
            // [B-ORACLE] diagnostics on timeout
            let srv = world.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let acp_state = acp.state().lock().unwrap();
            anyhow::bail!(
                "{err:#} | aid1={aid1} | send1={send1} | remote_msgs={list} | acp_reqs={:?} | acp_conns={}",
                acp_state.received_requests,
                acp_state.connections
            );
        }

        // Verify streamed assistant message fetched over network matches Server DB completely.
        let msgs1 = assert_thread_network_matches_server_db(world, CHIEF_THREAD_ID)?;
        let assistant1 = msgs1
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_aid1)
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
        world.failpoints(REMOTE_HOST).clear();
        world.hit("acp.partial_chunks_and_tool_call");

        // Record the provider_session_id established by turn 1 for session/load verification later.
        let provider_sid_1 = {
            // [B-ORACLE] read provider_session_id from remote-a snapshot
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == CHIEF_THREAD_ID)
                .and_then(|s| s.provider_session_id.clone())
                .context("expected provider_session_id after turn 1")?
        };
        oracle.check_step_invariants(world)?;

        // 2. Racing `session/cancel` (`acp.cancel_race`).
        // [B-SETUP] arm cancel-race failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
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

        let send2 = remote_call(
            world,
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
        let raw_aid2 = unqualified_entity_id(&aid2).to_owned();
        // Step briefly so the ACP prompt is in-flight, then cancel over network RPC.
        world.step_once()?;
        let cancel_res = remote_call(
            world,
            "chat.cancel",
            json!({ "thread_id": CHIEF_THREAD_ID }),
        )?;
        ensure!(
            cancel_res["thread_id"].as_str().map(unqualified_entity_id) == Some(CHIEF_THREAD_ID),
            "unexpected chat.cancel response: {cancel_res}"
        );
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for cancelled turn settlement
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid2 && m.status != ChatMessageStatus::Streaming))
        })?;
        world.failpoints(REMOTE_HOST).clear();
        world.hit("acp.cancel_race_handled");
        oracle.check_step_invariants(world)?;

        // 3. Mid-stream EOF crash (`acp.mid_stream_eof`) + abrupt remote server crash/bounce +
        //    `reconcile_startup_state` + `session/load` recovery.
        // [B-SETUP] arm mid-stream EOF failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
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
        let send3 = remote_call(
            world,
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
        let raw_aid3 = unqualified_entity_id(&aid3).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for EOF turn settlement
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid3 && m.status != ChatMessageStatus::Streaming))
        })?;
        world.failpoints(REMOTE_HOST).clear();
        world.hit("acp.mid_stream_eof_handled");

        // Abruptly crash and bounce remote-a; startup runs `reconcile_startup_state`, and
        // MultiHostClient reconnects over turmoil TCP + Noise_XX + zstd + yamux!
        world.crash_server(REMOTE_HOST)?;
        world.advance(Duration::from_millis(150))?;
        world.bounce_server(REMOTE_HOST)?;
        world.client_clear_retry_backoff(REMOTE_HOST)?;
        world.client_reconnect(Some(REMOTE_HOST))?;
        wait_remote_connected(world)?;

        // [B-ORACLE] verify startup reconciliation on remote-a
        let reconcile_report = world
            .server(REMOTE_HOST)
            .unwrap()
            .reconcile_startup_state()?;
        let _ = reconcile_report;
        let post_crash_snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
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
        let send4 = remote_call(
            world,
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
        let raw_aid4 = unqualified_entity_id(&aid4).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for session/load turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid4 && m.status == ChatMessageStatus::Completed))
        })?;

        let rec_after_load = acp
            .session_record(&provider_sid_1)
            .context("expected SimAcpSessionRecord for provider_sid_1")?;
        ensure!(
            rec_after_load.load_count >= 1,
            "expected session/load to be called on provider_sid_1 (load_count={})",
            rec_after_load.load_count
        );
        let msgs4 = assert_thread_network_matches_server_db(world, CHIEF_THREAD_ID)?;
        let assistant4 = msgs4
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_aid4)
            .context("assistant4 message missing after session/load")?;
        let text4: String = assistant4
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            text4 == "Recovered seamlessly via session/load.",
            "session/load recovery corrupted new assistant message: got {text4:?}"
        );
        world.hit("acp.session_load_recovered");
        oracle.check_step_invariants(world)?;

        // 4. `New Context` (`chat.new_context`) + `BotMemory` injection into fresh `session/new`.
        let memory_marker = format!("CHIEF-MEMORY-SEED-{seed}: Always verify invariants.");
        remote_call(
            world,
            "bot.memory.update",
            json!({
                "bot_id": CHIEF_BOT_ID,
                "content": memory_marker,
            }),
        )?;
        let reset_res = remote_call(
            world,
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
        let send5 = remote_call(
            world,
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
        let raw_aid5 = unqualified_entity_id(&aid5).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for new_context turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid5 && m.status == ChatMessageStatus::Completed))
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
        // [B-ORACLE] check remote-a ACP session transitioned to new provider_session_id
        let final_snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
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

        // 5. Mid-stream `chat.steer` + image attachment delivery + idempotent replay +
        //    image-only steer fallback + Chief rename (`bot.update` -> `chat_threads.title`).
        const TEST_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let img_count_before = acp.state().lock().unwrap().received_image_blocks.len();

        // Turn A: streams a partial text chunk, then pauses on a permission request so it stays
        // deterministically in-flight (`Streaming`) until `chat.steer` interrupts it.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Partial answer before steer..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": " SHOULD_NOT_FINISH" }
                }),
            ],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        // Turn B: steering turn that completes after receiving text + image blocks.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Steered response acknowledging screenshot." }
            })],
            ..SimAcpScriptedTurn::default()
        });

        let send_pre_steer = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-pre-steer-{seed}"),
                "text": "Start a long analysis",
            }),
        )?;
        let aid_pre = send_pre_steer["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for pre-steer turn")?
            .to_owned();
        let raw_aid_pre = unqualified_entity_id(&aid_pre).to_owned();

        // Wait until the first partial chunk AND the open permission request are persisted while
        // still Streaming (so `Agy`'s pending-permission guard deterministically routes this steer
        // through cancel-then-prompt rather than concurrent `session/prompt`).
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for streaming partial chunk and open permission action
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let has_chunk = msgs.iter().any(|m| {
                m.id == raw_aid_pre
                    && m.status == ChatMessageStatus::Streaming
                    && m.parts.iter().any(|p| match p {
                        ChatContentPart::Text { text } => {
                            text.contains("Partial answer before steer")
                        }
                        _ => false,
                    })
            });
            let snap = srv.snapshot()?;
            let has_open_perm = snap.pending_actions.iter().any(|a| {
                a.status.is_open() && a.kind == "permission" && a.thread_id == CHIEF_THREAD_ID
            });
            Ok(has_chunk && has_open_perm)
        })?;

        let steer_key = format!("acp-steer-{seed}");
        let steer_params = json!({
            "thread_id": CHIEF_THREAD_ID,
            "client_request_key": steer_key,
            "text": "Actually inspect this screenshot instead",
            "images": [{
                "name": "error.png",
                "mime_type": "image/png",
                "data_base64": TEST_PNG_B64,
                "width": 1,
                "height": 1,
            }],
        });
        let steer_res = remote_call(world, "chat.steer", steer_params.clone())?;
        ensure!(
            steer_res["created"].as_bool() == Some(true)
                && steer_res["steered"].as_bool() == Some(true)
                && steer_res["cancelled_previous"].as_bool() == Some(true),
            "expected mid-stream chat.steer to cancel previous turn and create steered message: {steer_res}"
        );
        let aid_steered = steer_res["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id from chat.steer")?
            .to_owned();
        let raw_aid_steered = unqualified_entity_id(&aid_steered).to_owned();

        // Duplicate `chat.steer` with identical `client_request_key` must be idempotent
        // and MUST NOT cancel the newly launched steering turn!
        let steer_dup = remote_call(world, "chat.steer", steer_params)?;
        ensure!(
            steer_dup["idempotent"].as_bool() == Some(true)
                && steer_dup["created"].as_bool() == Some(false)
                && steer_dup["cancelled_previous"].as_bool() == Some(false),
            "duplicate chat.steer key must be idempotent without cancelling active turn: {steer_dup}"
        );

        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for steered turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid_steered && m.status == ChatMessageStatus::Completed))
        })?;

        let msgs_after_steer = assert_thread_network_matches_server_db(world, CHIEF_THREAD_ID)?;
        let pre_msg = msgs_after_steer
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_aid_pre)
            .context("pre-steer assistant message missing")?;
        ensure!(
            pre_msg.status == ChatMessageStatus::Interrupted,
            "pre-steer partial message must be marked Interrupted, got: {:?}",
            pre_msg.status
        );
        ensure!(
            pre_msg.parts.iter().any(|p| match p {
                ChatContentPart::Text { text } => text.contains("Partial answer before steer"),
                _ => false,
            }),
            "pre-steer interrupted message must preserve accumulated parts: {:?}",
            pre_msg.parts
        );
        let steered_user_msg_id = steer_res["message"]["id"]
            .as_str()
            .context("missing steering user message id")?;
        let raw_steered_user_msg_id = unqualified_entity_id(steered_user_msg_id);
        let steered_user_msg = msgs_after_steer
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_steered_user_msg_id)
            .context("steering user message missing")?;
        ensure!(
            steered_user_msg.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Image { name, mime_type, data_base64, .. }
                    if name == "error.png" && mime_type == "image/png" && data_base64 == TEST_PNG_B64
            )),
            "steering user message must persist ChatContentPart::Image: {:?}",
            steered_user_msg.parts
        );
        let steered_assistant = msgs_after_steer
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_aid_steered)
            .context("steered assistant message missing")?;
        ensure!(
            steered_assistant.parts.iter().any(|p| match p {
                ChatContentPart::Text { text } => text.contains("Steered response"),
                _ => false,
            }),
            "steered assistant message missing expected reply: {:?}",
            steered_assistant.parts
        );
        let received_images = acp.state().lock().unwrap().received_image_blocks.clone();
        ensure!(
            received_images.len() > img_count_before
                && received_images
                    .iter()
                    .any(|(mime, data)| mime == "image/png" && data == TEST_PNG_B64),
            "SimAcpTransport must receive image block in session/prompt: {received_images:?}"
        );
        world.hit("acp.prompt_image_delivered");
        world.hit("acp.chat_steer_verified");

        // Image-only `chat.steer` when idle behaves like `chat.send` and produces `[Image: diagram.png]` preview.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Reviewed image-only attachment." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let img_only_res = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("acp-img-only-{seed}"),
                "images": [{
                    "name": "diagram.png",
                    "mime_type": "image/png",
                    "data_base64": TEST_PNG_B64,
                }],
            }),
        )?;
        let img_only_msg: ChatMessage = serde_json::from_value(img_only_res["message"].clone())?;
        ensure!(
            img_only_msg.preview_text(100).as_deref() == Some("[Image: diagram.png]"),
            "expected image-only preview_text '[Image: diagram.png]', got {:?}",
            img_only_msg.preview_text(100)
        );
        let aid_img_only = img_only_res["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for image-only steer")?
            .to_owned();
        let raw_aid_img_only = unqualified_entity_id(&aid_img_only).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for image-only turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid_img_only && m.status == ChatMessageStatus::Completed))
        })?;

        // Renaming Chief via `bot.update` updates both `bots.name` and `chat_threads.title`.
        let renamed = format!("Jarvis-{seed}");
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": CHIEF_BOT_ID,
                "name": renamed,
            }),
        )?;
        // [B-ORACLE] verify remote-a snapshot updated Chief bot name and thread title
        let snap_after_rename = world.server(REMOTE_HOST).unwrap().snapshot()?;
        ensure!(
            snap_after_rename
                .bots
                .iter()
                .any(|b| b.id == CHIEF_BOT_ID && b.name == renamed),
            "expected Chief bot.name updated to {renamed}"
        );
        ensure!(
            snap_after_rename
                .chat_threads
                .iter()
                .any(|t| t.id == CHIEF_THREAD_ID && t.title == renamed),
            "expected Chief chat_threads.title updated to {renamed}"
        );

        // 6. Explicit `agy` profile resolution (zero silent fallback to `codex`) +
        //    native `codex app-server` wire framing, streaming, image input & env isolation.
        // 6a. Unified custom `bot.create` (`builtin: false`) succeeds, `scope: "project"` is
        //     rejected, `main` (`builtin: true`) cannot be deleted/disabled, and unknown explicit
        //     `profile_id` MUST error cleanly instead of silently falling back.
        let created_custom = remote_call(
            world,
            "bot.create",
            json!({
                "name": "RecoveryCustomBot",
                "slug": format!("recovery-bot-{seed}"),
                "scope": "specialist",
            }),
        )?;
        ensure!(
            created_custom["bot"]["builtin"].as_bool() == Some(false),
            "custom bot must have builtin=false: {created_custom}"
        );
        let custom_bot_id = created_custom["bot"]["id"]
            .as_str()
            .context("custom bot id")?
            .to_owned();
        let retired_project = remote_call(
            world,
            "bot.create",
            json!({
                "name": "RetiredProjectBot",
                "scope": "project",
            }),
        )
        .expect_err("bot.create with scope=project must return retired error");
        ensure!(
            retired_project.to_string().contains("retired"),
            "bot.create(scope=project) must report retired error, got: {retired_project:#}"
        );
        let _ = remote_call(
            world,
            "bot.delete",
            json!({ "bot_id": canban_bots::MAIN_BOT_ID }),
        )
        .expect_err("bot.delete on built-in main must be rejected");
        let _ = remote_call(
            world,
            "bot.update",
            json!({ "bot_id": canban_bots::MAIN_BOT_ID, "enabled": false }),
        )
        .expect_err("disabling built-in main must be rejected");
        remote_call(world, "bot.delete", json!({ "bot_id": custom_bot_id }))?;
        let bad_conv = remote_call(
            world,
            "chat.thread.create",
            json!({ "title": "MissingProfileConv" }),
        )?;
        let bad_thread_id = bad_conv["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread.id")?
            .to_owned();
        let bad_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": bad_thread_id,
                "profile_id": "nonexistent-profile-xyz",
                "client_request_key": format!("acp-bad-prof-{seed}"),
                "text": "Should fail with Runtime not found",
            }),
        );
        ensure!(
            bad_send.as_ref().err().is_some_and(|e| e
                .to_string()
                .contains("Runtime not found: nonexistent-profile-xyz")),
            "unknown explicit profile_id must return Runtime not found error, got: {bad_send:?}"
        );

        // Explicit `acp_agent = "agy"` on a Conversation must launch `AcpBackendKind::Agy`
        // (never silently `codex`).
        let agy_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "AgyConv",
                "acp_agent": "agy",
            }),
        )?;
        let agy_thread_id = agy_conv["thread"]["id"]
            .as_str()
            .context("agy chat.thread.create must return thread.id")?
            .to_owned();
        let raw_agy_thread_id = unqualified_entity_id(&agy_thread_id).to_owned();
        let launches_before_agy = acp.state().lock().unwrap().launched_configs.len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Agy ACP turn succeeded." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let agy_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "client_request_key": format!("acp-agy-explicit-{seed}"),
                "text": "Verify explicit agy profile",
            }),
        )?;
        let agy_aid = agy_send["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for agy turn")?
            .to_owned();
        let raw_agy_aid = unqualified_entity_id(&agy_aid).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for explicit agy turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_agy_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_agy_aid && m.status == ChatMessageStatus::Completed))
        })?;
        {
            let st = acp.state().lock().unwrap();
            let agy_cfg = st
                .launched_configs
                .get(launches_before_agy)
                .context("expected AcpLaunchConfig for explicit agy turn")?;
            ensure!(
                agy_cfg.backend == AcpBackendKind::Agy && !agy_cfg.uses_codex_app_server(),
                "explicit acp_agent='agy' must launch AcpBackendKind::Agy, got: {agy_cfg:?}"
            );
        }
        world.hit("acp.agy_profile_resolution_no_fallback");

        // 6b. Native `codex app-server` wire framing, streaming deltas, image input, and env stripping.
        let codex_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "CodexConv",
                "acp_agent": "codex",
            }),
        )?;
        let codex_thread_id = codex_conv["thread"]["id"]
            .as_str()
            .context("codex chat.thread.create must return thread.id")?
            .to_owned();
        let raw_codex_thread_id = unqualified_entity_id(&codex_thread_id).to_owned();
        let launches_before_codex = acp.state().lock().unwrap().launched_configs.len();
        let reqs_before_codex = acp.state().lock().unwrap().received_requests.len();
        let imgs_before_codex = acp.state().lock().unwrap().received_image_blocks.len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Reasoning over codex app-server..." }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-codex-1",
                    "title": "cargo check",
                    "status": "running",
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-codex-1",
                    "status": "completed",
                    "output": "codex ok",
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Native codex app-server reply." }
                }),
            ],
            partial_chunk_bytes: Some(7),
            ..SimAcpScriptedTurn::default()
        });
        let codex_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "client_request_key": format!("acp-codex-native-{seed}"),
                "text": "Run via native codex app-server",
                "images": [{
                    "name": "codex.png",
                    "mime_type": "image/png",
                    "data_base64": TEST_PNG_B64,
                }],
            }),
        )?;
        let codex_aid = codex_send["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for codex turn")?
            .to_owned();
        let raw_codex_aid = unqualified_entity_id(&codex_aid).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for codex turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_codex_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_codex_aid && m.status == ChatMessageStatus::Completed))
        })?;
        {
            let st = acp.state().lock().unwrap();
            let codex_cfg = st
                .launched_configs
                .get(launches_before_codex)
                .context("expected AcpLaunchConfig for codex app-server turn")?;
            ensure!(
                codex_cfg.backend == AcpBackendKind::Codex && codex_cfg.uses_codex_app_server(),
                "profile_id='codex' must use native codex app-server, got: {codex_cfg:?}"
            );
            let spec = codex_cfg.to_command_spec();
            ensure!(
                spec.args == vec!["app-server".to_owned()],
                "codex app-server CommandSpec args must be ['app-server'], got: {:?}",
                spec.args
            );
            for key in STRIPPED_ACP_ENV_KEYS {
                ensure!(
                    spec.env_remove.iter().any(|k| k == key),
                    "codex app-server CommandSpec must strip env key {key}"
                );
            }
            let new_methods: Vec<&str> = st.received_requests[reqs_before_codex..]
                .iter()
                .map(|(m, _)| m.as_str())
                .collect();
            ensure!(
                new_methods.contains(&"thread/start") && new_methods.contains(&"turn/start"),
                "expected native codex app-server RPCs thread/start and turn/start, got: {new_methods:?}"
            );
            ensure!(
                st.received_image_blocks[imgs_before_codex..]
                    .iter()
                    .any(|(mime, data)| mime == "image/png" && data == TEST_PNG_B64),
                "codex app-server turn/start must deliver image input block"
            );
            // Verify Codex `turn/start` populates `_meta.canban` so global zero-dup oracle is
            // strictly enforced for Codex turns too (Item #4/#5).
            let codex_tel = st
                .prompt_telemetry
                .iter()
                .rev()
                .find(|t| t.thread_id.as_deref() == Some(raw_codex_thread_id.as_str()))
                .context("codex turn/start must populate _meta.canban.thread_id in SimAcpPromptTelemetry")?;
            ensure!(
                codex_tel.trigger_message_id.is_some() && codex_tel.client_request_key.is_some(),
                "codex turn/start must populate _meta.canban.trigger_message_id and client_request_key: {codex_tel:?}"
            );
        }
        let codex_msgs = assert_thread_network_matches_server_db(world, &codex_thread_id)?;
        let codex_assistant = codex_msgs
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_codex_aid)
            .context("codex assistant message missing")?;
        ensure!(
            codex_assistant
                .parts
                .iter()
                .any(|p| matches!(p, ChatContentPart::Thinking { text } if text.contains("codex app-server")))
                && codex_assistant
                    .parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::ToolCall { .. }))
                && codex_assistant
                    .parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::Text { text } if text.contains("Native codex app-server reply"))),
            "codex app-server assistant message missing translated parts: {:?}",
            codex_assistant.parts
        );
        world.hit("acp.codex_app_server_framing");

        // 7. Unified Subagent lifecycle across standard ACP (`invoke_subagent` + child
        //    `parentToolCallId` tool calls) and native `codex app-server` (`collabAgentToolCall`).
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "sub-acp-1",
                    "title": "invoke_subagent",
                    "kind": "subagent",
                    "status": "running",
                    "rawInput": {
                        "role": "researcher",
                        "model": "claude-sonnet-4",
                        "task": "Inspect ACP subagent routing",
                    }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "step-read-1",
                    "parentToolCallId": "sub-acp-1",
                    "title": "read_file",
                    "status": "running",
                    "rawInput": { "path": "crates/app-server/src/acp_runtime.rs" }
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "step-read-1",
                    "parentToolCallId": "sub-acp-1",
                    "status": "completed",
                    "rawOutput": "Read 240 lines",
                }),
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "sub-acp-1",
                    "status": "completed",
                    "rawOutput": "ACP subagent wiring verified",
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Subagent research complete." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let agy_sub_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "client_request_key": format!("acp-subagent-std-{seed}"),
                "text": "Delegate research to subagent",
            }),
        )?;
        let agy_sub_aid = agy_sub_send["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for standard ACP subagent turn")?
            .to_owned();
        let raw_agy_sub_aid = unqualified_entity_id(&agy_sub_aid).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for standard ACP subagent turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_agy_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_agy_sub_aid && m.status == ChatMessageStatus::Completed))
        })?;
        let agy_sub_msgs = assert_thread_network_matches_server_db(world, &agy_thread_id)?;
        let agy_sub_assistant = agy_sub_msgs
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_agy_sub_aid)
            .context("standard ACP subagent assistant message missing")?;
        ensure!(
            agy_sub_assistant.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent {
                    id,
                    role,
                    model,
                    status,
                    task,
                    latest_activity,
                    steps,
                    summary,
                    started_at,
                    finished_at,
                    ..
                } if id == "sub-acp-1"
                    && role == "researcher"
                    && model.as_deref() == Some("claude-sonnet-4")
                    && status == "completed"
                    && task == "Inspect ACP subagent routing"
                    && latest_activity.as_deref().is_some_and(|a| a.contains("read_file"))
                    && steps.len() == 1
                    && steps[0].id == "step-read-1"
                    && steps[0].status == "completed"
                    && summary.as_deref() == Some("ACP subagent wiring verified")
                    && started_at.is_some()
                    && finished_at.is_some()
                    && finished_at >= started_at
            )),
            "standard ACP subagent part missing expected nested steps/fields: {:?}",
            agy_sub_assistant.parts
        );
        ensure!(
            !agy_sub_assistant
                .parts
                .iter()
                .any(|p| matches!(p, ChatContentPart::ToolCall { id, .. } if id == "sub-acp-1" || id == "step-read-1")),
            "subagent call and nested child step must not leak as flat ToolCall parts: {:?}",
            agy_sub_assistant.parts
        );

        // Verify ACP stdio `session/load` history replay isolation on `agy_thread_id`:
        // Evict the warm `agy` session so the next turn must reconnect via `session/load`.
        // `SimAcp` replays all prior `user_message_chunk`, `agent_message_chunk`, and tool/subagent
        // updates ahead of the `session/load` response (matching real `agy acp --stdio`).
        // The new assistant message must contain ONLY the new turn's output.
        let agy_provider_sid = {
            // [B-ORACLE] inspect remote-a snapshot for agy provider_session_id
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == raw_agy_thread_id)
                .and_then(|s| s.provider_session_id.clone())
                .context("expected provider_session_id for agy_thread_id before session/load")?
        };
        // [B-SETUP] evict warm `agy` process (since `chat.cancel` preserves warm sessions) to force `session/load`
        world
            .server(REMOTE_HOST)
            .unwrap()
            .evict_live_session(&raw_agy_thread_id);
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Fresh agy reply after session/load." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let agy_reload_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "client_request_key": format!("acp-agy-reload-{seed}"),
                "text": "Follow up after agy session/load",
            }),
        )?;
        let agy_reload_aid = agy_reload_send["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for agy session/load turn")?
            .to_owned();
        let raw_agy_reload_aid = unqualified_entity_id(&agy_reload_aid).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for agy reload turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_agy_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_agy_reload_aid && m.status == ChatMessageStatus::Completed))
        })?;
        let agy_rec = acp
            .session_record(&agy_provider_sid)
            .context("expected SimAcpSessionRecord for agy_provider_sid")?;
        ensure!(
            agy_rec.load_count >= 1,
            "expected ACP stdio session/load on agy_provider_sid (load_count={})",
            agy_rec.load_count
        );
        ensure!(
            agy_rec.replay_history.len() >= 3,
            "expected SimAcp to have recorded prior turn updates for agy session/load replay (len={})",
            agy_rec.replay_history.len()
        );
        let agy_reload_msgs = assert_thread_network_matches_server_db(world, &agy_thread_id)?;
        let agy_reload_assistant = agy_reload_msgs
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_agy_reload_aid)
            .context("agy reload assistant message missing")?;
        let agy_reload_text: String = agy_reload_assistant
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            agy_reload_text == "Fresh agy reply after session/load.",
            "ACP session/load history replay leaked into new agy assistant message: got {agy_reload_text:?}"
        );
        ensure!(
            !agy_reload_assistant.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::ToolCall { .. } | ChatContentPart::Subagent { .. }
            )),
            "ACP session/load history replay leaked prior-turn tool/subagent parts into new agy message: {:?}",
            agy_reload_assistant.parts
        );

        // Native `codex app-server` `collabAgentToolCall` started -> delta -> completed.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "subagent_update",
                    "subagentId": "sub-codex-1",
                    "role": "reviewer",
                    "model": "gpt-5.3-codex",
                    "status": "running",
                    "task": "Review subagent schema",
                }),
                json!({
                    "sessionUpdate": "subagent_update",
                    "subagentId": "sub-codex-1",
                    "role": "reviewer",
                    "status": "running",
                    "latestActivity": "Checking crates/bots/src/lib.rs",
                }),
                json!({
                    "sessionUpdate": "subagent_update",
                    "subagentId": "sub-codex-1",
                    "role": "reviewer",
                    "status": "completed",
                    "summary": "Schema and wire mapping look clean.",
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Codex subagent review finished." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let codex_sub_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "client_request_key": format!("acp-subagent-codex-{seed}"),
                "text": "Run codex collabAgentToolCall subagent",
            }),
        )?;
        let codex_sub_aid = codex_sub_send["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for codex subagent turn")?
            .to_owned();
        let raw_codex_sub_aid = unqualified_entity_id(&codex_sub_aid).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for codex subagent turn completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_codex_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_codex_sub_aid && m.status == ChatMessageStatus::Completed))
        })?;
        let codex_sub_msgs = assert_thread_network_matches_server_db(world, &codex_thread_id)?;
        let codex_sub_assistant = codex_sub_msgs
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_codex_sub_aid)
            .context("codex subagent assistant message missing")?;
        ensure!(
            codex_sub_assistant.parts.iter().any(|p| matches!(
                p,
                ChatContentPart::Subagent {
                    id,
                    role,
                    model,
                    status,
                    task,
                    latest_activity,
                    summary,
                    started_at,
                    finished_at,
                    ..
                } if id == "sub-codex-1"
                    && role == "reviewer"
                    && model.as_deref() == Some("gpt-5.3-codex")
                    && status == "completed"
                    && task == "Review subagent schema"
                    && latest_activity.as_deref() == Some("Checking crates/bots/src/lib.rs")
                    && summary.as_deref() == Some("Schema and wire mapping look clean.")
                    && started_at.is_some()
                    && finished_at.is_some()
                    && finished_at >= started_at
            )),
            "codex collabAgentToolCall subagent part missing expected fields: {:?}",
            codex_sub_assistant.parts
        );
        world.hit("acp.subagent_lifecycle_verified");

        // 7. End-to-End Live Chat Push (`open_async_subscribe`) & Multi-Turn Warm Session
        //    ACP Payload Deduplication Verification over turmoil TCP + Noise_XX + yamux to remote-a.
        let remote_pubkey = world
            .servers
            .get(REMOTE_HOST)
            .and_then(|s| s.server_pubkey())
            .context("remote-a server_pubkey missing")?;
        let client_kp = world.client_keypair("ui-client")?;
        let live_transport = world.connect_raw_transport(
            &format!("{REMOTE_HOST}:{}", crate::world::SIM_PORT),
            client_kp,
            Some(remote_pubkey),
            TcpAuthMode::Key,
            "Sim Desktop Live Chat",
        )?;

        let captured_frames: Arc<Mutex<Vec<PushFrame>>> = Arc::new(Mutex::new(Vec::new()));
        let frames_for_task = Arc::clone(&captured_frames);
        let transport_for_sub = Arc::clone(&live_transport);
        let reader_abort = world.client_run_on("ui-client", 15_000, move |_| async move {
            let (mut stream, _handshake) = open_async_subscribe(
                &transport_for_sub,
                &json!({}),
                &["snapshot", "update", "utilities", "usage", "herdr"],
                Some(5_000),
            )
            .await?;
            let handle = tokio::spawn(async move {
                while let Ok(Some(frame)) = stream.next_frame().await {
                    frames_for_task.lock().unwrap().push(frame);
                }
            });
            Ok(handle.abort_handle())
        })?;

        let live_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": format!("Desktop Live Chat Conv {seed}"),
            }),
        )?;
        let live_thread_id = live_conv["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread.id")?
            .to_owned();
        let raw_live_thread_id = unqualified_entity_id(&live_thread_id).to_owned();

        // Turn 1 (fresh, multi-chunk streaming ACP turn).
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Live chunk 1. " }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Live chunk 2. " }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Live chunk 3." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let live_send1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": live_thread_id,
                "client_request_key": format!("desktop-live-t1-{seed}"),
                "text": format!("Desktop live fresh turn one prompt {seed}"),
                "trigger_turn": true,
            }),
        )?;
        let live_aid1 = live_send1["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for live turn 1")?
            .to_owned();
        let raw_live_aid1 = unqualified_entity_id(&live_aid1).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for live turn 1 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_live_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_live_aid1 && m.status == ChatMessageStatus::Completed))
        })?;

        let live_provider_sid = {
            // [B-ORACLE] read provider_session_id from remote-a snapshot
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == raw_live_thread_id)
                .and_then(|s| s.provider_session_id.clone())
                .context("expected provider_session_id for live_thread_id after turn 1")?
        };

        // Turn 2 (warm, same ACP session).
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Warm turn 2 part A. " }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Warm turn 2 part B." }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });
        let live_send2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": live_thread_id,
                "client_request_key": format!("desktop-live-t2-{seed}"),
                "text": format!("Desktop live warm turn two prompt {seed}"),
                "trigger_turn": true,
            }),
        )?;
        let live_aid2 = live_send2["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for live turn 2")?
            .to_owned();
        let raw_live_aid2 = unqualified_entity_id(&live_aid2).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for live turn 2 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_live_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_live_aid2 && m.status == ChatMessageStatus::Completed))
        })?;

        // Turn 3 (warm, same ACP session).
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm turn 3 completed cleanly." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let live_send3 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": live_thread_id,
                "client_request_key": format!("desktop-live-t3-{seed}"),
                "text": format!("Desktop live warm turn three prompt {seed}"),
                "trigger_turn": true,
            }),
        )?;
        let live_aid3 = live_send3["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id for live turn 3")?
            .to_owned();
        let raw_live_aid3 = unqualified_entity_id(&live_aid3).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for live turn 3 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_live_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_live_aid3 && m.status == ChatMessageStatus::Completed))
        })?;

        // Verify all 3 streamed turns fetched over network match Server DB completely
        // (no missing chunks/parts, no duplicate sequences).
        let live_net_msgs = assert_thread_network_matches_server_db(world, &live_thread_id)?;
        let net_t1_text: String = live_net_msgs
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_live_aid1)
            .context("live_aid1 missing over network")?
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            net_t1_text == "Live chunk 1. Live chunk 2. Live chunk 3.",
            "streamed live turn 1 text incomplete over network: {net_t1_text:?}"
        );
        let net_t2_text: String = live_net_msgs
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_live_aid2)
            .context("live_aid2 missing over network")?
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            net_t2_text == "Warm turn 2 part A. Warm turn 2 part B.",
            "streamed live turn 2 text incomplete over network: {net_t2_text:?}"
        );
        let net_t3_text: String = live_net_msgs
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_live_aid3)
            .context("live_aid3 missing over network")?
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            net_t3_text == "Warm turn 3 completed cleanly.",
            "streamed live turn 3 text incomplete over network: {net_t3_text:?}"
        );

        // Verify all 3 turns ran on the SAME warm session and pass ACP payload dedup invariants.
        let live_session_turns: Vec<_> = acp
            .prompt_telemetry()
            .into_iter()
            .filter(|t| t.session_id == live_provider_sid)
            .collect();
        ensure!(
            live_session_turns.len() == 3
                && live_session_turns[0].turn_index == 0
                && live_session_turns[1].turn_index == 1
                && live_session_turns[2].turn_index == 2,
            "expected 3 turns (turn_index 0, 1, 2) on warm session {live_provider_sid}, got {:?}",
            live_session_turns
                .iter()
                .map(|t| t.turn_index)
                .collect::<Vec<_>>()
        );
        crate::oracle::check_acp_payload_invariants(world)?;

        // Wait until the real AsyncSubscribeStream receives both `PushFrame::ChatDelta` and
        // `PushFrame::StateChanged { topic: "chat", .. }`.
        let frames_wait = Arc::clone(&captured_frames);
        let live_tid_wait = raw_live_thread_id.clone();
        world.wait_until(5_000, |_| {
            let frames = frames_wait.lock().unwrap();
            let has_delta = frames.iter().any(|f| {
                matches!(
                    f,
                    PushFrame::ChatDelta {
                        thread_id,
                        patch,
                        message,
                        ..
                    } if thread_id == &live_tid_wait && (patch.is_some() || message.is_some())
                )
            });
            let has_chat_topic = frames
                .iter()
                .any(|f| matches!(f, PushFrame::StateChanged { topic: "chat", .. }));
            Ok(has_delta && has_chat_topic)
        })?;
        reader_abort.abort();

        let frames = captured_frames.lock().unwrap().clone();

        // Assertion 1: PushFrame::ChatDelta arrives with streaming patch/message and applying
        // via ChatDeltaPatch::apply_to updates the local message list live.
        let mut local_msgs: Vec<ChatMessage> = Vec::new();
        let mut pure_delta_events: Vec<BackendEvent> = Vec::new();
        let mut applied_delta_count = 0usize;
        for frame in &frames {
            if let PushFrame::ChatDelta {
                thread_id,
                patch,
                message,
                ..
            } = frame
                && thread_id == &raw_live_thread_id
            {
                let parsed_patch = patch
                    .clone()
                    .and_then(|v| serde_json::from_value::<ChatDeltaPatch>(v).ok())
                    .or_else(|| {
                        message
                            .clone()
                            .and_then(|v| serde_json::from_value::<ChatMessage>(v).ok())
                            .map(|message| ChatDeltaPatch::FullMessage { message })
                    });
                if let Some(delta_patch) = parsed_patch
                    && delta_patch.apply_to(&mut local_msgs)
                {
                    applied_delta_count += 1;
                }
                pure_delta_events.push(BackendEvent::ChatDelta {
                    host_id: REMOTE_HOST.to_owned(),
                    thread_id: thread_id.clone(),
                    patch: patch.clone(),
                    message: message.clone(),
                });
            }
        }
        ensure!(
            applied_delta_count >= 1,
            "expected >= 1 PushFrame::ChatDelta applied via ChatDeltaPatch::apply_to for {live_thread_id}"
        );
        let live_msg1_text: String = local_msgs
            .iter()
            .find(|m| m.id == raw_live_aid1)
            .context("live assistant message 1 missing from ChatDeltaPatch-updated local_msgs")?
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            live_msg1_text.contains("Live chunk 1.")
                && live_msg1_text.contains("Live chunk 2.")
                && live_msg1_text.contains("Live chunk 3."),
            "ChatDeltaPatch::apply_to did not accumulate streamed chunks live: got {live_msg1_text:?}"
        );
        world.hit("desktop_live_chat.chat_delta_streamed");

        // Assertion 2: PushFrame::StateChanged { topic: "chat", .. } arrives (NOT rewritten to
        // "application") and plan_backend_events yields bump_chat_epoch == true.
        let chat_topic_event = frames
            .iter()
            .find_map(|f| match f {
                PushFrame::StateChanged {
                    topic: "chat",
                    card_id,
                    ..
                } => Some(BackendEvent::Host {
                    host_id: REMOTE_HOST.to_owned(),
                    event: AppEvent::Changed {
                        topic: "chat",
                        card_id: card_id.clone(),
                    },
                }),
                _ => None,
            })
            .context(
                "expected PushFrame::StateChanged { topic: \"chat\", .. } on AsyncSubscribeStream",
            )?;
        let chat_topic_plan = plan_backend_events(vec![chat_topic_event], true);
        ensure!(
            chat_topic_plan.bump_chat_epoch,
            "expected plan_backend_events on topic=\"chat\" to set bump_chat_epoch=true"
        );
        world.hit("desktop_live_chat.chat_topic_preserved");

        // Assertion 3: Pure BackendEvent::ChatDelta batch yields chat_deltas.len() >= 1 and
        // refresh_action == BackendRefreshAction::None (zero unnecessary full snapshot refresh).
        let delta_plan = plan_backend_events(pure_delta_events, true);
        ensure!(
            !delta_plan.chat_deltas.is_empty(),
            "expected plan_backend_events on pure ChatDelta batch to preserve chat_deltas"
        );
        ensure!(
            delta_plan.refresh_action == BackendRefreshAction::None,
            "expected pure ChatDelta batch to yield BackendRefreshAction::None, got {:?}",
            delta_plan.refresh_action
        );

        // =====================================================================
        // Item #4 Lifecycle & Race Verification:
        // 1. Mid-handshake `initialize`/`session_new` cancel & steer race -> ZERO zombie/overlapping `session/prompt`
        // 2. Offline `chat.steer` -> offline `chat.cancel` suppresses `trigger_turn` on replay
        // 3. Offline multi-send (`k1`, `k2`) replay on same thread never strands Turn #2
        // 4. Archive thread mid-stream cancels active ACP turn & rejects new sends (409 / archived)
        // 5. `chat.new_context` on virtual `thread:card:<id>` persists generation cleanly
        // =====================================================================
        {
            // (1a) Mid-handshake `chat.cancel` race during delayed `initialize`/`session/new`:
            let hs_cancel_tid = remote_call(
                world,
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Mid-handshake cancel race",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("mid-handshake cancel thread missing id")?
                .to_owned();
            let raw_hs_cancel_tid = unqualified_entity_id(&hs_cancel_tid).to_owned();
            acp.set_handshake_delay_ms(400);
            let prompts_before_hs_cancel = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(raw_hs_cancel_tid.as_str()))
                .count();
            let hs_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": hs_cancel_tid,
                    "client_request_key": format!("hs-cancel-{seed}"),
                    "text": "Cancel me while still in initialize/session_new",
                    "trigger_turn": true,
                }),
            )?;
            let hs_aid = hs_send["assistant_message_id"]
                .as_str()
                .context("hs_send missing assistant_message_id")?
                .to_owned();
            let raw_hs_aid = unqualified_entity_id(&hs_aid).to_owned();
            // Advance 100ms (strictly inside the 400ms handshake delay!), then cancel!
            world.advance(Duration::from_millis(100))?;
            let _ = remote_call(world, "chat.cancel", json!({ "thread_id": hs_cancel_tid }))?;
            world.wait_until(5_000, |w| {
                // [B-ORACLE] poll remote-a DB for mid-handshake cancel settlement
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_hs_cancel_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == raw_hs_aid && m.status != ChatMessageStatus::Streaming))
            })?;
            // Advance past handshake delay to ensure no zombie `session/prompt` arrives late!
            world.advance(Duration::from_millis(900))?;
            let prompts_after_hs_cancel = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(raw_hs_cancel_tid.as_str()))
                .count();
            ensure!(
                prompts_after_hs_cancel == prompts_before_hs_cancel,
                "mid-handshake chat.cancel produced a zombie session/prompt delivery! before={prompts_before_hs_cancel}, after={prompts_after_hs_cancel}"
            );

            // (1b) Mid-handshake `chat.steer` race during delayed `initialize`/`session/new`:
            let hs_steer_tid = remote_call(
                world,
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Mid-handshake steer race",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("mid-handshake steer thread missing id")?
                .to_owned();
            let raw_hs_steer_tid = unqualified_entity_id(&hs_steer_tid).to_owned();
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Steered post-handshake reply OK." }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let _ = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": hs_steer_tid,
                    "client_request_key": format!("hs-steer-1-{seed}"),
                    "text": "Initial turn still handshaking",
                    "trigger_turn": true,
                }),
            )?;
            world.advance(Duration::from_millis(100))?;
            let hs_steer_resp = remote_call(
                world,
                "chat.steer",
                json!({
                    "thread_id": hs_steer_tid,
                    "client_request_key": format!("hs-steer-2-{seed}"),
                    "text": "Steer while initial handshake in flight",
                }),
            )?;
            let hs_steer_aid = hs_steer_resp["assistant_message_id"]
                .as_str()
                .context("hs_steer missing assistant_message_id")?
                .to_owned();
            let raw_hs_steer_aid = unqualified_entity_id(&hs_steer_aid).to_owned();
            acp.set_handshake_delay_ms(0);
            world.wait_until(8_000, |w| {
                // [B-ORACLE] poll remote-a DB for mid-handshake steer completion
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_hs_steer_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == raw_hs_steer_aid && m.status == ChatMessageStatus::Completed))
            })?;
            let max_conc = acp
                .max_concurrent_prompts_by_thread()
                .get(&raw_hs_steer_tid)
                .copied()
                .unwrap_or(0);
            ensure!(
                max_conc <= 1,
                "mid-handshake steer produced overlapping session/prompt (max_concurrent={max_conc})"
            );
            world.hit("acp.mid_handshake_cancel_steer_zero_zombie");

            // (2) Offline `chat.steer` -> offline `chat.cancel` via `WebSyncEngine` suppresses
            //     `trigger_turn` on reconnect replay over turmoil TCP!
            let suppress_tid = remote_call(
                world,
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Offline steer-then-cancel suppression",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("suppress thread missing id")?
                .to_owned();
            let raw_suppress_tid = unqualified_entity_id(&suppress_tid).to_owned();
            let mut web_eng = canban_ui::web_sync::WebSyncEngine::new();
            // [B-SETUP] seed WebSyncEngine snapshot from remote-a
            web_eng.update_server_snapshot(world.server(REMOTE_HOST).unwrap().snapshot()?);
            let t_off = world.now_ms();
            let _ = web_eng
                .try_enqueue_offline(
                    "chat.steer",
                    &json!({
                        "thread_id": raw_suppress_tid,
                        "client_request_key": format!("off-steer-cancel-{seed}"),
                        "text": "Steered while offline then cancelled before reconnect",
                    }),
                    t_off,
                )
                .context("chat.steer must queue offline")??;
            let _ = web_eng
                .try_enqueue_offline(
                    "chat.cancel",
                    &json!({ "thread_id": raw_suppress_tid }),
                    t_off + 10,
                )
                .context("chat.cancel must queue offline")??;
            let prompts_before_suppress = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(raw_suppress_tid.as_str()))
                .count();
            while let Some(replay) = web_eng.next_ready_replay(world.now_ms()) {
                let resp = remote_call(world, replay.method, replay.params)?;
                let _ = web_eng.record_replay_ok(&replay.mutation_id, &resp, world.now_ms());
            }
            world.advance(Duration::from_millis(300))?;
            let prompts_after_suppress = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(raw_suppress_tid.as_str()))
                .count();
            ensure!(
                prompts_after_suppress == prompts_before_suppress,
                "offline chat.steer followed by offline chat.cancel MUST suppress trigger_turn on replay (before={prompts_before_suppress}, after={prompts_after_suppress})"
            );

            // (3) Offline multi-send (`k1`, `k2`) replay on same thread over network never strands Turn #2!
            let multi_tid = remote_call(
                world,
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Offline multi-send never strands turn 2",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("multi_tid missing id")?
                .to_owned();
            let raw_multi_tid = unqualified_entity_id(&multi_tid).to_owned();
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Multi-send reply 1." }
                })],
                inter_chunk_delay_ms: 80,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Multi-send reply 2." }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let mut multi_eng = canban_ui::web_sync::WebSyncEngine::new();
            // [B-SETUP] seed WebSyncEngine snapshot from remote-a
            multi_eng.update_server_snapshot(world.server(REMOTE_HOST).unwrap().snapshot()?);
            let k1 = format!("off-multi-k1-{seed}");
            let k2 = format!("off-multi-k2-{seed}");
            let _ = multi_eng
                .try_enqueue_offline(
                    "chat.send",
                    &json!({
                        "thread_id": raw_multi_tid,
                        "client_request_key": k1,
                        "text": "Offline turn 1",
                        "trigger_turn": true,
                    }),
                    world.now_ms(),
                )
                .context("k1 must queue offline")??;
            let _ = multi_eng
                .try_enqueue_offline(
                    "chat.send",
                    &json!({
                        "thread_id": raw_multi_tid,
                        "client_request_key": k2,
                        "text": "Offline turn 2",
                        "trigger_turn": true,
                    }),
                    world.now_ms() + 5,
                )
                .context("k2 must queue offline")??;
            // Replay FIFO through `WebSyncEngine` over real MultiHostClient -> remote-a
            // (handling transient retry if Turn #1 is active):
            let mut replayed_k2_ok = false;
            let replay_deadline = world.elapsed_ms().saturating_add(10_000);
            while multi_eng.has_queued_ops() {
                ensure!(
                    world.elapsed_ms() < replay_deadline,
                    "offline multi-send replay timed out after 10s virtual time"
                );
                if let Some(replay) = multi_eng.next_ready_replay(world.now_ms()) {
                    match remote_call(world, replay.method, replay.params) {
                        Ok(resp) => {
                            if replay.mutation_id == k2 {
                                replayed_k2_ok = true;
                            }
                            let _ = multi_eng.record_replay_ok(
                                &replay.mutation_id,
                                &resp,
                                world.now_ms(),
                            );
                        }
                        Err(err) => {
                            let _ = multi_eng.record_replay_err(
                                &replay.mutation_id,
                                &err.to_string(),
                                false,
                                world.now_ms(),
                            );
                        }
                    }
                } else {
                    world.step_once()?;
                }
            }
            ensure!(replayed_k2_ok, "k2 failed to replay cleanly");
            world.wait_until(10_000, |w| {
                // [B-ORACLE] poll remote-a DB for both multi-send turns completing
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_multi_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                let completed_bot_replies = msgs
                    .iter()
                    .filter(|m| {
                        matches!(
                            m.sender_kind,
                            canban_bots::ChatSenderKind::Bot | canban_bots::ChatSenderKind::Agent
                        ) && m.status == ChatMessageStatus::Completed
                    })
                    .count();
                let any_streaming = msgs
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming);
                Ok(completed_bot_replies >= 2 && !any_streaming)
            })?;
            let _ = assert_thread_network_matches_server_db(world, &multi_tid)?;
            world.hit("acp.offline_multi_send_and_steer_cancel_verified");

            // (4) Archiving a thread mid-stream cancels active ACP turn & rejects new sends (409 / archived)!
            let arch_tid = remote_call(
                world,
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Archive mid-stream thread",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("arch_tid missing id")?
                .to_owned();
            let raw_arch_tid = unqualified_entity_id(&arch_tid).to_owned();
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Chunk before archive..." }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Should not finish after archive" }
                    }),
                ],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
            let arch_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": arch_tid,
                    "client_request_key": format!("arch-stream-{seed}"),
                    "text": "Start streaming before archive",
                    "trigger_turn": true,
                }),
            )?;
            let arch_aid = arch_send["assistant_message_id"]
                .as_str()
                .context("arch_send missing assistant_message_id")?
                .to_owned();
            let raw_arch_aid = unqualified_entity_id(&arch_aid).to_owned();
            world.wait_until(5_000, |w| {
                // [B-ORACLE] poll remote-a DB for active ACP session
                let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
                Ok(snap
                    .acp_sessions
                    .iter()
                    .any(|s| s.thread_id == raw_arch_tid && s.state.is_active()))
            })?;
            let _ = remote_call(
                world,
                "chat.thread.update",
                json!({ "thread_id": arch_tid, "archived": true }),
            )?;
            world.wait_until(5_000, |w| {
                // [B-ORACLE] poll remote-a DB for archive cancellation settlement
                let srv = w.server(REMOTE_HOST).unwrap();
                let snap = srv.snapshot()?;
                let inactive = !snap
                    .acp_sessions
                    .iter()
                    .any(|s| s.thread_id == raw_arch_tid && s.state.is_active());
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_arch_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                let settled = msgs
                    .iter()
                    .any(|m| m.id == raw_arch_aid && m.status != ChatMessageStatus::Streaming);
                Ok(inactive && settled)
            })?;
            let rejected_err = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": arch_tid,
                    "client_request_key": format!("arch-rejected-{seed}"),
                    "text": "Must be rejected on archived thread",
                }),
            )
            .expect_err("chat.send on archived thread MUST be rejected")
            .to_string();
            ensure!(
                rejected_err.to_ascii_lowercase().contains("archived")
                    || rejected_err.contains("409"),
                "expected archived/409 rejection error, got: {rejected_err}"
            );
            world.hit("acp.archive_mid_stream_cancels_and_rejects");

            // (5) `chat.new_context` on virtual `thread:card:<id>` persists generation cleanly!
            let vcard = remote_call(
                world,
                "card.create",
                json!({
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Virtual Card NewContext {seed}"),
                    "body": "Card body",
                }),
            )?;
            let vcard_id = vcard["id"].as_str().context("vcard missing id")?.to_owned();
            let raw_vcard_id = unqualified_entity_id(&vcard_id).to_owned();
            let vcard_tid = format!("thread:card:{raw_vcard_id}");
            let nc_res = remote_call(world, "chat.new_context", json!({ "thread_id": vcard_tid }))?;
            let gen_after = nc_res["generation"].as_u64().unwrap_or(0);
            ensure!(
                gen_after >= 2,
                "chat.new_context on virtual thread:card:<id> must increment generation >= 2: {nc_res}"
            );
            let nc_res_2 =
                remote_call(world, "chat.new_context", json!({ "thread_id": vcard_tid }))?;
            let gen_after_2 = nc_res_2["generation"].as_u64().unwrap_or(0);
            ensure!(
                gen_after_2 == gen_after + 1,
                "second chat.new_context on virtual thread:card:<id> must persist & increment generation (first={gen_after}, second={gen_after_2}): {nc_res_2}"
            );
            // [B-ORACLE] verify virtual card thread persisted in remote-a snapshot
            let snap_after_nc = world.server(REMOTE_HOST).unwrap().snapshot()?;
            ensure!(
                snap_after_nc.chat_threads.iter().any(|t| t.id == vcard_tid),
                "virtual card thread '{vcard_tid}' must be materialized and persisted after chat.new_context"
            );
            world.hit("acp.card_thread_new_context_persisted");
        }

        // 10. Warm ACP session preservation across clean `chat.steer` / `chat.cancel`,
        //     bounded-timeout fallback respawn on hung cancel, and `chat.new_context` eviction.
        {
            let warm_tid = remote_call(
                world,
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Warm cancel & steer {seed}"),
                    "acp_agent": "pi",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("warm cancel thread missing id")?
                .to_owned();
            let raw_warm_tid = unqualified_entity_id(&warm_tid).to_owned();

            // Establish initial warm ACP child process on `warm_tid`.
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Warm session established." }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let init_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": warm_tid,
                    "client_request_key": format!("warm-init-{seed}"),
                    "text": "Initialize warm ACP process",
                }),
            )?;
            let raw_init_aid = unqualified_entity_id(
                init_send["assistant_message_id"]
                    .as_str()
                    .context("warm init missing assistant_message_id")?,
            )
            .to_owned();
            world.wait_until(10_000, |w| {
                // [B-ORACLE] poll remote-a DB for initial warm turn completion
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == raw_init_aid && m.status == ChatMessageStatus::Completed))
            })?;

            let warm_provider_sid = {
                // [B-ORACLE] inspect provider_session_id for warm_tid
                let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
                snap.acp_sessions
                    .iter()
                    .find(|s| s.thread_id == raw_warm_tid)
                    .and_then(|s| s.provider_session_id.clone())
                    .context("expected provider_session_id on warm_tid")?
            };
            let extract_mcp_token = |psid: &str| -> Result<String> {
                let rec = acp
                    .session_record(psid)
                    .context("SimAcpSessionRecord missing for warm_tid")?;
                rec.mcp_servers
                    .iter()
                    .flat_map(|s| s.env.iter())
                    .find(|e| e.name == "CANBAN_MCP_TOKEN")
                    .map(|e| e.value.clone())
                    .context("CANBAN_MCP_TOKEN missing in ACP session mcp_servers")
            };
            let warm_mcp_token = extract_mcp_token(&warm_provider_sid)?;
            {
                // [B-ORACLE] verify initial MCP token is valid before steer/cancel
                let resp = world
                    .server(REMOTE_HOST)
                    .unwrap()
                    .mcp_call_in_process(
                        &warm_mcp_token,
                        mcp_tool_call(700, "canban_list_needs_you", json!({})),
                    )
                    .context("initial warm MCP call returned None")?;
                ensure!(
                    resp.error.is_none(),
                    "initial warm MCP token should be valid, got: {resp:?}"
                );
            }

            // (10a) Warm `chat.steer` reuses the EXACT same ACP child process and MCP token.
            let conns_before_steer = acp.state().lock().unwrap().connections;
            let loads_before_steer = acp
                .session_record(&warm_provider_sid)
                .map_or(0, |r| r.load_count);
            let cancels_before_steer = acp.state().lock().unwrap().received_cancels.len();

            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Slow turn streaming..." }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": " SHOULD_BE_CANCELLED" }
                    }),
                ],
                inter_chunk_delay_ms: 4_000,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Steered cleanly on warm ACP child." }
                })],
                ..SimAcpScriptedTurn::default()
            });

            let slow_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": warm_tid,
                    "client_request_key": format!("warm-steer-slow-{seed}"),
                    "text": "Start slow streaming turn for warm steer",
                }),
            )?;
            let raw_slow_aid = unqualified_entity_id(
                slow_send["assistant_message_id"]
                    .as_str()
                    .context("warm slow send missing assistant_message_id")?,
            )
            .to_owned();
            world.wait_until(10_000, |w| {
                // [B-ORACLE] wait until slow turn emits first partial chunk while Streaming
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == raw_slow_aid
                        && m.status == ChatMessageStatus::Streaming
                        && m.parts.iter().any(|p| match p {
                            ChatContentPart::Text { text } => text.contains("Slow turn streaming"),
                            _ => false,
                        })
                }))
            })?;

            let warm_steer_res = remote_call(
                world,
                "chat.steer",
                json!({
                    "thread_id": warm_tid,
                    "client_request_key": format!("warm-steer-next-{seed}"),
                    "text": "Steer onto warm child without cold respawn",
                }),
            )?;
            ensure!(
                warm_steer_res["steered"].as_bool() == Some(true)
                    && warm_steer_res["cancelled_previous"].as_bool() == Some(true),
                "expected warm chat.steer to cancel active turn: {warm_steer_res}"
            );
            let raw_steered_aid = unqualified_entity_id(
                warm_steer_res["assistant_message_id"]
                    .as_str()
                    .context("warm steer missing assistant_message_id")?,
            )
            .to_owned();
            world.wait_until(10_000, |w| {
                // [B-ORACLE] poll remote-a DB for steered turn completion
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == raw_steered_aid && m.status == ChatMessageStatus::Completed))
            })?;

            let conns_after_steer = acp.state().lock().unwrap().connections;
            let loads_after_steer = acp
                .session_record(&warm_provider_sid)
                .map_or(0, |r| r.load_count);
            let cancels_after_steer = acp.state().lock().unwrap().received_cancels.len();
            let max_conc_steer = acp
                .max_concurrent_prompts_by_thread()
                .get(&raw_warm_tid)
                .copied()
                .unwrap_or(0);
            ensure!(
                cancels_after_steer == cancels_before_steer + 1,
                "warm chat.steer must send session/cancel (before={cancels_before_steer}, after={cancels_after_steer})"
            );
            ensure!(
                conns_after_steer == conns_before_steer,
                "warm chat.steer MUST reuse existing ACP process without cold respawn (before={conns_before_steer}, after={conns_after_steer})"
            );
            ensure!(
                loads_after_steer == loads_before_steer,
                "warm chat.steer MUST NOT run session/load (before={loads_before_steer}, after={loads_after_steer})"
            );
            ensure!(
                max_conc_steer <= 1,
                "warm chat.steer MUST serialize prompts with zero dual-process race (max_concurrent={max_conc_steer})"
            );
            {
                // [B-ORACLE] verify preserved MCP token still works after warm steer
                let resp = world
                    .server(REMOTE_HOST)
                    .unwrap()
                    .mcp_call_in_process(
                        &warm_mcp_token,
                        mcp_tool_call(701, "canban_list_needs_you", json!({})),
                    )
                    .context("post-steer warm MCP call returned None")?;
                ensure!(
                    resp.error.is_none(),
                    "preserved MCP token MUST still work after warm chat.steer, got: {resp:?}"
                );
            }
            let _ = assert_thread_network_matches_server_db(world, &warm_tid)?;
            world.hit("acp.warm_session_reused_on_steer");

            // (10b) Warm `chat.cancel` + subsequent `chat.send` reuses the EXACT same ACP process.
            let conns_before_cancel = acp.state().lock().unwrap().connections;
            let loads_before_cancel = acp
                .session_record(&warm_provider_sid)
                .map_or(0, |r| r.load_count);
            let cancels_before_cancel = acp.state().lock().unwrap().received_cancels.len();

            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Cancellable warm turn..." }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": " SHOULD_NOT_FINISH" }
                    }),
                ],
                inter_chunk_delay_ms: 4_000,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Follow-up after warm cancel." }
                })],
                ..SimAcpScriptedTurn::default()
            });

            let cancel_slow_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": warm_tid,
                    "client_request_key": format!("warm-cancel-slow-{seed}"),
                    "text": "Start slow turn for warm cancel",
                }),
            )?;
            let raw_cancel_slow_aid = unqualified_entity_id(
                cancel_slow_send["assistant_message_id"]
                    .as_str()
                    .context("warm cancel slow send missing assistant_message_id")?,
            )
            .to_owned();
            world.wait_until(10_000, |w| {
                // [B-ORACLE] wait until slow turn emits first chunk while Streaming
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == raw_cancel_slow_aid
                        && m.status == ChatMessageStatus::Streaming
                        && m.parts.iter().any(|p| match p {
                            ChatContentPart::Text { text } => {
                                text.contains("Cancellable warm turn")
                            }
                            _ => false,
                        })
                }))
            })?;

            let _ = remote_call(world, "chat.cancel", json!({ "thread_id": warm_tid }))?;
            world.wait_until(10_000, |w| {
                // [B-ORACLE] wait until cancelled message is Interrupted
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == raw_cancel_slow_aid && m.status == ChatMessageStatus::Interrupted
                }))
            })?;
            world.advance(Duration::from_millis(50))?;

            let post_cancel_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": warm_tid,
                    "client_request_key": format!("warm-post-cancel-{seed}"),
                    "text": "Send follow-up after warm cancel",
                }),
            )?;
            let raw_post_cancel_aid = unqualified_entity_id(
                post_cancel_send["assistant_message_id"]
                    .as_str()
                    .context("post-cancel send missing assistant_message_id")?,
            )
            .to_owned();
            world.wait_until(10_000, |w| {
                // [B-ORACLE] wait until follow-up turn completes
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == raw_post_cancel_aid && m.status == ChatMessageStatus::Completed
                }))
            })?;

            let conns_after_cancel = acp.state().lock().unwrap().connections;
            let loads_after_cancel = acp
                .session_record(&warm_provider_sid)
                .map_or(0, |r| r.load_count);
            let cancels_after_cancel = acp.state().lock().unwrap().received_cancels.len();
            ensure!(
                cancels_after_cancel == cancels_before_cancel + 1,
                "warm chat.cancel must send session/cancel (before={cancels_before_cancel}, after={cancels_after_cancel})"
            );
            ensure!(
                conns_after_cancel == conns_before_cancel,
                "chat.cancel + chat.send MUST reuse warm ACP process (before={conns_before_cancel}, after={conns_after_cancel})"
            );
            ensure!(
                loads_after_cancel == loads_before_cancel,
                "chat.cancel + chat.send MUST NOT run session/load (before={loads_before_cancel}, after={loads_after_cancel})"
            );
            {
                // [B-ORACLE] verify preserved MCP token still works after warm cancel + send
                let resp = world
                    .server(REMOTE_HOST)
                    .unwrap()
                    .mcp_call_in_process(
                        &warm_mcp_token,
                        mcp_tool_call(702, "canban_list_needs_you", json!({})),
                    )
                    .context("post-cancel warm MCP call returned None")?;
                ensure!(
                    resp.error.is_none(),
                    "preserved MCP token MUST still work after warm chat.cancel, got: {resp:?}"
                );
            }
            world.hit("acp.warm_session_reused_on_cancel");

            // (10c) Hung cancel past the 30s settle timeout falls back cleanly to evict + respawn + `session/load`.
            let conns_before_hung = acp.state().lock().unwrap().connections;
            let loads_before_hung = acp
                .session_record(&warm_provider_sid)
                .map_or(0, |r| r.load_count);
            // [B-SETUP] arm failpoint simulating an unresponsive ACP child ignoring session/cancel
            world.failpoints(REMOTE_HOST).arm(
                "acp.cancel.drop_wire_notification",
                FailpointAction::FailOnce(
                    "simulate unresponsive ACP child ignoring session/cancel".into(),
                ),
            );
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Hung turn before timeout..." }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": " SHOULD_NEVER_ARRIVE" }
                    }),
                ],
                inter_chunk_delay_ms: 60_000,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Recovered cleanly via bounded timeout respawn + session/load." }
                })],
                ..SimAcpScriptedTurn::default()
            });

            let hung_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": warm_tid,
                    "client_request_key": format!("warm-hung-slow-{seed}"),
                    "text": "Start hung turn that ignores cancel",
                }),
            )?;
            let raw_hung_aid = unqualified_entity_id(
                hung_send["assistant_message_id"]
                    .as_str()
                    .context("hung send missing assistant_message_id")?,
            )
            .to_owned();
            world.wait_until(10_000, |w| {
                // [B-ORACLE] wait until hung turn emits first partial chunk while Streaming
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == raw_hung_aid
                        && m.status == ChatMessageStatus::Streaming
                        && m.parts.iter().any(|p| match p {
                            ChatContentPart::Text { text } => {
                                text.contains("Hung turn before timeout")
                            }
                            _ => false,
                        })
                }))
            })?;

            let hung_steer_res = remote_call(
                world,
                "chat.steer",
                json!({
                    "thread_id": warm_tid,
                    "client_request_key": format!("warm-hung-steer-{seed}"),
                    "text": "Steer past hung cancel via bounded 30s timeout fallback",
                }),
            )?;
            let raw_hung_steered_aid = unqualified_entity_id(
                hung_steer_res["assistant_message_id"]
                    .as_str()
                    .context("hung steer missing assistant_message_id")?,
            )
            .to_owned();
            // Must settle shortly after the 30_000ms virtual-clock settle timeout (well under 40s).
            world.wait_until(40_000, |w| {
                // [B-ORACLE] poll remote-a DB for timeout-fallback steered turn completion
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_warm_tid, "limit": 30 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs.iter().any(|m| {
                    m.id == raw_hung_steered_aid && m.status == ChatMessageStatus::Completed
                }))
            })?;
            world.failpoints(REMOTE_HOST).clear();

            let conns_after_hung = acp.state().lock().unwrap().connections;
            let loads_after_hung = acp
                .session_record(&warm_provider_sid)
                .map_or(0, |r| r.load_count);
            ensure!(
                conns_after_hung == conns_before_hung + 1,
                "hung cancel timeout MUST evict and respawn exactly 1 fresh ACP process (before={conns_before_hung}, after={conns_after_hung})"
            );
            ensure!(
                loads_after_hung == loads_before_hung + 1,
                "hung cancel respawn MUST resume via session/load (before={loads_before_hung}, after={loads_after_hung})"
            );
            {
                // [B-ORACLE] old MCP token from evicted hung session MUST be revoked
                let old_resp = world
                    .server(REMOTE_HOST)
                    .unwrap()
                    .mcp_call_in_process(
                        &warm_mcp_token,
                        mcp_tool_call(703, "canban_list_needs_you", json!({})),
                    )
                    .context("old evicted MCP call returned None")?;
                ensure!(
                    old_resp.error.is_some(),
                    "evicted hung session MCP token MUST be revoked, got: {old_resp:?}"
                );
                // And the newly respawned session's MCP token MUST work!
                let respawned_mcp_token = acp
                    .state()
                    .lock()
                    .unwrap()
                    .launched_configs
                    .last()
                    .and_then(|cfg| cfg.mcp_bridge.as_ref())
                    .map(|b| b.mcp_token.clone())
                    .context("respawned AcpLaunchConfig missing mcp_bridge token")?;
                ensure!(
                    respawned_mcp_token != warm_mcp_token,
                    "respawned ACP session must receive a fresh MCP token"
                );
                let new_resp = world
                    .server(REMOTE_HOST)
                    .unwrap()
                    .mcp_call_in_process(
                        &respawned_mcp_token,
                        mcp_tool_call(704, "canban_list_needs_you", json!({})),
                    )
                    .context("respawned MCP call returned None")?;
                ensure!(
                    new_resp.error.is_none(),
                    "respawned ACP session MCP token MUST be valid, got: {new_resp:?}"
                );

                // Warm ACP session MCP tokens are strictly process-bound (no wall-clock TTL):
                // advancing well past the former 2h TTL must NOT expire an active warm token.
                world.advance(Duration::from_secs(3 * 60 * 60))?;
                let long_lived_resp = world
                    .server(REMOTE_HOST)
                    .unwrap()
                    .mcp_call_in_process(
                        &respawned_mcp_token,
                        mcp_tool_call(7041, "canban_list_needs_you", json!({})),
                    )
                    .context("long-lived warm MCP call returned None")?;
                ensure!(
                    long_lived_resp.error.is_none(),
                    "process-bound warm ACP session MCP token MUST NOT expire after 3h, got: {long_lived_resp:?}"
                );

                // (10d) `chat.new_context` STILL evicts warm session and revokes MCP token.
                let conns_before_nc = acp.state().lock().unwrap().connections;
                let _ = remote_call(world, "chat.new_context", json!({ "thread_id": warm_tid }))?;
                ensure!(
                    !world
                        .server(REMOTE_HOST)
                        .unwrap()
                        .has_live_acp_session(&raw_warm_tid),
                    "chat.new_context MUST evict warm live session"
                );
                let nc_revoked_resp = world
                    .server(REMOTE_HOST)
                    .unwrap()
                    .mcp_call_in_process(
                        &respawned_mcp_token,
                        mcp_tool_call(705, "canban_list_needs_you", json!({})),
                    )
                    .context("post-new_context MCP call returned None")?;
                ensure!(
                    nc_revoked_resp.error.is_some(),
                    "chat.new_context MUST revoke warm session MCP token, got: {nc_revoked_resp:?}"
                );
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Fresh context after eviction." }
                    })],
                    ..SimAcpScriptedTurn::default()
                });
                let nc_send = remote_call(
                    world,
                    "chat.send",
                    json!({
                        "thread_id": warm_tid,
                        "client_request_key": format!("warm-nc-send-{seed}"),
                        "text": "Fresh turn after new_context",
                    }),
                )?;
                let raw_nc_aid = unqualified_entity_id(
                    nc_send["assistant_message_id"]
                        .as_str()
                        .context("nc send missing assistant_message_id")?,
                )
                .to_owned();
                world.wait_until(10_000, |w| {
                    // [B-ORACLE] wait for post-new_context turn completion
                    let srv = w.server(REMOTE_HOST).unwrap();
                    let list = srv.call(
                        "chat.messages.list",
                        json!({ "thread_id": raw_warm_tid, "limit": 30 }),
                    )?;
                    let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                    Ok(msgs
                        .iter()
                        .any(|m| m.id == raw_nc_aid && m.status == ChatMessageStatus::Completed))
                })?;
                let conns_after_nc = acp.state().lock().unwrap().connections;
                ensure!(
                    conns_after_nc == conns_before_nc + 1,
                    "chat.new_context MUST force a fresh ACP spawn (before={conns_before_nc}, after={conns_after_nc})"
                );
            }
            world.hit("acp.cancel_fallback_respawn_verified");
            oracle.check_step_invariants(world)?;
        }

        // 11. Backend ACP permission ActionCard UX regression:
        //     - `extract_permission_body` populates command/path preview,
        //     - strips `"Permission required:"` prefix from `title`,
        //     - maps `allow_once`->`primary`, `allow_always`->`secondary`, `reject_*`->`danger`,
        //     - NEVER leaks sensitive keys (`token`/`secret`/`password`/`api_key`) into `body`.
        {
            let perm_ux_tid = remote_call(
                world,
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Permission ActionCard UX {seed}"),
                }),
            )?["thread"]["id"]
                .as_str()
                .context("perm_ux thread missing id")?
                .to_owned();
            let raw_perm_ux_tid = unqualified_entity_id(&perm_ux_tid).to_owned();

            // 11a. Command preview + title stripping + option styles.
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Command permission completed." }
                })],
                permission_request: Some(SimAcpPermissionSpec {
                    tool_call: json!({
                        "toolCallId": "tc-perm-cmd-1",
                        "title": "Run workspace tests",
                        "rawInput": { "command": "cargo test --workspace" }
                    }),
                    options: vec![
                        canban_acp::AcpPermissionOption {
                            option_id: "allow_once".to_owned(),
                            name: "Allow once".to_owned(),
                            kind: "allow_once".to_owned(),
                        },
                        canban_acp::AcpPermissionOption {
                            option_id: "allow_always".to_owned(),
                            name: "Always allow".to_owned(),
                            kind: "allow_always".to_owned(),
                        },
                        canban_acp::AcpPermissionOption {
                            option_id: "reject_once".to_owned(),
                            name: "Reject".to_owned(),
                            kind: "reject_once".to_owned(),
                        },
                    ],
                }),
                ..SimAcpScriptedTurn::default()
            });
            let cmd_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": perm_ux_tid,
                    "client_request_key": format!("perm-ux-cmd-{seed}"),
                    "text": "Run workspace test suite",
                }),
            )?;
            let raw_cmd_aid = unqualified_entity_id(
                cmd_send["assistant_message_id"]
                    .as_str()
                    .context("perm-ux-cmd missing assistant_message_id")?,
            )
            .to_owned();
            let mut cmd_card = None;
            world.wait_until(10_000, |w| {
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_perm_ux_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                for msg in &msgs {
                    if msg.id == raw_cmd_aid {
                        for part in &msg.parts {
                            if let ChatContentPart::ActionCard(card) = part {
                                cmd_card = Some(card.clone());
                                return Ok(true);
                            }
                        }
                    }
                }
                Ok(false)
            })?;
            let cmd_card = cmd_card.context("missing command permission ActionCard")?;
            ensure!(
                cmd_card.title == "Run workspace tests"
                    && !cmd_card.title.starts_with("Permission required:"),
                "permission ActionCard title must strip 'Permission required:' prefix, got {:?}",
                cmd_card.title
            );
            ensure!(
                cmd_card.body == "cargo test --workspace",
                "permission ActionCard body must extract command preview, got {:?}",
                cmd_card.body
            );
            let style_of = |id: &str| -> Option<&str> {
                cmd_card
                    .options
                    .iter()
                    .find(|o| o.id == id)
                    .and_then(|o| o.style.as_deref())
            };
            ensure!(
                style_of("allow_once") == Some("primary")
                    && style_of("allow_always") == Some("secondary")
                    && style_of("reject_once") == Some("danger"),
                "permission ActionCard option styles must map allow_once->primary, allow_always->secondary, reject_once->danger; got {:?}",
                cmd_card.options
            );
            let cmd_action_id = cmd_card.action_id.clone();
            remote_call(
                world,
                "action.resolve",
                json!({
                    "action_id": cmd_action_id,
                    "decision": "approve",
                    "option_id": "allow_once",
                    "decision_label": "Allow once",
                }),
            )?;
            world.wait_until(10_000, |w| {
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_perm_ux_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == raw_cmd_aid && m.status == ChatMessageStatus::Completed))
            })?;

            // 11b. Sensitive key redaction in `extract_permission_body`.
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Secret redaction turn completed." }
                })],
                permission_request: Some(SimAcpPermissionSpec {
                    tool_call: json!({
                        "toolCallId": "tc-perm-secret-1",
                        "title": "Deploy service",
                        "rawInput": {
                            "token": "tok-super-secret-1",
                            "secret": "sec-super-secret-2",
                            "password": "pw-super-secret-3",
                            "api_key": "sk-super-secret-4",
                            "env": "staging"
                        }
                    }),
                    options: vec![
                        canban_acp::AcpPermissionOption {
                            option_id: "allow_once".to_owned(),
                            name: "Allow once".to_owned(),
                            kind: "allow_once".to_owned(),
                        },
                        canban_acp::AcpPermissionOption {
                            option_id: "reject_always".to_owned(),
                            name: "Always deny".to_owned(),
                            kind: "reject_always".to_owned(),
                        },
                    ],
                }),
                ..SimAcpScriptedTurn::default()
            });
            let sec_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": perm_ux_tid,
                    "client_request_key": format!("perm-ux-secret-{seed}"),
                    "text": "Deploy to staging",
                }),
            )?;
            let raw_sec_aid = unqualified_entity_id(
                sec_send["assistant_message_id"]
                    .as_str()
                    .context("perm-ux-secret missing assistant_message_id")?,
            )
            .to_owned();
            let mut sec_card = None;
            world.wait_until(10_000, |w| {
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_perm_ux_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                for msg in &msgs {
                    if msg.id == raw_sec_aid {
                        for part in &msg.parts {
                            if let ChatContentPart::ActionCard(card) = part {
                                sec_card = Some(card.clone());
                                return Ok(true);
                            }
                        }
                    }
                }
                Ok(false)
            })?;
            let sec_card = sec_card.context("missing sensitive-redaction permission ActionCard")?;
            ensure!(
                sec_card.body.contains("env=staging"),
                "permission ActionCard body must preserve non-sensitive fields (env=staging), got {:?}",
                sec_card.body
            );
            for forbidden in [
                "tok-super-secret-1",
                "sec-super-secret-2",
                "pw-super-secret-3",
                "sk-super-secret-4",
                "token",
                "secret",
                "password",
                "api_key",
            ] {
                ensure!(
                    !sec_card.body.to_ascii_lowercase().contains(forbidden),
                    "permission ActionCard body MUST NEVER leak sensitive key/value {forbidden:?}: {:?}",
                    sec_card.body
                );
            }
            let sec_reject_style = sec_card
                .options
                .iter()
                .find(|o| o.id == "reject_always")
                .and_then(|o| o.style.as_deref());
            ensure!(
                sec_reject_style == Some("danger"),
                "reject_always must map to 'danger', got {sec_reject_style:?}"
            );
            let sec_action_id = sec_card.action_id.clone();
            remote_call(
                world,
                "action.resolve",
                json!({
                    "action_id": sec_action_id,
                    "decision": "approve",
                    "option_id": "allow_once",
                    "decision_label": "Allow once",
                }),
            )?;
            world.wait_until(10_000, |w| {
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_perm_ux_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == raw_sec_aid && m.status == ChatMessageStatus::Completed))
            })?;
            oracle.check_step_invariants(world)?;
        }

        // 12. Warm ACP session eviction on `card.archive`:
        // Create a card on `remote-a`, warm its `thread:card:{card_id}` live ACP session,
        // archive the card over real client RPC, and assert the live session is evicted with
        // zero leaked MCP bearer tokens.
        {
            let archive_dir = world.project_dir(&format!("acp-card-archive-{seed}"))?;
            let archive_proj = remote_call(
                world,
                "project.create",
                json!({
                    "name": format!("ACP Archive Evict {seed}"),
                    "directory": archive_dir,
                }),
            )?;
            let archive_pid = archive_proj["id"]
                .as_str()
                .context("archive project missing id")?
                .to_owned();
            let archive_card = world.client_call(
                "card.create",
                json!({
                    "project_id": archive_pid,
                    "title": format!("Archive Evict Card {seed}"),
                }),
                Some(&archive_pid),
            )?;
            let archive_cid = archive_card["id"]
                .as_str()
                .context("archive card missing id")?
                .to_owned();
            let archive_rev = archive_card["revision"]
                .as_u64()
                .context("archive card missing revision")?;
            let raw_archive_cid = unqualified_entity_id(&archive_cid).to_owned();
            let raw_card_tid = format!("thread:card:{raw_archive_cid}");

            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Warm card thread session ready." }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let card_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": raw_card_tid,
                    "client_request_key": format!("acp-card-archive-warm-{seed}"),
                    "text": "Warm up card ACP session before archive",
                }),
            )?;
            let raw_card_aid = unqualified_entity_id(
                card_send["assistant_message_id"]
                    .as_str()
                    .context("card warm send missing assistant_message_id")?,
            )
            .to_owned();
            world.wait_until(10_000, |w| {
                let srv = w.server(REMOTE_HOST).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": raw_card_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == raw_card_aid && m.status == ChatMessageStatus::Completed))
            })?;

            let (tokens_before, live_before) = {
                let srv = world.server(REMOTE_HOST).unwrap();
                (
                    srv.active_mcp_token_count(),
                    srv.has_live_acp_session(&raw_card_tid),
                )
            };
            ensure!(
                live_before,
                "expected warm live ACP session on {raw_card_tid} before card.archive"
            );
            ensure!(
                tokens_before >= 1,
                "expected at least 1 active MCP bearer token before card.archive, got {tokens_before}"
            );

            let _ = world.client_call(
                "card.archive",
                json!({
                    "card_id": archive_cid,
                    "revision": archive_rev,
                    "request_key": format!("acp-card-archive-{seed}"),
                }),
                Some(&archive_pid),
            )?;

            let srv = world.server(REMOTE_HOST).unwrap();
            ensure!(
                !srv.has_live_acp_session(&raw_card_tid),
                "card.archive must evict warm live ACP session for {raw_card_tid}"
            );
            ensure!(
                !srv.live_acp_session_snapshots()
                    .iter()
                    .any(|(tid, _, _, _)| tid == &raw_card_tid),
                "card.archive must remove {raw_card_tid} from live_acp_session_snapshots"
            );
            let tokens_after = srv.active_mcp_token_count();
            ensure!(
                tokens_after < tokens_before,
                "card.archive must revoke MCP bearer token for evicted card session (before={tokens_before}, after={tokens_after})"
            );
            oracle.check_step_invariants(world)?;
        }

        // 12. Native Pi (`pi --mode rpc`) binary discovery, `pi-acp` fallback, and wire-level
        //     `PiRpcSession` duplex verification (regression guard for #218).
        verify_pi_native_rpc_discovery_and_wire(world)?;
        world.hit("acp.pi_native_rpc_discovery_and_wire");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

fn verify_pi_native_rpc_discovery_and_wire(world: &mut SimWorld) -> Result<()> {
    use canban_acp::{
        AcpAgentCapabilities, AcpContentBlock, AcpEvent, AcpInitializeParams, AcpLaunchConfig,
        AcpSessionCancelParams, AcpSessionLoadParams, AcpSessionNewParams, AcpSessionPromptParams,
        AcpSessionSetModelParams, PiRpcSession, StructuredSession, parse_available_commands_update,
    };
    use std::collections::BTreeMap;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // 12a. Discovery & `acp.runtimes.list` with `pi` only, `pi-acp` only, and neither installed.
    let exec = world
        .exec_runner(REMOTE_HOST)
        .context("missing SimExec for remote-a")?;
    let empty_env = BTreeMap::new();

    exec.unregister_executable("pi");
    exec.unregister_executable("pi-acp");
    ensure!(
        canban_runtimes::find_acp_executable_with_runner(
            canban_runtimes::AcpBackendKind::Pi,
            &empty_env,
            exec.as_ref(),
        )
        .is_none(),
        "Pi must not be detected when neither 'pi' nor 'pi-acp' is installed"
    );
    {
        let srv = world.server(REMOTE_HOST).unwrap();
        let list = srv.call("acp.runtimes.list", json!({}))?;
        let pi_rt = list["runtimes"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["id"] == "pi"))
            .context("acp.runtimes.list missing 'pi' entry")?;
        ensure!(
            pi_rt["installed"].as_bool() == Some(false),
            "Pi must report installed=false when neither binary exists, got: {pi_rt}"
        );
    }

    // `pi` ONLY (no `pi-acp`) -> installed=true, binary="pi", uses_pi_rpc=true, args=["--mode", "rpc"].
    exec.register_executable("pi", "/sim/bin/pi");
    let found_pi = canban_runtimes::find_acp_executable_with_runner(
        canban_runtimes::AcpBackendKind::Pi,
        &empty_env,
        exec.as_ref(),
    )
    .context("Pi must be detected when native 'pi' is installed without 'pi-acp'")?;
    ensure!(
        found_pi.to_string_lossy() == "/sim/bin/pi",
        "expected /sim/bin/pi, got {}",
        found_pi.display()
    );
    {
        let mut cfg = AcpLaunchConfig::new(AcpBackendKind::Pi, "/sim/ws");
        cfg.program_override = Some(found_pi.to_string_lossy().into_owned());
        ensure!(
            cfg.uses_pi_rpc(),
            "native 'pi' binary must enable uses_pi_rpc()"
        );
        let spec = cfg.to_command_spec();
        ensure!(
            spec.args == vec!["--mode".to_owned(), "rpc".to_owned()],
            "native 'pi' CommandSpec args must be ['--mode', 'rpc'], got: {:?}",
            spec.args
        );
        for key in STRIPPED_ACP_ENV_KEYS {
            ensure!(
                spec.env_remove.iter().any(|k| k == key),
                "native 'pi' CommandSpec must strip env key {key}"
            );
        }
        let srv = world.server(REMOTE_HOST).unwrap();
        let list = srv.call("acp.runtimes.list", json!({}))?;
        let pi_rt = list["runtimes"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["id"] == "pi"))
            .context("acp.runtimes.list missing 'pi' entry")?;
        ensure!(
            pi_rt["installed"].as_bool() == Some(true) && pi_rt["binary"].as_str() == Some("pi"),
            "Pi must report installed=true and binary='pi' when only 'pi' is installed, got: {pi_rt}"
        );
    }

    // `pi-acp` ONLY (no `pi`) -> fallback installed=true, binary="pi-acp", uses_pi_rpc=false, args=[].
    exec.unregister_executable("pi");
    exec.register_executable("pi-acp", "/sim/bin/pi-acp");
    let found_legacy = canban_runtimes::find_acp_executable_with_runner(
        canban_runtimes::AcpBackendKind::Pi,
        &empty_env,
        exec.as_ref(),
    )
    .context("Pi must fall back to 'pi-acp' when native 'pi' is absent")?;
    ensure!(
        found_legacy.to_string_lossy() == "/sim/bin/pi-acp",
        "expected /sim/bin/pi-acp fallback, got {}",
        found_legacy.display()
    );
    {
        let mut cfg = AcpLaunchConfig::new(AcpBackendKind::Pi, "/sim/ws");
        cfg.program_override = Some(found_legacy.to_string_lossy().into_owned());
        ensure!(
            !cfg.uses_pi_rpc(),
            "legacy 'pi-acp' binary must NOT enable uses_pi_rpc()"
        );
        let spec = cfg.to_command_spec();
        ensure!(
            spec.args.is_empty(),
            "legacy 'pi-acp' CommandSpec args must be empty, got: {:?}",
            spec.args
        );
        let srv = world.server(REMOTE_HOST).unwrap();
        let list = srv.call("acp.runtimes.list", json!({}))?;
        let pi_rt = list["runtimes"]
            .as_array()
            .and_then(|arr| arr.iter().find(|r| r["id"] == "pi"))
            .context("acp.runtimes.list missing 'pi' entry")?;
        ensure!(
            pi_rt["installed"].as_bool() == Some(true)
                && pi_rt["binary"].as_str() == Some("pi-acp"),
            "Pi must report installed=true and binary='pi-acp' on legacy fallback, got: {pi_rt}"
        );
    }

    // Restore both for any subsequent quiescent checks.
    exec.register_executable("pi", "/sim/bin/pi");

    // 12b. Wire-level `PiRpcSession` over `tokio::io::duplex`.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024); // [B-INTERNAL] in-process PiRpcSession stdio pipe
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, mut server_w) = tokio::io::split(server_io);

        let recorded_cmds = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let recorded_peer = std::sync::Arc::clone(&recorded_cmds);

        let peer = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let mut sent_ui_dialog = false;
            let mut prompt_count = 0u32;
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(cmd) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                recorded_peer.lock().unwrap().push(cmd.clone());
                let cmd_type = cmd.get("type").and_then(Value::as_str).unwrap_or("");
                let req_id = cmd.get("id").and_then(Value::as_str).unwrap_or("");
                match cmd_type {
                    "extension_ui_response" => {}
                    "get_state" => {
                        if !sent_ui_dialog {
                            sent_ui_dialog = true;
                            let ui_status = json!({
                                "type": "extension_ui_request",
                                "id": "ui-status-1",
                                "method": "setStatus",
                                "statusKey": "advisor"
                            });
                            let ui_confirm = json!({
                                "type": "extension_ui_request",
                                "id": "ui-confirm-1",
                                "method": "confirm",
                                "title": "Trust?"
                            });
                            let _ = server_w
                                .write_all(format!("{ui_status}\n{ui_confirm}\n").as_bytes())
                                .await;
                        }
                        let resp = json!({
                            "id": req_id,
                            "type": "response",
                            "command": "get_state",
                            "success": true,
                            "data": {
                                "sessionId": "pi-sess-id-1",
                                "sessionFile": "/sim/pi/sessions/pi-sess-1.jsonl",
                                "thinkingLevel": "high",
                                "model": {
                                    "id": "deepseek-flash",
                                    "name": "DeepSeek V4.1 Flash",
                                    "provider": "deepseek",
                                    "reasoning": true,
                                    "thinkingLevelMap": {
                                        "low": "low",
                                        "medium": null,
                                        "high": "high",
                                        "max": "max"
                                    }
                                }
                            }
                        });
                        let _ = server_w.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    "get_available_models" => {
                        let resp = json!({
                            "id": req_id,
                            "type": "response",
                            "command": "get_available_models",
                            "success": true,
                            "data": {
                                "models": [
                                    {
                                        "id": "deepseek-flash",
                                        "name": "DeepSeek V4.1 Flash",
                                        "provider": "deepseek",
                                        "reasoning": true,
                                        "thinkingLevelMap": {
                                            "low": "low",
                                            "medium": null,
                                            "high": "high",
                                            "max": "max"
                                        }
                                    },
                                    {
                                        "id": "anthropic/claude-sonnet",
                                        "name": "Claude Sonnet",
                                        "provider": "openrouter",
                                        "reasoning": false
                                    }
                                ]
                            }
                        });
                        let _ = server_w.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    "get_commands" => {
                        let resp = json!({
                            "id": req_id,
                            "type": "response",
                            "command": "get_commands",
                            "success": true,
                            "data": {
                                "commands": [
                                    { "name": "review", "description": "Review code" }
                                ]
                            }
                        });
                        let _ = server_w.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    "set_model" | "set_thinking_level" => {
                        let resp = json!({
                            "id": req_id,
                            "type": "response",
                            "command": cmd_type,
                            "success": true,
                            "data": {}
                        });
                        let _ = server_w.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    "switch_session" => {
                        let resp = json!({
                            "id": req_id,
                            "type": "response",
                            "command": "switch_session",
                            "success": true,
                            "data": { "cancelled": false }
                        });
                        let _ = server_w.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                    "close_peer" => {
                        break;
                    }
                    "prompt" => {
                        prompt_count += 1;
                        let ack = json!({
                            "id": req_id,
                            "type": "response",
                            "command": "prompt",
                            "success": true,
                            "data": { "disposition": "started" }
                        });
                        let _ = server_w.write_all(format!("{ack}\n").as_bytes()).await;
                        if prompt_count == 1 {
                            let events = [
                                json!({
                                    "type": "message_update",
                                    "assistantMessageEvent": { "type": "thinking_delta", "contentIndex": 0, "delta": "Thinking..." }
                                }),
                                json!({
                                    "type": "tool_execution_start",
                                    "toolCallId": "tc-pi-1",
                                    "toolName": "bash",
                                    "args": { "command": "ls" }
                                }),
                                json!({
                                    "type": "tool_execution_update",
                                    "toolCallId": "tc-pi-1",
                                    "toolName": "bash",
                                    "partialResult": { "content": [{ "type": "text", "text": "part" }] }
                                }),
                                json!({
                                    "type": "tool_execution_end",
                                    "toolCallId": "tc-pi-1",
                                    "toolName": "bash",
                                    "result": { "content": [{ "type": "text", "text": "done" }] },
                                    "isError": false
                                }),
                                json!({
                                    "type": "message_update",
                                    "usage": { "input": 100, "output": 25, "cacheRead": 40, "cacheWrite": 5 },
                                    "assistantMessageEvent": { "type": "text_delta", "contentIndex": 1, "delta": "Pi RPC reply." }
                                }),
                                json!({
                                    "type": "agent_settled",
                                    "aborted": false
                                }),
                            ];
                            for ev in events {
                                let _ = server_w.write_all(format!("{ev}\n").as_bytes()).await;
                            }
                        }
                    }
                    "abort" => {
                        let ack = json!({
                            "id": req_id,
                            "type": "response",
                            "command": "abort",
                            "success": true
                        });
                        let settled = json!({
                            "type": "agent_settled",
                            "aborted": true
                        });
                        let _ = server_w
                            .write_all(format!("{ack}\n{settled}\n").as_bytes())
                            .await;
                    }
                    _ => {}
                }
                let _ = server_w.flush().await;
            }
        });

        let sess = PiRpcSession::new(client_r, client_w);
        let init = sess.initialize(AcpInitializeParams::default()).await?;
        let created = sess
            .session_new(AcpSessionNewParams {
                cwd: "/sim/ws".to_owned(),
                mcp_servers: Vec::new(),
                meta: None,
            })
            .await?;
        ensure!(
            created.session_id == "/sim/pi/sessions/pi-sess-1.jsonl",
            "session_new must return sessionFile as session_id for cold-restart switch_session, got: {}",
            created.session_id
        );
        let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
        ensure!(
            caps.supports_load && caps.supports_image && caps.models.len() == 2,
            "unexpected Pi RPC capabilities: {caps:?}"
        );
        let ds_model = caps
            .models
            .iter()
            .find(|m| m.id == "deepseek/deepseek-flash")
            .context("missing deepseek/deepseek-flash model")?;
        ensure!(
            ds_model.supported_efforts == vec!["low", "high", "max"],
            "thinkingLevelMap efforts mismatch: {:?}",
            ds_model.supported_efforts
        );

        let mut saw_commands = false;
        while let Some(ev) = sess.try_next_event() {
            if let AcpEvent::SessionUpdate(upd) = ev
                && let Some(cmds) = parse_available_commands_update(&upd.update)
                && cmds.iter().any(|c| c.name == "review")
            {
                saw_commands = true;
            }
        }
        ensure!(saw_commands, "expected available_commands_update from Pi get_commands");

        // Nested slash model ID preservation (`openrouter` + `anthropic/claude-sonnet`).
        sess.session_set_model(AcpSessionSetModelParams {
            session_id: created.session_id.clone(),
            model_id: "openrouter/anthropic/claude-sonnet".to_owned(),
        })
        .await?;
        // Switch back to deepseek-flash and verify `xhigh` maps to `max`.
        sess.session_set_model(AcpSessionSetModelParams {
            session_id: created.session_id.clone(),
            model_id: "deepseek/deepseek-flash".to_owned(),
        })
        .await?;
        sess.set_reasoning_effort(Some("xhigh".to_owned())).await?;

        // Turn 1: streaming thinking + tool + text + canonical token usage.
        let res1 = sess
            .session_prompt(AcpSessionPromptParams {
                session_id: created.session_id.clone(),
                prompt: vec![
                    AcpContentBlock::text("Hello Pi"),
                    AcpContentBlock::image(
                        "image/png",
                        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                    ),
                ],
                meta: None,
            })
            .await?;
        ensure!(
            res1.stop_reason == "end_turn",
            "expected end_turn, got {}",
            res1.stop_reason
        );
        let usage = res1
            .token_usage(AcpBackendKind::Pi)
            .context("expected canonical TokenUsage from Pi RPC prompt result")?;
        ensure!(
            usage.uncached_input_tokens == 100
                && usage.output_tokens == 25
                && usage.cached_read_tokens == 40
                && usage.cached_write_tokens == 5,
            "Pi RPC TokenUsage mismatch: {usage:?}"
        );
        let mut saw_thought = false;
        let mut saw_text = false;
        let mut saw_tool_start = false;
        let mut saw_tool_done = false;
        while let Some(ev) = sess.try_next_event() {
            if let AcpEvent::SessionUpdate(upd) = ev {
                match upd.update.get("sessionUpdate").and_then(Value::as_str) {
                    Some("agent_thought_chunk") => saw_thought = true,
                    Some("agent_message_chunk") => saw_text = true,
                    Some("tool_call") => saw_tool_start = true,
                    Some("tool_call_update")
                        if upd.update.get("status").and_then(Value::as_str)
                            == Some("completed") =>
                    {
                        saw_tool_done = true;
                    }
                    _ => {}
                }
            }
        }
        ensure!(
            saw_thought && saw_text && saw_tool_start && saw_tool_done,
            "missing streaming updates: thought={saw_thought} text={saw_text} tool_start={saw_tool_start} tool_done={saw_tool_done}"
        );

        // Turn 2: abort -> cancelled.
        let sid_for_cancel = created.session_id.clone();
        let prompt_fut = sess.session_prompt(AcpSessionPromptParams {
            session_id: created.session_id.clone(),
            prompt: vec![AcpContentBlock::text("Long task")],
            meta: None,
        });
        let cancel_fut = async {
            tokio::task::yield_now().await;
            sess.session_cancel(AcpSessionCancelParams {
                session_id: sid_for_cancel,
            })
            .await
        };
        let (res2, cancel_res) = tokio::join!(prompt_fut, cancel_fut);
        cancel_res?;
        let res2 = res2?;
        ensure!(
            res2.stop_reason == "cancelled",
            "aborted Pi RPC turn must return stop_reason='cancelled', got: {}",
            res2.stop_reason
        );

        // Session load -> switch_session.
        let loaded = sess
            .session_load(AcpSessionLoadParams {
                session_id: created.session_id.clone(),
                cwd: "/sim/ws".to_owned(),
                mcp_servers: Vec::new(),
                meta: None,
            })
            .await?;
        ensure!(
            loaded.session_id == "/sim/pi/sessions/pi-sess-1.jsonl",
            "session_load returned unexpected session_id: {}",
            loaded.session_id
        );

        // Verify peer observed auto-cancelled extension UI dialog, nested model ID split, and xhigh->max.
        let cmds = recorded_cmds.lock().unwrap().clone();
        ensure!(
            cmds.iter().any(|c| {
                c["type"] == "extension_ui_response"
                    && c["id"] == "ui-confirm-1"
                    && c["cancelled"] == true
            }),
            "PiRpcSession must auto-cancel interactive extension_ui_request dialogs"
        );
        ensure!(
            cmds.iter().any(|c| {
                c["type"] == "set_model"
                    && c["provider"] == "openrouter"
                    && c["modelId"] == "anthropic/claude-sonnet"
            }),
            "PiRpcSession must preserve nested '/' in modelId when splitting provider/modelId"
        );
        ensure!(
            cmds.iter().any(|c| {
                c["type"] == "set_thinking_level" && c["level"] == "max"
            }),
            "PiRpcSession must map canonical 'xhigh' to 'max' when model advertises 'max' without 'xhigh'"
        );

        // Trigger unexpected peer EOF (simulated subprocess crash) while `sess` is still alive
        // and verify `next_event()` yields `Some(AcpEvent::Closed { .. })` instead of hanging.
        peer.abort();
        let _ = peer.await;
        let closed_ev = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match sess.next_event().await {
                    Some(AcpEvent::Closed { reason }) => return Some(reason),
                    Some(_) => continue,
                    None => return None,
                }
            }
        })
        .await
        .context("PiRpcSession::next_event() hung after peer EOF instead of emitting Closed")?;
        ensure!(
            closed_ev.is_some(),
            "PiRpcSession must emit AcpEvent::Closed on peer EOF"
        );

        drop(sess);
        Ok::<(), anyhow::Error>(())
    })?;

    Ok(())
}
