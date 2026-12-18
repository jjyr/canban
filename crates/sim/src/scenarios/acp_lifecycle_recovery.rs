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
use canban_transport::TcpAuthMode;
use canban_types::{AppEvent, FailpointAction};
use canban_ui::{BackendRefreshAction, backend::BackendEvent, plan_backend_events};
use serde_json::json;

use crate::{
    acp_fake::{
        FP_ACP_CANCEL_RACE, FP_ACP_MID_STREAM_EOF, FP_ACP_PARTIAL_CHUNKS, SimAcpPermissionSpec,
        SimAcpScriptedTurn,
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
        let msgs4: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let assistant4 = msgs4
            .iter()
            .find(|m| m.id == aid4)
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

        let send_pre_steer = world.server_call(
            "local-server",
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

        // Wait until the first partial chunk is persisted while still Streaming.
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs.iter().any(|m| {
                m.id == aid_pre
                    && m.status == ChatMessageStatus::Streaming
                    && m.parts.iter().any(|p| match p {
                        ChatContentPart::Text { text } => {
                            text.contains("Partial answer before steer")
                        }
                        _ => false,
                    })
            }))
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
        let steer_res = world.server_call("local-server", "chat.steer", steer_params.clone())?;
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

        // Duplicate `chat.steer` with identical `client_request_key` must be idempotent
        // and MUST NOT cancel the newly launched steering turn!
        let steer_dup = world.server_call("local-server", "chat.steer", steer_params)?;
        ensure!(
            steer_dup["idempotent"].as_bool() == Some(true)
                && steer_dup["created"].as_bool() == Some(false)
                && steer_dup["cancelled_previous"].as_bool() == Some(false),
            "duplicate chat.steer key must be idempotent without cancelling active turn: {steer_dup}"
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
                .any(|m| m.id == aid_steered && m.status == ChatMessageStatus::Completed))
        })?;

        let msgs_after_steer: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let pre_msg = msgs_after_steer
            .iter()
            .find(|m| m.id == aid_pre)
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
        let steered_user_msg = msgs_after_steer
            .iter()
            .find(|m| m.id == steered_user_msg_id)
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
            .find(|m| m.id == aid_steered)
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
        let img_only_res = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == aid_img_only && m.status == ChatMessageStatus::Completed))
        })?;

        // Renaming Chief via `bot.update` updates both `bots.name` and `chat_threads.title`.
        let renamed = format!("Jarvis-{seed}");
        world.server_call(
            "local-server",
            "bot.update",
            json!({
                "bot_id": CHIEF_BOT_ID,
                "name": renamed,
            }),
        )?;
        let snap_after_rename = world.server("local-server").unwrap().snapshot()?;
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
        let created_custom = world.server_call(
            "local-server",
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
        let retired_project = world
            .server_call(
                "local-server",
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
        let _ = world
            .server_call(
                "local-server",
                "bot.delete",
                json!({ "bot_id": canban_bots::MAIN_BOT_ID }),
            )
            .expect_err("bot.delete on built-in main must be rejected");
        let _ = world
            .server_call(
                "local-server",
                "bot.update",
                json!({ "bot_id": canban_bots::MAIN_BOT_ID, "enabled": false }),
            )
            .expect_err("disabling built-in main must be rejected");
        world.server_call(
            "local-server",
            "bot.delete",
            json!({ "bot_id": custom_bot_id }),
        )?;
        let bad_conv = world.server_call(
            "local-server",
            "chat.thread.create",
            json!({ "title": "MissingProfileConv" }),
        )?;
        let bad_thread_id = bad_conv["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread.id")?
            .to_owned();
        let bad_send = world.server_call(
            "local-server",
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
        let agy_conv = world.server_call(
            "local-server",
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
        let launches_before_agy = acp.state().lock().unwrap().launched_configs.len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Agy ACP turn succeeded." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let agy_send = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": agy_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == agy_aid && m.status == ChatMessageStatus::Completed))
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
        let codex_conv = world.server_call(
            "local-server",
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
        let codex_send = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": codex_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == codex_aid && m.status == ChatMessageStatus::Completed))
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
                .find(|t| t.thread_id.as_deref() == Some(codex_thread_id.as_str()))
                .context("codex turn/start must populate _meta.canban.thread_id in SimAcpPromptTelemetry")?;
            ensure!(
                codex_tel.trigger_message_id.is_some() && codex_tel.client_request_key.is_some(),
                "codex turn/start must populate _meta.canban.trigger_message_id and client_request_key: {codex_tel:?}"
            );
        }
        let codex_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": codex_thread_id, "limit": 20 }),
            )?["messages"]
                .clone(),
        )?;
        let codex_assistant = codex_msgs
            .iter()
            .find(|m| m.id == codex_aid)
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
        let agy_sub_send = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": agy_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == agy_sub_aid && m.status == ChatMessageStatus::Completed))
        })?;
        let agy_sub_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": agy_thread_id, "limit": 20 }),
            )?["messages"]
                .clone(),
        )?;
        let agy_sub_assistant = agy_sub_msgs
            .iter()
            .find(|m| m.id == agy_sub_aid)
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
            let snap = world.server("local-server").unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == agy_thread_id)
                .and_then(|s| s.provider_session_id.clone())
                .context("expected provider_session_id for agy_thread_id before session/load")?
        };
        let _ = world.server_call(
            "local-server",
            "chat.cancel",
            json!({ "thread_id": agy_thread_id }),
        )?;
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Fresh agy reply after session/load." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let agy_reload_send = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": agy_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == agy_reload_aid && m.status == ChatMessageStatus::Completed))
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
        let agy_reload_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": agy_thread_id, "limit": 20 }),
            )?["messages"]
                .clone(),
        )?;
        let agy_reload_assistant = agy_reload_msgs
            .iter()
            .find(|m| m.id == agy_reload_aid)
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
        let codex_sub_send = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": codex_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == codex_sub_aid && m.status == ChatMessageStatus::Completed))
        })?;
        let codex_sub_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": codex_thread_id, "limit": 20 }),
            )?["messages"]
                .clone(),
        )?;
        let codex_sub_assistant = codex_sub_msgs
            .iter()
            .find(|m| m.id == codex_sub_aid)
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

        // 7. End-to-End Desktop Live Chat Push (`open_async_subscribe`) & Multi-Turn Warm Session
        //    ACP Payload Deduplication Verification.
        let local_pubkey = world
            .servers
            .get("local-server")
            .and_then(|s| s.server_pubkey())
            .context("local-server server_pubkey missing")?;
        let client_kp = world.client_keypair("ui-client")?;
        let live_transport = world.connect_raw_transport(
            &format!("local-server:{}", crate::world::SIM_PORT),
            client_kp,
            Some(local_pubkey),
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

        let live_conv = world.server_call(
            "local-server",
            "chat.thread.create",
            json!({
                "title": format!("Desktop Live Chat Conv {seed}"),
            }),
        )?;
        let live_thread_id = live_conv["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread.id")?
            .to_owned();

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
        let live_send1 = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": live_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == live_aid1 && m.status == ChatMessageStatus::Completed))
        })?;

        let live_provider_sid = {
            let snap = world.server("local-server").unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == live_thread_id)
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
        let live_send2 = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": live_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == live_aid2 && m.status == ChatMessageStatus::Completed))
        })?;

        // Turn 3 (warm, same ACP session).
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm turn 3 completed cleanly." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let live_send3 = world.server_call(
            "local-server",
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
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": live_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == live_aid3 && m.status == ChatMessageStatus::Completed))
        })?;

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
        let live_tid_wait = live_thread_id.clone();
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
                && thread_id == &live_thread_id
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
                    host_id: "local".to_owned(),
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
            .find(|m| m.id == live_aid1)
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
                    host_id: "local".to_owned(),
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
            let hs_cancel_tid = world.server_call(
                "local-server",
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Mid-handshake cancel race",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("mid-handshake cancel thread missing id")?
                .to_owned();
            acp.set_handshake_delay_ms(400);
            let prompts_before_hs_cancel = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(hs_cancel_tid.as_str()))
                .count();
            let hs_send = world.server_call(
                "local-server",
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
            // Advance 100ms (strictly inside the 400ms handshake delay!), then cancel!
            world.advance(Duration::from_millis(100))?;
            let _ = world.server_call(
                "local-server",
                "chat.cancel",
                json!({ "thread_id": hs_cancel_tid }),
            )?;
            world.wait_until(5_000, |w| {
                let srv = w.server("local-server").unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": hs_cancel_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == hs_aid && m.status != ChatMessageStatus::Streaming))
            })?;
            // Advance past handshake delay to ensure no zombie `session/prompt` arrives late!
            world.advance(Duration::from_millis(900))?;
            let prompts_after_hs_cancel = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(hs_cancel_tid.as_str()))
                .count();
            ensure!(
                prompts_after_hs_cancel == prompts_before_hs_cancel,
                "mid-handshake chat.cancel produced a zombie session/prompt delivery! before={prompts_before_hs_cancel}, after={prompts_after_hs_cancel}"
            );

            // (1b) Mid-handshake `chat.steer` race during delayed `initialize`/`session/new`:
            let hs_steer_tid = world.server_call(
                "local-server",
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Mid-handshake steer race",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("mid-handshake steer thread missing id")?
                .to_owned();
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Steered post-handshake reply OK." }
                })],
                ..SimAcpScriptedTurn::default()
            });
            let _ = world.server_call(
                "local-server",
                "chat.send",
                json!({
                    "thread_id": hs_steer_tid,
                    "client_request_key": format!("hs-steer-1-{seed}"),
                    "text": "Initial turn still handshaking",
                    "trigger_turn": true,
                }),
            )?;
            world.advance(Duration::from_millis(100))?;
            let hs_steer_resp = world.server_call(
                "local-server",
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
            acp.set_handshake_delay_ms(0);
            world.wait_until(8_000, |w| {
                let srv = w.server("local-server").unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": hs_steer_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == hs_steer_aid && m.status == ChatMessageStatus::Completed))
            })?;
            let max_conc = acp
                .max_concurrent_prompts_by_thread()
                .get(&hs_steer_tid)
                .copied()
                .unwrap_or(0);
            ensure!(
                max_conc <= 1,
                "mid-handshake steer produced overlapping session/prompt (max_concurrent={max_conc})"
            );
            world.hit("acp.mid_handshake_cancel_steer_zero_zombie");

            // (2) Offline `chat.steer` -> offline `chat.cancel` via `WebSyncEngine` suppresses
            //     `trigger_turn` on reconnect replay!
            let suppress_tid = world.server_call(
                "local-server",
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Offline steer-then-cancel suppression",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("suppress thread missing id")?
                .to_owned();
            let mut web_eng = canban_ui::web_sync::WebSyncEngine::new();
            web_eng.update_server_snapshot(world.server("local-server").unwrap().snapshot()?);
            let t_off = world.now_ms();
            let _ = web_eng
                .try_enqueue_offline(
                    "chat.steer",
                    &json!({
                        "thread_id": suppress_tid,
                        "client_request_key": format!("off-steer-cancel-{seed}"),
                        "text": "Steered while offline then cancelled before reconnect",
                    }),
                    t_off,
                )
                .context("chat.steer must queue offline")??;
            let _ = web_eng
                .try_enqueue_offline(
                    "chat.cancel",
                    &json!({ "thread_id": suppress_tid }),
                    t_off + 10,
                )
                .context("chat.cancel must queue offline")??;
            let prompts_before_suppress = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(suppress_tid.as_str()))
                .count();
            while let Some(replay) = web_eng.next_ready_replay(world.now_ms()) {
                let resp = world.server_call("local-server", replay.method, replay.params)?;
                let _ = web_eng.record_replay_ok(&replay.mutation_id, &resp, world.now_ms());
            }
            world.advance(Duration::from_millis(300))?;
            let prompts_after_suppress = acp
                .prompt_telemetry()
                .into_iter()
                .filter(|t| t.thread_id.as_deref() == Some(suppress_tid.as_str()))
                .count();
            ensure!(
                prompts_after_suppress == prompts_before_suppress,
                "offline chat.steer followed by offline chat.cancel MUST suppress trigger_turn on replay (before={prompts_before_suppress}, after={prompts_after_suppress})"
            );

            // (3) Offline multi-send (`k1`, `k2`) replay on same thread never strands Turn #2!
            let multi_tid = world.server_call(
                "local-server",
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Offline multi-send never strands turn 2",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("multi_tid missing id")?
                .to_owned();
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
            multi_eng.update_server_snapshot(world.server("local-server").unwrap().snapshot()?);
            let k1 = format!("off-multi-k1-{seed}");
            let k2 = format!("off-multi-k2-{seed}");
            let _ = multi_eng
                .try_enqueue_offline(
                    "chat.send",
                    &json!({
                        "thread_id": multi_tid,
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
                        "thread_id": multi_tid,
                        "client_request_key": k2,
                        "text": "Offline turn 2",
                        "trigger_turn": true,
                    }),
                    world.now_ms() + 5,
                )
                .context("k2 must queue offline")??;
            // Replay FIFO through `WebSyncEngine` (handling transient retry if Turn #1 is active):
            let mut replayed_k2_ok = false;
            world.wait_until(10_000, |w| {
                if !multi_eng.has_queued_ops() {
                    return Ok(true);
                }
                if let Some(replay) = multi_eng.next_ready_replay(w.now_ms()) {
                    match w
                        .server("local-server")
                        .unwrap()
                        .call(replay.method, replay.params)
                    {
                        Ok(resp) => {
                            if replay.mutation_id == k2 {
                                replayed_k2_ok = true;
                            }
                            let _ =
                                multi_eng.record_replay_ok(&replay.mutation_id, &resp, w.now_ms());
                        }
                        Err(err) => {
                            let _ = multi_eng.record_replay_err(
                                &replay.mutation_id,
                                &err.to_string(),
                                false,
                                w.now_ms(),
                            );
                        }
                    }
                }
                Ok(!multi_eng.has_queued_ops())
            })?;
            ensure!(replayed_k2_ok, "k2 failed to replay cleanly");
            world.wait_until(10_000, |w| {
                let srv = w.server("local-server").unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": multi_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                let completed_bot_replies = msgs
                    .iter()
                    .filter(|m| {
                        m.sender_kind == canban_bots::ChatSenderKind::Bot
                            && m.status == ChatMessageStatus::Completed
                    })
                    .count();
                let any_streaming = msgs
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming);
                Ok(completed_bot_replies >= 2 && !any_streaming)
            })?;
            world.hit("acp.offline_multi_send_and_steer_cancel_verified");

            // (4) Archiving a thread mid-stream cancels active ACP turn & rejects new sends (409 / archived)!
            let arch_tid = world.server_call(
                "local-server",
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": "Archive mid-stream thread",
                }),
            )?["thread"]["id"]
                .as_str()
                .context("arch_tid missing id")?
                .to_owned();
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
            let arch_send = world.server_call(
                "local-server",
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
            world.wait_until(5_000, |w| {
                let snap = w.server("local-server").unwrap().snapshot()?;
                Ok(snap
                    .acp_sessions
                    .iter()
                    .any(|s| s.thread_id == arch_tid && s.state.is_active()))
            })?;
            let _ = world.server_call(
                "local-server",
                "chat.thread.update",
                json!({ "thread_id": arch_tid, "archived": true }),
            )?;
            world.wait_until(5_000, |w| {
                let srv = w.server("local-server").unwrap();
                let snap = srv.snapshot()?;
                let inactive = !snap
                    .acp_sessions
                    .iter()
                    .any(|s| s.thread_id == arch_tid && s.state.is_active());
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": arch_tid, "limit": 20 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                let settled = msgs
                    .iter()
                    .any(|m| m.id == arch_aid && m.status != ChatMessageStatus::Streaming);
                Ok(inactive && settled)
            })?;
            let rejected_err = world
                .server_call(
                    "local-server",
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
            let vcard = world.server_call(
                "local-server",
                "card.create",
                json!({
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Virtual Card NewContext {seed}"),
                    "body": "Card body",
                }),
            )?;
            let vcard_id = vcard["id"].as_str().context("vcard missing id")?.to_owned();
            let vcard_tid = format!("thread:card:{vcard_id}");
            let nc_res = world.server_call(
                "local-server",
                "chat.new_context",
                json!({ "thread_id": vcard_tid }),
            )?;
            let gen_after = nc_res["generation"].as_u64().unwrap_or(0);
            ensure!(
                gen_after >= 2,
                "chat.new_context on virtual thread:card:<id> must increment generation >= 2: {nc_res}"
            );
            let nc_res_2 = world.server_call(
                "local-server",
                "chat.new_context",
                json!({ "thread_id": vcard_tid }),
            )?;
            let gen_after_2 = nc_res_2["generation"].as_u64().unwrap_or(0);
            ensure!(
                gen_after_2 == gen_after + 1,
                "second chat.new_context on virtual thread:card:<id> must persist & increment generation (first={gen_after}, second={gen_after_2}): {nc_res_2}"
            );
            let snap_after_nc = world.server("local-server").unwrap().snapshot()?;
            ensure!(
                snap_after_nc.chat_threads.iter().any(|t| t.id == vcard_tid),
                "virtual card thread '{vcard_tid}' must be materialized and persisted after chat.new_context"
            );
            world.hit("acp.card_thread_new_context_persisted");
        }

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
