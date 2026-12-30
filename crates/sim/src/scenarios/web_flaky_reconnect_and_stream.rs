//! Named DST scenario: `web_flaky_reconnect_and_stream`.
//!
//! Validates unified [`WebSyncEngine`] (`canban-sync` Outbox + ReadCache + ReconnectCoalescer +
//! `parse_ws_event_frame`) under deterministic simulated time:
//! 1. **Incremental `chat.delta` O(N) vs Full-Message O(N^2) + Zero `StateChanged` Storm**:
//!    - Subscribes to `PushEvent` on `local-server` while running a 50-chunk ACP streaming turn.
//!    - Feeds every WS `/api/events` JSON frame into real `WebSyncEngine::parse_ws_event_frame`,
//!      asserting `BackendEvent::ChatDelta`, 0 `PushEvent::StateChanged` during the 50 chunk updates,
//!      `<= 1` `server.app_state_calls()`, `0` `chat.messages.list` RPCs while streaming,
//!      exact `ReadCache` parity with server DB, and incremental wire bytes < 35% of O(N^2) baseline.
//! 2. **Frequent Network Flaps & Zero-Disruption Reconnect (`WebSyncEngine` + `if_none_match`)**:
//!    - Drives `WebSyncEngine::on_ws_disconnect` / `on_ws_open` / `check_post_reconnect_frame_gap` /
//!      `mark_resynced` across 12 rapid network flaps + post-reconnect sequence gap detection.
//!    - Asserts `if_none_match` returns `unchanged: true` (`<= 160 B`).
//! 3. **Unified `WebSyncEngine` Offline `canban_sync::Outbox` (`chat.*`, `card.move`, `action.resolve`)**:
//!    - Queues offline `chat.send` (5 messages), `chat.steer`, `chat.cancel`, `chat.mark_read`,
//!      `chat.thread.create`, `card.move`, and `action.resolve` into `WebSyncEngine`.
//!    - Verifies optimistic snapshot projection (`project_snapshot`), dynamic pending message
//!      augmentation (`cached_read`), JSON reload (`export_outbox_json`/`import_outbox_json`),
//!      `sync_items()` / `sync_action()` (`Retry`, `Discard`, `UseMine`, `UseEdited`),
//!      exponential backoff (`1s -> 2s -> 4s`), immediate `on_reconnect` flush, and dropped-ACK
//!      idempotency (`enqueue_on_transport_error`).
//! 4. **Idle Thread Completed Bot Message with `RichEmbed(kind: "card")`**:
//!    - Verifies `PushEvent::ChatDelta` -> `WebSyncEngine::parse_ws_event_frame` delivers the
//!      completed message into `ReadCache` cleanly.
//! 5. **`WebSyncEngine` `ReadCache` Persistence, Monotonic Merge, Eviction, & Offline Parity**:
//!    - Verifies `record_online_read` / `cached_read` / `export_cache_json` / `import_cache_json`,
//!      monotonic merge (delayed stale `chat.messages.list` never truncates or rewinds `Completed`
//!      back to `Streaming`), corrupt/session-mismatch rejection, byte-budget eviction, offline
//!      multi-send flush parity, and load-failure retry recovery.
use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use canban_bots::{
    ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus, ChatSenderKind,
    DEFAULT_RECONNECT_BANNER_GRACE_MS, DEFAULT_RECONNECT_RESYNC_COOLDOWN_MS, MAIN_BOT_ID,
    MAIN_THREAD_ID, MAX_MESSAGES_PER_THREAD, ResourceRef, RichEmbed, next_chat_follow_state,
};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::{AppEvent, FailpointAction, GLOBAL_PROJECT_ID, SyncAction, SyncItemState};
use canban_ui::{
    backend::BackendEvent,
    web_engine::{
        StartupAuthDecision, StartupAuthMachine, WEB_CHAT_CACHE_STORAGE_KEY,
        WEB_CHAT_OUTBOX_STORAGE_KEY, WEB_DEVICE_PREFS_STORAGE_KEY, WEB_SESSION_PREFS_STORAGE_KEY,
        WS_CLOSE_SESSION_REVOKED, WS_PING_PROBE_TIMEOUT_MS, WebClientEngine, WebHost as _,
        WebRpcError, WsAction, WsConnectionState, restore_project_from_prefs,
    },
    web_sync::{
        DEGRADED_EWMA_RTT_MS, DEGRADED_IN_FLIGHT_MS, MAX_ADAPTIVE_PING_TIMEOUT_MS,
        MAX_CONCURRENT_OUTBOX_IN_FLIGHT, MIN_ADAPTIVE_PING_TIMEOUT_MS, QuotaEvictionStep,
        ReplayOutcome, WEB_ACP_RUNTIMES_STORAGE_KEY, WEB_DRAFTS_STORAGE_KEY,
        WEB_SNAPSHOT_STORAGE_KEY, WS_SILENCE_PROBE_MS, WebSyncEngine, build_outbox_replay_events,
    },
};
use serde_json::{Value, json};

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    web_sim::{SimHttpFault, SimWebHost, SimWebStorage},
    webui_sim::{SimWebWsClient, SimWsInbound, WebUiSimSession, web_msg_text},
    wire_telemetry::WireChannel,
    world::{SIM_WEB_PORT, SimHttpRequest, SimWorldConfig, WEB_CLIENT_HOST, run_with_world},
};

fn build_50_chunk_streaming_updates(seed: u64) -> Vec<Value> {
    let mut updates = Vec::with_capacity(50);

    // Chunks 0..10 (10 chunks): streaming thinking tokens (`AppendThinking`).
    for i in 0..10 {
        updates.push(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {
                "type": "text",
                "text": format!(
                    "Step {i:02}: inspecting workspace topology, queue invariants, and seed={seed} stream state. "
                ),
            }
        }));
    }

    // Chunk 10: tool call started (`UpsertPart`).
    updates.push(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": format!("tc-flaky-{seed}"),
        "title": "Inspect workspace status",
        "status": "running",
        "rawInput": { "path": "crates/ui/src/web_sync.rs", "depth": 2 }
    }));

    // Chunk 11: tool call completed (`UpsertPart`).
    updates.push(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": format!("tc-flaky-{seed}"),
        "title": "Inspect workspace status",
        "status": "completed",
        "rawOutput": { "ok": true, "files_checked": 12, "warnings": 0 }
    }));

    // Chunks 12..50 (38 chunks): streaming assistant response text (`AppendText`).
    for i in 0..38 {
        updates.push(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {
                "type": "text",
                "text": format!(
                    "Paragraph {i:02}: incremental delta patch verified for mobile WebUI streaming over flaky cellular links (seed={seed}).\n"
                ),
            }
        }));
    }

    updates
}

struct StreamDeltaAccumulator {
    client_messages: Vec<ChatMessage>,
    assistant_msg_id: String,
    total_patches_applied: usize,
    incremental_patch_count: usize,
    append_thinking_count: usize,
    append_text_count: usize,
    upsert_part_count: usize,
    incremental_wire_bytes: usize,
    full_message_baseline_bytes: usize,
    state_changed_during_chunks: usize,
    ws_chat_deltas_parsed: usize,
    chunk_received_at_ms: Vec<u64>,
    completed_received_at_ms: Option<u64>,
    completed: bool,
}

impl StreamDeltaAccumulator {
    fn new(assistant_msg_id: String) -> Self {
        Self {
            client_messages: Vec::new(),
            assistant_msg_id,
            total_patches_applied: 0,
            incremental_patch_count: 0,
            append_thinking_count: 0,
            append_text_count: 0,
            upsert_part_count: 0,
            incremental_wire_bytes: 0,
            full_message_baseline_bytes: 0,
            state_changed_during_chunks: 0,
            ws_chat_deltas_parsed: 0,
            chunk_received_at_ms: Vec::new(),
            completed_received_at_ms: None,
            completed: false,
        }
    }

    fn drain(
        &mut self,
        ws: &mut SimWebWsClient,
        engine: &mut WebSyncEngine,
        now_ms: u64,
    ) -> Result<()> {
        while let Some(inbound) = ws.try_recv() {
            match inbound {
                SimWsInbound::Closed(code) => {
                    bail!(
                        "real WS /api/events closed unexpectedly during streaming (code={code:?})"
                    );
                }
                SimWsInbound::Frame {
                    received_at_ms,
                    frame,
                } => {
                    let topic = frame["topic"].as_str().unwrap_or_default();
                    if topic != "chat.delta"
                        && topic != "orchestration.delta"
                        && topic != "usage.changed"
                    {
                        // During the 50 incremental chunk updates (strictly between chunk #1 and
                        // chunk #50 completion), ZERO `StateChanged` WS frames may be emitted.
                        if self.incremental_patch_count > 0
                            && self.incremental_patch_count < 50
                            && !self.completed
                        {
                            self.state_changed_during_chunks += 1;
                        }
                        let _ = engine.parse_ws_event_frame(&frame, now_ms);
                        continue;
                    }
                    if topic != "chat.delta" {
                        let _ = engine.parse_ws_event_frame(&frame, now_ms);
                        continue;
                    }
                    let payload = &frame["payload"];
                    let thread_id = payload["thread_id"].as_str().unwrap_or_default().to_owned();
                    if thread_id != MAIN_THREAD_ID {
                        continue;
                    }
                    let seq_str = frame["id"].as_str().unwrap_or("0");
                    let seq = seq_str.parse::<u64>().unwrap_or(0);
                    let patch = payload.get("patch").cloned();
                    let message = payload.get("message").cloned();

                    // Feed the REAL `crates/web` `/api/events` JSON frame verbatim (without
                    // injecting `"host_id"`) into `WebSyncEngine::parse_ws_event_frame`.
                    let parsed_ev = engine.parse_ws_event_frame(&frame, now_ms);
                    ensure!(
                        matches!(parsed_ev, Some(BackendEvent::ChatDelta { .. })),
                        "WebSyncEngine::parse_ws_event_frame failed to emit BackendEvent::ChatDelta for seq={seq}: got {parsed_ev:?} (frame={frame})"
                    );
                    self.ws_chat_deltas_parsed += 1;

                    let patch_val = patch
                        .context("WS /api/events chat.delta missing required `patch` payload")?;
                    let parsed: ChatDeltaPatch = serde_json::from_value(patch_val.clone())
                        .context("deserialize ChatDeltaPatch from WS /api/events frame")?;

                    let applied = parsed.apply_to(&mut self.client_messages);
                    ensure!(
                        applied,
                        "ChatDeltaPatch::apply_to returned false for seq={seq}, patch={patch_val}"
                    );
                    self.total_patches_applied += 1;

                    if parsed.message_id() == self.assistant_msg_id {
                        match &parsed {
                            ChatDeltaPatch::AppendThinking { .. } => {
                                ensure!(
                                    message.is_none(),
                                    "incremental AppendThinking delta must omit full `message` payload"
                                );
                                self.append_thinking_count += 1;
                                self.chunk_received_at_ms.push(received_at_ms);
                                self.record_incremental_vs_full(seq, &thread_id, &patch_val)?;
                            }
                            ChatDeltaPatch::AppendText { .. } => {
                                ensure!(
                                    message.is_none(),
                                    "incremental AppendText delta must omit full `message` payload"
                                );
                                self.append_text_count += 1;
                                self.chunk_received_at_ms.push(received_at_ms);
                                self.record_incremental_vs_full(seq, &thread_id, &patch_val)?;
                            }
                            ChatDeltaPatch::UpsertPart { .. } => {
                                ensure!(
                                    message.is_none(),
                                    "incremental UpsertPart delta must omit full `message` payload"
                                );
                                self.upsert_part_count += 1;
                                self.chunk_received_at_ms.push(received_at_ms);
                                self.record_incremental_vs_full(seq, &thread_id, &patch_val)?;
                            }
                            ChatDeltaPatch::FullMessage { message: full_msg } => {
                                if full_msg.status == ChatMessageStatus::Completed {
                                    self.completed = true;
                                    self.completed_received_at_ms = Some(received_at_ms);
                                }
                            }
                            ChatDeltaPatch::SessionTokenUsage { .. } => {}
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn record_incremental_vs_full(
        &mut self,
        seq: u64,
        thread_id: &str,
        patch_val: &Value,
    ) -> Result<()> {
        self.incremental_patch_count += 1;
        let inc_frame = json!({
            "type": "event",
            "topic": "chat.delta",
            "id": seq.to_string(),
            "payload": {
                "thread_id": thread_id,
                "patch": patch_val,
            }
        });
        let inc_bytes = serde_json::to_vec(&inc_frame)?.len();

        let current_msg = self
            .client_messages
            .iter()
            .find(|m| m.id == self.assistant_msg_id)
            .context("reconstructed assistant message missing after apply_to")?;
        let full_frame = json!({
            "type": "event",
            "topic": "chat.delta",
            "id": seq.to_string(),
            "payload": {
                "thread_id": thread_id,
                "message": current_msg,
            }
        });
        let full_bytes = serde_json::to_vec(&full_frame)?.len();

        self.incremental_wire_bytes += inc_bytes;
        self.full_message_baseline_bytes += full_bytes;
        Ok(())
    }
}

pub fn run(seed: u64) -> Result<u64> {
    let cfg = SimWorldConfig::desktop_default(seed, "web_flaky_reconnect_and_stream");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        world.heal_and_quiesce(10_000)?;

        // =====================================================================
        // Test 1: Incremental `chat.delta` O(N) vs Full-Message O(N^2) +
        //         Zero `StateChanged` Storm + Real `WebSyncEngine` Ingestion
        // =====================================================================
        // Pair a real authenticated WebUI session on `local-server` (Desktop `web.pair.create` +
        // cross-host `turmoil` `POST /api/auth/pair`) and connect a REAL RFC 6455 WebSocket from
        // `"web-client"` to `("local-server", SIM_WEB_PORT)`!
        let (session_id, session_token) =
            world.web_pair_via_desktop("local-server", &format!("FlakyWeb-{seed}"))?;
        SimWebWsClient::assert_events_guards(world, "local-server", &session_token)?;
        let mut real_ws = SimWebWsClient::connect(world, "local-server", &session_token)?;

        let mut engine = WebSyncEngine::new();
        engine.reset_for_session(Some(session_id.clone()));

        // Seed `WebSyncEngine.reads` with the initially open thread before streaming begins.
        let pre_open_params =
            json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD });
        let pre_open_resp = world.web_rpc(
            "local-server",
            &session_token,
            "chat.messages.list",
            pre_open_params.clone(),
        )?;
        ensure!(
            engine.record_online_read(
                "chat.messages.list",
                &pre_open_params,
                &pre_open_resp,
                world.now_ms()
            ),
            "WebSyncEngine failed to cache initial open thread"
        );

        let app_state_calls_before = world
            .server("local-server")
            .context("local-server")?
            .app_state_call_count();

        let updates = build_50_chunk_streaming_updates(seed);
        ensure!(updates.len() == 50, "expected exactly 50 scripted updates");
        world
            .acp("local-server")
            .context("local-server acp")?
            .enqueue_turn(SimAcpScriptedTurn {
                updates,
                inter_chunk_delay_ms: 20,
                ..SimAcpScriptedTurn::default()
            });

        let send_resp = world.web_rpc(
            "local-server",
            &session_token,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("flaky-stream-prompt-{seed}"),
                "text": "Run a 50-chunk workspace analysis and stream the report.",
                "trigger_turn": true,
            }),
        )?;
        engine.record_online_mutation(
            "chat.send",
            &json!({ "thread_id": MAIN_THREAD_ID }),
            &send_resp,
            world.now_ms(),
        );
        let assistant_msg_id = send_resp["assistant_message_id"]
            .as_str()
            .context("chat.send missing assistant_message_id")?
            .to_owned();

        let mut acc = StreamDeltaAccumulator::new(assistant_msg_id.clone());
        world.wait_until(15_000, |w| {
            acc.drain(&mut real_ws, &mut engine, w.now_ms())?;
            Ok(acc.completed)
        })?;
        // Final drain for any trailing events emitted right after completion.
        acc.drain(&mut real_ws, &mut engine, world.now_ms())?;

        let app_state_calls_after = world
            .server("local-server")
            .context("local-server")?
            .app_state_call_count();
        let app_state_delta = app_state_calls_after.saturating_sub(app_state_calls_before);
        ensure!(
            acc.state_changed_during_chunks == 0,
            "50-chunk streaming turn emitted {} PushEvent::StateChanged frames during chunk updates (expected 0)",
            acc.state_changed_during_chunks
        );
        ensure!(
            app_state_delta <= 1,
            "50-chunk streaming turn triggered {app_state_delta} app.state calls on server (expected <= 1)"
        );
        world.hit("web_flaky.streaming_zero_state_changed_storm");

        ensure!(
            acc.incremental_patch_count == 50,
            "expected 50 incremental chat.delta patches, got {} (thinking={}, tool={}, text={})",
            acc.incremental_patch_count,
            acc.append_thinking_count,
            acc.upsert_part_count,
            acc.append_text_count,
        );
        ensure!(
            acc.append_thinking_count == 10
                && acc.upsert_part_count == 2
                && acc.append_text_count == 38,
            "unexpected incremental patch breakdown: thinking={}, upsert={}, text={}",
            acc.append_thinking_count,
            acc.upsert_part_count,
            acc.append_text_count,
        );
        ensure!(
            acc.ws_chat_deltas_parsed >= 50,
            "expected WebSyncEngine::parse_ws_event_frame to parse >= 50 chat.delta frames, got {}",
            acc.ws_chat_deltas_parsed
        );

        // Verify ACP virtual-clock telemetry recorded prompt_received_at_ms and all 50 chunk_emitted_at_ms.
        let acp_tel = world
            .acp("local-server")
            .context("local-server acp")?
            .prompt_telemetry();
        let last_tel = acp_tel
            .last()
            .context("expected SimAcpPromptTelemetry for 50-chunk turn")?;
        ensure!(
            last_tel.chunk_emitted_at_ms.len() == 50 && last_tel.completed_at_ms.is_some(),
            "expected 50 chunk timestamps & completed_at_ms on SimAcpPromptTelemetry: {:?}",
            last_tel
        );
        // Tight virtual-clock delivery latency check on REAL `crates/web` `/api/events` WS frames
        // (kills BOTH Sabotage P8a-1 in `acp_runtime.rs` AND Sabotage P8a-2 in `crates/web/src/lib.rs`!).
        ensure!(
            acc.chunk_received_at_ms.len() == 50,
            "expected 50 WS chunk arrival timestamps, got {}",
            acc.chunk_received_at_ms.len()
        );
        for (idx, (&recv_ms, &emit_ms)) in acc
            .chunk_received_at_ms
            .iter()
            .zip(last_tel.chunk_emitted_at_ms.iter())
            .enumerate()
        {
            ensure!(
                recv_ms >= emit_ms,
                "WS /api/events chunk #{idx} virtual-clock epoch-skew VIOLATION: recv={recv_ms} < emit={emit_ms}"
            );
            let delay_ms = recv_ms.saturating_sub(emit_ms);
            ensure!(
                delay_ms <= 50,
                "WS /api/events chunk #{idx} virtual-clock delivery latency VIOLATION: {delay_ms}ms > 50ms (emit={emit_ms}, recv={recv_ms})"
            );
        }
        let completed_recv_ms = acc
            .completed_received_at_ms
            .context("missing completed_received_at_ms")?;
        let completed_emit_ms = last_tel.completed_at_ms.unwrap();
        ensure!(
            completed_recv_ms >= completed_emit_ms,
            "WS /api/events turn completion virtual-clock epoch-skew VIOLATION: recv={completed_recv_ms} < emit={completed_emit_ms}"
        );
        let complete_delay_ms = completed_recv_ms.saturating_sub(completed_emit_ms);
        ensure!(
            complete_delay_ms <= 50,
            "WS /api/events turn completion delivery latency VIOLATION: {complete_delay_ms}ms > 50ms (emit={completed_emit_ms}, recv={completed_recv_ms})"
        );

        // Verify `WebSyncEngine.reads` cached message matches persisted server DB without any `chat.messages.list` RPC!
        let cached_after_stream = engine
            .cached_read("chat.messages.list", &pre_open_params, world.now_ms())
            .context("WebSyncEngine ReadCache missing open thread after streaming")?;
        let cached_msgs_after_stream: Vec<ChatMessage> =
            serde_json::from_value(cached_after_stream["messages"].clone())
                .context("deserialize cached_msgs_after_stream")?;
        let cached_assistant = cached_msgs_after_stream
            .iter()
            .find(|m| m.id == assistant_msg_id)
            .context("WebSyncEngine ReadCache missing streamed assistant message")?;

        let list_resp = world.web_rpc(
            "local-server",
            &session_token,
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
        )?;
        let persisted_msgs: Vec<ChatMessage> =
            serde_json::from_value(list_resp["messages"].clone())
                .context("deserialize chat.messages.list messages")?;
        let persisted_assistant = persisted_msgs
            .iter()
            .find(|m| m.id == assistant_msg_id)
            .context("persisted assistant message missing from chat.messages.list")?;
        let reconstructed_assistant = acc
            .client_messages
            .iter()
            .find(|m| m.id == assistant_msg_id)
            .context("reconstructed assistant message missing from client state")?;

        ensure!(
            reconstructed_assistant == persisted_assistant,
            "reconstructed ChatMessage from incremental ChatDeltaPatch diverged from server persisted message!\nreconstructed={reconstructed_assistant:?}\npersisted={persisted_assistant:?}"
        );
        ensure!(
            cached_assistant == persisted_assistant,
            "WebSyncEngine ReadCache assistant message diverged from server persisted message!\ncached={cached_assistant:?}\npersisted={persisted_assistant:?}"
        );

        let ratio = acc.incremental_wire_bytes as f64 / acc.full_message_baseline_bytes as f64;
        let savings_pct = (1.0 - ratio) * 100.0;
        println!(
            "[web_flaky_reconnect_and_stream] chat.delta streaming ({} incremental patches): incremental {} B vs full-message {} B, -{:.1}%",
            acc.incremental_patch_count,
            acc.incremental_wire_bytes,
            acc.full_message_baseline_bytes,
            savings_pct,
        );
        ensure!(
            acc.incremental_wire_bytes * 100 < acc.full_message_baseline_bytes * 35,
            "incremental chat.delta wire bytes ({} B) were not < 35% of full-message baseline ({} B, ratio={:.1}%)",
            acc.incremental_wire_bytes,
            acc.full_message_baseline_bytes,
            ratio * 100.0,
        );
        world.hit("web_flaky.incremental_chat_delta_verified");

        // =====================================================================
        // Test 2: Frequent Network Flaps & Zero-Disruption Reconnect via
        //         `WebSyncEngine` (`ReconnectCoalescer` + gap detection + `if_none_match`)
        // =====================================================================
        let init_req = json!({ "view": "mobile" });
        let init_resp = world.web_rpc(
            "local-server",
            &session_token,
            "app.state",
            init_req.clone(),
        )?;
        let _ = world.record_wire_rpc(WireChannel::WebMobile, "app.state", &init_req, &init_resp);
        let state_hash = init_resp["state_hash"]
            .as_str()
            .context("mobile app.state missing state_hash")?
            .to_owned();
        ensure!(
            !state_hash.is_empty(),
            "mobile app.state returned empty state_hash"
        );
        let base_snap: canban_types::Snapshot =
            serde_json::from_value(init_resp["snapshot"].clone())
                .context("deserialize initial mobile snapshot")?;
        engine.update_server_snapshot(base_snap);

        ensure!(
            engine.coalescer.banner_grace_ms == DEFAULT_RECONNECT_BANNER_GRACE_MS
                && engine.coalescer.resync_cooldown_ms == DEFAULT_RECONNECT_RESYNC_COOLDOWN_MS,
            "unexpected WebSyncEngine ReconnectCoalescer defaults"
        );
        let start_ms = world.now_ms();
        let _ = engine.on_ws_open(false, start_ms);
        engine.mark_resynced(start_ms);

        let mut total_flaps: usize = 0;
        let mut resync_count: usize = 0;
        let mut unchanged_resyncs: usize = 0;
        let mut max_inm_bytes: usize = 0;
        let mut brief_blip_banner_flashes: usize = 0;

        // 10 brief 400ms network blips spaced 300ms apart.
        for _ in 0..10 {
            total_flaps += 1;
            let t_disc = world.now_ms();
            engine.on_ws_disconnect(t_disc);
            world.advance(Duration::from_millis(400))?;
            let t_blip = world.now_ms();
            if engine.coalescer.should_show_banner(t_blip) {
                brief_blip_banner_flashes += 1;
            }
            ensure!(
                !engine.coalescer.should_show_banner(t_blip),
                "brief 400ms blip must NOT flash disconnect banner"
            );
            let should_resync = engine.on_ws_open(true, t_blip);
            ensure!(
                !engine.coalescer.should_show_banner(t_blip),
                "banner must remain hidden once reconnected"
            );
            if should_resync {
                resync_count += 1;
                let inm_req = json!({ "view": "mobile", "if_none_match": state_hash });
                let inm_resp =
                    world.web_rpc("local-server", &session_token, "app.state", inm_req.clone())?;
                let sample =
                    world.record_wire_rpc(WireChannel::WebMobile, "app.state", &inm_req, &inm_resp);
                ensure!(
                    inm_resp["unchanged"].as_bool() == Some(true),
                    "expected unchanged=true on coalesced reconnect resync: {inm_resp}"
                );
                ensure!(
                    sample.resp_raw_bytes <= 160,
                    "if_none_match unchanged response exceeded 160B: {}B",
                    sample.resp_raw_bytes
                );
                engine.mark_resynced(t_blip);
                unchanged_resyncs += 1;
                max_inm_bytes = max_inm_bytes.max(sample.resp_raw_bytes);
            }
            world.advance(Duration::from_millis(300))?;
        }

        // Flap 11: sustained 2000ms outage (>= 1500ms banner grace -> banner MUST appear).
        total_flaps += 1;
        let t_outage = world.now_ms();
        engine.on_ws_disconnect(t_outage);
        world.advance(Duration::from_millis(400))?;
        ensure!(
            !engine.coalescer.should_show_banner(world.now_ms()),
            "banner surfaced prematurely at 400ms into outage"
        );
        world.advance(Duration::from_millis(1_600))?;
        let t_outage_end = world.now_ms();
        ensure!(
            engine.coalescer.should_show_banner(t_outage_end),
            "banner failed to appear after 2000ms sustained outage (>= 1500ms grace)"
        );
        let should_resync_outage = engine.on_ws_open(true, t_outage_end);
        ensure!(
            !engine.coalescer.should_show_banner(t_outage_end),
            "banner did not clear after reconnecting from 2000ms outage"
        );
        if should_resync_outage {
            resync_count += 1;
            let inm_req = json!({ "view": "mobile", "if_none_match": state_hash });
            let inm_resp =
                world.web_rpc("local-server", &session_token, "app.state", inm_req.clone())?;
            let sample =
                world.record_wire_rpc(WireChannel::WebMobile, "app.state", &inm_req, &inm_resp);
            ensure!(
                inm_resp["unchanged"].as_bool() == Some(true) && sample.resp_raw_bytes <= 160,
                "post-outage if_none_match failed: bytes={} resp={inm_resp}",
                sample.resp_raw_bytes
            );
            engine.mark_resynced(t_outage_end);
            unchanged_resyncs += 1;
            max_inm_bytes = max_inm_bytes.max(sample.resp_raw_bytes);
        }

        // Flap 12: 2 consecutive disconnect failures within 200ms -> banner appears +
        // post-reconnect WS frame sequence gap bypasses cooldown and triggers immediate resync!
        total_flaps += 1;
        engine.on_ws_disconnect(world.now_ms());
        world.advance(Duration::from_millis(200))?;
        ensure!(
            !engine.coalescer.should_show_banner(world.now_ms()),
            "single disconnect at 200ms must not show banner"
        );
        engine.on_ws_disconnect(world.now_ms());
        ensure!(
            engine.coalescer.should_show_banner(world.now_ms()),
            "2 consecutive disconnect failures must show banner immediately"
        );
        let t_final_rec = world.now_ms();
        let fired_on_flap_12 = engine.on_ws_open(true, t_final_rec);
        ensure!(
            !engine.coalescer.should_show_banner(t_final_rec),
            "banner did not clear after reconnect"
        );
        ensure!(
            !fired_on_flap_12,
            "rapid reconnect within 2000ms cooldown should have been coalesced"
        );
        // Simulate first post-reconnect WS frame having a missed sequence gap -> MUST force resync!
        let prev_seq = engine.last_ws_seq.unwrap_or(1);
        ensure!(
            engine.check_post_reconnect_frame_gap(Some(prev_seq + 7), t_final_rec),
            "WebSyncEngine::check_post_reconnect_frame_gap did not trigger forced resync on missed sequence gap"
        );
        engine.mark_resynced(t_final_rec);

        ensure!(
            total_flaps == 12
                && resync_count > 0
                && resync_count < total_flaps
                && unchanged_resyncs == resync_count
                && brief_blip_banner_flashes == 0,
            "reconnect coalescing invariant failed: flaps={total_flaps}, resyncs={resync_count}, unchanged={unchanged_resyncs}, flashes={brief_blip_banner_flashes}"
        );
        println!(
            "[web_flaky_reconnect_and_stream] reconnect coalescing: {} flaps -> {} resyncs ({} unchanged <=160B, max {}B), brief-blip banner flashes: {}",
            total_flaps, resync_count, unchanged_resyncs, max_inm_bytes, brief_blip_banner_flashes,
        );
        world.hit("web_flaky.reconnect_coalesced_verified");

        // Verify REAL cross-host `turmoil` link latency & partition faults between `"web-client"`
        // and `"local-server"` (proving WebUI HTTP `/api/rpc` never bypasses Turmoil networking!).
        {
            world.set_link_latency(WEB_CLIENT_HOST, "local-server", Duration::from_millis(80));
            let t_before_lat = world.now_ms();
            let lat_resp = world.web_rpc(
                "local-server",
                &session_token,
                "app.state",
                json!({ "view": "mobile", "if_none_match": state_hash }),
            )?;
            let rtt_ms = world.now_ms().saturating_sub(t_before_lat);
            ensure!(
                lat_resp["unchanged"].as_bool() == Some(true) && rtt_ms >= 140,
                "expected real turmoil 80ms one-way link latency (~160ms RTT) on POST /api/rpc, got rtt={rtt_ms}ms resp={lat_resp}"
            );
            world.set_link_latency(WEB_CLIENT_HOST, "local-server", Duration::from_millis(10));

            world.partition(WEB_CLIENT_HOST, "local-server");
            let authority = format!("local-server:{SIM_WEB_PORT}");
            let part_req = SimHttpRequest::post_json(
                "/api/rpc",
                &json!({ "method": "app.state", "params": { "view": "mobile" } }),
            )?
            .with_header("Host", &authority)
            .with_header("Origin", format!("http://{authority}"))
            .with_cookie_token(&session_token)
            .with_timeout_ms(400);
            let part_res = world.web_http_request("local-server", part_req);
            ensure!(
                part_res.is_err(),
                "POST /api/rpc MUST fail while turmoil link web-client <-> local-server is partitioned, got {part_res:?}"
            );
            world.repair(WEB_CLIENT_HOST, "local-server");
            world.web_http_pool().clear_host("local-server");
            let recovered_inm = world.web_rpc(
                "local-server",
                &session_token,
                "app.state",
                json!({ "view": "mobile", "if_none_match": state_hash }),
            )?;
            ensure!(
                recovered_inm["unchanged"].as_bool() == Some(true),
                "expected POST /api/rpc recovery immediately after turmoil link repair: {recovered_inm}"
            );
            // Reconnect real WS cleanly after the partition so subsequent streaming checks have a live socket.
            real_ws.close();
            real_ws = SimWebWsClient::connect(world, "local-server", &session_token)?;
            world.hit("web_flaky.turmoil_partition_and_latency_verified");
        }

        // =====================================================================
        // Test 3: Unified `WebSyncEngine` Offline `canban_sync::Outbox`
        //         (`chat.send`/`steer`/`cancel`/`mark_read`/`thread.create`,
        //          `card.move`, `action.resolve`, JSON reload, `sync_items`/
        //          `sync_action`, exponential backoff, & dropped-ACK idempotency)
        // =====================================================================
        // Create a card on the server via Desktop client so offline `card.move` replays cleanly
        // against real authoritative server state on reconnect.
        let card_created = world.client_call(
            "card.create",
            json!({
                "host_id": "local",
                "project_id": GLOBAL_PROJECT_ID,
                "title": format!("WebSync Offline Card {seed}"),
                "body": "Initial body",
            }),
            None,
        )?;
        let test_card_id = card_created["id"]
            .as_str()
            .context("card.create missing id")?
            .to_owned();
        let test_card_rev = card_created["revision"].as_u64().unwrap_or(1);

        let snap_for_outbox_resp = world.web_rpc(
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "mobile" }),
        )?;
        let snap_for_outbox: canban_types::Snapshot =
            serde_json::from_value(snap_for_outbox_resp["snapshot"].clone())?;
        engine.update_server_snapshot(snap_for_outbox.clone());

