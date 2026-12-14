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
use canban_acp::{AcpBackendKind, STRIPPED_ACP_ENV_KEYS};
use canban_bots::{
    AcpSessionState, CHIEF_BOT_ID, CHIEF_THREAD_ID, ChatContentPart, ChatMessage, ChatMessageStatus,
};
use canban_types::FailpointAction;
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

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
