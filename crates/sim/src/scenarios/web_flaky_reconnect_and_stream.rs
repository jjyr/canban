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
use std::{collections::BTreeSet, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use canban_app_server::PushEvent;
use canban_bots::{
    ActionCard, CHAT_CACHE_VERSION, ChatCacheMergeOutcome, ChatContentPart, ChatDeltaPatch,
    ChatHistoryCache, ChatMessage, ChatMessageStatus, ChatOutboxQueue, ChatSenderKind,
    ChatSyncPlan, DEFAULT_RECONNECT_BANNER_GRACE_MS, DEFAULT_RECONNECT_RESYNC_COOLDOWN_MS,
    MAIN_BOT_ID, MAIN_THREAD_ID, MAX_CACHE_BYTES, MAX_CACHED_THREADS, MAX_MESSAGES_PER_THREAD,
    QueuedChatSend, ReconnectCoalescer, ResourceRef, RichEmbed, next_chat_follow_state,
};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::{AppEvent, FailpointAction, GLOBAL_PROJECT_ID};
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

        // =====================================================================
        // Test 5: `ChatHistoryCache` Incremental Sync, Gap/Reset Recovery,
        //         Eviction/Corrupt Recovery, Offline Multi-Send Outbox Parity,
        //         and Load-Failure Retry Recovery
        // =====================================================================
        {
            let session_id = format!("web-sess-cache-{seed}");
            let mut cache = ChatHistoryCache::new(Some(session_id.clone()));

            // Verify scroll-follow state helper semantics.
            ensure!(
                next_chat_follow_state(true, 0.0, 48.0)
                    && next_chat_follow_state(false, 48.0, 48.0)
                    && !next_chat_follow_state(true, 48.5, 48.0),
                "next_chat_follow_state threshold semantics mismatch"
            );

            // 5.1 Cold open -> FullPage -> persist JSON -> simulated browser reload -> Warm reopen (UpToDate, 0 RPCs).
            let snap_now = world
                .server("local-server")
                .context("local-server")?
                .snapshot()?;
            let server_last_seq_0 = snap_now
                .chat_threads
                .iter()
                .find(|t| t.id == MAIN_THREAD_ID)
                .map(|t| t.last_sequence)
                .context("MAIN_THREAD_ID missing from snapshot")?;

            ensure!(
                cache.plan_sync(MAIN_THREAD_ID, server_last_seq_0, false, false)
                    == ChatSyncPlan::FullPage {
                        limit: MAX_MESSAGES_PER_THREAD
                    },
                "cold open must plan FullPage"
            );

            let full_resp_0 = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
            )?;
            let full_msgs_0: Vec<ChatMessage> =
                serde_json::from_value(full_resp_0["messages"].clone())
                    .context("deserialize cold full page")?;
            ensure!(
                !full_msgs_0.is_empty(),
                "expected non-empty history before Test 5"
            );
            cache.store_full_page(MAIN_THREAD_ID, full_msgs_0.clone(), world.now_ms());

            let persisted_blob = cache.to_json_bounded();
            let mut cache =
                ChatHistoryCache::from_json_lossy(&persisted_blob, Some(session_id.as_str()));
            ensure!(
                cache.messages(MAIN_THREAD_ID) == full_msgs_0,
                "reloaded ChatHistoryCache diverged from cold FullPage"
            );
            ensure!(
                cache.plan_sync(MAIN_THREAD_ID, server_last_seq_0, false, false)
                    == ChatSyncPlan::UpToDate,
                "warm reopen with unchanged server_last_seq must return UpToDate (0 RPCs)"
            );

            // 5.2 New messages arrive while closed -> Incremental fetches ONLY missing tail -> exact DB parity.
            for i in 0..3 {
                world.server_call(
                    "local-server",
                    "chat.send",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "client_request_key": format!("cache-tail-{seed}-{i}"),
                        "text": format!("Tail message #{i} while thread closed (seed={seed})"),
                        "trigger_turn": false,
                    }),
                )?;
            }
            let snap_after_tail = world
                .server("local-server")
                .context("local-server")?
                .snapshot()?;
            let server_last_seq_1 = snap_after_tail
                .chat_threads
                .iter()
                .find(|t| t.id == MAIN_THREAD_ID)
                .map(|t| t.last_sequence)
                .context("MAIN_THREAD_ID missing after tail send")?;
            ensure!(
                server_last_seq_1 == server_last_seq_0 + 3,
                "expected server_last_seq to advance by 3: before={server_last_seq_0}, after={server_last_seq_1}"
            );

            let tail_plan = cache.plan_sync(MAIN_THREAD_ID, server_last_seq_1, false, false);
            ensure!(
                tail_plan
                    == ChatSyncPlan::Incremental {
                        after_sequence: server_last_seq_0,
                        limit: MAX_MESSAGES_PER_THREAD,
                    },
                "expected Incremental plan after_sequence={server_last_seq_0}, got {tail_plan:?}"
            );
            let inc_resp = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "after_sequence": server_last_seq_0,
                    "limit": MAX_MESSAGES_PER_THREAD,
                }),
            )?;
            let inc_msgs: Vec<ChatMessage> = serde_json::from_value(inc_resp["messages"].clone())
                .context("deserialize incremental tail")?;
            ensure!(
                inc_msgs.len() == 3,
                "Incremental RPC must return ONLY the 3 missing tail messages, got {}",
                inc_msgs.len()
            );
            let merge_outcome = cache.merge_incremental_page(
                MAIN_THREAD_ID,
                server_last_seq_0,
                inc_msgs,
                world.now_ms(),
            );
            ensure!(
                merge_outcome
                    == ChatCacheMergeOutcome::Merged {
                        added: 3,
                        updated: 0
                    },
                "unexpected merge_incremental_page outcome: {merge_outcome:?}"
            );

            let full_resp_1 = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
            )?;
            let full_msgs_1: Vec<ChatMessage> =
                serde_json::from_value(full_resp_1["messages"].clone())
                    .context("deserialize full_msgs_1")?;
            ensure!(
                cache.messages(MAIN_THREAD_ID) == full_msgs_1,
                "incremental cache merge diverged from AppServer DB"
            );

            // Also verify `prepend_earlier_page` with `before_sequence` on real AppServer.
            let latest_two = full_msgs_1[full_msgs_1.len().saturating_sub(2)..].to_vec();
            let oldest_seq_in_slice = latest_two[0].sequence;
            let mut earlier_cache = ChatHistoryCache::new(Some(session_id.clone()));
            earlier_cache.store_full_page(MAIN_THREAD_ID, latest_two, world.now_ms());
            let earlier_resp = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "before_sequence": oldest_seq_in_slice,
                    "limit": MAX_MESSAGES_PER_THREAD,
                }),
            )?;
            let earlier_msgs: Vec<ChatMessage> =
                serde_json::from_value(earlier_resp["messages"].clone())
                    .context("deserialize before_sequence page")?;
            earlier_cache.prepend_earlier_page(MAIN_THREAD_ID, earlier_msgs, world.now_ms());
            ensure!(
                earlier_cache.messages(MAIN_THREAD_ID) == full_msgs_1,
                "prepend_earlier_page diverged from AppServer DB"
            );

            // 5.3 Streaming / open ActionCard mutation -> plan_sync re-fetches from earliest_mutable_seq - 1.
            let mut mutable_msg = full_msgs_1.last().context("missing last message")?.clone();
            let mutable_seq = mutable_msg.sequence;
            mutable_msg.status = ChatMessageStatus::Streaming;
            mutable_msg
                .parts
                .push(ChatContentPart::ActionCard(ActionCard {
                    action_id: format!("act-cache-{seed}"),
                    kind: "approval".to_owned(),
                    title: "Pending approval".to_owned(),
                    body: String::new(),
                    status: "open".to_owned(),
                    options: Vec::new(),
                    resource_ref: None,
                    payload: Value::Null,
                }));
            ensure!(
                cache.apply_delta_patch(
                    MAIN_THREAD_ID,
                    &ChatDeltaPatch::FullMessage {
                        message: mutable_msg,
                    },
                    world.now_ms(),
                ),
                "apply_delta_patch failed for mutable message"
            );
            let mutable_plan = cache.plan_sync(MAIN_THREAD_ID, server_last_seq_1, true, false);
            ensure!(
                mutable_plan
                    == ChatSyncPlan::Incremental {
                        after_sequence: mutable_seq.saturating_sub(1),
                        limit: MAX_MESSAGES_PER_THREAD,
                    },
                "expected Incremental from earliest_mutable_seq-1 ({}), got {mutable_plan:?}",
                mutable_seq.saturating_sub(1)
            );
            let refetch_resp = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "after_sequence": mutable_seq.saturating_sub(1),
                    "limit": MAX_MESSAGES_PER_THREAD,
                }),
            )?;
            let refetch_msgs: Vec<ChatMessage> =
                serde_json::from_value(refetch_resp["messages"].clone())
                    .context("deserialize mutable refetch")?;
            ensure!(
                refetch_msgs.len() == 1 && refetch_msgs[0].sequence == mutable_seq,
                "mutable incremental refetch must fetch only the mutated message, got {} msgs",
                refetch_msgs.len()
            );
            let mutable_merge = cache.merge_incremental_page(
                MAIN_THREAD_ID,
                mutable_seq.saturating_sub(1),
                refetch_msgs,
                world.now_ms(),
            );
            ensure!(
                mutable_merge
                    == ChatCacheMergeOutcome::Merged {
                        added: 0,
                        updated: 1
                    },
                "expected in-place update of mutable message, got {mutable_merge:?}"
            );
            ensure!(
                cache.messages(MAIN_THREAD_ID) == full_msgs_1,
                "cache diverged after mutable message incremental refresh"
            );
            world.hit("web_flaky.chat_cache_incremental_sync_verified");

            // 5.4 Gap & server-reset recovery.
            let mut gap_msg = full_msgs_1
                .last()
                .context("missing last message for gap test")?
                .clone();
            gap_msg.id = format!("msg-gap-{seed}");
            gap_msg.sequence = server_last_seq_1 + 10;
            let gap_outcome = cache.merge_incremental_page(
                MAIN_THREAD_ID,
                server_last_seq_1,
                vec![gap_msg],
                world.now_ms(),
            );
            ensure!(
                gap_outcome == ChatCacheMergeOutcome::GapDetected,
                "expected GapDetected when fetched[0].sequence skips middle sequences, got {gap_outcome:?}"
            );
            // Fallback FullPage restores exact parity.
            let gap_full_resp = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
            )?;
            let gap_full_msgs: Vec<ChatMessage> =
                serde_json::from_value(gap_full_resp["messages"].clone())
                    .context("deserialize gap fallback full page")?;
            cache.store_full_page(MAIN_THREAD_ID, gap_full_msgs, world.now_ms());
            ensure!(
                cache.messages(MAIN_THREAD_ID) == full_msgs_1,
                "gap fallback FullPage did not restore exact DB parity"
            );
            // Server reset / host switch (`server_last_seq < cached_max_seq`) -> FullPage.
            let reset_plan = cache.plan_sync(
                MAIN_THREAD_ID,
                server_last_seq_1.saturating_sub(1),
                false,
                false,
            );
            ensure!(
                reset_plan
                    == ChatSyncPlan::FullPage {
                        limit: MAX_MESSAGES_PER_THREAD
                    },
                "expected FullPage when server_last_seq < cached_max_seq, got {reset_plan:?}"
            );
            world.hit("web_flaky.chat_cache_gap_and_reset_recovery_verified");

            // 5.5 Corrupt JSON, version/session mismatch, LRU & byte-budget eviction, retain_threads.
            let corrupt = ChatHistoryCache::from_json_lossy("{not-valid-json", Some(&session_id));
            ensure!(
                corrupt.threads.is_empty()
                    && corrupt.session_id.as_deref() == Some(session_id.as_str()),
                "corrupt JSON must recover to empty cache with expected session_id"
            );
            let wrong_session =
                ChatHistoryCache::from_json_lossy(&persisted_blob, Some("other-session"));
            ensure!(
                wrong_session.threads.is_empty()
                    && wrong_session.session_id.as_deref() == Some("other-session"),
                "mismatched session_id must discard cached threads"
            );
            let wrong_version_raw = json!({
                "version": CHAT_CACHE_VERSION + 99,
                "session_id": session_id,
                "threads": {},
            })
            .to_string();
            let wrong_version =
                ChatHistoryCache::from_json_lossy(&wrong_version_raw, Some(&session_id));
            ensure!(
                wrong_version.version == CHAT_CACHE_VERSION && wrong_version.threads.is_empty(),
                "unknown version must reset to current empty cache"
            );

            // LRU thread cap eviction (> MAX_CACHED_THREADS).
            let mut lru_cache = ChatHistoryCache::new(Some(session_id.clone()));
            let template_msg = full_msgs_1[0].clone();
            for i in 0..(MAX_CACHED_THREADS + 4) {
                let tid = format!("thread:lru:{i:02}");
                let mut m = template_msg.clone();
                m.id = format!("m-lru-{i:02}");
                m.thread_id = tid.clone();
                m.sequence = 1;
                lru_cache.store_full_page(&tid, vec![m], 1_000 + i as u64);
            }
            let lru_json = lru_cache.to_json_bounded();
            ensure!(
                lru_cache.threads.len() == MAX_CACHED_THREADS && lru_json.len() <= MAX_CACHE_BYTES,
                "LRU cap failed: threads={}, bytes={}",
                lru_cache.threads.len(),
                lru_json.len()
            );
            for evicted in 0..4 {
                ensure!(
                    !lru_cache
                        .threads
                        .contains_key(&format!("thread:lru:{evicted:02}")),
                    "expected oldest thread:lru:{evicted:02} to be evicted"
                );
            }

            // Byte-budget eviction (> MAX_CACHE_BYTES).
            let mut byte_cache = ChatHistoryCache::new(Some(session_id.clone()));
            let big_text = "x".repeat(400_000);
            for i in 0..6 {
                let tid = format!("thread:big:{i:02}");
                let mut m = template_msg.clone();
                m.id = format!("m-big-{i:02}");
                m.thread_id = tid.clone();
                m.sequence = 1;
                m.parts = vec![ChatContentPart::Text {
                    text: big_text.clone(),
                }];
                byte_cache.store_full_page(&tid, vec![m], 2_000 + i as u64);
            }
            let bounded_json = byte_cache.to_json_bounded();
            ensure!(
                bounded_json.len() <= MAX_CACHE_BYTES && byte_cache.threads.len() < 6,
                "byte-budget eviction failed: bytes={}, threads={}",
                bounded_json.len(),
                byte_cache.threads.len()
            );

            // `retain_threads` prunes deleted threads cleanly.
            let mut keep_ids = BTreeSet::new();
            keep_ids.insert("thread:lru:27".to_owned());
            lru_cache.retain_threads(&keep_ids);
            ensure!(
                lru_cache.threads.len() == 1 && lru_cache.threads.contains_key("thread:lru:27"),
                "retain_threads did not prune deleted threads cleanly"
            );
            world.hit("web_flaky.chat_cache_eviction_and_corrupt_recovery_verified");

            // 5.6 Offline multi-message send (3 consecutive messages) -> persist outbox + cache
            //     -> reload -> reconnect -> FIFO idempotent flush -> exact cache + DB parity.
            let mut offline_outbox = ChatOutboxQueue::new();
            let offline_now = world.now_ms();
            let mut offline_keys = Vec::with_capacity(3);
            for i in 0..3 {
                let key = format!("offline-multi-{seed}-{i}");
                ensure!(
                    offline_outbox.enqueue(QueuedChatSend {
                        client_request_key: key.clone(),
                        thread_id: MAIN_THREAD_ID.to_owned(),
                        content: format!("Offline consecutive message #{i} (seed={seed})"),
                        steer: false,
                        queued_at_ms: offline_now + i as u64,
                        attempts: 0,
                        next_retry_at_ms: offline_now,
                        last_error: None,
                    }),
                    "failed to queue offline message #{i}"
                );
                offline_keys.push(key);
            }
            // Simulate transient offline failure on head item, then persist both outbox & cache.
            ensure!(offline_outbox.mark_in_flight(&offline_keys[0]));
            ensure!(
                offline_outbox
                    .mark_transient_failure(&offline_keys[0], offline_now, "Network request failed")
                    .is_some()
            );
            let outbox_blob = offline_outbox
                .to_json()
                .context("serialize offline outbox")?;
            let cache_blob = cache.to_json_bounded();

            // Simulate browser reload while still offline, then reconnect.
            let mut offline_outbox =
                ChatOutboxQueue::from_json(&outbox_blob).context("reload offline outbox")?;
            let mut cache =
                ChatHistoryCache::from_json_lossy(&cache_blob, Some(session_id.as_str()));
            ensure!(
                offline_outbox.len() == 3,
                "reloaded offline outbox lost messages: {}",
                offline_outbox.len()
            );

            world.advance(Duration::from_millis(200))?;
            let rec_now = world.now_ms();
            offline_outbox.on_reconnect(rec_now);

            let mut replayed_second = false;
            while let Some(item) = offline_outbox.peek_ready(world.now_ms()).cloned() {
                ensure!(offline_outbox.mark_in_flight(&item.client_request_key));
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
                let msg: ChatMessage = serde_json::from_value(resp["message"].clone())
                    .context("deserialize confirmed offline message")?;
                // Simulate duplicate idempotent replay on message #2 to verify zero duplicates.
                if item.client_request_key == offline_keys[1] && !replayed_second {
                    replayed_second = true;
                    let dup_resp = world.server_call(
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
                    ensure!(
                        dup_resp["idempotent"].as_bool() == Some(true),
                        "expected idempotent=true on duplicate offline replay"
                    );
                }
                ensure!(
                    cache.apply_delta_patch(
                        MAIN_THREAD_ID,
                        &ChatDeltaPatch::FullMessage { message: msg },
                        world.now_ms(),
                    ),
                    "apply_delta_patch failed for confirmed offline message"
                );
                ensure!(offline_outbox.ack_sent(&item.client_request_key).is_some());
            }
            ensure!(
                offline_outbox.is_empty() && replayed_second,
                "offline outbox did not flush all 3 messages cleanly"
            );

            let db_after_offline_resp = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
            )?;
            let db_after_offline: Vec<ChatMessage> =
                serde_json::from_value(db_after_offline_resp["messages"].clone())
                    .context("deserialize DB after offline flush")?;
            ensure!(
                cache.messages(MAIN_THREAD_ID) == db_after_offline,
                "ChatHistoryCache diverged from AppServer DB after offline multi-send flush"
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

            // Red-Team regression 1: When > MAX_MESSAGES_PER_THREAD new messages exist on the
            // server, `plan_sync` must request `FullPage` instead of an ascending `Incremental`
            // page that would truncate the newest messages.
            let current_max = db_after_offline.last().map(|m| m.sequence).unwrap_or(0);
            let huge_jump_plan = cache.plan_sync(
                MAIN_THREAD_ID,
                current_max + (MAX_MESSAGES_PER_THREAD as u64) + 50,
                false,
                false,
            );
            ensure!(
                matches!(
                    huge_jump_plan,
                    ChatSyncPlan::FullPage {
                        limit
                    } if limit == MAX_MESSAGES_PER_THREAD
                ),
                "expected FullPage when > MAX_MESSAGES_PER_THREAD new messages exist, got {huge_jump_plan:?}"
            );

            // Red-Team regression 2: A `FullMessage` delta arriving across a sequence gap (e.g.
            // remote message created while offline before outbox flush) must be rejected by
            // `apply_delta_patch` so `max_sequence` does not jump past missed messages.
            let mut gapped_msg = db_after_offline
                .last()
                .cloned()
                .context("expected at least one message in DB")?;
            gapped_msg.id = format!("msg-gapped-{seed}");
            gapped_msg.sequence = current_max + 2;
            ensure!(
                !cache.apply_delta_patch(
                    MAIN_THREAD_ID,
                    &ChatDeltaPatch::FullMessage {
                        message: gapped_msg,
                    },
                    world.now_ms(),
                ),
                "apply_delta_patch must reject FullMessage that skips intermediate sequences"
            );
            ensure!(
                matches!(
                    cache.plan_sync(MAIN_THREAD_ID, current_max + 2, false, false),
                    ChatSyncPlan::Incremental {
                        after_sequence,
                        ..
                    } if after_sequence == current_max
                ),
                "cache max_sequence must remain at {current_max} after rejecting gapped FullMessage"
            );
            world.hit("web_flaky.offline_outbox_reconnect_cache_parity_verified");

            // 5.7 Load failure (injected `chat.messages.list` failpoint) -> explicit Retry -> clean recovery.
            world.server_call(
                "local-server",
                "chat.send",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "client_request_key": format!("retry-after-err-{seed}"),
                    "text": format!("Message awaiting retry recovery (seed={seed})"),
                    "trigger_turn": false,
                }),
            )?;
            let snap_retry = world
                .server("local-server")
                .context("local-server")?
                .snapshot()?;
            let server_last_seq_retry = snap_retry
                .chat_threads
                .iter()
                .find(|t| t.id == MAIN_THREAD_ID)
                .map(|t| t.last_sequence)
                .context("MAIN_THREAD_ID missing before retry check")?;

            world.failpoints("local-server").arm(
                "chat.messages.list",
                FailpointAction::FailOnce("injected storage.io_error".into()),
            );
            let retry_plan = cache.plan_sync(MAIN_THREAD_ID, server_last_seq_retry, false, false);
            let ChatSyncPlan::Incremental {
                after_sequence: retry_after_seq,
                limit: retry_limit,
            } = retry_plan
            else {
                bail!("expected Incremental plan before injected load failure, got {retry_plan:?}");
            };
            let failed_load = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "after_sequence": retry_after_seq,
                    "limit": retry_limit,
                }),
            );
            ensure!(
                failed_load.is_err(),
                "expected injected chat.messages.list failpoint to return error"
            );
            // User taps Retry -> re-plan sync -> RPC succeeds -> merge achieves exact DB parity.
            let recovered_plan =
                cache.plan_sync(MAIN_THREAD_ID, server_last_seq_retry, false, false);
            ensure!(
                recovered_plan == retry_plan,
                "retry must re-plan the exact same Incremental fetch after failure"
            );
            let retry_resp = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({
                    "thread_id": MAIN_THREAD_ID,
                    "after_sequence": retry_after_seq,
                    "limit": retry_limit,
                }),
            )?;
            let retry_msgs: Vec<ChatMessage> =
                serde_json::from_value(retry_resp["messages"].clone())
                    .context("deserialize retry messages")?;
            ensure!(
                retry_msgs.len() == 1,
                "retry incremental fetch should return only the 1 new message, got {}",
                retry_msgs.len()
            );
            ensure!(
                cache.merge_incremental_page(
                    MAIN_THREAD_ID,
                    retry_after_seq,
                    retry_msgs,
                    world.now_ms(),
                ) == ChatCacheMergeOutcome::Merged {
                    added: 1,
                    updated: 0,
                }
            );
            let final_db_resp = world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
            )?;
            let final_db_msgs: Vec<ChatMessage> =
                serde_json::from_value(final_db_resp["messages"].clone())
                    .context("deserialize final DB after retry")?;
            ensure!(
                cache.messages(MAIN_THREAD_ID) == final_db_msgs,
                "cache did not reach exact DB parity after Retry recovery"
            );
            world.hit("web_flaky.chat_load_error_retry_recovery_verified");
        }

        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