        let enqueue_now = world.now_ms();
        let mut expected_keys = Vec::with_capacity(5);
        let mut expected_texts = Vec::with_capacity(5);
        for i in 0..5 {
            let key = format!("flaky-outbox-{seed}-{i}");
            let content = format!("Offline FIFO message #{i} (seed={seed})");
            let receipt = engine
                .try_enqueue_offline(
                    "chat.send",
                    &json!({
                        "thread_id": MAIN_THREAD_ID,
                        "client_request_key": key,
                        "text": content,
                        "trigger_turn": false,
                    }),
                    enqueue_now + i as u64,
                )
                .context("chat.send must be queueable offline")??;
            ensure!(
                receipt["offline_queued"].as_bool() == Some(true),
                "expected offline_queued receipt for chat.send: {receipt}"
            );
            expected_keys.push(key);
            expected_texts.push(content);
        }
        // First verify strict per-thread FIFO exponential backoff (1s -> 2s -> 4s) & `on_reconnect`
        // wakeup on the 5 `MAIN_THREAD_ID` chat.send items.
        let persisted_5_json = engine
            .export_outbox_json()
            .context("WebSyncEngine::export_outbox_json returned None for 5 queued messages")?;
        let mut reloaded_5 = WebSyncEngine::new();
        reloaded_5.reset_for_session(Some(session_id.clone()));
        reloaded_5.update_server_snapshot(snap_for_outbox.clone());
        ensure!(reloaded_5.import_outbox_json(&persisted_5_json));
        if let Some(cache_blob) = engine.export_cache_json() {
            ensure!(reloaded_5.import_cache_json(&cache_blob));
        }
        engine = reloaded_5;

        for (attempt_idx, expected_backoff_ms) in [(1u32, 1_000u64), (2, 2_000), (3, 4_000)] {
            let now = world.now_ms();
            let head = engine
                .next_ready_replay(now)
                .context("expected head item #0 to be ready")?;
            ensure!(
                head.mutation_id == expected_keys[0],
                "FIFO violation before attempt {attempt_idx}: got {}",
                head.mutation_id
            );
            // Strict sequential FIFO: while #0 is InFlight, no second replay may start.
            ensure!(
                engine.next_ready_replay(now).is_none(),
                "later item became ready while head was InFlight"
            );
            let outcome =
                engine.record_replay_err(&head.mutation_id, "HTTP 503 unavailable", false, now);
            let ReplayOutcome::RetryBackoff { retry_at_ms } = outcome else {
                bail!("attempt {attempt_idx}: expected RetryBackoff, got {outcome:?}");
            };
            ensure!(
                retry_at_ms == now + expected_backoff_ms,
                "attempt {attempt_idx} backoff mismatch: got {}ms, expected {}ms",
                retry_at_ms.saturating_sub(now),
                expected_backoff_ms,
            );
            ensure!(engine.next_retry_wakeup_ms() == Some(retry_at_ms));

            if attempt_idx < 3 {
                ensure!(
                    engine.next_ready_replay(retry_at_ms - 1).is_none(),
                    "item became ready 1ms before backoff elapsed"
                );
                world.advance(Duration::from_millis(expected_backoff_ms - 20))?;
                ensure!(
                    engine.next_ready_replay(world.now_ms()).is_none(),
                    "item became ready 20ms before backoff elapsed"
                );
                world.advance(Duration::from_millis(20))?;
                ensure!(
                    engine.has_queued_ops(),
                    "expected queued ops at backoff boundary"
                );
            }
        }

        // Reconnect before the 4s backoff expires: `on_reconnect` must make #0 immediately ready.
        world.advance(Duration::from_millis(100))?;
        let reconnect_now = world.now_ms();
        ensure!(
            engine.next_ready_replay(reconnect_now).is_none(),
            "head should still be in 4s backoff before on_reconnect"
        );
        engine.on_reconnect(reconnect_now);

        // Now also enqueue offline `chat.thread.create`, `chat.steer`, `chat.cancel`,
        // `chat.mark_read`, `card.move`, and `action.resolve` to verify unified outbox coverage,
        // optimistic snapshot projection, `sync_items()`/`sync_action(Discard)`, and JSON reload!
        let offline_thread_id = format!("thread:conv-web-offline-{seed}");
        let create_thread_receipt = engine
            .try_enqueue_offline(
                "chat.thread.create",
                &json!({
                    "thread_id": offline_thread_id,
                    "scope_id": GLOBAL_PROJECT_ID,
                    "title": format!("Offline Web Thread {seed}"),
                }),
                enqueue_now + 10,
            )
            .context("chat.thread.create must be queueable offline")??;
        ensure!(
            create_thread_receipt["thread"]["id"].as_str() == Some(offline_thread_id.as_str()),
            "offline chat.thread.create receipt missing thread id: {create_thread_receipt}"
        );
        let _steer_receipt = engine
            .try_enqueue_offline(
                "chat.steer",
                &json!({
                    "thread_id": offline_thread_id,
                    "client_request_key": format!("web-steer-offline-{seed}"),
                    "text": "Offline steered instruction",
                }),
                enqueue_now + 11,
            )
            .context("chat.steer must be queueable offline")??;
        let _cancel_receipt = engine
            .try_enqueue_offline(
                "chat.cancel",
                &json!({
                    "thread_id": offline_thread_id,
                }),
                enqueue_now + 12,
            )
            .context("chat.cancel must be queueable offline")??;
        let _mark_read_receipt = engine
            .try_enqueue_offline(
                "chat.mark_read",
                &json!({
                    "thread_id": MAIN_THREAD_ID,
                    "sequence": 1,
                }),
                enqueue_now + 13,
            )
            .context("chat.mark_read must be queueable offline")??;
        let _move_receipt = engine
            .try_enqueue_offline(
                "card.move",
                &json!({
                    "card_id": test_card_id,
                    "stage": "review",
                    "revision": test_card_rev,
                }),
                enqueue_now + 14,
            )
            .context("card.move must be queueable offline")??;
        // Also queue an offline `action.resolve` (we'll inspect it via `sync_items()` and test `SyncAction::Discard`).
        let offline_action_key = format!("web-offline-action-res-{seed}");
        let _action_receipt = engine
            .try_enqueue_offline(
                "action.resolve",
                &json!({
                    "action_id": format!("act-offline-probe-{seed}"),
                    "decision": "approve",
                    "resolution_request_key": offline_action_key,
                }),
                enqueue_now + 15,
            )
            .context("action.resolve must be queueable offline")??;

        // Verify optimistic snapshot projection reflects offline thread creation + card move!
        let projected = engine.project_snapshot(&snap_for_outbox);
        ensure!(
            projected
                .chat_threads
                .iter()
                .any(|t| t.id == offline_thread_id),
            "WebSyncEngine::project_snapshot missing offline-created chat thread"
        );
        ensure!(
            projected
                .cards
                .iter()
                .any(|c| c.id == test_card_id && c.stage == "review"),
            "WebSyncEngine::project_snapshot did not project offline card.move to Ready"
        );
        // Verify dynamic pending message augmentation in `cached_read` without persisting optimistic ghosts.
        let augmented = engine
            .cached_read("chat.messages.list", &pre_open_params, enqueue_now + 16)
            .context("cached_read should return augmented chat.messages.list")?;
        let augmented_msgs: Vec<ChatMessage> =
            serde_json::from_value(augmented["messages"].clone())?;
        ensure!(
            augmented_msgs
                .iter()
                .any(|m| m.client_request_key.as_deref() == Some(expected_keys[0].as_str())),
            "WebSyncEngine::cached_read did not dynamically augment pending offline chat.send"
        );

        // Verify `sync_items()` + `sync_action(Discard)` + `export_outbox_json`/`import_outbox_json` reload.
        let items_before_discard = engine.sync_items();
        ensure!(
            items_before_discard.len() == 11,
            "expected 11 pending outbox sync items (5 chat.send + thread.create + steer + cancel + mark_read + card.move + action.resolve), got {}",
            items_before_discard.len()
        );
        engine.sync_action(&offline_action_key, SyncAction::Discard, enqueue_now + 17)?;
        ensure!(
            engine.pending_count() == 10,
            "SyncAction::Discard did not remove action.resolve mutation (pending={})",
            engine.pending_count()
        );

        // Persist and reload outbox + cache via JSON (`localStorage` simulation).
        let persisted_outbox_json = engine
            .export_outbox_json()
            .context("WebSyncEngine::export_outbox_json returned None for non-empty outbox")?;
        let persisted_cache_json = engine
            .export_cache_json()
            .context("WebSyncEngine::export_cache_json returned None for non-empty ReadCache")?;
        let mut reloaded_engine = WebSyncEngine::new();
        reloaded_engine.reset_for_session(Some(session_id.clone()));
        reloaded_engine.update_server_snapshot(snap_for_outbox.clone());
        ensure!(
            reloaded_engine.import_outbox_json(&persisted_outbox_json),
            "WebSyncEngine::import_outbox_json failed for matching session_id"
        );
        ensure!(
            reloaded_engine.import_cache_json(&persisted_cache_json),
            "WebSyncEngine::import_cache_json failed for matching session_id"
        );
        ensure!(
            reloaded_engine.pending_count() == 10,
            "reloaded WebSyncEngine lost outbox items: {}",
            reloaded_engine.pending_count()
        );
        engine = reloaded_engine;
        engine.on_reconnect(world.now_ms());

        // Verify `ChatCancel` suppressed `trigger_turn` on the queued offline `ChatSteer` op!
        {
            let outbox_raw = engine
                .export_outbox_json()
                .context("export_outbox_json missing after offline chat.steer + chat.cancel")?;
            let outbox_val: Value = serde_json::from_str(&outbox_raw)?;
            let steer_suppressed = outbox_val["outbox"]["ops"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|op| {
                    op["kind"].as_str() == Some("chat_steer")
                        && op["params"]["thread_id"].as_str() == Some(offline_thread_id.as_str())
                        && op["params"]["trigger_turn"].as_bool() == Some(false)
                });
            ensure!(
                steer_suppressed,
                "OFFLINE CANCEL SUPPRESSION VIOLATION: queued chat.steer for {offline_thread_id} must have trigger_turn=false after chat.cancel enqueue! outbox={outbox_val}"
            );
        }

        // Flush all 10 queued mutations in FIFO order, simulating a dropped ACK on message #2
        // (index 1) and verifying idempotent replay + `chat.steer`/`chat.cancel` suppression!
        let prompts_before_offline_flush = world
            .acp("local-server")
            .context("local-server acp")?
            .prompt_telemetry()
            .len();
        let mut saw_suppressed_steer_replay = false;
        let mut dropped_ack_simulated = false;
        let mut dropped_ack_first_msg_id: Option<String> = None;
        let mut delivered_ids: Vec<String> = Vec::with_capacity(5);

        while engine.has_queued_ops() {
            let now = world.now_ms();
            let replay = engine
                .next_ready_replay(now)
                .context("expected ready replay during outbox flush")?;

            if replay.method == "chat.steer"
                && replay.params["thread_id"].as_str() == Some(offline_thread_id.as_str())
            {
                ensure!(
                    replay.params["trigger_turn"].as_bool() == Some(false),
                    "OFFLINE CANCEL SUPPRESSION VIOLATION: replayed chat.steer must carry trigger_turn=false: {}",
                    replay.params
                );
                saw_suppressed_steer_replay = true;
            }

            let resp = world.web_rpc(
                "local-server",
                &session_token,
                replay.method,
                replay.params.clone(),
            )?;

            if replay.mutation_id == expected_keys[1] && !dropped_ack_simulated {
                let msg_id = resp["message"]["id"]
                    .as_str()
                    .context("chat.send missing message.id")?
                    .to_owned();
                ensure!(
                    resp["created"].as_bool() == Some(true),
                    "first delivery of message #2 must report created=true: {resp}"
                );
                dropped_ack_simulated = true;
                dropped_ack_first_msg_id = Some(msg_id);

                // Client experienced transport error after server committed.
                let err_outcome = engine.record_replay_err(
                    &replay.mutation_id,
                    "transport dropped HTTP ACK",
                    true,
                    now,
                );
                ensure!(
                    err_outcome == ReplayOutcome::StoppedConnection,
                    "transport error must return StoppedConnection, got {err_outcome:?}"
                );
                let retry_at = engine
                    .next_retry_wakeup_ms()
                    .context("expected retry wakeup after dropped ACK")?;
                world.advance(Duration::from_millis(retry_at.saturating_sub(now)))?;
                continue;
            }

            if replay.mutation_id == expected_keys[1] && dropped_ack_simulated {
                let msg_id = resp["message"]["id"]
                    .as_str()
                    .context("chat.send missing message.id on retry")?
                    .to_owned();
                ensure!(
                    resp["idempotent"].as_bool() == Some(true)
                        && resp["created"].as_bool() == Some(false),
                    "retry of dropped-ACK message #2 must be idempotent: {resp}"
                );
                ensure!(
                    dropped_ack_first_msg_id.as_deref() == Some(msg_id.as_str()),
                    "idempotent retry returned different message ID: first={dropped_ack_first_msg_id:?}, retry={msg_id}"
                );
                delivered_ids.push(msg_id);
            } else if expected_keys.contains(&replay.mutation_id) {
                let msg_id = resp["message"]["id"]
                    .as_str()
                    .context("chat.send missing message.id")?
                    .to_owned();
                delivered_ids.push(msg_id);
            }

            let ok_outcome = engine.record_replay_ok(&replay.mutation_id, &resp, world.now_ms());
            ensure!(
                matches!(ok_outcome, ReplayOutcome::Applied { .. }),
                "record_replay_ok returned unexpected outcome: {ok_outcome:?}"
            );
        }

        ensure!(
            engine.pending_count() == 0 && delivered_ids.len() == 5 && dropped_ack_simulated,
            "outbox flush incomplete: pending={}, delivered={}, dropped_ack={}",
            engine.pending_count(),
            delivered_ids.len(),
            dropped_ack_simulated,
        );
        world.advance(Duration::from_millis(200))?;
        let prompts_after_offline_flush = world
            .acp("local-server")
            .context("local-server acp")?
            .prompt_telemetry();
        let spawned_for_offline_thread = prompts_after_offline_flush
            .iter()
            .filter(|t| t.thread_id.as_deref() == Some(offline_thread_id.as_str()))
            .count();
        ensure!(
            saw_suppressed_steer_replay
                && spawned_for_offline_thread == 0
                && prompts_after_offline_flush.len() == prompts_before_offline_flush,
            "OFFLINE CANCEL SUPPRESSION VIOLATION: chat.cancel + chat.steer spawned {spawned_for_offline_thread} ACP turns for {offline_thread_id} (before={prompts_before_offline_flush}, after={}, saw_suppressed={saw_suppressed_steer_replay})",
            prompts_after_offline_flush.len()
        );

        // Verify `card.move` and `chat.thread.create` actually landed on `local-server`!
        let post_flush_resp = world.web_rpc(
            "local-server",
            &session_token,
            "app.state",
            json!({ "view": "mobile" }),
        )?;
        let post_flush_snap: canban_types::Snapshot =
            serde_json::from_value(post_flush_resp["snapshot"].clone())?;
        ensure!(
            post_flush_snap
                .cards
                .iter()
                .any(|c| c.id == test_card_id && c.stage == "review"),
            "offline card.move did not land on local-server after WebSyncEngine outbox flush"
        );
        ensure!(
            post_flush_snap
                .chat_threads
                .iter()
                .any(|t| t.id == offline_thread_id),
            "offline chat.thread.create did not land on local-server after WebSyncEngine outbox flush"
        );

