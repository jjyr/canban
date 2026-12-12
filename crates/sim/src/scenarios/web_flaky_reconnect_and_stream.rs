//! Named DST scenario: `web_flaky_reconnect_and_stream`.
//!
//! Validates Phase 6 WebUI/Mobile flaky-network resilience and true incremental `chat.delta`
//! streaming under deterministic simulated time:
//! 1. **Incremental `chat.delta` O(N) vs Full-Message O(N^2)**:
//!    - Subscribes to `PushEvent::ChatDelta` on `local-server` while running a 50-chunk ACP
//!      streaming turn (thinking chunks + tool_call/tool_call_update + streaming text chunks).
//!    - Applies every emitted `ChatDeltaPatch` to a client `Vec<ChatMessage>` via
//!      `ChatDeltaPatch::apply_to`, asserting 100% return `true` and that the reconstructed
//!      final `ChatMessage` matches the server's persisted `chat.messages.list` identically.
//!    - Compares total incremental WS `chat.delta` JSON wire bytes against the O(N^2)
//!      full-message baseline and asserts incremental bytes < 35% of baseline.
//! 2. **Frequent Network Flaps & Zero-Disruption Reconnect (`ReconnectCoalescer` + `if_none_match`)**:
//!    - Simulates 12 rapid disconnect/reconnect cycles (brief 400ms blips, a 2000ms outage, and
//!      2 consecutive disconnect failures) advancing the simulated clock.
//!    - Asserts `should_show_banner` stays `false` on brief 400ms blips and turns `true` after
//!      `>= 1500ms` or `>= 2` consecutive failures.
//!    - Asserts `should_resync_on_reconnect` coalesces rapid flaps within the 2000ms cooldown
//!      window, and every resync with unchanged server state returns `unchanged: true` (`<= 160 B`).
//! 3. **Offline/Flaky FIFO `ChatOutboxQueue` + Dropped-ACK Idempotency**:
//!    - Enqueues 5 messages while disconnected, persists and reloads via `to_json`/`from_json`.
//!    - Verifies exponential backoff (`1s -> 2s -> 4s`), immediate wakeup on `on_reconnect`,
//!      and a dropped ACK on message #2 replayed with the exact same `client_request_key`.
//!    - Flushes all 5 messages and asserts `chat.messages.list` contains all 5 in exact FIFO
//!      order with 0 lost and 0 duplicates, and `queue.is_empty()`.
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use canban_app_server::PushEvent;
use canban_bots::{
    ChatContentPart, ChatDeltaPatch, ChatMessage, ChatMessageStatus, ChatOutboxQueue,
    ChatSenderKind, DEFAULT_RECONNECT_BANNER_GRACE_MS, DEFAULT_RECONNECT_RESYNC_COOLDOWN_MS,
    MAIN_BOT_ID, MAIN_THREAD_ID, QueuedChatSend, ReconnectCoalescer, ResourceRef, RichEmbed,
};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::{AppEvent, GLOBAL_PROJECT_ID};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::TryRecvError;

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    wire_telemetry::WireChannel,
    world::{SimWorldConfig, run_with_world},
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
        "rawInput": { "path": "crates/bots/src/client_queue.rs", "depth": 2 }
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
            completed: false,
        }
    }

    fn drain(&mut self, rx: &mut tokio::sync::broadcast::Receiver<PushEvent>) -> Result<()> {
        loop {
            match rx.try_recv() {
                Ok(PushEvent::ChatDelta {
                    seq,
                    thread_id,
                    patch,
                    message,
                }) => {
                    if thread_id != MAIN_THREAD_ID {
                        continue;
                    }
                    let patch_val =
                        patch.context("PushEvent::ChatDelta missing required `patch` payload")?;
                    let parsed: ChatDeltaPatch = serde_json::from_value(patch_val.clone())
                        .context("deserialize ChatDeltaPatch from PushEvent::ChatDelta")?;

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
                                self.record_incremental_vs_full(seq, &thread_id, &patch_val)?;
                            }
                            ChatDeltaPatch::AppendText { .. } => {
                                ensure!(
                                    message.is_none(),
                                    "incremental AppendText delta must omit full `message` payload"
                                );
                                self.append_text_count += 1;
                                self.record_incremental_vs_full(seq, &thread_id, &patch_val)?;
                            }
                            ChatDeltaPatch::UpsertPart { .. } => {
                                ensure!(
                                    message.is_none(),
                                    "incremental UpsertPart delta must omit full `message` payload"
                                );
                                self.upsert_part_count += 1;
                                self.record_incremental_vs_full(seq, &thread_id, &patch_val)?;
                            }
                            ChatDeltaPatch::FullMessage { message: full_msg } => {
                                if full_msg.status == ChatMessageStatus::Completed {
                                    self.completed = true;
                                }
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Lagged(skipped)) => {
                    bail!(
                        "PushEvent broadcast lagged and dropped {skipped} events during streaming test"
                    );
                }
                Err(TryRecvError::Closed) => break,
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
        // Test 1: Incremental `chat.delta` O(N) vs Full-Message O(N^2)
        // =====================================================================
        let mut push_rx = world
            .server("local-server")
            .context("local-server")?
            .subscribe_push();

        let updates = build_50_chunk_streaming_updates(seed);
        ensure!(updates.len() == 50, "expected exactly 50 scripted updates");
        world
            .acp("local-server")
            .context("local-server acp")?
            .enqueue_turn(SimAcpScriptedTurn {
                updates,
                ..SimAcpScriptedTurn::default()
            });

        let send_resp = world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("flaky-stream-prompt-{seed}"),
                "text": "Run a 50-chunk workspace analysis and stream the report.",
                "trigger_turn": true,
            }),
        )?;
        let assistant_msg_id = send_resp["assistant_message_id"]
            .as_str()
            .context("chat.send missing assistant_message_id")?
            .to_owned();

        let mut acc = StreamDeltaAccumulator::new(assistant_msg_id.clone());
        world.wait_until(10_000, |_w| {
            acc.drain(&mut push_rx)?;
            Ok(acc.completed)
        })?;
        // Final drain for any trailing events emitted right after completion.
        acc.drain(&mut push_rx)?;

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

        let list_resp = world.server_call(
            "local-server",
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
        // Test 2: Frequent Network Flaps & Zero-Disruption Reconnect
        // =====================================================================
        let init_req = json!({ "view": "mobile" });
        let init_resp = world.server_call("local-server", "app.state", init_req.clone())?;
        let _ = world.record_wire_rpc(WireChannel::WebMobile, "app.state", &init_req, &init_resp);
        let state_hash = init_resp["state_hash"]
            .as_str()
            .context("mobile app.state missing state_hash")?
            .to_owned();
        ensure!(
            !state_hash.is_empty(),
            "mobile app.state returned empty state_hash"
        );

        let mut coalescer = ReconnectCoalescer::default();
        ensure!(
            coalescer.banner_grace_ms == DEFAULT_RECONNECT_BANNER_GRACE_MS
                && coalescer.resync_cooldown_ms == DEFAULT_RECONNECT_RESYNC_COOLDOWN_MS,
            "unexpected ReconnectCoalescer defaults"
        );
        let start_ms = world.now_ms();
        coalescer.on_connected(start_ms);
        coalescer.mark_resynced(start_ms);

        let mut total_flaps: usize = 0;
        let mut resync_count: usize = 0;
        let mut unchanged_resyncs: usize = 0;
        let mut max_inm_bytes: usize = 0;
        let mut brief_blip_banner_flashes: usize = 0;

        // 10 brief 400ms network blips spaced 300ms apart.
        for _ in 0..10 {
            total_flaps += 1;
            let t_disc = world.now_ms();
            coalescer.on_disconnect(t_disc);
            world.advance(Duration::from_millis(400))?;
            let t_blip = world.now_ms();
            if coalescer.should_show_banner(t_blip) {
                brief_blip_banner_flashes += 1;
            }
            ensure!(
                !coalescer.should_show_banner(t_blip),
                "brief 400ms blip must NOT flash disconnect banner"
            );
            coalescer.on_connected(t_blip);
            ensure!(
                !coalescer.should_show_banner(t_blip),
                "banner must remain hidden once reconnected"
            );
            if coalescer.should_resync_on_reconnect(t_blip, false) {
                resync_count += 1;
                let inm_req = json!({ "view": "mobile", "if_none_match": state_hash });
                let inm_resp = world.server_call("local-server", "app.state", inm_req.clone())?;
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
                unchanged_resyncs += 1;
                max_inm_bytes = max_inm_bytes.max(sample.resp_raw_bytes);
            }
            world.advance(Duration::from_millis(300))?;
        }

        // Flap 11: sustained 2000ms outage (>= 1500ms banner grace -> banner MUST appear).
        total_flaps += 1;
        let t_outage = world.now_ms();
        coalescer.on_disconnect(t_outage);
        world.advance(Duration::from_millis(400))?;
        ensure!(
            !coalescer.should_show_banner(world.now_ms()),
            "banner surfaced prematurely at 400ms into outage"
        );
        world.advance(Duration::from_millis(1_600))?;
        let t_outage_end = world.now_ms();
        ensure!(
            coalescer.should_show_banner(t_outage_end),
            "banner failed to appear after 2000ms sustained outage (>= 1500ms grace)"
        );
        coalescer.on_connected(t_outage_end);
        ensure!(
            !coalescer.should_show_banner(t_outage_end),
            "banner did not clear after reconnecting from 2000ms outage"
        );
        if coalescer.should_resync_on_reconnect(t_outage_end, false) {
            resync_count += 1;
            let inm_req = json!({ "view": "mobile", "if_none_match": state_hash });
            let inm_resp = world.server_call("local-server", "app.state", inm_req.clone())?;
            let sample =
                world.record_wire_rpc(WireChannel::WebMobile, "app.state", &inm_req, &inm_resp);
            ensure!(
                inm_resp["unchanged"].as_bool() == Some(true) && sample.resp_raw_bytes <= 160,
                "post-outage if_none_match failed: bytes={} resp={inm_resp}",
                sample.resp_raw_bytes
            );
            unchanged_resyncs += 1;
            max_inm_bytes = max_inm_bytes.max(sample.resp_raw_bytes);
        }

        // Flap 12: 2 consecutive disconnect failures within 200ms -> banner MUST appear immediately.
        total_flaps += 1;
        coalescer.on_disconnect(world.now_ms());
        world.advance(Duration::from_millis(200))?;
        ensure!(
            !coalescer.should_show_banner(world.now_ms()),
            "single disconnect at 200ms must not show banner"
        );
        coalescer.on_disconnect(world.now_ms());
        ensure!(
            coalescer.should_show_banner(world.now_ms()),
            "2 consecutive disconnect failures must show banner immediately"
        );
        let t_final_rec = world.now_ms();
        coalescer.on_connected(t_final_rec);
        ensure!(
            !coalescer.should_show_banner(t_final_rec),
            "banner did not clear after reconnect"
        );
        // Immediate reconnect within 2000ms of previous resync should be coalesced.
        let fired_on_flap_12 = coalescer.should_resync_on_reconnect(t_final_rec, false);
        ensure!(
            !fired_on_flap_12,
            "rapid reconnect within 2000ms cooldown should have been coalesced"
        );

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

        // =====================================================================
        // Test 3: Offline/Flaky FIFO `ChatOutboxQueue` + Dropped-ACK Idempotency
        // =====================================================================
        let mut queue = ChatOutboxQueue::new();
        let enqueue_now = world.now_ms();
        let mut expected_keys = Vec::with_capacity(5);
        let mut expected_texts = Vec::with_capacity(5);
        for i in 0..5 {
            let key = format!("flaky-outbox-{seed}-{i}");
            let content = format!("Offline FIFO message #{i} (seed={seed})");
            let inserted = queue.enqueue(QueuedChatSend {
                client_request_key: key.clone(),
                thread_id: MAIN_THREAD_ID.to_owned(),
                content: content.clone(),
                steer: false,
                queued_at_ms: enqueue_now + i as u64,
                attempts: 0,
                next_retry_at_ms: enqueue_now,
                last_error: None,
            });
            ensure!(inserted, "failed to enqueue outbox item #{i}");
            expected_keys.push(key);
            expected_texts.push(content);
        }
        // Duplicate client_request_key must be rejected.
        ensure!(
            !queue.enqueue(QueuedChatSend {
                client_request_key: expected_keys[0].clone(),
                thread_id: MAIN_THREAD_ID.to_owned(),
                content: "duplicate".to_owned(),
                steer: false,
                queued_at_ms: enqueue_now,
                attempts: 0,
                next_retry_at_ms: enqueue_now,
                last_error: None,
            }),
            "duplicate client_request_key was not rejected by ChatOutboxQueue::enqueue"
        );
        ensure!(
            queue.len() == 5,
            "expected 5 queued items before persistence"
        );

        // Persist and reload via `to_json()` / `from_json()`.
        let persisted_json = queue.to_json().context("ChatOutboxQueue::to_json")?;
        let mut queue =
            ChatOutboxQueue::from_json(&persisted_json).context("ChatOutboxQueue::from_json")?;
        ensure!(
            queue.len() == 5 && queue.pending_for_thread(MAIN_THREAD_ID).len() == 5,
            "reloaded ChatOutboxQueue lost items: len={}",
            queue.len()
        );

        // Verify exponential backoff (1s -> 2s -> 4s) on transient failures while offline.
        for (attempt_idx, expected_backoff_ms) in [(1u32, 1_000u64), (2, 2_000), (3, 4_000)] {
            let now = world.now_ms();
            let head = queue
                .peek_ready(now)
                .context("expected head item #0 to be ready")?
                .clone();
            ensure!(
                head.client_request_key == expected_keys[0],
                "FIFO violation before attempt {attempt_idx}: got {}",
                head.client_request_key
            );
            ensure!(queue.mark_in_flight(&head.client_request_key));
            // Strict per-thread FIFO: while #0 is in-flight, #1..#4 must not be peeked.
            ensure!(
                queue.peek_ready(now).is_none(),
                "later item in same thread became ready while head was in-flight"
            );
            let next_retry = queue
                .mark_transient_failure(
                    &head.client_request_key,
                    now,
                    format!("offline transient failure #{attempt_idx}"),
                )
                .context("mark_transient_failure returned None")?;
            ensure!(
                next_retry == now + expected_backoff_ms,
                "attempt {attempt_idx} backoff mismatch: got {}ms, expected {}ms",
                next_retry.saturating_sub(now),
                expected_backoff_ms,
            );
            ensure!(queue.next_wakeup_ms() == Some(next_retry));

            if attempt_idx < 3 {
                // Exact 1ms boundary check on the pure-time queue state machine.
                ensure!(
                    queue.peek_ready(next_retry - 1).is_none(),
                    "item became ready 1ms before backoff elapsed"
                );
                // Advance simulated clock in 20ms tick-aligned steps.
                world.advance(Duration::from_millis(expected_backoff_ms - 20))?;
                ensure!(
                    queue.peek_ready(world.now_ms()).is_none(),
                    "item became ready 20ms before backoff elapsed"
                );
                world.advance(Duration::from_millis(20))?;
                ensure!(
                    queue
                        .peek_ready(world.now_ms())
                        .is_some_and(|i| i.client_request_key == expected_keys[0]),
                    "item did not become ready at backoff boundary"
                );
            }
        }

        // Reconnect before the 4s backoff expires: `on_reconnect` must make #0 immediately ready.
        world.advance(Duration::from_millis(100))?;
        let reconnect_now = world.now_ms();
        ensure!(
            queue.peek_ready(reconnect_now).is_none(),
            "head should still be in 4s backoff before on_reconnect"
        );
        queue.on_reconnect(reconnect_now);
        ensure!(
            queue
                .peek_ready(reconnect_now)
                .is_some_and(|i| i.client_request_key == expected_keys[0]),
            "on_reconnect did not reset backoff for immediate flush"
        );

        // Flush all 5 messages in FIFO order, simulating a dropped ACK on message #2 (index 1).
        let mut dropped_ack_simulated = false;
        let mut dropped_ack_first_msg_id: Option<String> = None;
        let mut delivered_ids: Vec<String> = Vec::with_capacity(5);

        while !queue.is_empty() {
            let now = world.now_ms();
            let item = queue
                .peek_ready(now)
                .context("expected ready item during outbox flush")?
                .clone();
            ensure!(queue.mark_in_flight(&item.client_request_key));

            let resp = world.server_call(
                "local-server",
                "chat.send",
                json!({
                    "thread_id": item.thread_id,
                    "client_request_key": item.client_request_key,
                    "text": item.content,
                    "steer": item.steer,
                    "trigger_turn": false,
                }),
            )?;
            let msg_id = resp["message"]["id"]
                .as_str()
                .context("chat.send missing message.id")?
                .to_owned();

            if item.client_request_key == expected_keys[1] && !dropped_ack_simulated {
                // Server committed message #2, but client never received the HTTP ACK.
                ensure!(
                    resp["created"].as_bool() == Some(true),
                    "first delivery of message #2 must report created=true: {resp}"
                );
                dropped_ack_simulated = true;
                dropped_ack_first_msg_id = Some(msg_id);

                let retry_at = queue
                    .mark_transient_failure(&item.client_request_key, now, "dropped HTTP ACK")
                    .context("mark_transient_failure on dropped ACK")?;
                // Advance to retry window (no later message may overtake #2).
                world.advance(Duration::from_millis(retry_at.saturating_sub(now)))?;
                let next_head = queue
                    .peek_ready(world.now_ms())
                    .context("message #2 must be next after dropped ACK backoff")?;
                ensure!(
                    next_head.client_request_key == expected_keys[1],
                    "FIFO broken after dropped ACK: expected {}, got {}",
                    expected_keys[1],
                    next_head.client_request_key
                );
                continue;
            }

            if item.client_request_key == expected_keys[1] && dropped_ack_simulated {
                // Idempotent retry after dropped ACK must return the exact same message ID.
                ensure!(
                    resp["idempotent"].as_bool() == Some(true)
                        && resp["created"].as_bool() == Some(false),
                    "retry of dropped-ACK message #2 must be idempotent: {resp}"
                );
                ensure!(
                    dropped_ack_first_msg_id.as_deref() == Some(msg_id.as_str()),
                    "idempotent retry returned different message ID: first={dropped_ack_first_msg_id:?}, retry={msg_id}"
                );
            }

            let acked = queue.ack_sent(&item.client_request_key);
            ensure!(acked.is_some(), "ack_sent returned None");
            delivered_ids.push(msg_id);
        }

        ensure!(
            queue.is_empty() && delivered_ids.len() == 5 && dropped_ack_simulated,
            "outbox flush incomplete: empty={}, delivered={}, dropped_ack={}",
            queue.is_empty(),
            delivered_ids.len(),
            dropped_ack_simulated,
        );

        let final_list = world.server_call(
            "local-server",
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
        //         `AppEvent::Changed { topic: "chat" }`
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
            let has_streaming = has_streaming_session || has_streaming_msg;
            ensure!(
                !has_streaming,
                "expected MAIN_THREAD_ID to be idle (has_streaming == false) before Test 4"
            );

            // Ensure `MAIN_BOT_ID` can post directly without approval gating.
            world.server_call(
                "local-server",
                "bot.update",
                json!({
                    "bot_id": MAIN_BOT_ID,
                    "permission_mode": "auto",
                }),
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
                    expires_at: now_ms + 60_000,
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
                            "name": "canban_dispatch_card",
                            "arguments": {
                                "title": format!("Idle Thread Card Embed {seed}"),
                                "body": "Card dispatched for idle-thread RichEmbed push check.",
                            }
                        }),
                    },
                )
                .context("canban_dispatch_card response missing")?;
            let dispatch_json: Value = serde_json::from_str(
                dispatch_resp
                    .result
                    .as_ref()
                    .and_then(|r| r["content"][0]["text"].as_str())
                    .context("canban_dispatch_card text missing")?,
            )?;
            let idle_card_id = dispatch_json["id"]
                .as_str()
                .context("dispatched idle card id missing")?
                .to_owned();

            // Subscribe right before posting the completed Bot message to the idle thread.
            let mut idle_push_rx = srv.subscribe_push();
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

            // Verify `PushEvent::ChatDelta` was emitted and applies cleanly to idle client state.
            let mut saw_idle_chat_delta = false;
            loop {
                match idle_push_rx.try_recv() {
                    Ok(PushEvent::ChatDelta {
                        thread_id, patch, ..
                    }) if thread_id == MAIN_THREAD_ID => {
                        let patch_val = patch.context("idle PushEvent::ChatDelta missing patch")?;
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
                    Ok(_) => {}
                    Err(TryRecvError::Empty) | Err(TryRecvError::Closed) => break,
                    Err(TryRecvError::Lagged(skipped)) => {
                        bail!("idle push_rx lagged by {skipped} events");
                    }
                }
            }
            ensure!(
                saw_idle_chat_delta,
                "expected PushEvent::ChatDelta for completed Bot message '{posted_msg_id}' on idle thread"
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

            // Verify `AppEvent::Changed { topic: "chat", .. }` was emitted.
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

        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