        // Verify `sync_action` conflict resolution (`UseMine` & `UseEdited`) on `WebSyncEngine`.
        {
            engine.update_server_snapshot(post_flush_snap.clone());
            let card_rev_now = post_flush_snap
                .cards
                .iter()
                .find(|c| c.id == test_card_id)
                .map(|c| c.revision)
                .context("test_card_id missing")?;
            // Desktop client updates title concurrently while WebUI queues an offline edit on the same title.
            let _ = world.client_call(
                "card.update",
                json!({
                    "host_id": "local",
                    "card_id": test_card_id,
                    "title": format!("Server Concurrent Title {seed}"),
                    "revision": card_rev_now,
                }),
                None,
            )?;
            let conflict_key = format!("web-conflict-edit-{seed}");
            let _ = engine
                .try_enqueue_offline(
                    "card.update",
                    &json!({
                        "card_id": test_card_id,
                        "title": format!("Offline Conflicting Title {seed}"),
                        "revision": card_rev_now,
                        "request_key": conflict_key,
                    }),
                    world.now_ms(),
                )
                .context("card.update must be queueable offline")??;
            let replay = engine
                .next_ready_replay(world.now_ms())
                .context("expected queued card.update replay")?;
            let err_msg = world
                .web_rpc(
                    "local-server",
                    &session_token,
                    replay.method,
                    replay.params.clone(),
                )
                .expect_err("stale revision card.update must fail with revision_conflict")
                .to_string();
            let refreshed_resp = world.web_rpc(
                "local-server",
                &session_token,
                "app.state",
                json!({ "view": "mobile" }),
            )?;
            let refreshed: canban_types::Snapshot =
                serde_json::from_value(refreshed_resp["snapshot"].clone())?;
            let conflict_outcome = engine.record_replay_err_with_snapshot(
                &replay.mutation_id,
                &err_msg,
                false,
                Some(refreshed),
                world.now_ms(),
            );
            ensure!(
                conflict_outcome == ReplayOutcome::RetryImmediate,
                "expected ReplayOutcome::RetryImmediate to trigger re-classification against refreshed snapshot, got {conflict_outcome:?}"
            );
            // Next `next_ready_replay` re-classifies against the refreshed snapshot -> `Conflict`!
            ensure!(
                engine.next_ready_replay(world.now_ms()).is_none(),
                "overlapping title edit must transition to Conflict and block replay"
            );
            let sync_views = engine.sync_items();
            ensure!(
                sync_views
                    .iter()
                    .any(|v| v.mutation_id == conflict_key && v.state == SyncItemState::Conflict),
                "sync_items() must surface conflicted card.update: {sync_views:?}"
            );
            // Resolve conflict via `SyncAction::UseEdited` and verify clean replay!
            let mut edited = BTreeMap::new();
            edited.insert("title".to_owned(), format!("Merged Edited Title {seed}"));
            engine.sync_action(
                &conflict_key,
                SyncAction::UseEdited { fields: edited },
                world.now_ms(),
            )?;
            let resolved_replay = engine
                .next_ready_replay(world.now_ms())
                .context("UseEdited mutation must become immediately ready")?;
            let resolved_resp = world.web_rpc(
                "local-server",
                &session_token,
                resolved_replay.method,
                resolved_replay.params,
            )?;
            let resolved_outcome = engine.record_replay_ok(
                &resolved_replay.mutation_id,
                &resolved_resp,
                world.now_ms(),
            );
            ensure!(
                matches!(resolved_outcome, ReplayOutcome::Applied { .. })
                    && engine.conflict_count() == 0
                    && engine.pending_count() == 0,
                "UseEdited conflict resolution failed: outcome={resolved_outcome:?}"
            );
        }
        world.hit("web_flaky.web_sync_engine_outbox_and_sync_actions");

        let final_list = world.web_rpc(
            "local-server",
            &session_token,
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
        )?;
        let final_msgs: Vec<ChatMessage> = serde_json::from_value(final_list["messages"].clone())
            .context("deserialize final chat.messages.list")?;
        let outbox_msgs: Vec<&ChatMessage> = final_msgs
            .iter()
            .filter(|m| {
                m.sender_kind == ChatSenderKind::User
                    && m.client_request_key
                        .as_deref()
                        .is_some_and(|k| k.starts_with(&format!("flaky-outbox-{seed}-")))
            })
            .collect();

        ensure!(
            outbox_msgs.len() == 5,
            "expected exactly 5 persisted outbox messages (0 lost, 0 duplicates), found {}",
            outbox_msgs.len()
        );
        for (idx, msg) in outbox_msgs.iter().enumerate() {
            ensure!(
                msg.client_request_key.as_deref() == Some(expected_keys[idx].as_str()),
                "FIFO key mismatch at index {idx}: expected {}, got {:?}",
                expected_keys[idx],
                msg.client_request_key
            );
            let msg_text: String = msg
                .parts
                .iter()
                .filter_map(|p| match p {
                    ChatContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            ensure!(
                msg_text == expected_texts[idx],
                "FIFO text mismatch at index {idx}: expected '{}', got '{}'",
                expected_texts[idx],
                msg_text
            );
            ensure!(
                msg.id == delivered_ids[idx],
                "FIFO message id mismatch at index {idx}: expected {}, got {}",
                delivered_ids[idx],
                msg.id
            );
        }
        world.hit("web_flaky.outbox_queue_fifo_idempotent_verified");

        // =====================================================================
        // Test 4: Idle Thread (`has_streaming == false`) Completed Bot Message
        //         with `RichEmbed(kind: "card")` -> `PushEvent::ChatDelta` +
        //         `WebSyncEngine::parse_ws_event_frame` + `AppEvent::Changed`
        // =====================================================================
        {
            let snap_before_idle = world
                .server("local-server")
                .context("local-server")?
                .snapshot()?;
            let has_streaming_session = snap_before_idle
                .acp_sessions
                .iter()
                .any(|s| s.thread_id == MAIN_THREAD_ID && s.state.is_active());
            let has_streaming_msg = final_msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            ensure!(
                !has_streaming_session && !has_streaming_msg,
                "expected MAIN_THREAD_ID to be idle before Test 4"
            );

            world.client_call(
                "bot.update",
                json!({
                    "host_id": "local",
                    "bot_id": MAIN_BOT_ID,
                    "permission_mode": "auto",
                }),
                None,
            )?;

            let srv = world.server("local-server").context("local-server")?;
            let now_ms = srv.now_ms() as i64;
            let token = srv.mcp_registry().issue_token(
                &format!("sess-flaky-idle-{seed}"),
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(MAIN_BOT_ID.to_owned()),
                    scope_id: None,
                    resource_ref: None,
                    source_trust: McpSourceTrust::TrustedOwner,
                    enabled_toolsets: vec!["core".into(), "kanban".into()],
                    issued_at: now_ms,
                    expires_at: None,
                },
            )?;

            let dispatch_resp = srv
                .mcp_call_in_process(
                    &token,
                    JsonRpcRequest {
                        jsonrpc: JSONRPC_VERSION.to_owned(),
                        id: Some(JsonRpcId::Number(1)),
                        method: "tools/call".to_owned(),
                        params: json!({
                            "name": "canban_create_task",
                            "arguments": {
                                "title": format!("Idle Thread Card Embed {seed}"),
                                "body": "Card dispatched for idle-thread RichEmbed push check.",
                            }
                        }),
                    },
                )
                .context("canban_create_task response missing")?;
            let dispatch_json: Value = serde_json::from_str(
                dispatch_resp
                    .result
                    .as_ref()
                    .and_then(|r| r["content"][0]["text"].as_str())
                    .context("canban_create_task text missing")?,
            )?;
            let idle_card_id = dispatch_json["id"]
                .as_str()
                .context("dispatched idle card id missing")?
                .to_owned();

            // Drain any stale frames already sitting on `real_ws` before posting the idle bot message.
            while real_ws.try_recv().is_some() {}
            let idle_app_rx = srv.subscribe();
            let mut idle_client_msgs = final_msgs.clone();

            let card_embed = RichEmbed {
                kind: "card".to_owned(),
                title: format!("Idle Thread Card Embed {seed}"),
                subtitle: Some("General · #1".to_owned()),
                status: Some("inbox".to_owned()),
                resource_ref: Some(ResourceRef::new(
                    "card",
                    idle_card_id.clone(),
                    Some(GLOBAL_PROJECT_ID.to_owned()),
                )),
                fields: Vec::new(),
                payload: json!({
                    "card_id": idle_card_id,
                    "project_id": GLOBAL_PROJECT_ID,
                }),
            };
            let post_resp = srv
                .mcp_call_in_process(
                    &token,
                    JsonRpcRequest {
                        jsonrpc: JSONRPC_VERSION.to_owned(),
                        id: Some(JsonRpcId::Number(2)),
                        method: "tools/call".to_owned(),
                        params: json!({
                            "name": "canban_post_message",
                            "arguments": {
                                "thread_id": MAIN_THREAD_ID,
                                "text": "Dispatched card while thread was idle.",
                                "embed": card_embed,
                            }
                        }),
                    },
                )
                .context("canban_post_message response missing")?;
            let post_json: Value = serde_json::from_str(
                post_resp
                    .result
                    .as_ref()
                    .and_then(|r| r["content"][0]["text"].as_str())
                    .context("canban_post_message text missing")?,
            )?;
            let posted_msg_id = post_json["id"]
                .as_str()
                .context("posted completed bot message id missing")?
                .to_owned();

            let mut saw_idle_chat_delta = false;
            world.wait_until(5_000, |w| {
                while let Some(inbound) = real_ws.try_recv() {
                    if let SimWsInbound::Frame { frame, .. } = inbound
                        && frame["topic"].as_str() == Some("chat.delta")
                        && frame["payload"]["thread_id"].as_str() == Some(MAIN_THREAD_ID)
                    {
                        let ev = engine.parse_ws_event_frame(&frame, w.now_ms());
                        ensure!(
                            matches!(ev, Some(BackendEvent::ChatDelta { .. })),
                            "WebSyncEngine failed to parse idle ChatDelta frame: {frame}"
                        );
                        let patch_val = frame["payload"]
                            .get("patch")
                            .cloned()
                            .context("idle WS chat.delta missing patch")?;
                        let parsed: ChatDeltaPatch = serde_json::from_value(patch_val)
                            .context("deserialize idle ChatDeltaPatch")?;
                        ensure!(
                            parsed.apply_to(&mut idle_client_msgs),
                            "ChatDeltaPatch::apply_to returned false on idle thread"
                        );
                        if parsed.message_id() == posted_msg_id {
                            saw_idle_chat_delta = true;
                        }
                    }
                }
                Ok(saw_idle_chat_delta)
            })?;
            ensure!(
                saw_idle_chat_delta,
                "expected real WS /api/events chat.delta for completed Bot message '{posted_msg_id}' on idle thread"
            );

            let applied_msg = idle_client_msgs
                .iter()
                .find(|m| m.id == posted_msg_id)
                .context("applied completed Bot message missing from idle client state")?;
            ensure!(
                applied_msg.status == ChatMessageStatus::Completed
                    && applied_msg.sender_kind == ChatSenderKind::Bot,
                "unexpected applied idle message metadata: {applied_msg:?}"
            );
            let has_card_embed = applied_msg.parts.iter().any(|p| {
                matches!(
                    p,
                    ChatContentPart::RichEmbed(e)
                        if e.kind == "card"
                            && e.payload.get("card_id").and_then(Value::as_str)
                                == Some(idle_card_id.as_str())
                )
            });
            ensure!(
                has_card_embed,
                "applied idle message missing RichEmbed(kind='card') for {idle_card_id}: {:?}",
                applied_msg.parts
            );

            let mut saw_chat_app_event = false;
            while let Ok(ev) = idle_app_rx.try_recv() {
                if matches!(ev, AppEvent::Changed { topic: "chat", .. }) {
                    saw_chat_app_event = true;
                }
            }
            ensure!(
                saw_chat_app_event,
                "expected AppEvent::Changed {{ topic: \"chat\" }} after posting completed Bot message on idle thread"
            );

            let _ = srv
                .mcp_registry()
                .revoke_session(&format!("sess-flaky-idle-{seed}"));
            world.hit("web_flaky.idle_completed_card_embed_push_verified");
        }

        // =====================================================================
        // Test 5: Unified `WebSyncEngine` `ReadCache` Persistence, Incremental
        //         Tail Merge, Monotonic Merge Against Delayed Stale Responses,
        //         Eviction/Corrupt Recovery, Offline Multi-Send Parity & Retry
        // =====================================================================
        {
            ensure!(
                next_chat_follow_state(true, 0.0, 48.0)
                    && next_chat_follow_state(false, 48.0, 48.0)
                    && !next_chat_follow_state(true, 48.5, 48.0),
                "next_chat_follow_state threshold semantics mismatch"
            );

            let cache_session_id = format!("web-sess-cache-{seed}");
            let mut cache_engine = WebSyncEngine::new();
            cache_engine.reset_for_session(Some(cache_session_id.clone()));

            // 5.1 Cold open -> record_online_read -> export_cache_json -> simulated reload -> warm hit (0 RPCs).
            let list_params =
                json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD });
            let full_resp_0 = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                list_params.clone(),
            )?;
            let full_msgs_0: Vec<ChatMessage> =
                serde_json::from_value(full_resp_0["messages"].clone())
                    .context("deserialize cold full page")?;
            ensure!(
                !full_msgs_0.is_empty(),
                "expected non-empty history before Test 5"
            );
            ensure!(
                cache_engine.record_online_read(
                    "chat.messages.list",
                    &list_params,
                    &full_resp_0,
                    world.now_ms()
                ),
                "WebSyncEngine::record_online_read failed for cold full page"
            );
            let server_last_seq_0 = full_msgs_0.last().map(|m| m.sequence).unwrap_or(0);

            let persisted_cache_blob = cache_engine
                .export_cache_json()
                .context("export_cache_json missing")?;
            let mut reloaded = WebSyncEngine::new();
            reloaded.reset_for_session(Some(cache_session_id.clone()));
            ensure!(
                reloaded.import_cache_json(&persisted_cache_blob),
                "import_cache_json failed"
            );
            let warm_hit = reloaded
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .context("warm reopen cached_read missed after reload")?;
            let warm_msgs: Vec<ChatMessage> = serde_json::from_value(warm_hit["messages"].clone())?;
            ensure!(
                warm_msgs == full_msgs_0,
                "reloaded WebSyncEngine ReadCache diverged from cold full page"
            );
            cache_engine = reloaded;

            // 5.2 New messages arrive while closed -> incremental `after_sequence` -> merges into ReadCache -> exact DB parity.
            for i in 0..3 {
                world.web_rpc(
                    "local-server",
                    &session_token,
                    "chat.send",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "client_request_key": format!("cache-tail-{seed}-{i}"),
                        "text": format!("Tail message #{i} while thread closed (seed={seed})"),
                        "trigger_turn": false,
                    }),
                )?;
            }
            let inc_params = json!({
                "thread_id": MAIN_THREAD_ID,
                "after_sequence": server_last_seq_0,
                "limit": MAX_MESSAGES_PER_THREAD,
            });
            let inc_resp = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                inc_params.clone(),
            )?;
            let inc_msgs: Vec<ChatMessage> = serde_json::from_value(inc_resp["messages"].clone())?;
            ensure!(
                inc_msgs.len() == 3,
                "Incremental RPC must return ONLY the 3 missing tail messages, got {}",
                inc_msgs.len()
            );
            ensure!(
                cache_engine.record_online_read(
                    "chat.messages.list",
                    &inc_params,
                    &inc_resp,
                    world.now_ms()
                ),
                "record_online_read failed for incremental tail page"
            );

            let full_resp_1 = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                list_params.clone(),
            )?;
            let full_msgs_1: Vec<ChatMessage> =
                serde_json::from_value(full_resp_1["messages"].clone())?;
            let cached_after_inc = cache_engine
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .context("cached_read missing after incremental merge")?;
            let cached_msgs_1: Vec<ChatMessage> =
                serde_json::from_value(cached_after_inc["messages"].clone())?;
            ensure!(
                cached_msgs_1 == full_msgs_1,
                "WebSyncEngine ReadCache diverged from AppServer DB after incremental tail merge"
            );
            world.hit("web_flaky.chat_cache_incremental_sync_verified");

            // 5.3 Monotonic ReadCache Merge Oracle (Pillar 6):
            //     Inject a delayed stale `chat.messages.list` where the completed assistant message
            //     appears truncated & `Streaming`, AFTER `WebSyncEngine` already holds the newer
            //     `Completed` message -> assert ZERO truncation & ZERO rewind back to `Streaming`!
            let mut stale_resp = full_resp_1.clone();
            if let Some(arr) = stale_resp["messages"].as_array_mut()
                && let Some(stale_entry) = arr
                    .iter_mut()
                    .find(|v| v["id"].as_str() == Some(assistant_msg_id.as_str()))
            {
                stale_entry["status"] = json!("streaming");
                stale_entry["parts"] = json!([{ "type": "text", "text": "Truncated stale text" }]);
            }
            ensure!(
                cache_engine.record_online_read(
                    "chat.messages.list",
                    &list_params,
                    &stale_resp,
                    world.now_ms()
                ),
                "record_online_read failed on stale response"
            );
            let after_stale = cache_engine
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .context("cached_read missing after stale response")?;
            let after_stale_msgs: Vec<ChatMessage> =
                serde_json::from_value(after_stale["messages"].clone())?;
            let monotonic_assistant = after_stale_msgs
                .iter()
                .find(|m| m.id == assistant_msg_id)
                .context("assistant message missing after stale response")?;
            ensure!(
                monotonic_assistant.status == ChatMessageStatus::Completed
                    && monotonic_assistant == persisted_assistant,
                "MONOTONIC READCACHE VIOLATION: delayed stale chat.messages.list truncated or rewound Completed assistant message: {:?}",
                monotonic_assistant
            );
            world.hit("web_flaky.web_sync_engine_monotonic_read_cache");

            // 5.4 Gap/reset recovery via full-page reload restores exact parity.
            let gap_full_resp = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                list_params.clone(),
            )?;
            ensure!(
                cache_engine.record_online_read(
                    "chat.messages.list",
                    &list_params,
                    &gap_full_resp,
                    world.now_ms()
                ),
                "gap fallback record_online_read failed"
            );
            world.hit("web_flaky.chat_cache_gap_and_reset_recovery_verified");

            // 5.5 Corrupt JSON, session mismatch, unknown version rejection, & byte-budget eviction.
            let mut probe_engine = WebSyncEngine::new();
            probe_engine.reset_for_session(Some(cache_session_id.clone()));
            ensure!(
                !probe_engine.import_cache_json("{not-valid-json"),
                "corrupt cache JSON must return false"
            );
            ensure!(
                !probe_engine.import_outbox_json("{not-valid-json"),
                "corrupt outbox JSON must return false"
            );
            let mut wrong_sess_engine = WebSyncEngine::new();
            wrong_sess_engine.reset_for_session(Some("other-session".to_owned()));
            ensure!(
                !wrong_sess_engine.import_cache_json(&persisted_cache_blob),
                "mismatched session_id must reject persisted ReadCache"
            );
            let wrong_ver = json!({
                "version": 999,
                "session_id": cache_session_id,
                "cache": {},
            })
            .to_string();
            ensure!(
                !probe_engine.import_cache_json(&wrong_ver),
                "unknown ReadCache version must be rejected"
            );

            // Byte-budget eviction on `WebSyncEngine::with_cache_budget`.
            let budget_bytes = 64 * 1024;
            let mut small_engine = WebSyncEngine::with_cache_budget(budget_bytes);
            small_engine.reset_for_session(Some(cache_session_id.clone()));
            let big_text = "x".repeat(20_000);
            for i in 0..8 {
                let tid = format!("thread:big:{i:02}");
                let mut m = full_msgs_1[0].clone();
                m.id = format!("m-big-{i:02}");
                m.thread_id = tid.clone();
                m.sequence = 1;
                m.parts = vec![ChatContentPart::Text {
                    text: big_text.clone(),
                }];
                let p = json!({ "thread_id": tid, "limit": MAX_MESSAGES_PER_THREAD });
                let r =
                    json!({ "thread": Value::Null, "messages": [m], "read_cursor": Value::Null });
                let _ =
                    small_engine.record_online_read("chat.messages.list", &p, &r, 2_000 + i as u64);
            }
            ensure!(
                small_engine.reads.total_bytes() <= budget_bytes && small_engine.reads.len() < 8,
                "WebSyncEngine ReadCache byte-budget eviction failed: bytes={}, len={}",
                small_engine.reads.total_bytes(),
                small_engine.reads.len()
            );
            world.hit("web_flaky.chat_cache_eviction_and_corrupt_recovery_verified");

            // 5.6 Offline multi-send (3 consecutive messages) -> export outbox + cache -> reload ->
            //     reconnect -> FIFO idempotent flush -> exact ReadCache + DB parity.
            let offline_now = world.now_ms();
            let mut offline_keys = Vec::with_capacity(3);
            for i in 0..3 {
                let key = format!("offline-multi-{seed}-{i}");
                let _ = cache_engine
                    .try_enqueue_offline(
                        "chat.send",
                        &json!({
                            "thread_id": MAIN_THREAD_ID,
                            "client_request_key": key,
                            "text": format!("Offline consecutive message #{i} (seed={seed})"),
                            "trigger_turn": false,
                        }),
                        offline_now + i as u64,
                    )
                    .context("chat.send must queue offline")??;
                offline_keys.push(key);
            }
            // Simulate transient failure on head before reload.
            let head_fail = cache_engine
                .next_ready_replay(offline_now)
                .context("expected head offline-multi")?;
            let _ = cache_engine.record_replay_err(
                &head_fail.mutation_id,
                "Network request failed",
                true,
                offline_now,
            );
            let outbox_blob = cache_engine
                .export_outbox_json()
                .context("export offline-multi outbox")?;
            let cache_blob = cache_engine
                .export_cache_json()
                .context("export offline-multi cache")?;

            let mut reloaded_offline = WebSyncEngine::new();
            reloaded_offline.reset_for_session(Some(cache_session_id.clone()));
            ensure!(reloaded_offline.import_outbox_json(&outbox_blob));
            ensure!(reloaded_offline.import_cache_json(&cache_blob));
            ensure!(
                reloaded_offline.pending_count() == 3,
                "reloaded offline WebSyncEngine lost messages: {}",
                reloaded_offline.pending_count()
            );
            cache_engine = reloaded_offline;

            world.advance(Duration::from_millis(200))?;
            cache_engine.on_reconnect(world.now_ms());

            let mut replayed_second = false;
            while let Some(replay) = cache_engine.next_ready_replay(world.now_ms()) {
                let resp = world.web_rpc(
                    "local-server",
                    &session_token,
                    replay.method,
                    replay.params.clone(),
                )?;
                if replay.mutation_id == offline_keys[1] && !replayed_second {
                    replayed_second = true;
                    let dup_resp = world.web_rpc(
                        "local-server",
                        &session_token,
                        replay.method,
                        replay.params.clone(),
                    )?;
                    ensure!(
                        dup_resp["idempotent"].as_bool() == Some(true),
                        "expected idempotent=true on duplicate offline replay"
                    );
                }
                let _ = cache_engine.record_replay_ok(&replay.mutation_id, &resp, world.now_ms());
            }
            ensure!(
                cache_engine.pending_count() == 0 && replayed_second,
                "offline outbox did not flush all 3 messages cleanly"
            );

            let db_after_offline_resp = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                list_params.clone(),
            )?;
            let db_after_offline: Vec<ChatMessage> =
                serde_json::from_value(db_after_offline_resp["messages"].clone())?;
            let cached_after_offline = cache_engine
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .context("cached_read missing after offline flush")?;
            let cached_offline_msgs: Vec<ChatMessage> =
                serde_json::from_value(cached_after_offline["messages"].clone())?;
            ensure!(
                cached_offline_msgs == db_after_offline,
                "WebSyncEngine ReadCache diverged from AppServer DB after offline multi-send flush"
            );
            let offline_tail_keys: Vec<&str> = db_after_offline
                .iter()
                .filter_map(|m| m.client_request_key.as_deref())
                .filter(|k| k.starts_with(&format!("offline-multi-{seed}-")))
                .collect();
            ensure!(
                offline_tail_keys == offline_keys.iter().map(String::as_str).collect::<Vec<_>>(),
                "offline multi-send FIFO order/uniqueness mismatch: {offline_tail_keys:?}"
            );
            world.hit("web_flaky.offline_outbox_reconnect_cache_parity_verified");

            // 5.7 Load failure (injected `chat.messages.list` failpoint) -> explicit Retry -> clean recovery.
            let prev_max = db_after_offline.last().map(|m| m.sequence).unwrap_or(0);
            world.web_rpc(
                "local-server",
                &session_token,
                "chat.send",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "client_request_key": format!("retry-after-err-{seed}"),
                    "text": format!("Message awaiting retry recovery (seed={seed})"),
                    "trigger_turn": false,
                }),
            )?;
            world.failpoints("local-server").arm(
                "chat.messages.list",
                FailpointAction::FailOnce("injected storage.io_error".into()),
            );
            let retry_params = json!({
                "thread_id": MAIN_THREAD_ID,
                "after_sequence": prev_max,
                "limit": MAX_MESSAGES_PER_THREAD,
            });
            let failed_load = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                retry_params.clone(),
            );
            ensure!(
                failed_load.is_err(),
                "expected injected chat.messages.list failpoint to return error"
            );
            let retry_resp = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                retry_params.clone(),
            )?;
            let retry_msgs: Vec<ChatMessage> =
                serde_json::from_value(retry_resp["messages"].clone())?;
            ensure!(
                retry_msgs.len() == 1,
                "retry incremental fetch should return only the 1 new message, got {}",
                retry_msgs.len()
            );
            ensure!(
                cache_engine.record_online_read(
                    "chat.messages.list",
                    &retry_params,
                    &retry_resp,
                    world.now_ms()
                ),
                "record_online_read failed after Retry recovery"
            );
            let final_db_resp = world.web_rpc(
                "local-server",
                &session_token,
                "chat.messages.list",
                list_params.clone(),
            )?;
            let final_db_msgs: Vec<ChatMessage> =
                serde_json::from_value(final_db_resp["messages"].clone())?;
            let final_cached = cache_engine
                .cached_read("chat.messages.list", &list_params, world.now_ms())
                .context("cached_read missing after retry recovery")?;
            let final_cached_msgs: Vec<ChatMessage> =
                serde_json::from_value(final_cached["messages"].clone())?;
            ensure!(
                final_cached_msgs == final_db_msgs,
                "WebSyncEngine ReadCache did not reach exact DB parity after Retry recovery"
            );
            world.hit("web_flaky.chat_load_error_retry_recovery_verified");
        }

        // =====================================================================
        // Test 6 (Regression #84-1): Post-server-restart `chat.delta` delivery
        //   after `AppServer.push_seq` resets to 0 while `web_sessions` persist!
        // =====================================================================
        {
            real_ws.close();
            // `engine` previously processed 50+ `chat.delta` frames (`last_delta_seq > 50`).
            // Bounce `local-server` so `AppServer.push_seq` resets to 0, while the persisted
            // `web_session` token remains valid across restart!
            world.bounce_server("local-server")?;
            world.heal_and_quiesce(10_000)?;
            let mut post_restart_ws =
                SimWebWsClient::connect(world, "local-server", &session_token)?;
            let restart_now = world.now_ms();
            engine.on_ws_disconnect(restart_now);
            let _ = engine.on_ws_open_plan(true, restart_now);

            world
                .acp("local-server")
                .context("local-server acp after bounce")?
                .enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "PostRestartChunk1-" }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "PostRestartChunk2" }
                        }),
                    ],
                    inter_chunk_delay_ms: 20,
                    ..SimAcpScriptedTurn::default()
                });
            let restart_send = world.web_rpc(
                "local-server",
                &session_token,
                "chat.send",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "client_request_key": format!("post-restart-delta-{seed}"),
                    "text": "Verify post-restart chat.delta delivery after push_seq reset",
                    "trigger_turn": true,
                }),
            )?;
            let restart_asst_id = restart_send["assistant_message_id"]
                .as_str()
                .context("post-restart chat.send missing assistant_message_id")?
                .to_owned();

            let mut restart_deltas_parsed = 0usize;
            let mut saw_low_seq_frame = false;
            let mut saw_restart_completed = false;
            world.wait_until(10_000, |w| {
                while let Some(inbound) = post_restart_ws.try_recv() {
                    if let SimWsInbound::Frame { frame, .. } = inbound
                        && frame["topic"].as_str() == Some("chat.delta")
                        && frame["payload"]["thread_id"].as_str() == Some(MAIN_THREAD_ID)
                    {
                        let frame_seq = frame["id"]
                            .as_str()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(u64::MAX);
                        if frame_seq < 50 {
                            saw_low_seq_frame = true;
                        }
                        let parsed_ev = engine.parse_ws_event_frame(&frame, w.now_ms());
                        ensure!(
                            matches!(parsed_ev, Some(BackendEvent::ChatDelta { .. })),
                            "REGRESSION #84-1 VIOLATION: post-restart chat.delta (id={frame_seq}) was dropped by WebSyncEngine! frame={frame}"
                        );
                        restart_deltas_parsed += 1;
                        if let Some(patch_val) = frame["payload"].get("patch")
                            && let Ok(ChatDeltaPatch::FullMessage { message }) =
                                serde_json::from_value::<ChatDeltaPatch>(patch_val.clone())
                            && message.id == restart_asst_id
                            && message.status == ChatMessageStatus::Completed
                        {
                            saw_restart_completed = true;
                        }
                    }
                }
                Ok(saw_restart_completed)
            })?;
            ensure!(
                saw_low_seq_frame && restart_deltas_parsed >= 3 && saw_restart_completed,
                "REGRESSION #84-1: expected low-seq post-restart chat.delta delivery (low_seq={saw_low_seq_frame}, parsed={restart_deltas_parsed}, completed={saw_restart_completed})"
            );
            post_restart_ws.close();
        }

        // =====================================================================
        // Test 7: Full-Stack `WebClientEngine` + `SimWebHost` + `SimWebStorage`
        //         against REAL `canban_web::router` + REAL `AppServer` + SQLite
        // =====================================================================
        verify_full_stack_web_engine_resilience(world, seed)?;

        // =====================================================================
        // Test 8: Round 1 `WebSyncEngine` Offline Cold-Boot Snapshot Hydration,
        //         Quota Eviction, Non-HoL Per-Entity Outbox, & `WebNetworkHealth`
        // =====================================================================
        verify_web_sync_engine_round1_resilience(world, seed, &session_id, &session_token)?;

        // =====================================================================
        // Test 9: Round 2 `WebSyncEngine` Session-Scoped Drafts & ACP Runtimes
        //         Cold-Boot Reload Hydration + Strict Session Isolation/Wipe
        // =====================================================================
        verify_web_sync_drafts_and_acp_runtimes_session_isolation(
            world,
            seed,
            &session_id,
            &session_token,
        )?;

        // =====================================================================
        // Test 10: Mounted WebUI (`WebUiSimSession` + `WebSyncEngine` + real
        //          `canban-web` WS `/api/events`) Live Mid-Stream `chat.steer`
        //          + Thread Switch + Browser Reload + Wire-to-DOM Content & Order
        // =====================================================================
        verify_mounted_webui_live_steer_dom_parity(world, seed)?;

        // =====================================================================
        // Test 11: Cellular Bandwidth Cap (32–128 KB/s) + Transient `path_clog`
        //          Backpressure on Large `app.state` & Streaming Chat Burst
        //          (real Noise + yamux/1 + Turmoil + `FaultyStream` + WebUI WS)
        // =====================================================================
        verify_cellular_bandwidth_cap_and_path_clog(world, seed, &session_token)?;

        world.heal_and_quiesce(10_000)?;
        world.wire_dedup_audit().assert_all_clean().map_err(|msg| {
            anyhow::anyhow!("web_flaky_reconnect_and_stream WireDedupAudit violation: {msg}")
        })?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

fn verify_cellular_bandwidth_cap_and_path_clog(
    world: &mut crate::world::SimWorld,
    seed: u64,
    session_token: &str,
) -> Result<()> {
    // 1. Seed a rich project + 20 cards (~16 KiB `app.state`) + 24-chunk ACP streaming turn
    //    on `remote-a`, which `ui-client` accesses over REAL Noise + yamux/1 + Turmoil + `FaultyStream`.
    let remote_dir = world.project_dir("cellular-remote-a")?;
    let remote_proj_res = world.client_call(
        "project.create",
        json!({
            "host_id": "remote-a",
            "name": "Cellular Remote-A Project",
            "directory": remote_dir,
        }),
        None,
    )?;
    let remote_proj = remote_proj_res["id"]
        .as_str()
        .context("remote-a project.create missing id")?
        .to_owned();

    let mut seeded_cards = Vec::with_capacity(20);
    for i in 0..20 {
        let body = format!(
            "Cellular large app.state card #{i:02} (seed={seed}): {}",
            "frame-chunk-0123456789abcdef-".repeat(14)
        );
        let c = world.client_call(
            "card.create",
            json!({
                "host_id": "remote-a",
                "project_id": remote_proj,
                "title": format!("Cellular State Card {i:02} ({seed})"),
                "body": body,
            }),
            None,
        )?;
        seeded_cards.push(
            c["id"]
                .as_str()
                .context("remote-a card.create missing id")?
                .to_owned(),
        );
    }

    let bw_thread = world.client_call(
        "chat.thread.create",
        json!({
            "host_id": "remote-a",
            "scope_id": remote_proj,
            "title": "Cellular Bandwidth + Clog Stream",
        }),
        None,
    )?;
    let bw_tid = bw_thread["thread"]["id"]
        .as_str()
        .context("remote-a chat.thread.create missing thread.id")?
        .to_owned();

    let stream_updates: Vec<Value> = (0..24)
        .map(|i| {
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!(
                        "CellularStream {i:02}: constrained link token-bucket + path_clog burst (seed={seed}) {}\n",
                        "delta-bytes-".repeat(18)
                    ),
                }
            })
        })
        .collect();
    world
        .acp("remote-a")
        .context("missing remote-a acp")?
        .enqueue_turn(SimAcpScriptedTurn {
            updates: stream_updates,
            inter_chunk_delay_ms: 15,
            ..SimAcpScriptedTurn::default()
        });

    // Deterministic cellular bandwidth cap in [32, 128] KB/s + 1_000ms transient `path_clog`.
    let bw_kbps = 32 + (seed % 3) * 32;
    let bw_bps = bw_kbps * 1024;
    let clog_ms = 1_000u64;
    let bw_before = world.stream_fault_policy().bandwidth_throttle_events();
    let clog_before = world.stream_fault_policy().path_clog_events();

    world
        .stream_fault_policy()
        .arm_bandwidth_cap("remote-a", bw_bps, Some(2048), Some(clog_ms));

    let t_start = world.now_ms();
    let send_res = world.client_call(
        "chat.send",
        json!({
            "thread_id": bw_tid,
            "text": "Run 24-chunk cellular streaming burst with large app.state.",
            "client_request_key": format!("web-flaky-cellular-stream-{seed}"),
            "trigger_turn": true,
        }),
        None,
    )?;
    let asst_id = send_res["assistant_message_id"]
        .as_str()
        .context("remote-a chat.send missing assistant_message_id")?
        .to_owned();

    // Pull large `app.state` over the bandwidth-capped + clogged `FaultyStream`.
    let state_resp = world.client_call("app.state", json!({ "host_id": "remote-a" }), None)?;
    let state_bytes = serde_json::to_vec(&state_resp)?.len();
    ensure!(
        state_bytes >= 10_240,
        "expected large remote-a app.state >= 10 KiB under cellular cap, got {state_bytes} B"
    );
    let cards = state_resp["snapshot"]["cards"]
        .as_array()
        .or_else(|| state_resp["cards"].as_array())
        .context("remote-a app.state missing cards")?;
    for cid in &seeded_cards {
        ensure!(
            cards.iter().any(|c| c["id"].as_str() == Some(cid.as_str())),
            "large remote-a app.state missing seeded card '{cid}'"
        );
    }

    // Wait for the streaming turn to complete cleanly with zero deadlock.
    let bw_deadline = world.now_ms() + 25_000;
    loop {
        let list = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": bw_tid, "limit": 50 }),
            None,
        )?;
        let done = list["messages"].as_array().is_some_and(|msgs| {
            msgs.iter().any(|m| {
                m["id"].as_str() == Some(asst_id.as_str())
                    && m["status"].as_str() == Some("completed")
            })
        });
        if done {
            break;
        }
        ensure!(
            world.now_ms() < bw_deadline,
            "timed out waiting for remote-a 24-chunk streaming turn under cellular bandwidth cap + path_clog"
        );
        world.advance(Duration::from_millis(100))?;
    }
    let elapsed_ms = world.now_ms().saturating_sub(t_start);

    let bw_after = world.stream_fault_policy().bandwidth_throttle_events();
    let clog_after = world.stream_fault_policy().path_clog_events();
    ensure!(
        elapsed_ms >= clog_ms && elapsed_ms < 25_000,
        "expected cellular bandwidth+clog elapsed_ms in {clog_ms}..25000ms, got {elapsed_ms}ms"
    );
    ensure!(
        bw_after > bw_before && crate::trace::coverage_hit_count("net.fault.bandwidth_cap") > 0,
        "expected FaultyStream bandwidth_cap to fire on remote-a (before={bw_before}, after={bw_after})"
    );
    ensure!(
        clog_after > clog_before && crate::trace::coverage_hit_count("net.fault.path_clog") > 0,
        "expected FaultyStream path_clog to fire on remote-a (before={clog_before}, after={clog_after})"
    );

    // Complete client vs authoritative server message parity.
    let client_msgs = world.client_call(
        "chat.messages.list",
        json!({ "thread_id": bw_tid, "limit": 50 }),
        None,
    )?;
    let server_msgs = world.server_call(
        "remote-a",
        "chat.messages.list",
        json!({ "thread_id": bw_tid, "limit": 50 }),
    )?;
    ensure!(
        client_msgs["messages"] == server_msgs["messages"],
        "remote-a client vs server message parity diverged after cellular bandwidth cap + path_clog"
    );

    // Heal `remote-a` and verify immediate clean recovery + zero parked wakers.
    world.stream_fault_policy().heal_host("remote-a");
    ensure!(
        world.stream_fault_policy().parked_waker_count() == 0,
        "expected 0 parked stream wakers after healing remote-a, got {}",
        world.stream_fault_policy().parked_waker_count()
    );
    let t_heal = world.now_ms();
    let heal_send = world.client_call(
        "chat.send",
        json!({
            "thread_id": bw_tid,
            "text": "post-heal cellular probe",
            "client_request_key": format!("web-flaky-cellular-post-heal-{seed}"),
            "trigger_turn": false,
        }),
        None,
    )?;
    let heal_elapsed = world.now_ms().saturating_sub(t_heal);
    ensure!(
        heal_send["message"]["id"].is_string() && heal_elapsed < 500,
        "post-heal recovery RPC failed or remained throttled: elapsed={heal_elapsed}ms resp={heal_send}"
    );

    // 2. Also verify WebUI HTTP `/api/rpc` large `app.state` + real WS `/api/events` streaming
    //    burst over cellular Turmoil latency on `local-server`.
    world.set_link_latency(WEB_CLIENT_HOST, "local-server", Duration::from_millis(45));
    let mut ws = SimWebWsClient::connect(world, "local-server", session_token)?;
    let mut engine = WebSyncEngine::new();
    let ws_updates: Vec<Value> = (0..12)
        .map(|i| {
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!("WebCellular {i:02}: constrained WS burst (seed={seed}).\n"),
                }
            })
        })
        .collect();
    world
        .acp("local-server")
        .context("local-server acp")?
        .enqueue_turn(SimAcpScriptedTurn {
            updates: ws_updates,
            inter_chunk_delay_ms: 15,
            ..SimAcpScriptedTurn::default()
        });
    let web_send = world.web_rpc(
        "local-server",
        session_token,
        "chat.send",
        json!({
            "thread_id": MAIN_THREAD_ID,
            "client_request_key": format!("web-flaky-ws-cellular-{seed}"),
            "text": "Run 12-chunk WebUI cellular WS burst.",
            "trigger_turn": true,
        }),
    )?;
    let web_asst_id = web_send["assistant_message_id"]
        .as_str()
        .context("web cellular chat.send missing assistant_message_id")?
        .to_owned();
    let web_state = world.web_rpc(
        "local-server",
        session_token,
        "app.state",
        json!({ "view": "mobile" }),
    )?;
    ensure!(
        web_state["snapshot"].is_object(),
        "WebUI cellular app.state missing snapshot"
    );
    let mut acc = StreamDeltaAccumulator::new(web_asst_id.clone());
    world.wait_until(15_000, |w| {
        acc.drain(&mut ws, &mut engine, w.now_ms())?;
        Ok(acc.completed)
    })?;
    acc.drain(&mut ws, &mut engine, world.now_ms())?;
    ws.close();
    world.set_link_latency(WEB_CLIENT_HOST, "local-server", Duration::from_millis(10));

    let persisted_list = world.web_rpc(
        "local-server",
        session_token,
        "chat.messages.list",
        json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
    )?;
    let persisted_msgs: Vec<ChatMessage> =
        serde_json::from_value(persisted_list["messages"].clone())?;
    let persisted_asst = persisted_msgs
        .iter()
        .find(|m| m.id == web_asst_id)
        .context("web cellular persisted assistant message missing")?;
    let reconstructed_asst = acc
        .client_messages
        .iter()
        .find(|m| m.id == web_asst_id)
        .context("web cellular reconstructed assistant message missing")?;
    ensure!(
        reconstructed_asst == persisted_asst && acc.append_text_count == 12,
        "web cellular WS stream parity failed (append_text_count={})",
        acc.append_text_count
    );

    world.hit("web_flaky.bandwidth_cap_and_path_clog_verified");
    Ok(())
}

fn verify_mounted_webui_live_steer_dom_parity(
    world: &mut crate::world::SimWorld,
    seed: u64,
) -> Result<()> {
    if let Some(exec) = world.exec_runner("local-server") {
        exec.register_executable("agy", "/sim/bin/agy");
    }
    // [B-SETUP] Raise scheduler concurrency cap before mounting the WebUI steer test.
    let _ = world.server_call(
        "local-server",
        "scheduler.configure",
        json!({ "max_agents": 64 }),
    );

    let mut web = WebUiSimSession::new(world, "local-server", seed ^ 0x57EE, 30, 40)?;
    let steer_bot = world.web_rpc(
        "local-server",
        web.session_token(),
        "bot.create",
        json!({
            "name": format!("WebFlaky Steer Agy {seed}"),
            "profile_id": "agy",
        }),
    )?;
    let steer_bot_id = steer_bot["bot"]["id"]
        .as_str()
        .context("Test 10: bot.create missing bot.id")?;
    let steer_tid = format!(
        "thread:bot:{}",
        canban_types::unqualified_entity_id(steer_bot_id)
    );
    let other_tid = world.web_rpc(
        "local-server",
        web.session_token(),
        "chat.thread.create",
        json!({
            "scope_id": GLOBAL_PROJECT_ID,
            "title": format!("WebFlaky Switch Target {seed}"),
        }),
    )?["thread"]["id"]
        .as_str()
        .context("Test 10: chat.thread.create missing thread.id")?
        .to_owned();

    web.refresh_server_snapshot_world(world)?;
    {
        let tid = steer_tid.clone();
        web.act(move |_, st| st.push_chat(tid))?;
    }
    web.pump_until(world, 6_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending())
    })?;

    let send_txt = format!("WebFlaky live steer prompt {seed}");
    let pre_chunk = format!("WebFlakyPreSteerChunk-{seed}-");
    let steer_txt = format!("WebFlaky mid-stream steer {seed}");
    let thought_txt = format!("WebFlakySteerThought-{seed}");
    let reply_a = format!("WebFlakySteerReplyA-{seed}-");
    let reply_b = format!("WebFlakySteerReplyB-{seed}");
    let reply_full = format!("{reply_a}{reply_b}");
    let never_tail = format!("never-web-flaky-tail-{seed}");

    if let Some(acp) = world.acp("local-server") {
        acp.failpoints().clear();
        let mut st = acp.state().lock().unwrap();
        st.scripted_turns.clear();
        st.hold_merge_queue_turns = false;
        st.handshake_delay_ms = 0;
        drop(st);
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": pre_chunk }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": never_tail }
                }),
            ],
            inter_chunk_delay_ms: 1_500,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": thought_txt }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": reply_a }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": reply_b }
                }),
            ],
            inter_chunk_delay_ms: 40,
            ..SimAcpScriptedTurn::default()
        });
    }

    web.type_composer(&send_txt)?;
    web.press("Send")?;
    web.pump_until(world, 12_000, true, |sess, w| {
        let phase_ok = w
            .server("local-server")
            .and_then(|srv| srv.live_acp_session_phase(&steer_tid))
            .is_some_and(|p| p.can_native_steer());
        Ok(phase_ok && sess.mounted.text(&pre_chunk))
    })?;

    web.type_composer(&steer_txt)?;
    web.press("Queue")?;
    web.pump_until(world, 5_000, true, |sess, _| {
        Ok(sess.mounted.node("Steer now").is_some())
    })?;
    web.press("Steer now")?;

    web.pump_until(world, 15_000, true, |sess, w| {
        let srv = w.server("local-server").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": steer_tid, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let done_reply = msgs.iter().any(|m| {
            m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Completed
                && web_msg_text(m).contains(&reply_full)
        });
        Ok(!any_streaming
            && done_reply
            && !sess.has_in_flight_or_pending()
            && sess.mounted.text(&reply_full))
    })?;
    for _ in 0..3 {
        web.step_world(world, true)?;
    }

    let read_web_msgs = |sess: &mut WebUiSimSession, tid: &str| -> Result<Vec<ChatMessage>> {
        let tid = tid.to_owned();
        sess.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .map(|st| st.messages.clone())
                    .unwrap_or_default()
            })
        })
    };

    let db_msgs: Vec<ChatMessage> = serde_json::from_value(
        world.server("local-server").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": steer_tid, "limit": 100 }),
        )?["messages"]
            .clone(),
    )?;
    let state_before = read_web_msgs(&mut web, &steer_tid)?;
    let dom_before = web.mounted.all_visible_texts();

    // Thread switch-away & switch-back.
    {
        let other = other_tid.clone();
        web.act(move |_, st| {
            st.pop();
            st.push_chat(other);
        })?;
    }
    web.pump_until(world, 8_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending())
    })?;
    {
        let tid = steer_tid.clone();
        web.act(move |_, st| {
            st.pop();
            st.push_chat(tid);
        })?;
    }
    web.pump_until(world, 8_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&reply_full))
    })?;
    for _ in 0..3 {
        web.step_world(world, true)?;
    }
    let state_after_switch = read_web_msgs(&mut web, &steer_tid)?;
    let dom_after_switch = web.mounted.all_visible_texts();

    // Full browser reload (`WebSyncEngine` localStorage export/import + unmount + clear in-RAM UI
    // cache + remount chat screen so it truly re-hydrates from ReadCache & server DB!).
    let (_, restored_cache) = web.simulate_browser_reload(world.now_ms())?;
    ensure!(
        restored_cache,
        "Test 10: WebUI simulate_browser_reload failed to restore ReadCache"
    );
    web.act(move |ui, st| {
        ui.chats.threads.update(|m| {
            m.clear();
        });
        st.pop();
    })?;
    web.pump()?;
    {
        let tid = steer_tid.clone();
        web.act(move |_, st| {
            st.push_chat(tid);
        })?;
    }
    web.pump_until(world, 10_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&reply_full))
    })?;
    for _ in 0..3 {
        web.step_world(world, true)?;
    }
    let state_after_reload = read_web_msgs(&mut web, &steer_tid)?;
    let dom_after_reload = web.mounted.all_visible_texts();

    let assert_dom_parity = |label: &str, dom: &[String]| -> Result<()> {
        ensure!(
            !dom.iter().any(|t| t.contains(&never_tail)),
            "Test 10 ({label}): cancelled pre-steer tail leaked into WebUI DOM: {dom:?}"
        );
        // Slice starting at the first user prompt in this thread so we inspect strictly the
        // active chat transcript (excluding the background Chats list preview mounted earlier
        // in the navigation stack, which only displays the latest message snippet).
        let transcript_start = dom
            .iter()
            .position(|t| t.contains(&send_txt))
            .with_context(|| {
                format!(
                    "Test 10 ({label}): send prompt {send_txt:?} missing from WebUI DOM: {dom:?}"
                )
            })?;
        let transcript_dom = &dom[transcript_start..];
        let count_in_transcript = |needle: &str| -> usize {
            transcript_dom
                .iter()
                .map(|t| t.matches(needle).count())
                .sum()
        };
        for (tag, needle) in [
            ("send", send_txt.as_str()),
            ("pre_steer", pre_chunk.as_str()),
            ("steer", steer_txt.as_str()),
            ("thought", thought_txt.as_str()),
            ("reply_full", reply_full.as_str()),
        ] {
            let cnt = count_in_transcript(needle);
            ensure!(
                cnt == 1,
                "Test 10 ({label}): expected exact 1 transcript DOM substring occurrence of {tag} ({needle:?}), got {cnt} | transcript={transcript_dom:?}"
            );
        }
        let send_i = transcript_dom
            .iter()
            .position(|t| t.contains(&send_txt))
            .context("send missing")?;
        let pre_i = transcript_dom
            .iter()
            .position(|t| t.contains(&pre_chunk))
            .context("pre_chunk missing")?;
        let steer_i = transcript_dom
            .iter()
            .position(|t| t.contains(&steer_txt))
            .context("steer missing")?;
        let thought_i = transcript_dom
            .iter()
            .position(|t| t.contains(&thought_txt))
            .context("thought missing")?;
        let reply_i = transcript_dom
            .iter()
            .position(|t| t.contains(&reply_full))
            .context("reply_full missing")?;
        ensure!(
            send_i < pre_i && pre_i < steer_i && steer_i < thought_i && thought_i < reply_i,
            "Test 10 ({label}) WEBUI RENDERED DOM CAUSAL ORDER VIOLATION: send={send_i}, pre={pre_i}, steer={steer_i}, thought={thought_i}, reply={reply_i} | transcript={transcript_dom:?}"
        );
        Ok(())
    };

    assert_dom_parity("before_switch", &dom_before)?;
    assert_dom_parity("after_switch", &dom_after_switch)?;
    assert_dom_parity("after_reload", &dom_after_reload)?;

    // Exact DB <-> UI state ID order parity across live stream, switch, and browser reload.
    let db_ids: Vec<&str> = db_msgs.iter().map(|m| m.id.as_str()).collect();
    let before_ids: Vec<&str> = state_before.iter().map(|m| m.id.as_str()).collect();
    let switch_ids: Vec<&str> = state_after_switch.iter().map(|m| m.id.as_str()).collect();
    let reload_ids: Vec<&str> = state_after_reload.iter().map(|m| m.id.as_str()).collect();
    ensure!(
        db_ids == before_ids && db_ids == switch_ids && db_ids == reload_ids,
        "Test 10 WEBUI DB<->UI MESSAGE ID ORDER DIVERGENCE:\n  db={db_ids:?}\n  before={before_ids:?}\n  switch={switch_ids:?}\n  reload={reload_ids:?}"
    );

    // Wire-emitted -> DB -> DOM completeness check for every non-tainted wire chunk on `steer_tid`.
    let emitted = world
        .acp("local-server")
        .context("local-server acp missing")?
        .untainted_emitted_parent_replies();
    let wire_texts: Vec<String> = emitted
        .into_iter()
        .filter(|e| {
            e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                && e.thread_id.as_deref() == Some(steer_tid.as_str())
        })
        .map(|e| e.text)
        .collect();
    ensure!(
        wire_texts.iter().any(|t| t.contains(&pre_chunk))
            && wire_texts.iter().any(|t| t.contains(&reply_a))
            && wire_texts.iter().any(|t| t.contains(&reply_b)),
        "Test 10: expected ACP wire telemetry to contain pre_chunk + reply_a + reply_b, got {wire_texts:?}"
    );
    let combined_dom_reload = dom_after_reload.join("\n");
    for chunk in &wire_texts {
        ensure!(
            db_msgs.iter().any(|m| web_msg_text(m).contains(chunk)),
            "Test 10: wire-emitted chunk {chunk:?} missing from server DB"
        );
        ensure!(
            combined_dom_reload.contains(chunk),
            "Test 10: wire-emitted chunk {chunk:?} missing from reloaded WebUI DOM"
        );
    }

    world.hit("web_flaky.webui_live_steer_dom_order_and_reload_parity");
    Ok(())
}

fn verify_web_sync_engine_round1_resilience(
    world: &mut crate::world::SimWorld,
    seed: u64,
    session_id: &str,
    session_token: &str,
) -> Result<()> {
    // -------------------------------------------------------------------------
    // 8.1 Offline cold-boot snapshot + read-cache + outbox JSON persistence &
    //     hydration -> offline mutations -> online reconcile
    // -------------------------------------------------------------------------
    let t0 = world.now_ms();
    let init_state = world.web_rpc(
        "local-server",
        session_token,
        "app.state",
        json!({ "view": "mobile" }),
    )?;
    let init_snap: canban_types::Snapshot = serde_json::from_value(init_state["snapshot"].clone())
        .context("Test 8.1 deserialize mobile snapshot")?;

    let mut eng1 = WebSyncEngine::new();
    eng1.reset_for_session(Some(session_id.to_owned()));
    ensure!(
        eng1.snapshot_storage_key() == WEB_SNAPSHOT_STORAGE_KEY,
        "unexpected snapshot_storage_key: {}",
        eng1.snapshot_storage_key()
    );
    eng1.update_server_snapshot_at(init_snap.clone(), t0);

    let list_params = json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD });
    let list_resp = world.web_rpc(
        "local-server",
        session_token,
        "chat.messages.list",
        list_params.clone(),
    )?;
    ensure!(
        eng1.record_online_read("chat.messages.list", &list_params, &list_resp, t0),
        "Test 8.1 failed to cache chat.messages.list"
    );
    let rt_params = json!({});
    let rt_resp = world.web_rpc(
        "local-server",
        session_token,
        "acp.runtimes.list",
        rt_params.clone(),
    )?;
    ensure!(
        eng1.record_online_read("acp.runtimes.list", &rt_params, &rt_resp, t0),
        "Test 8.1 failed to cache acp.runtimes.list"
    );

    // Enqueue offline mutations before simulated browser cold close/reopen.
    let cold_msg_1_key = format!("r1-cold-msg1-{seed}");
    let cold_msg_1_text = format!("Cold-boot offline message #1 (seed={seed})");
    let cold_card_key = format!("r1-cold-card-{seed}");
    let cold_card_title = format!("Cold-boot offline card {seed}");
    let r_msg1 = eng1
        .try_enqueue_offline(
            "chat.send",
            &json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": cold_msg_1_key,
                "text": cold_msg_1_text,
                "trigger_turn": false,
            }),
            t0 + 10,
        )
        .context("chat.send must be queueable offline")??;
    ensure!(r_msg1["offline_queued"] == true);
    let r_card = eng1
        .try_enqueue_offline(
            "card.create",
            &json!({
                "project_id": GLOBAL_PROJECT_ID,
                "request_key": cold_card_key,
                "title": cold_card_title,
                "body": "Created before offline cold boot",
            }),
            t0 + 20,
        )
        .context("card.create must be queueable offline")??;
    ensure!(r_card["offline_queued"] == true);

    let snap_json = eng1
        .export_snapshot_json()
        .context("Test 8.1 export_snapshot_json returned None")?;
    let cache_json = eng1
        .export_cache_json()
        .context("Test 8.1 export_cache_json returned None")?;
    let outbox_json = eng1
        .export_outbox_json()
        .context("Test 8.1 export_outbox_json returned None")?;

    // Wrong session MUST be rejected for all 3 persisted blobs.
    let mut wrong_sess = WebSyncEngine::new();
    wrong_sess.reset_for_session(Some("wrong-session-id".to_owned()));
    ensure!(
        !wrong_sess.import_snapshot_json(&snap_json, t0 + 100)
            && !wrong_sess.import_cache_json(&cache_json)
            && !wrong_sess.import_outbox_json(&outbox_json),
        "Test 8.1 persisted blobs must reject mismatched session_id"
    );

    // Cold boot completely offline with ZERO network RPCs.
    world.advance(Duration::from_millis(500))?;
    let t_boot = world.now_ms();
    let mut eng2 = WebSyncEngine::new();
    eng2.reset_for_session(Some(session_id.to_owned()));
    ensure!(
        eng2.import_snapshot_json(&snap_json, t_boot),
        "Test 8.1 cold-boot import_snapshot_json failed"
    );
    ensure!(
        eng2.snapshot_cached_at_ms == Some(t0) && eng2.health.snapshot_cached_at_ms == Some(t0),
        "Test 8.1 import_snapshot_json must preserve original cached_at_ms={t0}: snap={:?} health={:?}",
        eng2.snapshot_cached_at_ms,
        eng2.health.snapshot_cached_at_ms
    );
    // Second import MUST NOT clobber an already-loaded live snapshot.
    ensure!(
        !eng2.import_snapshot_json(&snap_json, t_boot + 50),
        "Test 8.1 import_snapshot_json must not overwrite an already-loaded snapshot"
    );
    ensure!(eng2.import_cache_json(&cache_json));
    ensure!(eng2.import_outbox_json(&outbox_json));
    ensure!(eng2.pending_count() == 2);

    // Verify immediate offline projection + cached reads + second offline mutation on cold-booted engine.
    let cold_projected = eng2
        .projected_snapshot()
        .context("Test 8.1 projected_snapshot missing after cold boot")?;
    ensure!(
        cold_projected
            .cards
            .iter()
            .any(|c| c.title == cold_card_title),
        "Test 8.1 cold-boot projected snapshot missing offline-created card"
    );
    ensure!(
        eng2.cached_read("acp.runtimes.list", &rt_params, t_boot)
            .is_some(),
        "Test 8.1 cold-boot ReadCache missing cached acp.runtimes.list"
    );
    let cold_msg_2_key = format!("r1-cold-msg2-{seed}");
    let cold_msg_2_text = format!("Cold-boot offline message #2 (seed={seed})");
    let _ = eng2
        .try_enqueue_offline(
            "chat.send",
            &json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": cold_msg_2_key,
                "text": cold_msg_2_text,
                "trigger_turn": false,
            }),
            t_boot + 10,
        )
        .context("second offline chat.send must queue")??;
    let cached_chat_offline = eng2
        .cached_read("chat.messages.list", &list_params, t_boot + 20)
        .context("Test 8.1 cold-boot cached chat.messages.list missing")?;
    let cached_chat_msgs: Vec<ChatMessage> =
        serde_json::from_value(cached_chat_offline["messages"].clone())?;
    ensure!(
        cached_chat_msgs
            .iter()
            .any(|m| m.client_request_key.as_deref() == Some(cold_msg_1_key.as_str()))
            && cached_chat_msgs
                .iter()
                .any(|m| m.client_request_key.as_deref() == Some(cold_msg_2_key.as_str())),
        "Test 8.1 cold-boot cached_read must dynamically augment both offline messages"
    );

    // Reconnect online and reconcile all 3 queued mutations against real local-server.
    world.advance(Duration::from_millis(200))?;
    let mut safety_rounds = 0usize;
    while eng2.pending_count() > 0 {
        safety_rounds += 1;
        ensure!(
            safety_rounds <= 16,
            "Test 8.1 online reconcile did not converge"
        );
        let now = world.now_ms();
        let ready = eng2.next_ready_replays(now, MAX_CONCURRENT_OUTBOX_IN_FLIGHT);
        ensure!(
            !ready.is_empty(),
            "Test 8.1 expected ready replays on reconnect"
        );
        for replay in ready {
            let reply =
                world.web_rpc("local-server", session_token, replay.method, replay.params)?;
            let outcome = eng2.record_replay_ok(&replay.mutation_id, &reply, now);
            ensure!(
                matches!(outcome, ReplayOutcome::Applied { .. }),
                "Test 8.1 expected Applied outcome for {}, got {outcome:?}",
                replay.method
            );
        }
    }
    let synced_at = world.now_ms();
    let synced_state = world.web_rpc(
        "local-server",
        session_token,
        "app.state",
        json!({ "view": "mobile" }),
    )?;
    let synced_snap: canban_types::Snapshot =
        serde_json::from_value(synced_state["snapshot"].clone())?;
    eng2.update_server_snapshot_at(synced_snap.clone(), synced_at);
    ensure!(
        eng2.pending_count() == 0
            && eng2.health.last_synced_at_ms == Some(synced_at)
            && synced_snap.cards.iter().any(|c| c.title == cold_card_title),
        "Test 8.1 reconciled server snapshot missing cold-boot card or sync timestamp"
    );
    // [B-ORACLE] Direct server DB read to verify exact single-copy persistence after outbox replay.
    let server_msgs_after_cold: Vec<ChatMessage> = serde_json::from_value(
        world.server_call("local-server", "chat.messages.list", list_params.clone())?["messages"]
            .clone(),
    )?;
    for key in [&cold_msg_1_key, &cold_msg_2_key] {
        let cnt = server_msgs_after_cold
            .iter()
            .filter(|m| m.client_request_key.as_deref() == Some(key.as_str()))
            .count();
        ensure!(
            cnt == 1,
            "Test 8.1 expected exact 1 server DB copy of {key}, got {cnt}"
        );
    }
    world.hit("web_flaky.offline_cold_boot_snapshot_hydrate");

    // -------------------------------------------------------------------------
    // 8.2 Priority `QuotaExceeded` eviction (`evict_for_quota`):
    //     oldest read-cache -> clear read-cache -> drop persisted snapshot ->
    //     Exhausted (NEVER drops mutation outbox!)
    // -------------------------------------------------------------------------
    let t_q = world.now_ms();
    let mut q_eng = WebSyncEngine::new();
    q_eng.reset_for_session(Some(session_id.to_owned()));
    q_eng.update_server_snapshot_at(synced_snap.clone(), t_q);

    let q_params: Vec<Value> = (1..=4)
        .map(|i| json!({ "card_id": format!("quota-card-{i}-{seed}"), "target": "main" }))
        .collect();
    for (idx, params) in q_params.iter().enumerate() {
        ensure!(
            q_eng.record_online_read(
                "git.compare",
                params,
                &json!({ "files": [{ "filename": format!("f{idx}.rs"), "status": "modified" }] }),
                t_q + (idx as u64 + 1) * 10,
            ),
            "Test 8.2 failed to seed read-cache entry {idx}"
        );
    }
    for i in 1..=2 {
        let _ = q_eng
            .try_enqueue_offline(
                "chat.send",
                &json!({
                    "thread_id": MAIN_THREAD_ID,
                    "client_request_key": format!("r1-quota-outbox-{i}-{seed}"),
                    "text": format!("Must survive QuotaExceeded #{i}"),
                    "trigger_turn": false,
                }),
                t_q + 100 + i,
            )
            .context("Test 8.2 outbox enqueue")??;
    }

    // Step 1: evict oldest half (2 of 4 read-cache entries).
    let step1 = q_eng.evict_for_quota();
    ensure!(
        step1
            == QuotaEvictionStep::EvictedReadCacheEntries {
                evicted: 2,
                remaining: 2
            },
        "Test 8.2 step1 expected EvictedReadCacheEntries(2, 2), got {step1:?}"
    );
    ensure!(
        q_eng
            .cached_read("git.compare", &q_params[0], t_q + 200)
            .is_none()
            && q_eng
                .cached_read("git.compare", &q_params[1], t_q + 200)
                .is_none()
            && q_eng
                .cached_read("git.compare", &q_params[2], t_q + 200)
                .is_some()
            && q_eng
                .cached_read("git.compare", &q_params[3], t_q + 200)
                .is_some(),
        "Test 8.2 step1 did not evict strictly the 2 oldest read-cache entries"
    );
    ensure!(q_eng.export_snapshot_json().is_some() && q_eng.pending_count() == 2);

    // Step 2: evict oldest half of remaining 2 (1 of 2).
    let step2 = q_eng.evict_for_quota();
    ensure!(
        step2
            == QuotaEvictionStep::EvictedReadCacheEntries {
                evicted: 1,
                remaining: 1
            },
        "Test 8.2 step2 expected EvictedReadCacheEntries(1, 1), got {step2:?}"
    );
    ensure!(q_eng.export_snapshot_json().is_some() && q_eng.pending_count() == 2);

    // Step 3: clear last remaining read-cache entry.
    let step3 = q_eng.evict_for_quota();
    ensure!(
        step3 == QuotaEvictionStep::ClearedReadCache && q_eng.reads.is_empty(),
        "Test 8.2 step3 expected ClearedReadCache, got {step3:?}"
    );
    ensure!(q_eng.export_snapshot_json().is_some() && q_eng.pending_count() == 2);

    // Step 4: drop persisted snapshot (keeping in-memory snapshot intact for UI, outbox intact).
    let step4 = q_eng.evict_for_quota();
    ensure!(
        step4 == QuotaEvictionStep::DroppedPersistedSnapshot
            && q_eng.export_snapshot_json().is_none()
            && q_eng.last_server_snapshot.is_some()
            && q_eng.pending_count() == 2
            && q_eng.export_outbox_json().is_some(),
        "Test 8.2 step4 expected DroppedPersistedSnapshot with outbox preserved, got {step4:?}"
    );

    // Step 5: Exhausted — outbox MUST NEVER be dropped.
    let step5 = q_eng.evict_for_quota();
    ensure!(
        step5 == QuotaEvictionStep::Exhausted
            && q_eng.pending_count() == 2
            && q_eng.export_outbox_json().is_some(),
        "Test 8.2 step5 expected Exhausted with outbox strictly preserved, got {step5:?}"
    );
    world.hit("web_flaky.quota_eviction_preserves_outbox");

    // -------------------------------------------------------------------------
    // 8.3 Per-entity non-HoL concurrent outbox replay (`next_ready_replays`):
    //     up to 4 distinct `block_key()`s in-flight simultaneously, strict
    //     per-entity FIFO, and entity A backoff NEVER stalls entities B..E!
    // -------------------------------------------------------------------------
    let mut hol_cards = Vec::with_capacity(4);
    for label in ['B', 'C', 'D', 'E'] {
        let created = world.web_rpc(
            "local-server",
            session_token,
            "card.create",
            json!({
                "project_id": GLOBAL_PROJECT_ID,
                "title": format!("NonHoL-{label}-Init-{seed}"),
                "body": "initial",
            }),
        )?;
        let cid = created["id"].as_str().context("hol card id")?.to_owned();
        let rev = created["revision"].as_u64().unwrap_or(1);
        hol_cards.push((label, cid, rev));
    }
    let hol_snap: canban_types::Snapshot = serde_json::from_value(
        world.web_rpc(
            "local-server",
            session_token,
            "app.state",
            json!({ "view": "mobile" }),
        )?["snapshot"]
            .clone(),
    )?;
    let t_hol = world.now_ms();
    let mut hol_eng = WebSyncEngine::new();
    hol_eng.reset_for_session(Some(session_id.to_owned()));
    hol_eng.update_server_snapshot_at(hol_snap, t_hol);

    let a1_key = format!("r1-nonhol-a1-{seed}");
    let a2_key = format!("r1-nonhol-a2-{seed}");
    let _ = hol_eng
        .try_enqueue_offline(
            "chat.send",
            &json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": a1_key,
                "text": format!("NonHoL Entity A #1 (seed={seed})"),
                "trigger_turn": false,
            }),
            t_hol + 1,
        )
        .context("enqueue A1")??;
    let _ = hol_eng
        .try_enqueue_offline(
            "chat.send",
            &json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": a2_key,
                "text": format!("NonHoL Entity A #2 (seed={seed})"),
                "trigger_turn": false,
            }),
            t_hol + 2,
        )
        .context("enqueue A2")??;
    let mut card_keys = Vec::with_capacity(4);
    for (idx, (label, cid, rev)) in hol_cards.iter().enumerate() {
        let rk = format!("r1-nonhol-card-{label}-{seed}");
        let _ = hol_eng
            .try_enqueue_offline(
                "card.update",
                &json!({
                    "card_id": cid,
                    "revision": rev,
                    "request_key": rk,
                    "title": format!("NonHoL-{label}-Updated-{seed}"),
                }),
                t_hol + 10 + idx as u64,
            )
            .context("enqueue card update")??;
        card_keys.push((label, cid.clone(), rk));
    }
    ensure!(hol_eng.pending_count() == 6);

    // Batch 1: MUST dispatch exactly 4 distinct entities (`A1`, `B1`, `C1`, `D1`), holding back
    // `A2` (same entity as `A1`) and `E1` (5th distinct entity exceeding concurrency cap 4).
    let batch1 = hol_eng.next_ready_replays(t_hol + 20, 8);
    let batch1_ids: Vec<&str> = batch1.iter().map(|r| r.mutation_id.as_str()).collect();
    ensure!(
        batch1.len() == MAX_CONCURRENT_OUTBOX_IN_FLIGHT
            && hol_eng.in_flight_count() == MAX_CONCURRENT_OUTBOX_IN_FLIGHT
            && batch1_ids
                == vec![
                    a1_key.as_str(),
                    card_keys[0].2.as_str(),
                    card_keys[1].2.as_str(),
                    card_keys[2].2.as_str(),
                ],
        "Test 8.3 batch1 expected [A1, B1, C1, D1], got {batch1_ids:?}"
    );
    ensure!(
        hol_eng.next_ready_replays(t_hol + 20, 4).is_empty(),
        "Test 8.3 must not exceed MAX_CONCURRENT_OUTBOX_IN_FLIGHT=4"
    );

    // Fail `A1` transiently -> backs off for 1000ms. `A2` stays blocked, but `E1` launches IMMEDIATELY!
    let fail_a1 = hol_eng.record_replay_err(&a1_key, "HTTP 503 unavailable", false, t_hol + 20);
    ensure!(
        fail_a1
            == ReplayOutcome::RetryBackoff {
                retry_at_ms: t_hol + 1_020
            },
        "Test 8.3 expected A1 RetryBackoff at +1000ms, got {fail_a1:?}"
    );
    let batch2 = hol_eng.next_ready_replays(t_hol + 20, 4);
    ensure!(
        batch2.len() == 1 && batch2[0].mutation_id == card_keys[3].2,
        "Test 8.3 Entity E must dispatch immediately while Entity A is backed off (and A2 must remain blocked): got {:?}",
        batch2.iter().map(|r| &r.mutation_id).collect::<Vec<_>>()
    );

    // Complete B1, C1, D1, E1 against real server while Entity A is still in backoff!
    for replay in batch1.into_iter().skip(1).chain(batch2) {
        let reply = world.web_rpc("local-server", session_token, replay.method, replay.params)?;
        let out = hol_eng.record_replay_ok(&replay.mutation_id, &reply, t_hol + 50);
        ensure!(matches!(out, ReplayOutcome::Applied { .. }));
    }
    ensure!(
        hol_eng.pending_count() == 2 && hol_eng.in_flight_count() == 0,
        "Test 8.3 only Entity A (A1, A2) should remain pending after B..E commit"
    );
    // Still inside A1 backoff window -> neither A1 nor A2 may dispatch!
    ensure!(
        hol_eng.next_ready_replays(t_hol + 500, 4).is_empty(),
        "Test 8.3 A2 must NEVER leapfrog backed-off A1"
    );

    // Backoff expires -> ONLY A1 dispatches (strict per-entity FIFO), then A2 after A1 commits!
    let batch3 = hol_eng.next_ready_replays(t_hol + 1_020, 4);
    ensure!(
        batch3.len() == 1 && batch3[0].mutation_id == a1_key,
        "Test 8.3 expected only A1 ready after backoff, got {:?}",
        batch3.iter().map(|r| &r.mutation_id).collect::<Vec<_>>()
    );
    let a1_reply = world.web_rpc(
        "local-server",
        session_token,
        batch3[0].method,
        batch3[0].params.clone(),
    )?;
    ensure!(matches!(
        hol_eng.record_replay_ok(&batch3[0].mutation_id, &a1_reply, t_hol + 1_030),
        ReplayOutcome::Applied { .. }
    ));
    let batch4 = hol_eng.next_ready_replays(t_hol + 1_030, 4);
    ensure!(
        batch4.len() == 1 && batch4[0].mutation_id == a2_key,
        "Test 8.3 expected A2 ready immediately after A1 applied, got {:?}",
        batch4.iter().map(|r| &r.mutation_id).collect::<Vec<_>>()
    );
    let a2_reply = world.web_rpc(
        "local-server",
        session_token,
        batch4[0].method,
        batch4[0].params.clone(),
    )?;
    ensure!(matches!(
        hol_eng.record_replay_ok(&batch4[0].mutation_id, &a2_reply, t_hol + 1_040),
        ReplayOutcome::Applied { .. }
    ));
    ensure!(hol_eng.pending_count() == 0);

    // [B-ORACLE] Direct server DB read to verify strict FIFO order (`A1.sequence < A2.sequence`).
    let hol_msgs: Vec<ChatMessage> = serde_json::from_value(
        world.server_call("local-server", "chat.messages.list", list_params)?["messages"].clone(),
    )?;
    let seq_a1 = hol_msgs
        .iter()
        .find(|m| m.client_request_key.as_deref() == Some(a1_key.as_str()))
        .context("A1 missing in server DB")?
        .sequence;
    let seq_a2 = hol_msgs
        .iter()
        .find(|m| m.client_request_key.as_deref() == Some(a2_key.as_str()))
        .context("A2 missing in server DB")?
        .sequence;
    ensure!(
        seq_a1 < seq_a2,
        "Test 8.3 per-entity FIFO violated: A1 seq={seq_a1} >= A2 seq={seq_a2}"
    );
    let post_hol_snap = world
        .server("local-server")
        .context("local-server")?
        .snapshot()?;
    for (label, cid, _) in &card_keys {
        let card = post_hol_snap
            .cards
            .iter()
            .find(|c| c.id == *cid)
            .with_context(|| format!("Test 8.3 card {label} missing"))?;
        ensure!(
            card.title == format!("NonHoL-{label}-Updated-{seed}"),
            "Test 8.3 card {label} title mismatch: {}",
            card.title
        );
    }
    world.hit("web_flaky.non_hol_per_entity_outbox");

    // -------------------------------------------------------------------------
    // 8.4 `WebNetworkHealth` degraded / RTT / adaptive-ping / 35s-silence-probe
    // -------------------------------------------------------------------------
    let t_h = world.now_ms();
    let mut h_eng = WebSyncEngine::new();
    ensure!(
        !h_eng.health.is_degraded(t_h)
            && h_eng.health.effective_rtt_ms(t_h) == 0
            && h_eng.health.adaptive_ping_timeout_ms() == MIN_ADAPTIVE_PING_TIMEOUT_MS
            && !h_eng.health.needs_ws_silence_probe(t_h),
        "Test 8.4 unexpected initial WebNetworkHealth: {:?}",
        h_eng.health
    );

    // Fast 100ms RPC -> healthy EWMA, adaptive ping clamped to MIN (4000ms).
    h_eng.health.record_rpc_start(1, t_h);
    h_eng.health.record_rpc_ok(1, t_h + 100);
    ensure!(
        h_eng.health.ewma_rtt_ms == Some(100)
            && h_eng.health.effective_rtt_ms(t_h + 100) == 100
            && !h_eng.health.is_degraded(t_h + 100)
            && h_eng.health.adaptive_ping_timeout_ms() == MIN_ADAPTIVE_PING_TIMEOUT_MS,
        "Test 8.4 fast RPC health mismatch: {:?}",
        h_eng.health
    );

    // In-flight RPC crossing `DEGRADED_IN_FLIGHT_MS` (3000ms) surfaces degraded BEFORE timeout.
    let t_slow = t_h + 1_000;
    h_eng.health.record_rpc_start(2, t_slow);
    ensure!(
        !h_eng.health.is_degraded(t_slow + DEGRADED_IN_FLIGHT_MS - 1)
            && h_eng
                .health
                .effective_rtt_ms(t_slow + DEGRADED_IN_FLIGHT_MS - 1)
                == 100,
        "Test 8.4 in-flight RPC below 3000ms must not report degraded prematurely"
    );
    ensure!(
        h_eng.health.is_degraded(t_slow + DEGRADED_IN_FLIGHT_MS)
            && h_eng
                .health
                .effective_rtt_ms(t_slow + DEGRADED_IN_FLIGHT_MS)
                == DEGRADED_IN_FLIGHT_MS,
        "Test 8.4 in-flight RPC >= 3000ms must immediately report degraded & effective_rtt_ms=3000"
    );
    h_eng.health.record_rpc_cancel(2);
    ensure!(
        h_eng.health.in_flight_count() == 0 && !h_eng.health.is_degraded(t_slow + 4_000),
        "Test 8.4 record_rpc_cancel must clear in-flight tracking cleanly"
    );

    // Sustained high RTT lifts EWMA >= DEGRADED_EWMA_RTT_MS (2500ms) & scales adaptive ping timeout.
    let mut t_cur = t_slow + 5_000;
    for id in 10..20 {
        h_eng.health.record_rpc_start(id, t_cur);
        h_eng.health.record_rpc_ok(id, t_cur + 3_200);
        t_cur += 3_500;
    }
    let mid_ewma = h_eng.health.ewma_rtt_ms.unwrap_or(0);
    let mid_ping = h_eng.health.adaptive_ping_timeout_ms();
    ensure!(
        mid_ewma >= DEGRADED_EWMA_RTT_MS
            && h_eng.health.is_degraded(t_cur)
            && mid_ping == mid_ewma * 3
            && mid_ping > MIN_ADAPTIVE_PING_TIMEOUT_MS
            && mid_ping < MAX_ADAPTIVE_PING_TIMEOUT_MS,
        "Test 8.4 sustained 3200ms RTT must degrade EWMA & scale adaptive ping: ewma={mid_ewma} ping={mid_ping}"
    );

    // Extreme RTT clamps adaptive ping timeout at MAX_ADAPTIVE_PING_TIMEOUT_MS (15_000ms).
    for id in 20..35 {
        h_eng.health.record_rpc_start(id, t_cur);
        h_eng.health.record_rpc_ok(id, t_cur + 8_000);
        t_cur += 8_500;
    }
    ensure!(
        h_eng.health.adaptive_ping_timeout_ms() == MAX_ADAPTIVE_PING_TIMEOUT_MS,
        "Test 8.4 extreme RTT must clamp adaptive ping timeout to {MAX_ADAPTIVE_PING_TIMEOUT_MS}ms, got {}",
        h_eng.health.adaptive_ping_timeout_ms()
    );

    // Transport error increments consecutive_http_timeouts -> degraded; next ok clears counter.
    h_eng.health.reset();
    h_eng.health.record_rpc_start(40, t_cur);
    h_eng.health.record_rpc_transport_error(40, t_cur + 500);
    ensure!(
        h_eng.health.consecutive_http_timeouts == 1 && h_eng.health.is_degraded(t_cur + 500),
        "Test 8.4 transport error must set consecutive_http_timeouts=1 and is_degraded=true"
    );
    h_eng.health.record_rpc_start(41, t_cur + 600);
    h_eng.health.record_rpc_ok(41, t_cur + 700);
    ensure!(
        h_eng.health.consecutive_http_timeouts == 0 && !h_eng.health.is_degraded(t_cur + 700),
        "Test 8.4 successful fast RPC must clear consecutive_http_timeouts and degraded state"
    );

    // 35s WebSocket silence watchdog (`WS_SILENCE_PROBE_MS`).
    let t_ws = t_cur + 1_000;
    h_eng.health.record_ws_frame(t_ws);
    ensure!(
        !h_eng
            .health
            .needs_ws_silence_probe(t_ws + WS_SILENCE_PROBE_MS - 1),
        "Test 8.4 WS silence probe must NOT fire before 35_000ms"
    );
    ensure!(
        h_eng
            .health
            .needs_ws_silence_probe(t_ws + WS_SILENCE_PROBE_MS),
        "Test 8.4 WS silence probe MUST fire at >= 35_000ms silence"
    );
    h_eng.health.record_ws_frame(t_ws + WS_SILENCE_PROBE_MS);
    ensure!(
        !h_eng
            .health
            .needs_ws_silence_probe(t_ws + WS_SILENCE_PROBE_MS),
        "Test 8.4 incoming WS frame must reset silence watchdog"
    );
    world.hit("web_flaky.network_health_degraded_and_watchdog");

    Ok(())
}

fn verify_web_sync_drafts_and_acp_runtimes_session_isolation(
    world: &mut crate::world::SimWorld,
    seed: u64,
    session_id: &str,
    session_token: &str,
) -> Result<()> {
    let mut eng1 = WebSyncEngine::new();
    eng1.reset_for_session(Some(session_id.to_owned()));
    ensure!(
        eng1.drafts_storage_key() == WEB_DRAFTS_STORAGE_KEY
            && eng1.acp_runtimes_storage_key() == WEB_ACP_RUNTIMES_STORAGE_KEY,
        "Test 9 unexpected storage keys: drafts={} acp_runtimes={}",
        eng1.drafts_storage_key(),
        eng1.acp_runtimes_storage_key()
    );
    ensure!(
        eng1.export_drafts_json().is_none() && eng1.export_acp_runtimes_json().is_none(),
        "Test 9 empty engine must export None for drafts and acp_runtimes"
    );

    // Populate session-scoped chat & card drafts + primary/per-host ACP runtimes.
    let mut chat_drafts = BTreeMap::new();
    chat_drafts.insert(
        MAIN_THREAD_ID.to_owned(),
        format!("Unsent main chat draft across cold boot (seed={seed})"),
    );
    chat_drafts.insert(
        format!("thread:conv-draft-{seed}"),
        "Follow-up conversation draft".to_owned(),
    );
    let mut card_drafts = BTreeMap::new();
    card_drafts.insert(
        format!("new-card:{GLOBAL_PROJECT_ID}"),
        json!({
            "title": format!("Offline draft card {seed}"),
            "body": "Persisted across browser reload",
            "updated_at": world.now_ms(),
        }),
    );
    card_drafts.insert(
        format!("card:edit-{seed}"),
        json!({
            "title": "Edited card draft",
            "updated_at": world.now_ms() + 5,
        }),
    );
    ensure!(
        eng1.set_drafts(chat_drafts.clone(), card_drafts.clone()),
        "Test 9 initial set_drafts must report changed=true"
    );
    ensure!(
        !eng1.set_drafts(chat_drafts.clone(), card_drafts.clone()),
        "Test 9 identical set_drafts must be idempotent (changed=false)"
    );

    let local_runtimes = world.web_rpc(
        "local-server",
        session_token,
        "acp.runtimes.list",
        json!({}),
    )?;
    let remote_runtimes = json!({
        "default_acp_agent": "codex",
        "runtimes": [{
            "id": "codex",
            "name": "Codex (remote)",
            "installed": true,
            "capabilities": { "models": ["gpt-5"] },
        }],
    });
    let mut by_host = BTreeMap::new();
    by_host.insert("local".to_owned(), local_runtimes.clone());
    by_host.insert("devpc".to_owned(), remote_runtimes.clone());
    ensure!(
        eng1.set_acp_runtimes(
            Some(local_runtimes.clone()),
            Some("local".to_owned()),
            by_host.clone(),
        ),
        "Test 9 initial set_acp_runtimes must report changed=true"
    );
    ensure!(
        !eng1.set_acp_runtimes(
            Some(local_runtimes.clone()),
            Some("local".to_owned()),
            by_host.clone(),
        ),
        "Test 9 identical set_acp_runtimes must be idempotent (changed=false)"
    );

    let drafts_json = eng1
        .export_drafts_json()
        .context("Test 9 export_drafts_json returned None")?;
    let runtimes_json = eng1
        .export_acp_runtimes_json()
        .context("Test 9 export_acp_runtimes_json returned None")?;

    // 1. Offline cold-boot reload hydration (matching session_id, zero network RPCs).
    let mut cold = WebSyncEngine::new();
    cold.reset_for_session(Some(session_id.to_owned()));
    ensure!(
        cold.import_drafts_json(&drafts_json),
        "Test 9 cold-boot import_drafts_json failed for matching session_id"
    );
    ensure!(
        cold.import_acp_runtimes_json(&runtimes_json),
        "Test 9 cold-boot import_acp_runtimes_json failed for matching session_id"
    );
    ensure!(
        cold.chat_drafts == chat_drafts && cold.card_drafts == card_drafts,
        "Test 9 cold-boot hydrated drafts diverged from exported drafts"
    );
    ensure!(
        cold.acp_runtimes_primary.as_ref() == Some(&local_runtimes)
            && cold.acp_runtimes_owner_host.as_deref() == Some("local")
            && cold.acp_runtimes_by_host == by_host,
        "Test 9 cold-boot hydrated acp_runtimes diverged from exported metadata"
    );

    // 2. Merge-safety: pre-existing live in-memory drafts/runtimes are preserved when older
    //    persisted blobs arrive asynchronously after cold boot.
    let mut live_merge = WebSyncEngine::new();
    live_merge.reset_for_session(Some(session_id.to_owned()));
    let newer_main_draft = format!("Newer live typed draft (seed={seed})");
    let mut live_chat = BTreeMap::new();
    live_chat.insert(MAIN_THREAD_ID.to_owned(), newer_main_draft.clone());
    live_merge.set_drafts(live_chat, BTreeMap::new());
    let newer_primary = json!({ "default_acp_agent": "claude", "runtimes": [] });
    let mut live_hosts = BTreeMap::new();
    live_hosts.insert("devpc".to_owned(), newer_primary.clone());
    live_merge.set_acp_runtimes(
        Some(newer_primary.clone()),
        Some("devpc".to_owned()),
        live_hosts,
    );
    ensure!(
        live_merge.import_drafts_json(&drafts_json)
            && live_merge.import_acp_runtimes_json(&runtimes_json),
        "Test 9 merge import failed on matching session_id"
    );
    ensure!(
        live_merge
            .chat_drafts
            .get(MAIN_THREAD_ID)
            .map(String::as_str)
            == Some(newer_main_draft.as_str())
            && live_merge
                .chat_drafts
                .contains_key(&format!("thread:conv-draft-{seed}"))
            && live_merge.card_drafts == card_drafts,
        "Test 9 import_drafts_json must preserve live in-memory drafts while hydrating missing keys"
    );
    ensure!(
        live_merge.acp_runtimes_primary.as_ref() == Some(&newer_primary)
            && live_merge.acp_runtimes_owner_host.as_deref() == Some("devpc")
            && live_merge.acp_runtimes_by_host.get("devpc") == Some(&newer_primary)
            && live_merge.acp_runtimes_by_host.get("local") == Some(&local_runtimes),
        "Test 9 import_acp_runtimes_json must preserve live runtimes while hydrating missing hosts"
    );

    // 3. Strict rejection on mismatched session_id, unauthenticated (None) session, wrong version,
    //    and corrupt JSON.
    let mut wrong_sess = WebSyncEngine::new();
    wrong_sess.reset_for_session(Some(format!("mismatched-session-{seed}")));
    ensure!(
        !wrong_sess.import_drafts_json(&drafts_json)
            && !wrong_sess.import_acp_runtimes_json(&runtimes_json)
            && wrong_sess.chat_drafts.is_empty()
            && wrong_sess.card_drafts.is_empty()
            && wrong_sess.acp_runtimes_primary.is_none()
            && wrong_sess.acp_runtimes_by_host.is_empty(),
        "Test 9 mismatched session_id MUST reject both drafts and acp_runtimes without mutating state"
    );

    let mut no_sess = WebSyncEngine::new();
    no_sess.reset_for_session(None);
    ensure!(
        !no_sess.import_drafts_json(&drafts_json)
            && !no_sess.import_acp_runtimes_json(&runtimes_json),
        "Test 9 None session MUST reject session-scoped drafts and acp_runtimes"
    );

    let mut bad_ver_drafts: Value = serde_json::from_str(&drafts_json)?;
    bad_ver_drafts["version"] = json!(999);
    let mut bad_ver_rt: Value = serde_json::from_str(&runtimes_json)?;
    bad_ver_rt["version"] = json!(999);
    let mut ver_check = WebSyncEngine::new();
    ver_check.reset_for_session(Some(session_id.to_owned()));
    ensure!(
        !ver_check.import_drafts_json(&bad_ver_drafts.to_string())
            && !ver_check.import_acp_runtimes_json(&bad_ver_rt.to_string())
            && !ver_check.import_drafts_json("{corrupt")
            && !ver_check.import_acp_runtimes_json("{corrupt"),
        "Test 9 wrong version or corrupt JSON MUST be rejected cleanly"
    );

    // 4. Strict wipe on `reset_for_session` (session switch / sign-out / 401/4401).
    cold.reset_for_session(Some(format!("rotated-session-{seed}")));
    ensure!(
        cold.chat_drafts.is_empty()
            && cold.card_drafts.is_empty()
            && cold.acp_runtimes_primary.is_none()
            && cold.acp_runtimes_owner_host.is_none()
            && cold.acp_runtimes_by_host.is_empty()
            && cold.export_drafts_json().is_none()
            && cold.export_acp_runtimes_json().is_none(),
        "Test 9 reset_for_session MUST wipe all cached drafts and acp_runtimes"
    );
    ensure!(
        !cold.import_drafts_json(&drafts_json) && !cold.import_acp_runtimes_json(&runtimes_json),
        "Test 9 post-reset engine MUST reject previous session's persisted blobs"
    );

    world.hit("web_flaky.drafts_and_acp_runtimes_session_isolation");
    Ok(())
}

fn verify_full_stack_web_engine_resilience(
    world: &mut crate::world::SimWorld,
    seed: u64,
) -> Result<()> {
    let dir_a = world.project_dir("web-engine-alpha")?;
    let dir_b = world.project_dir("web-engine-beta")?;
    let proj_a = world.client_call(
        "project.create",
        json!({ "host_id": "local", "name": "Web Alpha", "directory": dir_a }),
        None,
    )?;
    let proj_b = world.client_call(
        "project.create",
        json!({ "host_id": "local", "name": "Web Beta", "directory": dir_b }),
        None,
    )?;
    let pid_a = proj_a["id"].as_str().context("pid_a")?.to_owned();
    let pid_b = proj_b["id"].as_str().context("pid_b")?.to_owned();
    ensure!(pid_a != pid_b, "expected distinct project IDs");

    let initial_now = world.now_ms();

    // Create a pairing code via Desktop `MultiHostClient`; `WebClientEngine::auth_pair` will
    // exchange it via real cross-host `turmoil` HTTP `POST /api/auth/pair`.
    let pair_code_1 = world.client_call(
        "web.pair.create",
        json!({ "host_id": "local", "ttl_secs": 300 }),
        None,
    )?["code"]
        .as_str()
        .context("pair_code_1")?
        .to_owned();
    let pair_code_2 = world.client_call(
        "web.pair.create",
        json!({ "host_id": "local", "ttl_secs": 300 }),
        None,
    )?["code"]
        .as_str()
        .context("pair_code_2")?
        .to_owned();

    let storage = SimWebStorage::new();
    let host = SimWebHost::for_turmoil(world, "local-server", storage.clone(), initial_now);
    let fence_storage = SimWebStorage::new();
    let fence_host =
        SimWebHost::for_turmoil(world, "local-server", fence_storage.clone(), initial_now);

    let hits = world.web_client_run_local(600_000, move || async move {
        let mut hits: Vec<&'static str> = Vec::new();
        let engine = WebClientEngine::new(host.clone());
        engine.set_chat_send_trigger_turn(Some(false));

        let session = engine
            .auth_pair(&pair_code_1, "Sim Mobile Safari")
            .await
            .map_err(|e| anyhow::anyhow!("auth_pair failed: {e}"))?;
        ensure!(
            session.authenticated && session.session_id.is_some(),
            "expected authenticated web session after pair: {session:?}"
        );

        // Save `last_project = pid_b` (second project, NOT projects.first()!) and `theme = "dracula"`.
        let cfg_res = engine
            .call_routed(
                "utilities.configure",
                json!({ "theme": "dracula", "last_project": pid_b }),
            )
            .await
            .map_err(|e| anyhow::anyhow!("local utilities.configure failed: {e}"))?;
        ensure!(
            cfg_res["preferences"]["theme"].as_str() == Some("dracula")
                && cfg_res["preferences"]["last_project"].as_str() == Some(pid_b.as_str()),
            "local utilities.configure returned unexpected state: {cfg_res}"
        );
        ensure!(
            host.rpc_call_count("utilities.configure") == 0
                && host.rpc_call_count("utilities.state") == 0,
            "utilities.configure / utilities.state MUST NEVER hit /api/rpc!"
        );
        ensure!(
            host.theme_syncs()
                .iter()
                .any(|p| p["theme"].as_str() == Some("dracula")
                    && p["bg"].as_str().is_some_and(|b| b.starts_with('#'))),
            "expected canban:theme:sync emission on theme change: {:?}",
            host.theme_syncs()
        );

        // Pre-seed chat cache in storage before testing cold-boot delayed storage race.
        let snap0 = engine
            .merged_snapshot_if_changed()
            .await
            .map_err(|e| anyhow::anyhow!("initial app.state: {e}"))?
            .context("expected initial snapshot")?;
        let main_seq_0 = snap0
            .chat_threads
            .iter()
            .find(|t| t.id == MAIN_THREAD_ID)
            .map(|t| t.last_sequence)
            .context("MAIN_THREAD_ID missing")?;
        let cached_0 = engine
            .sync_chat_thread(MAIN_THREAD_ID, main_seq_0, false, false)
            .await
            .map_err(|e| anyhow::anyhow!("initial sync_chat_thread: {e}"))?;
        ensure!(!cached_0.is_empty(), "expected non-empty chat cache before reload");

        // Pre-seed 1 persisted outbox message in storage before reload so we verify strict FIFO
        // merge ordering (`[persisted, newer_in_memory]`) when delayed storage reads resolve!
        host.set_online(false);
        let persisted_outbox_key = engine
            .enqueue_chat_send(
                MAIN_THREAD_ID.to_owned(),
                format!("Persisted pre-reload outbox msg (seed={seed})"),
                false,
            )
            .await;
        host.set_online(true);
        ensure!(
            storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some(),
            "expected persisted outbox item in SimWebStorage before reload"
        );

        // ---------------------------------------------------------------------
        // 6.1 Cold-boot async `storage.get` delayed past `app.state`
        // ---------------------------------------------------------------------
        let reloaded = host.reload_web_client();
        reloaded.set_chat_send_trigger_turn(Some(false));
        let reads_before_cold = storage.reads_started();
        storage.set_hold_reads(true);

        // Start `auth_session()` (will block on `ensure_storage_loaded()` while reads are held!)
        let reloaded_auth = reloaded.clone();
        let auth_task = tokio::task::spawn_local(async move { reloaded_auth.auth_session().await });
        tokio::task::yield_now().await;

        // Meanwhile, `app.state` completes IMMEDIATELY before `storage.get` resolves!
        let cold_snap = reloaded
            .merged_snapshot_if_changed()
            .await
            .map_err(|e| anyhow::anyhow!("cold app.state failed: {e}"))?
            .context("expected cold snapshot")?;
        ensure!(
            cold_snap.projects.first().map(|p| p.id.as_str()) != Some(pid_b.as_str()),
            "test precondition: pid_b must not be projects.first() (first={:?}, pid_b={pid_b})",
            cold_snap.projects.first().map(|p| &p.id)
        );

        // Concurrently start `utilities.state` (simulating `presenter::refresh` restoring project)
        // AND enqueue a new in-memory outbox message + apply a newer in-memory chat delta BEFORE
        // `storage.get` resolves!
        let reloaded_prefs = reloaded.clone();
        let prefs_task =
            tokio::task::spawn_local(async move { reloaded_prefs.call_routed("utilities.state", json!({})).await });
        tokio::task::yield_now().await;

        let in_flight_outbox_key = reloaded
            .enqueue_chat_send(
                MAIN_THREAD_ID.to_owned(),
                format!("In-memory msg queued during delayed cold storage load (seed={seed})"),
                false,
            )
            .await;
        // Simulate a thread load + live WS delta completing in memory BEFORE delayed `storage.get`
        // finishes with older persisted cache -> coalesced merge MUST keep the newer in-memory state!
        reloaded
            .store_chat_full_page(MAIN_THREAD_ID, cached_0.clone())
            .await;
        let mut newer_msg = cached_0.last().context("last cached msg")?.clone();
        newer_msg.id = format!("in-mem-delta-{seed}");
        newer_msg.sequence = main_seq_0 + 1;
        let applied_delta = reloaded
            .apply_cached_chat_delta(
                MAIN_THREAD_ID,
                &ChatDeltaPatch::FullMessage {
                    message: newer_msg.clone(),
                },
            )
            .await;
        ensure!(applied_delta, "expected in-memory delta to apply during delayed load");

        // Prove the delayed storage read actually started and is genuinely parked behind the gate!
        ensure!(
            storage.reads_started() > reads_before_cold && !reloaded.is_storage_loaded(),
            "expected cold storage load to be genuinely parked on hold_reads gate (before={reads_before_cold}, now={})",
            storage.reads_started()
        );

        // Now release delayed `storage.get` reads!
        storage.set_hold_reads(false);
        let auth_res = auth_task
            .await
            .context("join auth_task")?
            .map_err(|e| anyhow::anyhow!("cold auth_session failed: {e}"))?;
        ensure!(auth_res.authenticated, "expected cold auth_session authenticated");
        let prefs_state = prefs_task
            .await
            .context("join prefs_task")?
            .map_err(|e| anyhow::anyhow!("cold utilities.state failed: {e}"))?;

        let restored_pid = restore_project_from_prefs(&cold_snap.projects, &prefs_state);
        ensure!(
            restored_pid.as_deref() == Some(pid_b.as_str()),
            "cold boot delayed storage must restore saved last_project={pid_b}, got {restored_pid:?}"
        );
        ensure!(
            prefs_state["preferences"]["theme"].as_str() == Some("dracula"),
            "cold boot must restore saved theme=dracula: {prefs_state}"
        );
        let merged_keys: Vec<String> = reloaded
            .outbox_items()
            .into_iter()
            .map(|i| i.client_request_key)
            .collect();
        ensure!(
            merged_keys == vec![persisted_outbox_key.clone(), in_flight_outbox_key.clone()],
            "coalesced storage load must preserve persisted + in-memory outbox in strict FIFO order: {merged_keys:?}"
        );
        ensure!(
            reloaded
                .cached_chat_messages(MAIN_THREAD_ID)
                .iter()
                .any(|m| m.id == newer_msg.id),
            "coalesced storage load clobbered newer in-memory chat delta!"
        );
        // Clean up the synthetic test delta & flush both persisted + in-memory outbox items cleanly.
        reloaded
            .store_chat_full_page(MAIN_THREAD_ID, cached_0.clone())
            .await;
        let (acked_cold, _, _) = reloaded.flush_outbox_once().await;
        ensure!(
            acked_cold == 2 && reloaded.outbox_len() == 0,
            "failed to flush both cold outbox items (acked={acked_cold}, remaining={})",
            reloaded.outbox_len()
        );

        // Verify `load_gen` fencing: if `handle_unauthorized` fires while `set_authenticated`'s
        // `ensure_storage_loaded` is parked on delayed reads (with session prefs & outbox on
        // disk), waiting tasks wake cleanly without deadlock, stale session data is discarded,
        // and the post-401 reload keeps device `theme` while leaving session state empty.
        for key in [
            WEB_DEVICE_PREFS_STORAGE_KEY,
            WEB_SESSION_PREFS_STORAGE_KEY,
            WEB_CHAT_OUTBOX_STORAGE_KEY,
        ] {
            if let Some(raw) = storage.get_raw(key) {
                fence_storage.inject_raw(key, Some(&raw));
            }
        }
        fence_host.set_now_ms(host.now_ms());
        let fenced_tab = WebClientEngine::new(fence_host);
        let reads_before_fence = fence_storage.reads_started();
        fence_storage.set_hold_reads(true);
        let fenced_reader = fenced_tab.clone();
        let fenced_auth = auth_res.clone();
        let fenced_task = tokio::task::spawn_local(async move {
            fenced_reader.set_authenticated(&fenced_auth).await;
        });
        tokio::task::yield_now().await;
        ensure!(
            fence_storage.reads_started() > reads_before_fence && fenced_tab.is_authenticated(),
            "expected fenced set_authenticated storage load to be parked on storage gate"
        );
        fenced_tab.handle_unauthorized().await;
        fence_storage.set_hold_reads(false);
        fenced_task.await.context("join fenced_task")?;
        ensure!(
            !fenced_tab.is_authenticated()
                && fenced_tab.session_id().is_none()
                && fenced_tab.is_storage_loaded()
                && fenced_tab.outbox_len() == 0
                && fenced_tab.preferences().session.last_project.is_none()
                && fenced_tab.preferences().device.theme == "dracula",
            "stale storage load must be fenced after handle_unauthorized while preserving device theme: auth={} sid={:?} loaded={} outbox={} prefs={:?}",
            fenced_tab.is_authenticated(),
            fenced_tab.session_id(),
            fenced_tab.is_storage_loaded(),
            fenced_tab.outbox_len(),
            fenced_tab.preferences()
        );
        hits.push("web_flaky.cold_boot_delayed_storage_restore_verified");

        // ---------------------------------------------------------------------
        // 6.2 `QuotaExceededError` priority eviction: evicts `chat_cache` first,
        //     preserves `outbox` & `prefs`, converges cleanly after reload
        // ---------------------------------------------------------------------
        let mut bloated_msgs = cached_0.clone();
        let mut big_msg = cached_0[0].clone();
        big_msg.id = format!("big-quota-msg-{seed}");
        big_msg.sequence = main_seq_0 + 50;
        big_msg.parts = vec![ChatContentPart::Text {
            text: "Q".repeat(24_000),
        }];
        bloated_msgs.push(big_msg);
        reloaded
            .store_chat_full_page(MAIN_THREAD_ID, bloated_msgs)
            .await;
        let cache_bytes_before = storage
            .get_raw(WEB_CHAT_CACHE_STORAGE_KEY)
            .map(|s| s.len())
            .unwrap_or(0);
        ensure!(
            cache_bytes_before > 20_000,
            "expected large chat_cache before quota test, got {cache_bytes_before}B"
        );

        // Set byte quota tight enough to reject adding outbox while chat_cache is present,
        // yet comfortably able to hold prefs + outbox once chat_cache is evicted!
        let tight_quota = cache_bytes_before;
        storage.set_byte_quota(Some(tight_quota));
        reloaded.host().set_online(false);
        let q_key_1 = reloaded
            .enqueue_chat_send(
                MAIN_THREAD_ID.to_owned(),
                format!("Quota survivor msg #1 (seed={seed})"),
                false,
            )
            .await;
        let q_key_2 = reloaded
            .enqueue_chat_send(
                MAIN_THREAD_ID.to_owned(),
                format!("Quota survivor msg #2 (seed={seed})"),
                false,
            )
            .await;
        ensure!(
            storage.quota_exceeded_count() > 0,
            "expected SimWebStorage to trigger QuotaExceededError"
        );
        ensure!(
            storage.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_none(),
            "QuotaExceeded must evict chat_cache first to preserve outbox & prefs"
        );
        ensure!(
            storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some()
                && storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some()
                && storage.get_raw(WEB_SESSION_PREFS_STORAGE_KEY).is_some(),
            "outbox and prefs MUST survive QuotaExceeded eviction of chat_cache"
        );

        // Clear quota, reload browser client, come back online, flush outbox -> exact DB parity!
        storage.set_byte_quota(None);
        let after_quota = host.reload_web_client();
        after_quota.set_chat_send_trigger_turn(Some(false));
        after_quota.host().set_online(true);
        let s_q = after_quota
            .auth_session()
            .await
            .map_err(|e| anyhow::anyhow!("after_quota auth_session: {e}"))?;
        ensure!(s_q.authenticated);
        let p_q = after_quota
            .call_routed("utilities.state", json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("after_quota utilities.state: {e}"))?;
        ensure!(
            p_q["preferences"]["theme"].as_str() == Some("dracula")
                && p_q["preferences"]["last_project"].as_str() == Some(pid_b.as_str()),
            "prefs did not survive QuotaExceeded + reload: {p_q}"
        );
        ensure!(
            after_quota.outbox_len() == 2,
            "both outbox messages must survive QuotaExceeded + reload, got {}",
            after_quota.outbox_len()
        );
        let (acked_q, _, _) = after_quota.flush_outbox_once().await;
        ensure!(
            acked_q == 2 && after_quota.outbox_len() == 0,
            "expected 2 quota-surviving outbox messages flushed, acked={acked_q}"
        );
        let db_after_q: Vec<ChatMessage> = serde_json::from_value(
            after_quota
                .call_routed(
                    "chat.messages.list",
                    json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
                )
                .await
                .map_err(|e| anyhow::anyhow!("list after quota: {e}"))?["messages"]
                .clone(),
        )?;
        ensure!(
            db_after_q.iter().any(|m| m.client_request_key.as_deref() == Some(q_key_1.as_str()))
                && db_after_q
                    .iter()
                    .any(|m| m.client_request_key.as_deref() == Some(q_key_2.as_str())),
            "quota-surviving outbox messages missing from AppServer SQLite"
        );
        hits.push("web_flaky.quota_exceeded_priority_eviction_verified");

        // ---------------------------------------------------------------------
        // 6.3 Corrupt/truncated JSON in SimWebStorage -> lossy recovery without panic
        // ---------------------------------------------------------------------
        storage.inject_raw(WEB_DEVICE_PREFS_STORAGE_KEY, Some("{corrupt-device-json"));
        storage.inject_raw(WEB_SESSION_PREFS_STORAGE_KEY, Some("{\"session_id\":"));
        storage.inject_raw(WEB_CHAT_OUTBOX_STORAGE_KEY, Some("[truncated"));
        storage.inject_raw(WEB_CHAT_CACHE_STORAGE_KEY, Some("{\"version\":1,\"threads\":{"));

        let corrupt_client = host.reload_web_client();
        corrupt_client.set_chat_send_trigger_turn(Some(false));
        let s_corrupt = corrupt_client
            .auth_session()
            .await
            .map_err(|e| anyhow::anyhow!("corrupt auth_session: {e}"))?;
        ensure!(s_corrupt.authenticated);
        let p_corrupt = corrupt_client
            .call_routed("utilities.state", json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("corrupt utilities.state: {e}"))?;
        ensure!(
            p_corrupt["preferences"]["theme"].as_str() == Some("canban")
                && p_corrupt["preferences"]["last_project"].is_null(),
            "corrupt prefs JSON did not recover cleanly to defaults: {p_corrupt}"
        );
        ensure!(
            corrupt_client.outbox_len() == 0,
            "corrupt outbox JSON must recover to empty queue"
        );
        let snap_corrupt = corrupt_client
            .merged_snapshot_if_changed()
            .await
            .map_err(|e| anyhow::anyhow!("corrupt app.state: {e}"))?
            .context("expected snapshot")?;
        let seq_corrupt = snap_corrupt
            .chat_threads
            .iter()
            .find(|t| t.id == MAIN_THREAD_ID)
            .map(|t| t.last_sequence)
            .context("MAIN_THREAD_ID missing")?;
        let recovered_msgs = corrupt_client
            .sync_chat_thread(MAIN_THREAD_ID, seq_corrupt, false, false)
            .await
            .map_err(|e| anyhow::anyhow!("corrupt sync_chat_thread: {e}"))?;
        ensure!(
            recovered_msgs == db_after_q,
            "corrupt storage recovery did not converge to exact DB parity"
        );
        hits.push("web_flaky.corrupt_storage_lossy_recovery_verified");

        // ---------------------------------------------------------------------
        // 6.4 Multi-tab shared `SimWebStorage` + page reload -> exact DB convergence
        // ---------------------------------------------------------------------
        let tab_a = WebClientEngine::new(host.spawn_tab());
        let tab_b = WebClientEngine::new(host.spawn_tab());
        tab_a.set_chat_send_trigger_turn(Some(false));
        tab_b.set_chat_send_trigger_turn(Some(false));
        ensure!(tab_a.auth_session().await.is_ok_and(|s| s.authenticated));
        ensure!(tab_b.auth_session().await.is_ok_and(|s| s.authenticated));

        // Tab A sends 2 messages while online; Tab B sends 1 message while offline then reloads.
        let tab_a_k1 = tab_a
            .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), format!("Tab A #1 (seed={seed})"), false)
            .await;
        let tab_a_k2 = tab_a
            .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), format!("Tab A #2 (seed={seed})"), false)
            .await;
        let (acked_a, _, _) = tab_a.flush_outbox_once().await;
        ensure!(acked_a == 2 && tab_a.outbox_len() == 0);

        tab_b.host().set_online(false);
        let tab_b_k1 = tab_b
            .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), format!("Tab B offline #1 (seed={seed})"), false)
            .await;
        // Reload Tab B on the shared SimWebStorage while online.
        let tab_b_reloaded = tab_b.host().reload_web_client();
        tab_b_reloaded.set_chat_send_trigger_turn(Some(false));
        tab_b_reloaded.host().set_online(true);
        tab_b_reloaded.on_network_change(true);
        ensure!(tab_b_reloaded.auth_session().await.is_ok_and(|s| s.authenticated));
        let (acked_b, _, _) = tab_b_reloaded.flush_outbox_once().await;
        ensure!(
            acked_b == 1 && tab_b_reloaded.outbox_len() == 0,
            "expected tab_b_reloaded to flush 1 item (acked_b={acked_b}, remaining={})",
            tab_b_reloaded.outbox_len()
        );

        let snap_mt = tab_a
            .merged_snapshot_if_changed()
            .await
            .map_err(|e| anyhow::anyhow!("multi-tab snapshot: {e}"))?
            .context("multi-tab snapshot")?;
        let seq_mt = snap_mt
            .chat_threads
            .iter()
            .find(|t| t.id == MAIN_THREAD_ID)
            .map(|t| t.last_sequence)
            .context("MAIN_THREAD_ID")?;
        let msgs_a = tab_a
            .sync_chat_thread(MAIN_THREAD_ID, seq_mt, false, false)
            .await
            .map_err(|e| anyhow::anyhow!("tab_a sync: {e}"))?;
        let msgs_b = tab_b_reloaded
            .sync_chat_thread(MAIN_THREAD_ID, seq_mt, false, false)
            .await
            .map_err(|e| anyhow::anyhow!("tab_b sync: {e}"))?;
        let db_mt: Vec<ChatMessage> = serde_json::from_value(
            tab_a
                .call_routed(
                    "chat.messages.list",
                    json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
                )
                .await
                .map_err(|e| anyhow::anyhow!("db_mt: {e}"))?["messages"]
                .clone(),
        )?;
        ensure!(
            msgs_a == db_mt && msgs_b == db_mt,
            "multi-tab caches diverged from DB!"
        );
        for key in [&tab_a_k1, &tab_a_k2, &tab_b_k1] {
            let count = db_mt
                .iter()
                .filter(|m| m.client_request_key.as_deref() == Some(key.as_str()))
                .count();
            ensure!(count == 1, "expected exactly 1 copy of {key}, got {count}");
        }
        hits.push("web_flaky.multi_tab_reload_convergence_verified");

        // ---------------------------------------------------------------------
        // 6.5 Stale-socket fencing (`socket_gen`) & browser `error`+`closed` dedup
        // ---------------------------------------------------------------------
        let ws_host = host.spawn_tab();
        let ws_eng = WebClientEngine::new(ws_host.clone());
        ensure!(ws_eng.auth_session().await.is_ok_and(|s| s.authenticated));
        let connects_start = ws_host.ws_connects().len();
        let act1 = ws_eng.connect_ws();
        let gen1 = ws_eng.active_socket_gen();
        ensure!(
            gen1 == 1 && act1.iter().any(|a| matches!(a, WsAction::Connect { socket_gen: 1, .. })),
            "expected gen=1 connect: {act1:?}"
        );
        ws_eng.on_ws_open(gen1);
        ensure!(
            ws_eng.ws_state() == WsConnectionState::Connected && !ws_eng.ws_banner_visible(),
            "expected gen=1 connected"
        );
        // Record chat delta seqs on gen=1: same-connection duplicates & lower seqs are dropped.
        ensure!(
            !ws_eng.is_duplicate_chat_delta_seq(1)
                && !ws_eng.is_duplicate_chat_delta_seq(50)
                && ws_eng.is_duplicate_chat_delta_seq(50)
                && ws_eng.is_duplicate_chat_delta_seq(1),
            "same-connection chat delta dedup failed on gen=1"
        );

        // Foreground/reconnect spawns gen=2 and opens it (simulating server restart where
        // server delta seq restarts at 1).
        ws_eng.on_ws_error(gen1); // transient disconnect on gen=1
        ws_host.advance_ms(600);
        let fg_actions = ws_eng.on_foreground();
        let gen2 = ws_eng.active_socket_gen();
        ensure!(
            gen2 == 2 && fg_actions.iter().any(|a| matches!(a, WsAction::Connect { socket_gen: 2, .. })),
            "expected gen=2 connect on foreground: {fg_actions:?}"
        );
        ws_eng.on_ws_open(gen2);
        let epoch_after_gen2 = ws_eng.reconnect_epoch();
        ensure!(
            ws_eng.ws_state() == WsConnectionState::Connected
                && !ws_eng.ws_banner_visible()
                && epoch_after_gen2 >= 1,
            "expected gen=2 connected with bumped reconnect_epoch={epoch_after_gen2}"
        );
        ensure!(
            !ws_eng.is_duplicate_chat_delta_seq(1),
            "POST-RESTART DELTA BLACKOUT: WS reconnect on_ws_open(gen=2) must clear last_delta_seq so seq=1 is accepted"
        );
        ensure!(
            ws_eng.is_duplicate_chat_delta_seq(1),
            "chat delta dedup must remain active after gen=2 reconnect"
        );
        // Stale `on_ws_open(gen=1)` must NOT clear `last_delta_seq`.
        let stale_open = ws_eng.on_ws_open(gen1);
        ensure!(
            stale_open.is_empty() && ws_eng.is_duplicate_chat_delta_seq(1),
            "stale on_ws_open(gen=1) must not clear last_delta_seq: {stale_open:?}"
        );
        // `WsAction::Resync` on an already-connected socket via `reconnect_now()` must also
        // clear `last_delta_seq`.
        ensure!(!ws_eng.is_duplicate_chat_delta_seq(12));
        let resync_acts = ws_eng.reconnect_now();
        ensure!(
            resync_acts == vec![WsAction::Resync] && !ws_eng.is_duplicate_chat_delta_seq(1),
            "WsAction::Resync must clear last_delta_seq: {resync_acts:?}"
        );

        // Late `onclose(gen=1)` and `onerror(gen=1)` arrive AFTER `gen=2` opened -> MUST BE IGNORED!
        let connects_before_stale = ws_host.ws_connects().len();
        let stale_err = ws_eng.on_ws_error(gen1);
        let stale_close = ws_eng.on_ws_closed(gen1, Some(1006)).await;
        let stale_4401 = ws_eng.on_ws_closed(gen1, Some(WS_CLOSE_SESSION_REVOKED)).await;
        ensure!(
            stale_err.is_empty() && stale_close.is_empty() && stale_4401.is_empty(),
            "stale socket gen=1 events MUST be fenced/ignored: err={stale_err:?} close={stale_close:?} 4401={stale_4401:?}"
        );
        ensure!(
            ws_eng.ws_state() == WsConnectionState::Connected
                && !ws_eng.ws_banner_visible()
                && ws_eng.active_socket_gen() == gen2
                && ws_host.ws_connects().len() == connects_before_stale
                && ws_host.ws_connects().len() > connects_start,
            "stale socket gen=1 corrupted gen=2 connected state!"
        );

        // Browser `error` + `closed` pair on active `gen=2` is deduped (stays within grace!).
        let pair_err = ws_eng.on_ws_error(gen2);
        let pair_close = ws_eng.on_ws_closed(gen2, Some(1006)).await;
        ensure!(
            !pair_err.is_empty() && pair_close.is_empty() && !ws_eng.ws_banner_visible(),
            "browser error+closed pair on same gen must be deduped (not flash banner immediately)"
        );
        hits.push("web_flaky.ws_stale_socket_fencing_verified");

        // ---------------------------------------------------------------------
        // 6.6 Startup transient 503/network error x3 -> stays reconnecting -> succeeds;
        //     contrast with 401 / WS 4401 -> immediate Unauthenticated
        // ---------------------------------------------------------------------
        let boot_host = host.spawn_tab();
        let boot_eng = WebClientEngine::new(boot_host.clone());
        boot_host.queue_fault(
            "/api/auth/session",
            SimHttpFault::SyntheticStatus(503, "daemon restarting".into()),
        );
        boot_host.queue_fault("/api/auth/session", SimHttpFault::NetworkTimeout);
        boot_host.queue_fault(
            "/api/auth/session",
            SimHttpFault::SyntheticStatus(502, "bad gateway not found".into()),
        );

        let mut startup = StartupAuthMachine::new(boot_host.now_ms());
        let expected_delays = [500u64, 1_000, 2_000];
        for (idx, expected_delay) in expected_delays.iter().enumerate() {
            let res = boot_eng.auth_session().await;
            ensure!(
                res.as_ref().is_err_and(WebRpcError::is_transient),
                "startup attempt {idx} expected transient error, got {res:?}"
            );
            let decision = startup.on_result(&res, boot_host.now_ms());
            match decision {
                StartupAuthDecision::RetryAfter {
                    delay_ms,
                    show_hint,
                } => {
                    ensure!(
                        delay_ms == *expected_delay,
                        "startup attempt {idx} backoff mismatch: got {delay_ms}, expected {expected_delay}"
                    );
                    if idx == 0 {
                        ensure!(!show_hint, "hint should not show at t=0ms");
                    }
                    boot_host.advance_ms(delay_ms);
                }
                other => bail!(
                    "transient startup failure #{idx} MUST stay reconnecting (never Unauthenticated), got {other:?}"
                ),
            }
        }
        // After 3500ms (>= 3000ms), hint flag is true; 4th attempt succeeds!
        ensure!(startup.should_show_reconnecting_hint(boot_host.now_ms()));
        let ok_res = boot_eng.auth_session().await;
        ensure!(
            matches!(
                startup.on_result(&ok_res, boot_host.now_ms()),
                StartupAuthDecision::Authenticated(_)
            ),
            "4th startup attempt should authenticate cleanly: {ok_res:?}"
        );

        // Contrast: definite `401` / `authenticated == false` -> immediate Unauthenticated!
        let unauth_host = host.spawn_tab();
        unauth_host.set_cookie_token(Some("bogus-revoked-cookie".into()));
        let unauth_eng = WebClientEngine::new(unauth_host.clone());
        let mut startup_unauth = StartupAuthMachine::new(unauth_host.now_ms());
        let unauth_res = unauth_eng.auth_session().await;
        ensure!(
            startup_unauth.on_result(&unauth_res, unauth_host.now_ms())
                == StartupAuthDecision::Unauthenticated,
            "invalid cookie must immediately transition to Unauthenticated: {unauth_res:?}"
        );
        // Contrast: WS close code `4401` on authenticated engine -> immediate logout!
        boot_eng.connect_ws();
        let boot_gen = boot_eng.active_socket_gen();
        boot_eng.on_ws_open(boot_gen);
        let rev_acts = boot_eng
            .on_ws_closed(boot_gen, Some(WS_CLOSE_SESSION_REVOKED))
            .await;
        ensure!(
            rev_acts == vec![WsAction::SessionRevoked] && !boot_eng.is_authenticated(),
            "WS close 4401 must immediately revoke session: {rev_acts:?}"
        );
        hits.push("web_flaky.startup_auth_transient_recovery_verified");

        // ---------------------------------------------------------------------
        // 6.7 Zombie half-open sleep-wake ping timeout + online/offline immediate wakeup
        // ---------------------------------------------------------------------
        let z_host = host.spawn_tab();
        let z_eng = WebClientEngine::new(z_host.clone());
        ensure!(z_eng.auth_session().await.is_ok_and(|s| s.authenticated));
        z_eng.connect_ws();
        let z_gen1 = z_eng.active_socket_gen();
        z_eng.on_ws_open(z_gen1);

        // Case A: Healthy socket responds to foreground ping probe with pong.
        let fg_probe_1 = z_eng.on_foreground();
        ensure!(
            fg_probe_1.iter().any(|a| matches!(a, WsAction::SendPing { socket_gen } if *socket_gen == z_gen1))
                && fg_probe_1.iter().any(|a| matches!(a, WsAction::SchedulePingTimeout { delay_ms, .. } if *delay_ms == WS_PING_PROBE_TIMEOUT_MS)),
            "on_foreground while connected must send ping probe with 2500ms timeout: {fg_probe_1:?}"
        );
        z_host.advance_ms(200);
        let pong_acts = z_eng.on_ws_pong(z_gen1);
        ensure!(
            z_eng.pending_ping_probe_gen().is_none()
                && z_eng.ws_state() == WsConnectionState::Connected
                && pong_acts.contains(&WsAction::FlushOutbox),
            "pong must clear ping probe and keep socket connected: {pong_acts:?}"
        );

        // Case B: Zombie socket drops ping -> 2500ms timeout forces close & fresh reconnect!
        z_host.advance_ms(5_000);
        let _ = z_eng.on_foreground();
        let zombie_probe = z_eng
            .pending_ping_probe_gen()
            .context("expected pending ping probe")?;
        z_host.advance_ms(WS_PING_PROBE_TIMEOUT_MS);
        let epoch_before_zombie = z_eng.reconnect_epoch();
        let timeout_acts = z_eng.on_ws_ping_timeout(zombie_probe);
        let z_gen2 = z_eng.active_socket_gen();
        ensure!(
            z_gen2 == z_gen1 + 1
                && timeout_acts.contains(&WsAction::CloseSocket { socket_gen: z_gen1 })
                && timeout_acts.iter().any(|a| matches!(a, WsAction::Connect { socket_gen, .. } if *socket_gen == z_gen2)),
            "zombie ping timeout must close old socket and reconnect immediately: {timeout_acts:?}"
        );
        z_eng.on_ws_open(z_gen2);
        ensure!(
            z_eng.reconnect_epoch() == epoch_before_zombie + 1,
            "zombie reconnect must increment reconnect_epoch"
        );
        // Verify JS-bridge generation parity after CloseSocket + Connect (no off-by-1 desync!):
        // subsequent SendPing on `z_gen2` MUST NOT be dropped by the JS bridge.
        ensure!(
            z_host.js_socket_gen() == z_gen2
                && z_host.js_active_socket_gen() == Some(z_gen2)
                && z_host.dropped_ws_sends() == 0,
            "JS bridge socketGen desynced after zombie CloseSocket+Connect: js_gen={} active={:?} expected={z_gen2} dropped={}",
            z_host.js_socket_gen(),
            z_host.js_active_socket_gen(),
            z_host.dropped_ws_sends()
        );
        let fg_probe_2 = z_eng.on_foreground();
        ensure!(
            fg_probe_2
                .iter()
                .any(|a| matches!(a, WsAction::SendPing { socket_gen } if *socket_gen == z_gen2))
                && z_host.dropped_ws_sends() == 0,
            "follow-up SendPing on z_gen2 was dropped by JS bridge socketGen mismatch: dropped={}",
            z_host.dropped_ws_sends()
        );
        let _ = z_eng.on_ws_pong(z_gen2);

        // Case C: `offline` pauses outbox & cancels backoff; `online` wakes immediately!
        z_eng.on_ws_error(z_gen2);
        let _ = z_eng.on_auth_check_complete(&Err(WebRpcError::Offline("offline".into()))).await;
        z_host.set_online(false);
        let off_acts = z_eng.on_network_change(false);
        ensure!(
            off_acts.contains(&WsAction::SetOutboxOffline(true)),
            "offline transition must pause outbox: {off_acts:?}"
        );
        z_host.advance_ms(300);
        z_host.set_online(true);
        let on_acts = z_eng.on_network_change(true);
        ensure!(
            on_acts.contains(&WsAction::SetOutboxOffline(false))
                && on_acts.iter().any(|a| matches!(a, WsAction::Connect { .. })),
            "online transition must immediately unpause outbox and reconnect without waiting backoff: {on_acts:?}"
        );
        let z_gen_connecting = z_eng.active_socket_gen();

        // Case C.2: `offline` while `Connecting` must close the in-flight socket, bump
        // `active_socket_gen`, and reject a stale `on_ws_open(z_gen_connecting)` while offline.
        z_host.set_online(false);
        let off_connecting_acts = z_eng.on_network_change(false);
        ensure!(
            off_connecting_acts.contains(&WsAction::CloseSocket {
                socket_gen: z_gen_connecting,
            }) && z_eng.active_socket_gen() != z_gen_connecting,
            "offline while Connecting must close in-flight socket and bump active_socket_gen: {off_connecting_acts:?}"
        );
        z_eng.on_ws_open(z_gen_connecting);
        ensure!(
            z_eng.ws_state() != WsConnectionState::Connected,
            "stale on_ws_open while offline must not transition to Connected: {:?}",
            z_eng.ws_state()
        );
        z_host.set_online(true);
        let on_after_connecting_acts = z_eng.on_network_change(true);
        ensure!(
            on_after_connecting_acts
                .iter()
                .any(|a| matches!(a, WsAction::Connect { .. })),
            "returning online after offline-during-Connecting must spawn fresh socket: {on_after_connecting_acts:?}"
        );
        let z_gen3 = z_eng.active_socket_gen();
        z_eng.on_ws_open(z_gen3);

        // Case D: Reverse-proxy / SSO auth expiration (e.g. Cloudflare Access 302 -> opaqueredirect):
        // - `StartupAuthMachine` emits `ProxyAuthRequired` (never wipes cached Canban session).
        // - `WebRpcError::ProxyAuthRequired` never drops queued outbox chat sends.
        // - `WsConnectionEngine` halts futile WS reconnect loops, keeps banner visible,
        //   turns `reconnect_now()` into `WsAction::TriggerProxyReauth`, and auto-recovers
        //   on `on_foreground()` once the proxy session is restored!
        let proxy_err = WebRpcError::ProxyAuthRequired("Gateway sign-in required".into());
        ensure!(
            !proxy_err.is_transient() && !proxy_err.is_permanent_chat_send(),
            "ProxyAuthRequired must be non-transient without permanently dropping outbox chat sends"
        );
        let mut startup_proxy = StartupAuthMachine::new(z_host.now_ms());
        ensure!(
            matches!(
                startup_proxy.on_result(&Err(proxy_err.clone()), z_host.now_ms()),
                StartupAuthDecision::ProxyAuthRequired(_)
            ),
            "StartupAuthMachine must emit ProxyAuthRequired on proxy auth redirect"
        );
        let _ = z_eng.on_ws_closed(z_gen3, Some(1006)).await;
        let proxy_acts = z_eng.on_auth_check_complete(&Err(proxy_err)).await;
        ensure!(
            proxy_acts.is_empty()
                && z_eng.proxy_auth_required()
                && z_eng.ws_state() == WsConnectionState::Disconnected
                && z_eng.ws_banner_visible()
                && z_eng.is_authenticated(),
            "ProxyAuthRequired must halt WS retry loop, show banner, and preserve local auth: acts={proxy_acts:?}"
        );
        let reauth_acts = z_eng.reconnect_now();
        ensure!(
            reauth_acts == vec![WsAction::TriggerProxyReauth],
            "reconnect_now while proxy_auth_required must emit TriggerProxyReauth: {reauth_acts:?}"
        );
        let fg_probe_proxy = z_eng.on_foreground();
        ensure!(
            fg_probe_proxy == vec![WsAction::CheckAuthSession],
            "on_foreground while proxy_auth_required must re-probe auth session: {fg_probe_proxy:?}"
        );
        let recovered_session = z_eng.auth_session().await?;
        let recover_acts = z_eng.on_auth_check_complete(&Ok(recovered_session)).await;
        ensure!(
            !z_eng.proxy_auth_required()
                && recover_acts
                    .iter()
                    .any(|a| matches!(a, WsAction::Connect { .. })),
            "valid auth probe after proxy re-auth must clear flag and reconnect WS: {recover_acts:?}"
        );
        let z_gen4 = z_eng.active_socket_gen();
        z_eng.on_ws_open(z_gen4);
        ensure!(
            z_eng.ws_state() == WsConnectionState::Connected && !z_eng.proxy_auth_required(),
            "WS must return to Connected after proxy re-auth recovery"
        );

        // Case E: Production WASM unified helpers (`start_ping_probe_with_timeout`,
        // `on_ws_frame_activity`, `mark_proxy_auth_required`, and connected `on_network_change(false)`).
        let adaptive_probe = z_eng.start_ping_probe_with_timeout(4_500, false);
        ensure!(
            adaptive_probe.iter().any(|a| matches!(
                a,
                WsAction::SchedulePingTimeout { delay_ms: 4_500, .. }
            )) && z_eng.ws_ping_probe_pending(),
            "start_ping_probe_with_timeout must arm 4500ms probe: {adaptive_probe:?}"
        );
        let activity_acts = z_eng.on_ws_frame_activity(z_gen4);
        ensure!(
            activity_acts.contains(&WsAction::FlushOutbox)
                && !z_eng.ws_ping_probe_pending()
                && z_eng.ws_is_connected(),
            "on_ws_frame_activity must clear pending ping probe on active socket: {activity_acts:?}"
        );
        z_host.set_online(false);
        let offline_connected = z_eng.on_network_change(false);
        ensure!(
            offline_connected.contains(&WsAction::CloseSocket { socket_gen: z_gen4 })
                && offline_connected.contains(&WsAction::SetOutboxOffline(true))
                && !z_eng.ws_is_connected()
                && z_eng.ws_banner_visible(),
            "offline transition while connected must close active socket and show banner: {offline_connected:?}"
        );
        z_host.set_online(true);
        let online_rec = z_eng.on_network_change(true);
        let z_gen5 = z_eng.active_socket_gen();
        ensure!(
            z_gen5 > z_gen4
                && online_rec
                    .iter()
                    .any(|a| matches!(a, WsAction::Connect { socket_gen, .. } if *socket_gen == z_gen5)),
            "online recovery after connected offline must open fresh socket gen: {online_rec:?}"
        );
        z_eng.on_ws_open(z_gen5);
        let forced_proxy = z_eng.mark_proxy_auth_required();
        ensure!(
            forced_proxy == vec![WsAction::CloseSocket { socket_gen: z_gen5 }]
                && z_eng.proxy_auth_required()
                && !z_eng.ws_is_connected()
                && z_eng.ws_banner_visible(),
            "mark_proxy_auth_required must close active socket and halt reconnect: {forced_proxy:?}"
        );
        z_eng.clear_proxy_auth_required();
        ensure!(
            !z_eng.proxy_auth_required(),
            "clear_proxy_auth_required must reset proxy auth gate"
        );

        // Case F: Duplicate same-gen `error` + `closed` dedup, `CheckAuthSession` -> `ProxyAuthRequired`
        // transition + `clear_proxy_auth_required`, and `request_auth_pair` / session switch hygiene.
        let _ = z_eng.reconnect_now();
        let z_gen6 = z_eng.active_socket_gen();
        z_eng.on_ws_open(z_gen6);
        let err_acts = z_eng.on_ws_error(z_gen6);
        ensure!(
            err_acts.contains(&WsAction::CheckAuthSession)
                && z_eng.ws_attempt_failed()
                && !z_eng.ws_is_connected(),
            "first same-gen on_ws_error must mark attempt failed and emit CheckAuthSession: {err_acts:?}"
        );
        let retry_after_err = z_eng.ws_next_retry_at_ms();
        let dup_close_acts = z_eng.on_ws_closed_sync(z_gen6, Some(1006));
        ensure!(
            dup_close_acts.is_empty() && z_eng.ws_next_retry_at_ms() == retry_after_err,
            "duplicate same-gen on_ws_closed_sync after on_ws_error must return empty actions without double-incrementing reconnect failures: {dup_close_acts:?}"
        );
        let proxy_check_acts = z_eng
            .on_auth_check_complete(&Err(WebRpcError::ProxyAuthRequired(
                "SSO redirect on CheckAuthSession".into(),
            )))
            .await;
        ensure!(
            proxy_check_acts.is_empty()
                && z_eng.proxy_auth_required()
                && z_eng.ws_state() == WsConnectionState::Disconnected
                && z_eng.ws_banner_visible()
                && z_eng.is_authenticated(),
            "CheckAuthSession -> ProxyAuthRequired must halt WS retries and preserve local auth: {proxy_check_acts:?}"
        );
        z_eng.clear_proxy_auth_required();
        ensure!(
            !z_eng.proxy_auth_required(),
            "clear_proxy_auth_required must clear proxy_auth_required after CheckAuthSession transition"
        );

        // Session switch via `request_auth_pair` + `set_authenticated`: no premature state/storage
        // mutation before `set_authenticated`, stale session prefs cleared, device theme preserved.
        let pair_host = host.spawn_tab();
        let pair_eng = WebClientEngine::new(pair_host.clone());
        let old_sess = pair_eng
            .auth_session()
            .await
            .map_err(|e| anyhow::anyhow!("pair_eng auth_session: {e}"))?;
        ensure!(old_sess.authenticated && old_sess.session_id.is_some());
        let _ = pair_eng
            .call_routed(
                "utilities.configure",
                json!({ "theme": "dracula", "last_project": pid_b }),
            )
            .await
            .map_err(|e| anyhow::anyhow!("pair_eng utilities.configure: {e}"))?;
        ensure!(
            pair_eng.preferences().session.last_project.as_deref() == Some(pid_b.as_str())
                && pair_eng.preferences().device.theme == "dracula",
            "expected old session prefs before switch"
        );
        let switched_sess = pair_eng
            .request_auth_pair(&pair_code_2, "Sim Session Switch")
            .await
            .map_err(|e| anyhow::anyhow!("request_auth_pair failed: {e}"))?;
        ensure!(
            switched_sess.authenticated
                && switched_sess.session_id.is_some()
                && switched_sess.session_id != old_sess.session_id
                && pair_eng.session_id() == old_sess.session_id,
            "request_auth_pair must return new session without prematurely mutating engine state: switched={switched_sess:?} current={:?}",
            pair_eng.session_id()
        );
        ensure!(
            !pair_eng.is_duplicate_chat_delta_seq(77) && pair_eng.is_duplicate_chat_delta_seq(77),
            "expected last_delta_seq recorded before session switch"
        );
        pair_eng.set_authenticated(&switched_sess).await;
        ensure!(
            !pair_eng.is_duplicate_chat_delta_seq(1),
            "session switch via set_authenticated must clear last_delta_seq"
        );
        ensure!(
            pair_eng.session_id() == switched_sess.session_id
                && pair_eng.preferences().session.session_id == switched_sess.session_id
                && pair_eng.preferences().session.last_project.is_none()
                && pair_eng.preferences().device.theme == "dracula",
            "session switch must update session_id, clear stale session prefs, and preserve device theme: {:?}",
            pair_eng.preferences()
        );
        let repeat_sync = pair_eng.set_authenticated_sync(&switched_sess);
        ensure!(
            repeat_sync == (false, false, false),
            "repeated set_authenticated_sync for same session must be a no-op: {repeat_sync:?}"
        );

        hits.push("web_flaky.ws_zombie_ping_and_network_wakeup_verified");

        // ---------------------------------------------------------------------
        // 6.8 Outbox offline >2 min + 502 "not found" transient (no silent drop!)
        //     + Dropped-ACK HTTP fault idempotency + idempotent read auto-retry
        // ---------------------------------------------------------------------
        let ob_host = host.spawn_tab();
        let ob_eng = WebClientEngine::new(ob_host.clone());
        ob_eng.set_chat_send_trigger_turn(Some(false));
        ensure!(ob_eng.auth_session().await.is_ok_and(|s| s.authenticated));
        ob_eng.connect_ws();
        let ob_gen = ob_eng.active_socket_gen();
        ob_eng.on_ws_open(ob_gen);

        // Go offline for 150 seconds (>2 min) and enqueue 2 messages: 0 attempts burned, 0 dropped!
        ob_host.set_online(false);
        ob_eng.on_network_change(false);
        let long_k1 = ob_eng
            .enqueue_chat_send(
                MAIN_THREAD_ID.to_owned(),
                format!("Survived 150s offline + 9x 502 #1 (seed={seed})"),
                false,
            )
            .await;
        let long_k2 = ob_eng
            .enqueue_chat_send(
                MAIN_THREAD_ID.to_owned(),
                format!("Survived 150s offline + 9x 502 #2 (seed={seed})"),
                false,
            )
            .await;
        for _ in 0..10 {
            ob_host.advance_ms(15_000);
            let (a, t, p) = ob_eng.flush_outbox_once().await;
            ensure!(a == 0 && t == 0 && p == 0, "offline outbox must not dispatch or fail");
        }
        ensure!(
            ob_eng.outbox_len() == 2 && ob_eng.outbox_items().iter().all(|i| i.attempts == 0),
            "150s offline must burn 0 attempts and drop 0 messages: {:?}",
            ob_eng.outbox_items()
        );

        // Return online, inject 9 consecutive `502 Bad Gateway` responses whose body says
        // `"upstream not found"` -> MUST be classified transient AND NEVER silently deleted!
        ob_host.set_online(true);
        ob_eng.on_network_change(true);
        for _ in 0..9 {
            ob_host.queue_fault(
                "chat.send",
                SimHttpFault::SyntheticStatus(502, "upstream not found".into()),
            );
        }
        for _ in 0..8 {
            let (a, t, p) = ob_eng.flush_outbox_once().await;
            ensure!(
                a == 0 && t == 1 && p == 0,
                "502 with 'not found' body MUST be transient (not permanent!): a={a} t={t} p={p}"
            );
            ob_host.advance_ms(20_000);
        }
        // After 8 transient attempts, item #1 is paused/retryable — STILL PRESERVED (NOT deleted)!
        ensure!(
            ob_eng.outbox_len() == 2 && ob_eng.outbox_items()[0].is_paused_retryable(),
            "outbox MUST NOT silently delete message after CHAT_OUTBOX_MAX_TRANSIENT_ATTEMPTS: {:?}",
            ob_eng.outbox_items()
        );
        // Drain the 9th queued 502 fault via clear or reconnect cycle:
        // On reconnect (`on_ws_open`), paused/retryable item resets attempts and resumes!
        let ob_gen2 = ob_eng.active_socket_gen();
        ob_eng.on_ws_open(ob_gen2);
        // Attempt 1 hits the 9th 502 transient; then queue a Dropped-ACK after server commit!
        let (_, t9, p9) = ob_eng.flush_outbox_once().await;
        ensure!(t9 == 1 && p9 == 0);
        ob_host.advance_ms(2_000);
        ob_host.queue_fault("chat.send", SimHttpFault::DropAckAfterServerCommit);
        let (a_drop, t_drop, p_drop) = ob_eng.flush_outbox_once().await;
        ensure!(
            a_drop == 0 && t_drop == 1 && p_drop == 0 && ob_eng.outbox_len() == 2,
            "dropped ACK should retry as transient: a={a_drop} t={t_drop} p={p_drop}"
        );
        ob_host.advance_ms(5_000);
        let (a_final, t_final, p_final) = ob_eng.flush_outbox_once().await;
        ensure!(
            a_final == 2 && t_final == 0 && p_final == 0 && ob_eng.outbox_len() == 0,
            "idempotent retry after dropped ACK must flush both items cleanly: a={a_final} t={t_final} p={p_final}"
        );

        // Verify exact 1 copy of each message in SQLite (0 duplicates despite Dropped-ACK!).
        let db_final: Vec<ChatMessage> = serde_json::from_value(
            ob_eng
                .call_routed(
                    "chat.messages.list",
                    json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
                )
                .await
                .map_err(|e| anyhow::anyhow!("final list: {e}"))?["messages"]
                .clone(),
        )?;
        for key in [&long_k1, &long_k2] {
            let count = db_final
                .iter()
                .filter(|m| m.client_request_key.as_deref() == Some(key.as_str()))
                .count();
            ensure!(
                count == 1,
                "expected exact 1 DB copy of {key} after dropped ACK retry, got {count}"
            );
        }

        // Verify idempotent read auto-retry (2 quick retries on transient errors while online).
        ob_host.queue_fault(
            "app.state",
            SimHttpFault::SyntheticStatus(503, "temporarily unavailable".into()),
        );
        ob_host.queue_fault("app.state", SimHttpFault::NetworkTimeout);
        let auto_retried = ob_eng
            .call_routed("app.state", json!({ "view": "mobile" }))
            .await;
        ensure!(
            auto_retried.is_ok(),
            "idempotent read app.state must auto-retry 2 transient failures and succeed: {auto_retried:?}"
        );
        hits.push("web_flaky.outbox_long_offline_and_502_transient_verified");

        // Verify `build_outbox_replay_events` multi-host host_id routing, transport/503 retry
        // isolation, permanent server-error rollback event, and replay-success metadata events.
        {
            let mut ev_sync = WebSyncEngine::new();
            ev_sync.host_id = "local".to_owned();
            let mut ts = 9_000_000_u64;

            // 1. Multi-host `chat.send` -> transport / 503 retries emit zero rollback events;
            //    `PermanentFailed` emits `ChatOutboxFailed` with `host_id = "remote-gpu"`.
            let send_params = json!({
                "thread_id": MAIN_THREAD_ID,
                "host_id": "remote-gpu",
                "text": "multi-host outbox fail check",
                "client_request_key": format!("mh-fail-{seed}"),
            });
            let _ = ev_sync
                .try_enqueue_offline("chat.send", &send_params, ts)
                .context("enqueue multi-host chat.send")??;
            let step = ev_sync
                .next_ready_replays(ts, 4)
                .into_iter()
                .next()
                .context("next_ready_replays for multi-host fail")?;
            let out_tr = ev_sync.record_replay_err(&step.mutation_id, "network down", true, ts + 10);
            ensure!(
                build_outbox_replay_events(
                    &out_tr,
                    step.method,
                    &step.params,
                    Err("network down"),
                    &step.host_id,
                )
                .is_empty(),
                "StoppedConnection must emit zero replay events"
            );
            ts += 5_000;
            let step = ev_sync
                .next_ready_replays(ts, 4)
                .into_iter()
                .next()
                .context("next_ready_replays for 503")?;
            let out_503 = ev_sync.record_replay_err_with_snapshot(
                &step.mutation_id,
                "503 Service Unavailable",
                false,
                None,
                ts,
            );
            ensure!(
                matches!(out_503, ReplayOutcome::RetryBackoff { .. })
                    && build_outbox_replay_events(
                        &out_503,
                        step.method,
                        &step.params,
                        Err("503 Service Unavailable"),
                        &step.host_id,
                    )
                    .is_empty(),
                "503 RetryBackoff must emit zero replay events"
            );
            ts += 10_000;
            let step = ev_sync
                .next_ready_replays(ts, 4)
                .into_iter()
                .next()
                .context("next_ready_replays for PermanentFailed")?;
            let out_perm = ev_sync.record_replay_err_with_snapshot(
                &step.mutation_id,
                "409 Conflict: thread archived",
                false,
                None,
                ts,
            );
            let fail_evs = build_outbox_replay_events(
                &out_perm,
                step.method,
                &step.params,
                Err("409 Conflict: thread archived"),
                &step.host_id,
            );
            ensure!(
                fail_evs.iter().any(|ev| matches!(
                    ev,
                    BackendEvent::ChatOutboxFailed {
                        host_id,
                        thread_id,
                        request_key,
                        error,
                    } if host_id == "remote-gpu"
                        && thread_id == MAIN_THREAD_ID
                        && request_key == &format!("mh-fail-{seed}")
                        && error.contains("archived")
                )),
                "PermanentFailed must emit ChatOutboxFailed with remote host_id, got {fail_evs:?}"
            );
            // Clear the permanently failed outbox item before testing subsequent chat.steer on the same thread.
            ev_sync.sync_action(&step.mutation_id, SyncAction::Discard, ts)?;

            // 2. Multi-host `chat.steer` (`native_steer: true`) -> emits `ChatDelta` +
            //    `ChatOutboxApplied { native_steer: true }` with `host_id = "remote-gpu"`.
            let steer_key = format!("mh-steer-{seed}");
            let steer_params = json!({
                "thread_id": MAIN_THREAD_ID,
                "host_id": "remote-gpu",
                "text": "multi-host native steer",
                "client_request_key": steer_key,
            });
            let _ = ev_sync
                .try_enqueue_offline("chat.steer", &steer_params, ts + 100)
                .context("enqueue multi-host chat.steer")??;
            let step = ev_sync
                .next_ready_replays(ts + 100, 4)
                .into_iter()
                .find(|s| s.method == "chat.steer")
                .context("next_ready_replays for multi-host chat.steer")?;
            let steer_reply = json!({
                "message": ChatMessage {
                    id: format!("msg-mh-steer-{seed}"),
                    thread_id: MAIN_THREAD_ID.to_owned(),
                    sequence: 77,
                    client_request_key: Some(steer_key.clone()),
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: "multi-host native steer".to_owned(),
                    }],
                    status: ChatMessageStatus::Completed,
                    created_at: ts + 100,
                    updated_at: ts + 100,
                },
                "created": true,
                "steered": true,
                "native_steer": true,
                "assistant_message_id": Value::Null,
            });
            let out_steer = ev_sync.record_replay_ok(&step.mutation_id, &steer_reply, ts + 200);
            let steer_evs = build_outbox_replay_events(
                &out_steer,
                step.method,
                &step.params,
                Ok(&steer_reply),
                &step.host_id,
            );
            ensure!(
                steer_evs.iter().any(|ev| matches!(
                    ev,
                    BackendEvent::ChatDelta { host_id, thread_id, .. }
                        if host_id == "remote-gpu" && thread_id == MAIN_THREAD_ID
                )) && steer_evs.iter().any(|ev| matches!(
                    ev,
                    BackendEvent::ChatOutboxApplied {
                        host_id,
                        thread_id,
                        request_key,
                        assistant_message_id: None,
                        native_steer: true,
                        user_message_sequence: Some(77),
                    } if host_id == "remote-gpu"
                        && thread_id == MAIN_THREAD_ID
                        && request_key == &steer_key
                )),
                "chat.steer replay must emit ChatDelta + ChatOutboxApplied with remote host_id, got {steer_evs:?}"
            );
        }

        Ok::<Vec<&'static str>, anyhow::Error>(hits)
    })?;
    for prop in hits {
        world.hit(prop);
    }

    Ok(())
}
