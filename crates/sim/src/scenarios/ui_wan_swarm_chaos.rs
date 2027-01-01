//! Randomized Swarm UI/WebUI WAN Chaos Driver (`run_ui_wan_swarm_chaos_slice`),
//! wired into `scenarios::chaos`.
//!
//! Drives randomized Desktop (`frame::screen`), Native Mobile (`mobile::screen`), and WebUI
//! (`WebUiSimSession`: `mobile::screen` + `WebSyncEngine` + real `canban-web` gateway)
//! interactions under randomized WAN latency and faults, verifying `t=0ms` optimistic TTFF,
//! rendered DOM causal order, Desktop sleep-resume catchup, and zero-duplicate ACP delivery.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_types::{ChatMessage, ChatMessageStatus, ChatSenderKind, unqualified_entity_id};
use canban_ui::{chats::state as chats_state, components::composer as composer_ui};
use serde_json::json;

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    net::StreamFaultConfig,
    oracle_bots::check_bots_invariants,
    scenarios::ui_harness::{
        DesktopSimSession, MobileSimSession, assert_desktop_sleep_resume_webui_sync,
        assert_rendered_dom_causal_order, msg_text,
    },
    webui_sim::{WebUiSimSession, web_msg_text},
    world::{PRIMARY_CLIENT, SimWorld},
};

/// Bounded RTT-proportional virtual-time budgets for the Desktop and Mobile steer phases.
///
/// Clearing the prior turn's per-frame `StreamFaultConfig` spike isolates the steer phase from
/// stacked frame delays while preserving the active WAN link latency (`wan_base_ms..=wan_max_ms`).
/// Budgets scale proportionally to active RTT with strict upper bounds so real hangs still fail.
#[derive(Clone, Copy, Debug)]
struct SteerWanBudgets {
    inter_chunk_delay_ms: u64,
    steer_pump_ms: u64,
    control_pump_ms: u64,
    switch_pump_ms: u64,
}

fn steer_wan_budgets(
    world: &SimWorld,
    client_host: &str,
    wan_max_one_way_ms: u64,
) -> SteerWanBudgets {
    let active_rtt_ms = if client_host == "local" {
        0
    } else {
        let measured_rtt_ms = world
            .client_host_summaries_on(PRIMARY_CLIENT)
            .into_iter()
            .find(|s| s.id == client_host)
            .and_then(|s| match s.connection {
                canban_types::HostConnectionState::Connected { rtt_ms, .. } => Some(rtt_ms),
                _ => None,
            })
            .unwrap_or(0);
        measured_rtt_ms.max(wan_max_one_way_ms.saturating_mul(2))
    };
    SteerWanBudgets {
        inter_chunk_delay_ms: (15_000u64.saturating_add(active_rtt_ms.saturating_mul(6)))
            .clamp(15_000, 45_000),
        steer_pump_ms: (15_000u64.saturating_add(active_rtt_ms.saturating_mul(8)))
            .clamp(15_000, 55_000),
        control_pump_ms: (8_000u64.saturating_add(active_rtt_ms.saturating_mul(3)))
            .clamp(8_000, 25_000),
        switch_pump_ms: (12_000u64.saturating_add(active_rtt_ms.saturating_mul(5)))
            .clamp(12_000, 40_000),
    }
}

fn is_transient_webui_handshake_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && matches!(
                io_err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            )
        {
            return true;
        }
        let msg = cause.to_string().to_ascii_lowercase();
        msg.contains("connection is closed")
            || msg.contains("broken pipe")
            || msg.contains("unexpected eof")
            || msg.contains("connection reset")
    })
}

fn connect_webui_session_with_transient_retry(
    world: &mut SimWorld,
    host_name: &str,
    seed: u64,
    wan_uplink_ms: u64,
    wan_downlink_ms: u64,
) -> Result<WebUiSimSession> {
    const MAX_ATTEMPTS: usize = 3;
    const RETRY_BACKOFF_MS: u64 = 50;

    let mut last_err = None;
    for attempt in 1..=MAX_ATTEMPTS {
        match WebUiSimSession::new(world, host_name, seed, wan_uplink_ms, wan_downlink_ms) {
            Ok(session) => return Ok(session),
            Err(err) if attempt < MAX_ATTEMPTS && is_transient_webui_handshake_error(&err) => {
                last_err = Some(err);
                world.advance(Duration::from_millis(RETRY_BACKOFF_MS * attempt as u64))?;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "CHAOS UI SWARM: WebUiSimSession::new({host_name}) failed on attempt {attempt}/{MAX_ATTEMPTS}"
                    )
                });
            }
        }
    }
    Err(last_err.expect("retry loop recorded error")).with_context(|| {
        format!(
            "CHAOS UI SWARM: WebUiSimSession::new({host_name}) failed after {MAX_ATTEMPTS} attempts"
        )
    })
}

/// Randomized Swarm UI/WebUI Chaos Driver wired into `chaos.rs` (Item #3).
///
/// Deterministically drives randomized sequences of Desktop (`frame::screen`), Native Mobile
/// (`mobile::screen` + `ClientBackend`), and WebUI (`WebUiSimSession`: `mobile::screen` +
/// `WebSyncEngine` + real `canban-web` gateway) interactions (send, queue, steer, stop, switch
/// thread, card move/update, action.resolve, offline/reload/reconnect) under randomized WAN
/// latency and faults, asserting `t=0ms` non-blocking optimistic TTFF and global zero-duplicate
/// ACP delivery.
pub(super) fn run_ui_wan_swarm_chaos_slice(
    world: &mut SimWorld,
    seed: u64,
    desktop_local: bool,
    target_remote: Option<&str>,
) -> Result<()> {
    use rand::{Rng, SeedableRng, rngs::StdRng};

    let mut rng = StdRng::seed_from_u64(seed ^ 0x8B1A_77E5_C0DE_51A9);
    let wan_up_ms = rng.random_range(100..=600);
    let wan_down_ms = rng.random_range(150..=900);

    // Register simulated ACP binaries on all chaos servers so host-scoped `acp.runtimes.list`
    // (introduced by Multi-Host Bots) reports installed runtimes matching `SimAcpTransport`.
    let server_names: Vec<String> = world.servers.keys().cloned().collect();
    for host_name in &server_names {
        if let Some(exec) = world.exec_runner(host_name) {
            for bin in ["agy", "codex", "claude", "pi", "pi-acp"] {
                exec.register_executable(bin, format!("/sim/bin/{bin}"));
            }
        }
    }

    // Pick a live server host for mounted WebUI (`WebSyncEngine` + real `canban-web` gateway),
    // preferring a host with no active workflow runs so `max_agents` is free.
    let web_host = if desktop_local && world.server("local-server").is_some() {
        "local-server".to_owned()
    } else if let Some(idle_srv) = world.servers.keys().find(|h| {
        world
            .server(h)
            .and_then(|s| s.snapshot().ok())
            .is_some_and(|snap| snap.workflow_runs.is_empty())
    }) {
        idle_srv.clone()
    } else if let Some(rem) = target_remote.filter(|r| world.server(r).is_some()) {
        rem.to_owned()
    } else {
        let Some(first) = world.servers.keys().next().cloned() else {
            return Ok(());
        };
        first
    };
    // [B-SETUP] Ensure the selected host has agent concurrency headroom above any running workflows/terminals.
    let _ = world.server_call(
        &web_host,
        "scheduler.configure",
        json!({ "max_agents": 64 }),
    );

    // 1. Mounted WebUI (`mobile::screen` + `WebSyncEngine` + real `canban-web` `/api/rpc` + WS `/api/events`):
    if world.server(&web_host).is_some() {
        let mut web = connect_webui_session_with_transient_retry(world, &web_host, seed, 20, 20)?;
        let web_tid = match world.web_rpc(
            &web_host,
            web.session_token(),
            "chat.thread.create",
            json!({
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": format!("Chaos WebUI Swarm Thread {seed}"),
            }),
        ) {
            Ok(v) => v["thread"]["id"].as_str().map(str::to_owned),
            Err(_) => None,
        };
        if let Some(web_tid) = web_tid {
            web.refresh_server_snapshot_world(world)?;
            {
                let tid = web_tid.clone();
                web.act(move |_, st| st.push_chat(tid))?;
            }
            web.pump_until(world, 3_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            web.set_wan_latency(world, wan_up_ms, wan_down_ms);

            // Clear any leftover scripted turns or transient failpoints from earlier chaos ops
            // so this mounted UI slice deterministically consumes its own scripted turn.
            if let Some(acp) = world.acp(&web_host) {
                acp.failpoints().clear();
                let mut st = acp.state().lock().unwrap();
                st.scripted_turns.clear();
                st.hold_merge_queue_turns = false;
                st.handshake_delay_ms = 0;
                drop(st);
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosWebReply-{seed}") }
                    })],
                    inter_chunk_delay_ms: 40,
                    ..SimAcpScriptedTurn::default()
                });
            }
            let t0 = world.now_ms();
            // Arm continuous 0-rebuild guard across focus, soft keyboard open/close/reopen,
            // typing, Send, live streaming `chat.delta`, and reply completion.
            web.watch_chat_composer_zero_rebuild("chaos_webui_send_and_keyboard")?;
            web.focus_composer()?;
            web.set_web_keyboard(true, 300.0)?;
            web.set_web_keyboard(false, 0.0)?;
            web.set_web_keyboard(true, 300.0)?;
            web.type_composer(&format!("Chaos WebUI send {seed}"))?;
            web.press("Send")?;
            ensure!(
                world.now_ms() == t0 && web.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
                "CHAOS UI SWARM (WebUI): Send did not provide t=0ms Stop feedback"
            );
            web.pump_until(world, 20_000, true, |sess, _| {
                Ok(sess.mounted.text(&format!("ChaosWebReply-{seed}")))
            })?;
            web.set_web_keyboard(false, 0.0)?;
            web.clear_zero_rebuild_watch();

            // Mounted WebUI (`WebUiSimSession` + `WebSyncEngine` + real `canban-web` WS `/api/events`)
            // live mid-stream `chat.steer` + thread switch + browser reload + full rendered DOM
            // content & causal order parity `[send < pre_steer < steer < post_steer]`.
            let web_steer_bot = world.web_rpc(
                &web_host,
                web.session_token(),
                "bot.create",
                json!({
                    "name": format!("Chaos WebUI Steer Agy {seed}"),
                    "profile_id": "agy",
                }),
            )?;
            let web_steer_bot_id = web_steer_bot["bot"]["id"]
                .as_str()
                .context("CHAOS UI SWARM (WebUI): steer bot.create missing bot.id")?;
            let web_steer_tid = format!("thread:bot:{}", unqualified_entity_id(web_steer_bot_id));
            web.refresh_server_snapshot_world(world)?;
            {
                let tid = web_steer_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            web.pump_until(world, 10_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;

            let web_send_txt = format!("ChaosWebSteerSend-{seed}");
            let web_pre_txt = format!("ChaosWebSteerPre-{seed}-");
            let web_never_tail = format!("never-chaos-web-steer-tail-{seed}");
            let web_steer_txt = format!("ChaosWebSteerMid-{seed}");
            let web_reply_a = format!("ChaosWebSteerReplyA-{seed}-");
            let web_reply_b = format!("ChaosWebSteerReplyB-{seed}");
            let web_reply_full = format!("{web_reply_a}{web_reply_b}");
            if let Some(acp) = world.acp(&web_host) {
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
                            "content": { "type": "text", "text": web_pre_txt }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": web_never_tail }
                        }),
                    ],
                    inter_chunk_delay_ms: 15_000,
                    ..SimAcpScriptedTurn::default()
                });
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": web_reply_a }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": web_reply_b }
                        }),
                    ],
                    inter_chunk_delay_ms: 40,
                    ..SimAcpScriptedTurn::default()
                });
            }
            web.watch_chat_composer_zero_rebuild("chaos_webui_steer_and_stream")?;
            web.focus_composer()?;
            web.set_web_keyboard(true, 300.0)?;
            web.type_composer(&web_send_txt)?;
            web.press("Send")?;
            web.pump_until(world, 25_000, true, |sess, w| {
                let phase_ok = w
                    .server(&web_host)
                    .and_then(|srv| srv.live_acp_session_phase(&web_steer_tid))
                    .is_some_and(|p| p.can_native_steer());
                Ok(phase_ok && sess.mounted.text(&web_pre_txt))
            })
            .context("CHAOS UI SWARM (WebUI): steer target did not reach can_native_steer + visible pre-steer chunk")?;
            // Toggle soft keyboard mid-stream while typing & queuing a steer message:
            // must preserve exact composer container & input NodeId (0 rebuilds).
            web.set_web_keyboard(false, 0.0)?;
            web.focus_composer()?;
            web.set_web_keyboard(true, 300.0)?;
            web.type_composer(&web_steer_txt)?;
            web.press("Queue")?;
            web.pump_until(world, 8_000, true, |sess, _| {
                Ok(sess.mounted.node("Steer now").is_some())
            })?;
            web.press("Steer now")?;
            web.pump_until(world, 25_000, true, |sess, w| {
                let srv = w.server(&web_host).unwrap();
                let list = srv.call(
                    "chat.messages.list",
                    json!({ "thread_id": web_steer_tid, "limit": 100 }),
                )?;
                let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
                let any_streaming = msgs
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming);
                let done = msgs.iter().any(|m| {
                    m.sender_kind != ChatSenderKind::User
                        && m.status == ChatMessageStatus::Completed
                        && web_msg_text(m).contains(&web_reply_full)
                });
                Ok(!any_streaming
                    && done
                    && !sess.has_in_flight_or_pending()
                    && sess.mounted.text(&web_reply_full))
            })?;
            web.set_web_keyboard(false, 0.0)?;
            ensure!(
                web.zero_rebuild_pumps_checked() >= 4,
                "CHAOS UI SWARM (WebUI): expected >=4 continuous 0-rebuild pump checks, got {}",
                web.zero_rebuild_pumps_checked()
            );
            web.clear_zero_rebuild_watch();
            world.hit("chaos.webui.composer_zero_rebuild_verified");
            for _ in 0..3 {
                web.step_world(world, true)?;
            }
            let web_db_msgs: Vec<ChatMessage> = serde_json::from_value(
                world.server(&web_host).unwrap().call(
                    "chat.messages.list",
                    json!({ "thread_id": web_steer_tid, "limit": 100 }),
                )?["messages"]
                    .clone(),
            )?;
            let web_db_ids: Vec<&str> = web_db_msgs.iter().map(|m| m.id.as_str()).collect();
            let web_dom_before = web.mounted.all_visible_texts();
            // Switch away to `web_tid` and back to `web_steer_tid`.
            {
                let other = web_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(other);
                })?;
            }
            web.pump_until(world, 12_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            {
                let tid = web_steer_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            web.pump_until(world, 12_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&web_reply_full))
            })?;
            for _ in 0..3 {
                web.step_world(world, true)?;
            }
            let web_dom_after_switch = web.mounted.all_visible_texts();
            // Full browser reload (`WebSyncEngine` localStorage JSON reload + unmount/remount).
            let (_, web_restored_cache) = web.simulate_browser_reload(world.now_ms())?;
            ensure!(
                web_restored_cache,
                "CHAOS UI SWARM (WebUI): simulate_browser_reload failed to restore ReadCache"
            );
            web.act(move |ui, st| {
                ui.chats.threads.update(|m| {
                    m.clear();
                });
                st.pop();
            })?;
            web.pump()?;
            {
                let tid = web_steer_tid.clone();
                web.act(move |_, st| st.push_chat(tid))?;
            }
            web.pump_until(world, 15_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&web_reply_full))
            })?;
            for _ in 0..3 {
                web.step_world(world, true)?;
            }
            let web_dom_after_reload = web.mounted.all_visible_texts();
            let web_ids_after_reload: Vec<String> = {
                let tid = web_steer_tid.clone();
                web.read(move |ui, _| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid)
                            .map(|st| st.messages.iter().map(|msg| msg.id.clone()).collect())
                            .unwrap_or_default()
                    })
                })?
            };
            let web_markers = [
                ("send", web_send_txt.as_str()),
                ("pre_steer", web_pre_txt.as_str()),
                ("steer", web_steer_txt.as_str()),
                ("post_steer_reply", web_reply_full.as_str()),
            ];
            let web_forbid = [web_never_tail.as_str()];
            assert_rendered_dom_causal_order(
                &web_dom_before,
                &web_markers,
                &web_forbid,
                "CHAOS UI SWARM (WebUI) before_switch",
            )?;
            assert_rendered_dom_causal_order(
                &web_dom_after_switch,
                &web_markers,
                &web_forbid,
                "CHAOS UI SWARM (WebUI) after_switch",
            )?;
            assert_rendered_dom_causal_order(
                &web_dom_after_reload,
                &web_markers,
                &web_forbid,
                "CHAOS UI SWARM (WebUI) after_reload",
            )?;
            let web_reload_refs: Vec<&str> =
                web_ids_after_reload.iter().map(String::as_str).collect();
            ensure!(
                web_db_ids == web_reload_refs,
                "CHAOS UI SWARM (WebUI) DB<->UI ID ORDER DIVERGENCE: db={web_db_ids:?}, reload={web_reload_refs:?}"
            );
            let web_acp = world
                .acp(&web_host)
                .context("CHAOS UI SWARM (WebUI): server acp missing")?;
            let web_wire_chunks: Vec<String> = web_acp
                .untainted_emitted_parent_replies()
                .into_iter()
                .filter(|e| {
                    e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                        && e.thread_id.as_deref() == Some(web_steer_tid.as_str())
                })
                .map(|e| e.text)
                .collect();
            ensure!(
                !web_wire_chunks.is_empty()
                    && web_wire_chunks.iter().any(|t| t.contains(&web_pre_txt))
                    && web_wire_chunks.iter().any(|t| t.contains(&web_reply_a))
                    && web_wire_chunks.iter().any(|t| t.contains(&web_reply_b)),
                "CHAOS UI SWARM (WebUI): wire telemetry missing expected steer chunks: {web_wire_chunks:?}"
            );
            let joined = web_dom_after_reload.join("\n");
            for chunk in &web_wire_chunks {
                let trimmed = chunk.trim();
                if trimmed.is_empty() {
                    continue;
                }
                ensure!(
                    joined.contains(trimmed),
                    "CHAOS UI SWARM (WebUI) wire->DOM loss: wire chunk {chunk:?} missing from reloaded WebUI DOM"
                );
            }
            world.hit("chaos.ui_wan_swarm.webui_steer_causal_order");

            // Restore normal WAN latency before setting up the large-history slow-WAN slice.
            web.set_wan_latency(world, 20, 20);
            {
                let large_tid = WebUiSimSession::seed_large_chat_history_thread(
                    world,
                    &web_host,
                    web.session_token(),
                    &format!("Chaos Large History {seed}"),
                    &format!("ChaosLarge-{seed}"),
                    36,
                    12 * 1024,
                )?;
                web.refresh_server_snapshot_world(world)?;
                let slow_bps = 45_000 + ((seed % 4) * 15_000);
                web.set_wan_latency(world, wan_up_ms.min(1_500), wan_down_ms.min(2_000));
                web.set_wan_bandwidth_bps(Some(slow_bps));
                let timeouts_before = web.http_timeouts_triggered;
                {
                    let tid = large_tid.clone();
                    web.act(move |_, st| {
                        st.pop();
                        st.push_chat(tid);
                    })?;
                }
                {
                    let tid = large_tid.clone();
                    web.pump_until(world, 30_000, true, move |sess, _| {
                        let loaded = sess.read({
                            let tid = tid.clone();
                            move |ui, _| {
                                ui.chats.threads.with_untracked(|m| {
                                    m.get(&tid)
                                        .is_some_and(|st| st.initialized && !st.messages.is_empty())
                                })
                            }
                        })?;
                        Ok(loaded
                            && sess
                                .mounted
                                .text(&format!("ChaosLarge-{seed}-36 assistant reply")))
                    })?;
                }
                ensure!(
                    web.http_timeouts_triggered == timeouts_before,
                    "CHAOS UI SWARM (WebUI): large-history cold open timed out on slow WAN ({slow_bps} B/s)"
                );
                if web.mounted.node("Load earlier").is_some() {
                    web.press("Load earlier")?;
                    web.pump_until(world, 25_000, true, |sess, _| {
                        Ok(!sess.has_in_flight_or_pending())
                    })?;
                }
                let seqs = web.read({
                    let tid = large_tid.clone();
                    move |ui, _| {
                        ui.chats.threads.with_untracked(|m| {
                            m.get(&tid)
                                .map(|st| {
                                    st.messages
                                        .iter()
                                        .map(|msg| msg.sequence)
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default()
                        })
                    }
                })?;
                ensure!(
                    !seqs.is_empty() && seqs.windows(2).all(|w| w[0] < w[1]),
                    "CHAOS UI SWARM (WebUI): large-history sequences not strictly ascending: {seqs:?}"
                );
                web.set_wan_bandwidth_bps(None);
                web.set_wan_latency(world, 20, 20);
                world.hit("chaos.ui_wan_swarm.webui_large_history_slow_wan");
            }

            // Restore normal WAN latency before setting up the offline burst fixtures via real WebUI HTTP RPCs.
            web.set_wan_latency(world, 20, 20);
            let chaos_card = world.web_rpc(
                &web_host,
                web.session_token(),
                "card.create",
                json!({
                    "project_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Chaos WebUI Card {seed}"),
                }),
            )?;
            let chaos_card_id = chaos_card["id"]
                .as_str()
                .context("chaos_card id missing")?
                .to_owned();
            let chaos_perm_tid = world.web_rpc(
                &web_host,
                web.session_token(),
                "chat.thread.create",
                json!({
                    "scope_id": canban_types::GLOBAL_PROJECT_ID,
                    "title": format!("Chaos WebUI Perm Thread {seed}"),
                }),
            )?["thread"]["id"]
                .as_str()
                .context("chaos_perm_tid missing")?
                .to_owned();
            if let Some(acp) = world.acp(&web_host) {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosWebPermOK-{seed}") }
                    })],
                    permission_request: Some(SimAcpPermissionSpec::default()),
                    ..SimAcpScriptedTurn::default()
                });
            }
            let _ = world.web_rpc(
                &web_host,
                web.session_token(),
                "chat.send",
                json!({
                    "thread_id": chaos_perm_tid,
                    "client_request_key": format!("chaos-web-perm-{seed}"),
                    "text": "Trigger chaos WebUI permission action",
                    "trigger_turn": true,
                }),
            )?;
            let chaos_action_id = {
                let mut found = None;
                world.wait_until(8_000, |w| {
                    let snap = w.server(&web_host).unwrap().snapshot()?;
                    if let Some(pa) = snap
                        .pending_actions
                        .iter()
                        .find(|a| a.thread_id == chaos_perm_tid && a.status.is_open())
                    {
                        found = Some(pa.id.clone());
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                found.context("chaos_action_id missing")?
            };

            // Randomized offline burst: mounted `card.move`, `card.update`, `action.resolve` +
            // offline `chat.thread.create`/`send`/`steer`/`cancel` -> browser JSON reload -> reconnect FIFO drain!
            web.refresh_server_snapshot_world(world)?;
            {
                let tid = chaos_perm_tid.clone();
                web.act(move |_, st| {
                    st.pop();
                    st.push_chat(tid);
                })?;
            }
            web.pump_until(world, 5_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending()
                    && sess.mounted.find_button("Allow once").is_some())
            })?;
            web.set_offline(world, true)?;
            // Drive REAL mounted controls offline: `action.resolve`, `card.move`, `card.hold_auto_merge`!
            web.press_enabled_button("Allow once")?;
            {
                let cid = chaos_card_id.clone();
                web.act(move |ui, _| {
                    canban_ui::presenter::move_card(ui, &cid, "review");
                    canban_ui::presenter::hold_auto_merge(ui, &cid, 1, true);
                })?;
            }
            web.step_world(world, false)?;
            let off_now = world.now_ms();
            let off_tid = format!("thread:conv-chaos-web-{seed}");
            let mut queued_ops = 3usize;
            {
                let mut eng = web.engine().lock().unwrap();
                let _ = eng
                    .try_enqueue_offline(
                        "chat.thread.create",
                        &json!({
                            "thread_id": off_tid,
                            "scope_id": canban_types::GLOBAL_PROJECT_ID,
                            "title": format!("Chaos WebUI Offline Thread {seed}"),
                        }),
                        off_now,
                    )
                    .context("chat.thread.create must queue offline")??;
                queued_ops += 1;
                let op_count = rng.random_range(2..=4);
                for i in 0..op_count {
                    match rng.random_range(0..3) {
                        0 => {
                            let _ = eng
                                .try_enqueue_offline(
                                    "chat.send",
                                    &json!({
                                        "thread_id": off_tid,
                                        "client_request_key": format!("chaos-web-off-s-{seed}-{i}"),
                                        "text": format!("Chaos web offline send {i}"),
                                        "trigger_turn": false,
                                    }),
                                    off_now + 1 + i as u64,
                                )
                                .context("chat.send must queue offline")??;
                            queued_ops += 1;
                        }
                        1 => {
                            let _ = eng
                                .try_enqueue_offline(
                                    "chat.steer",
                                    &json!({
                                        "thread_id": off_tid,
                                        "client_request_key": format!("chaos-web-off-st-{seed}-{i}"),
                                        "text": format!("Chaos web offline steer {i}"),
                                    }),
                                    off_now + 1 + i as u64,
                                )
                                .context("chat.steer must queue offline")??;
                            queued_ops += 1;
                        }
                        _ => {
                            let _ = eng
                                .try_enqueue_offline(
                                    "chat.cancel",
                                    &json!({ "thread_id": off_tid }),
                                    off_now + 1 + i as u64,
                                )
                                .context("chat.cancel must queue offline")??;
                            queued_ops += 1;
                        }
                    }
                }
            }
            web.push_projected_snapshot_to_ui(world.now_ms())?;
            let expected_pending = web.engine().lock().unwrap().pending_count();
            ensure!(
                expected_pending >= 1 && expected_pending <= queued_ops,
                "CHAOS UI SWARM (WebUI): unexpected offline outbox count {expected_pending} (queued {queued_ops})"
            );
            let (reloaded_ob, _) = web.simulate_browser_reload(world.now_ms())?;
            ensure!(
                reloaded_ob && web.engine().lock().unwrap().pending_count() == expected_pending,
                "CHAOS UI SWARM (WebUI): browser reload lost offline outbox ops (expected {expected_pending}, got {})",
                web.engine().lock().unwrap().pending_count()
            );
            web.set_offline(world, false)?;
            web.pump_until(world, 15_000, true, |sess, _| {
                Ok(!sess.has_in_flight_or_pending())
            })?;
            let snap_after_chaos_web = world.server(&web_host).unwrap().snapshot()?;
            ensure!(
                snap_after_chaos_web
                    .cards
                    .iter()
                    .any(|c| c.id == chaos_card_id && c.stage == "review")
                    && !snap_after_chaos_web
                        .pending_actions
                        .iter()
                        .any(|a| a.id == chaos_action_id && a.status.is_open()),
                "CHAOS UI SWARM (WebUI): offline mounted card.move / action.resolve did not commit on {web_host}"
            );
            world.hit("chaos.ui_wan_swarm.webui");
        }
    }

    // 2. Mounted Desktop (`frame::screen`) OR Native Mobile (`mobile::screen` + `ClientBackend`)
    //    operating against a live host under randomized WAN latency (prefer an idle remote
    //    without active workflow runs when available):
    let idle_remote = world
        .servers
        .keys()
        .find(|h| {
            h.as_str() != "local-server"
                && world
                    .server(h)
                    .and_then(|s| s.snapshot().ok())
                    .is_some_and(|snap| snap.workflow_runs.is_empty())
        })
        .cloned();
    let client_host = if let Some(rem) = idle_remote {
        rem
    } else if let Some(rem) = target_remote.filter(|r| world.server(r).is_some()) {
        rem.to_owned()
    } else if desktop_local {
        "local".to_owned()
    } else {
        return Ok(());
    };
    let ui_thread_title = format!("Chaos UI Swarm Thread {seed}");
    // Ensure any stale half-open remote stream from earlier chaos packet-loss ops is
    // healed and connected before setup RPCs (`chat.thread.create` + non-outbox `bot.create`).
    // Natural recovery without forced reconnect was already verified in `quiesce_natural_with`.
    if client_host != "local" {
        world.heal_and_quiesce(10_000)?;
    }
    let created_tid = match world.client_call(
        "chat.thread.create",
        json!({
            "host_id": client_host,
            "scope_id": canban_types::GLOBAL_PROJECT_ID,
            "title": ui_thread_title,
        }),
        None,
    ) {
        Ok(v) => v["thread"]["id"].as_str().map(str::to_owned),
        Err(_) => None,
    };
    let Some(created_tid) = created_tid else {
        return Ok(());
    };
    if client_host != "local" {
        let connected = world
            .client_host_summaries_on(PRIMARY_CLIENT)
            .iter()
            .find(|s| s.id == client_host)
            .is_some_and(|s| s.is_connected());
        if !connected {
            world.heal_and_quiesce(10_000)?;
        }
    }
    // Create a deterministic Agy steer bot on `client_host` BEFORE injecting WAN latency so
    // Desktop & Mobile steer checks NEVER silently skip due to missing `other_tid` or
    // non-native-steer default agent mutations in chaos!
    let steer_bot_created = world.client_call(
        "bot.create",
        json!({
            "host_id": client_host,
            "name": format!("Chaos UI Steer Agy {seed}"),
            "profile_id": "agy",
        }),
        None,
    )?;
    let steer_bot_id = steer_bot_created["bot"]["id"]
        .as_str()
        .context("CHAOS UI SWARM: steer bot.create missing bot.id")?;
    let steer_raw_tid = format!("thread:bot:{}", unqualified_entity_id(steer_bot_id));
    // Ensure PRIMARY_CLIENT's merged snapshot & entity_hosts include the new remote threads
    // before mounting Desktop/Mobile UI and injecting WAN latency.
    world.heal_and_quiesce(10_000)?;
    let merged_snap_for_ui = world.client_merged_snapshot()?;
    let ui_tid = merged_snap_for_ui
        .chat_threads
        .iter()
        .find(|t| t.title == ui_thread_title)
        .map(|t| t.id.clone())
        .unwrap_or(created_tid);
    let steer_ui_tid = merged_snap_for_ui
        .chat_threads
        .iter()
        .find(|t| unqualified_entity_id(&t.id) == steer_raw_tid)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| {
            if client_host == "local" {
                steer_raw_tid.clone()
            } else {
                format!("host::{client_host}::{steer_raw_tid}")
            }
        });
    let acp_server_key = if client_host == "local" {
        "local-server"
    } else {
        client_host.as_str()
    };
    // [B-SETUP] Ensure chaos UI host has agent concurrency headroom.
    let _ = world.server_call(
        acp_server_key,
        "scheduler.configure",
        json!({ "max_agents": 64 }),
    );
    let mut wan_max_one_way_ms: u64 = 0;
    if client_host != "local" {
        let wan_base_ms = rng.random_range(500..=1_400);
        let wan_max_ms = wan_base_ms + rng.random_range(300..=1_200);
        wan_max_one_way_ms = wan_max_ms;
        let asym_read_ms = rng.random_range(30..=90);
        let asym_write_ms = rng.random_range(10..=35);
        world.set_link_latency(
            PRIMARY_CLIENT,
            &client_host,
            Duration::from_millis(wan_base_ms),
        );
        world.set_link_max_message_latency(
            PRIMARY_CLIENT,
            &client_host,
            Duration::from_millis(wan_max_ms),
        );
        world.stream_fault_policy().set_for_host(
            client_host.clone(),
            StreamFaultConfig {
                extra_read_latency_ms: asym_read_ms,
                extra_write_latency_ms: asym_write_ms,
                ..StreamFaultConfig::default()
            },
        );
    }

    let mut mid_stream_spiked = false;
    if desktop_local {
        let mut desk = DesktopSimSession::new(world, seed ^ 0xD35E)?;
        {
            let tid = ui_tid.clone();
            desk.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        desk.pump_until(world, 8_000, true, |sess, _| {
            let tid = ui_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })
        })?;
        if let Some(acp) = world.acp(acp_server_key) {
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
                        "content": { "type": "text", "text": format!("ChaosDeskPart1-{seed}-") }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosDeskReply-{seed}") }
                    }),
                ],
                inter_chunk_delay_ms: 140,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosDeskPart1-{seed}-") }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosDeskFollowup-{seed}") }
                    }),
                ],
                inter_chunk_delay_ms: 140,
                ..SimAcpScriptedTurn::default()
            });
        }
        let t_send = world.now_ms();
        desk.act(move |ui| {
            ui.chats.draft.set(format!("Chaos desktop prompt {seed}"));
            chats_state::send_message(ui);
        })?;
        ensure!(
            world.now_ms() == t_send && desk.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "CHAOS UI SWARM (Desktop): Send did not produce t=0ms Stop button"
        );
        // Randomly queue a follow-up or inject a mid-stream latency spike + press Stop/complete!
        let do_stop = rng.random_bool(0.35);
        if do_stop {
            let p1 = format!("ChaosDeskPart1-{seed}-");
            let spike_host = client_host.clone();
            desk.pump_until(world, 60_000, true, |sess, w| {
                if !mid_stream_spiked && sess.mounted.text(&p1) {
                    mid_stream_spiked = true;
                    if spike_host != "local" {
                        w.stream_fault_policy().set_for_host(
                            spike_host.clone(),
                            StreamFaultConfig {
                                extra_read_latency_ms: 180,
                                extra_write_latency_ms: 50,
                                ..StreamFaultConfig::default()
                            },
                        );
                    }
                    return Ok(true);
                }
                Ok(false)
            })?;
            desk.press(composer_ui::STOP_TOOLTIP)?;
            desk.pump_until(world, 30_000, true, |sess, _| {
                Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
            })?;
        } else {
            desk.act(move |ui| {
                ui.chats.draft.set(format!("Chaos desktop queued {seed}"));
            })?;
            desk.press_prefix("Queue (")?;
            let p1 = format!("ChaosDeskPart1-{seed}-");
            let followup = format!("ChaosDeskFollowup-{seed}");
            let spike_host = client_host.clone();
            desk.pump_until(world, 60_000, true, |sess, w| {
                if !mid_stream_spiked && sess.mounted.text(&p1) {
                    mid_stream_spiked = true;
                    if spike_host != "local" {
                        w.stream_fault_policy().set_for_host(
                            spike_host.clone(),
                            StreamFaultConfig {
                                extra_read_latency_ms: 180,
                                extra_write_latency_ms: 50,
                                ..StreamFaultConfig::default()
                            },
                        );
                    }
                }
                Ok(sess.mounted.text(&followup))
            })?;
        }
        // Mounted Desktop UI live `chat.send` -> mid-stream `chat.steer` -> agent reply ->
        // switch to another thread (`ui_tid`) and switch back (`steer_ui_tid`):
        // NO silent skip — explicitly targets deterministic Agy thread `steer_ui_tid`, asserts
        // `can_native_steer()`, and verifies FULL rendered DOM order & content parity
        // `[send < pre_steer_reply < steer < post_steer_reply]` BEFORE AND AFTER switch!
        //
        // Isolate the steer phase from the prior turn's mid-stream `StreamFaultConfig` spike
        // while keeping the active randomized WAN link latency (`wan_base_ms..=wan_max_ms`).
        if client_host != "local" {
            world.stream_fault_policy().clear_for_host(&client_host);
        }
        let steer_budgets = steer_wan_budgets(world, &client_host, wan_max_one_way_ms);
        {
            let tid = steer_ui_tid.clone();
            desk.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        desk.pump_until(world, steer_budgets.steer_pump_ms, true, |sess, _| {
            let tid = steer_ui_tid.clone();
            let init = sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })?;
            Ok(init && sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        let steer_send_txt = format!("ChaosDeskSteerSend-{seed}");
        let steer_mid_txt = format!("ChaosDeskSteerMid-{seed}");
        let steer_p1 = format!("ChaosDeskSteerPart1-{seed}-");
        let steer_never_tail = format!("never-chaos-steer-tail-{seed}");
        let steer_reply_a = format!("ChaosDeskSteerReplyA-{seed}-");
        let steer_reply_b = format!("ChaosDeskSteerReplyB-{seed}");
        let steer_reply_full = format!("{steer_reply_a}{steer_reply_b}");
        if let Some(acp) = world.acp(acp_server_key) {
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
                        "content": { "type": "text", "text": steer_p1 }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": steer_never_tail }
                    }),
                ],
                inter_chunk_delay_ms: steer_budgets.inter_chunk_delay_ms,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": steer_reply_a }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": steer_reply_b }
                    }),
                ],
                inter_chunk_delay_ms: 40,
                ..SimAcpScriptedTurn::default()
            });
        }
        {
            let txt = steer_send_txt.clone();
            desk.act(move |ui| {
                ui.chats.draft.set(txt);
                chats_state::send_message(ui);
            })?;
        }
        desk.pump_until(world, steer_budgets.steer_pump_ms, true, |sess, w| {
            let phase_ok = w
                .server(acp_server_key)
                .and_then(|srv| srv.live_acp_session_phase(&steer_raw_tid))
                .is_some_and(|p| p.can_native_steer());
            Ok(phase_ok && sess.mounted.text(&steer_p1))
        })
        .context("CHAOS UI SWARM (Desktop): steer target did not reach can_native_steer + visible pre-steer chunk")?;
        {
            let tid = steer_ui_tid.clone();
            let txt = steer_mid_txt.clone();
            desk.act(move |ui| {
                chats_state::send_payload(ui, tid, txt, Vec::new(), "chat.steer", false);
            })?;
        }
        desk.pump_until(world, steer_budgets.steer_pump_ms, true, |sess, w| {
            let srv = w.server(acp_server_key).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&steer_reply_full)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&steer_reply_full))
        })?;
        for _ in 0..3 {
            desk.step_world(world, true)?;
        }
        type RenderedMsgRow = (String, u64, ChatSenderKind, ChatMessageStatus, String);
        let snapshot_rendered =
            |sess: &mut DesktopSimSession, tid: &str| -> Result<Vec<RenderedMsgRow>> {
                let tid = tid.to_owned();
                sess.read(move |ui| {
                    ui.chats.threads.with_untracked(|m| {
                        m.get(&tid)
                            .map(|st| {
                                st.messages
                                    .iter()
                                    .map(|msg| {
                                        (
                                            msg.id.clone(),
                                            msg.sequence,
                                            msg.sender_kind,
                                            msg.status,
                                            msg_text(msg),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    })
                })
            };
        let before_switch = snapshot_rendered(&mut desk, &steer_ui_tid)?;
        let desk_dom_before = desk.mounted.all_visible_texts();
        {
            let other = ui_tid.clone();
            desk.act(move |ui| chats_state::open_thread(ui, other))?;
        }
        desk.pump_until(world, steer_budgets.switch_pump_ms, true, |sess, _| {
            let other = ui_tid.clone();
            sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&other).is_some_and(|st| st.initialized))
            })
        })
        .context("CHAOS UI SWARM (Desktop): switch-away thread did not initialize")?;
        {
            let tid = steer_ui_tid.clone();
            desk.act(move |ui| {
                chats_state::open_thread(ui, tid.clone());
                chats_state::load_thread_messages(ui, tid, false);
            })?;
        }
        desk.pump_until(world, steer_budgets.switch_pump_ms, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&steer_reply_full))
        })?;
        for _ in 0..3 {
            desk.step_world(world, true)?;
        }
        let after_switch = snapshot_rendered(&mut desk, &steer_ui_tid)?;
        let desk_dom_after = desk.mounted.all_visible_texts();
        let desk_db_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server(acp_server_key).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?["messages"]
                .clone(),
        )?;
        let desk_db_ids: Vec<&str> = desk_db_msgs.iter().map(|m| m.id.as_str()).collect();
        let ids_before: Vec<&str> = before_switch
            .iter()
            .map(|(id, ..)| unqualified_entity_id(id))
            .collect();
        let ids_after: Vec<&str> = after_switch
            .iter()
            .map(|(id, ..)| unqualified_entity_id(id))
            .collect();
        ensure!(
            ids_before == ids_after && ids_before == desk_db_ids,
            "CHAOS UI SWARM (Desktop) DB<->UI THREAD-SWITCH ORDER DIVERGENCE:\n  db={desk_db_ids:?}\n  before={before_switch:?}\n  after={after_switch:?}"
        );
        let desk_markers = [
            ("send", steer_send_txt.as_str()),
            ("pre_steer_reply", steer_p1.as_str()),
            ("steer", steer_mid_txt.as_str()),
            ("post_steer_reply", steer_reply_full.as_str()),
        ];
        let desk_forbid = [steer_never_tail.as_str()];
        assert_rendered_dom_causal_order(
            &desk_dom_before,
            &desk_markers,
            &desk_forbid,
            "CHAOS UI SWARM (Desktop) DOM before_switch",
        )?;
        assert_rendered_dom_causal_order(
            &desk_dom_after,
            &desk_markers,
            &desk_forbid,
            "CHAOS UI SWARM (Desktop) DOM after_switch",
        )?;
        let desk_acp = world
            .acp(acp_server_key)
            .context("CHAOS UI SWARM (Desktop): server acp missing")?;
        let desk_wire_chunks: Vec<String> = desk_acp
            .untainted_emitted_parent_replies()
            .into_iter()
            .filter(|e| {
                e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                    && e.thread_id.as_deref() == Some(steer_raw_tid.as_str())
            })
            .map(|e| e.text)
            .collect();
        ensure!(
            !desk_wire_chunks.is_empty()
                && desk_wire_chunks.iter().any(|t| t.contains(&steer_p1))
                && desk_wire_chunks.iter().any(|t| t.contains(&steer_reply_a))
                && desk_wire_chunks.iter().any(|t| t.contains(&steer_reply_b)),
            "CHAOS UI SWARM (Desktop): wire telemetry missing expected steer chunks: {desk_wire_chunks:?}"
        );
        let joined = desk_dom_after.join("\n");
        for chunk in &desk_wire_chunks {
            let trimmed = chunk.trim();
            if trimmed.is_empty() {
                continue;
            }
            ensure!(
                joined.contains(trimmed),
                "CHAOS UI SWARM (Desktop) wire->DOM loss: wire chunk {chunk:?} missing from Desktop DOM"
            );
        }
        desk_acp.state().lock().unwrap().scripted_turns.clear();
        world.hit("chaos.ui_wan_swarm.desktop_steer_causal_order");
        assert_desktop_sleep_resume_webui_sync(
            world,
            &mut desk,
            acp_server_key,
            &client_host,
            seed ^ 0x51EE_C4A0,
            "CHAOS UI SWARM (Desktop Sleep-Resume)",
        )?;
        world.hit("chaos.ui_wan_swarm.desktop_sleep_resume_webui_sync");
        world.hit("chaos.ui_wan_swarm.desktop");
    } else {
        let mut mob = MobileSimSession::new(world, seed ^ 0xA0B1)?;
        {
            let tid = ui_tid.clone();
            mob.act(move |_, st| st.push_chat(tid))?;
        }
        mob.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        if let Some(acp) = world.acp(acp_server_key) {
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
                        "content": { "type": "text", "text": format!("ChaosMobPart1-{seed}-") }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("ChaosMobReply-{seed}") }
                    }),
                ],
                inter_chunk_delay_ms: 80,
                ..SimAcpScriptedTurn::default()
            });
        }
        let t_send = world.now_ms();
        mob.type_composer(&format!("Chaos mobile prompt {seed}"))?;
        mob.press("Send")?;
        ensure!(
            world.now_ms() == t_send && mob.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
            "CHAOS UI SWARM (Mobile): Send did not produce t=0ms Stop button"
        );
        let p1 = format!("ChaosMobPart1-{seed}-");
        let reply = format!("ChaosMobReply-{seed}");
        let spike_host = client_host.clone();
        mob.pump_until(world, 25_000, true, |sess, w| {
            if !mid_stream_spiked && sess.mounted.text(&p1) {
                mid_stream_spiked = true;
                if spike_host != "local" {
                    w.stream_fault_policy().set_for_host(
                        spike_host.clone(),
                        StreamFaultConfig {
                            extra_read_latency_ms: 180,
                            extra_write_latency_ms: 50,
                            ..StreamFaultConfig::default()
                        },
                    );
                }
            }
            Ok(sess.mounted.text(&reply))
        })?;

        // Mounted Mobile UI live mid-stream `chat.steer` + switch-away (`ui_tid`) / switch-back
        // (`steer_ui_tid`) + full rendered DOM content & causal order parity
        // `[send < pre_steer_reply < steer < post_steer_reply]`.
        //
        // Isolate the steer phase from the prior turn's mid-stream `StreamFaultConfig` spike
        // while keeping the active randomized WAN link latency (`wan_base_ms..=wan_max_ms`).
        if client_host != "local" {
            world.stream_fault_policy().clear_for_host(&client_host);
        }
        let steer_budgets = steer_wan_budgets(world, &client_host, wan_max_one_way_ms);
        {
            let tid = steer_ui_tid.clone();
            mob.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        mob.pump_until(world, steer_budgets.switch_pump_ms, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        let mob_steer_send = format!("ChaosMobSteerSend-{seed}");
        let mob_steer_p1 = format!("ChaosMobSteerPre-{seed}-");
        let mob_steer_never = format!("never-chaos-mob-steer-tail-{seed}");
        let mob_steer_mid = format!("ChaosMobSteerMid-{seed}");
        let mob_steer_reply_a = format!("ChaosMobSteerReplyA-{seed}-");
        let mob_steer_reply_b = format!("ChaosMobSteerReplyB-{seed}");
        let mob_steer_reply_full = format!("{mob_steer_reply_a}{mob_steer_reply_b}");
        if let Some(acp) = world.acp(acp_server_key) {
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
                        "content": { "type": "text", "text": mob_steer_p1 }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": mob_steer_never }
                    }),
                ],
                inter_chunk_delay_ms: steer_budgets.inter_chunk_delay_ms,
                ..SimAcpScriptedTurn::default()
            });
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": mob_steer_reply_a }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": mob_steer_reply_b }
                    }),
                ],
                inter_chunk_delay_ms: 40,
                ..SimAcpScriptedTurn::default()
            });
        }
        mob.type_composer(&mob_steer_send)?;
        mob.press("Send")?;
        mob.pump_until(world, steer_budgets.steer_pump_ms, true, |sess, w| {
            let phase_ok = w
                .server(acp_server_key)
                .and_then(|srv| srv.live_acp_session_phase(&steer_raw_tid))
                .is_some_and(|p| p.can_native_steer());
            Ok(phase_ok && sess.mounted.text(&mob_steer_p1))
        })
        .context("CHAOS UI SWARM (Mobile): steer target did not reach can_native_steer + visible pre-steer chunk")?;
        mob.type_composer(&mob_steer_mid)?;
        mob.press("Queue")?;
        mob.pump_until(world, steer_budgets.control_pump_ms, true, |sess, _| {
            Ok(sess.mounted.node("Steer now").is_some())
        })?;
        mob.press("Steer now")?;
        mob.pump_until(world, steer_budgets.steer_pump_ms, true, |sess, w| {
            let srv = w.server(acp_server_key).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&mob_steer_reply_full)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&mob_steer_reply_full))
        })?;
        for _ in 0..3 {
            mob.step_world(world, true)?;
        }
        let mob_dom_before = mob.mounted.all_visible_texts();
        {
            let other = ui_tid.clone();
            mob.act(move |_, st| {
                st.pop();
                st.push_chat(other);
            })?;
        }
        mob.pump_until(world, steer_budgets.switch_pump_ms, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        {
            let tid = steer_ui_tid.clone();
            mob.act(move |_, st| {
                st.pop();
                st.push_chat(tid);
            })?;
        }
        mob.pump_until(world, steer_budgets.switch_pump_ms, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&mob_steer_reply_full))
        })?;
        for _ in 0..3 {
            mob.step_world(world, true)?;
        }
        let mob_dom_after = mob.mounted.all_visible_texts();
        let mob_db_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server(acp_server_key).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": steer_raw_tid, "limit": 200 }),
            )?["messages"]
                .clone(),
        )?;
        let mob_db_ids: Vec<&str> = mob_db_msgs.iter().map(|m| m.id.as_str()).collect();
        let mob_ui_ids: Vec<String> = {
            let tid = steer_ui_tid.clone();
            mob.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| unqualified_entity_id(&msg.id).to_owned())
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let mob_ui_refs: Vec<&str> = mob_ui_ids.iter().map(String::as_str).collect();
        ensure!(
            mob_db_ids == mob_ui_refs,
            "CHAOS UI SWARM (Mobile) DB<->UI ID ORDER DIVERGENCE: db={mob_db_ids:?}, mob={mob_ui_refs:?}"
        );
        let mob_markers = [
            ("send", mob_steer_send.as_str()),
            ("pre_steer_reply", mob_steer_p1.as_str()),
            ("steer", mob_steer_mid.as_str()),
            ("post_steer_reply", mob_steer_reply_full.as_str()),
        ];
        let mob_forbid = [mob_steer_never.as_str()];
        assert_rendered_dom_causal_order(
            &mob_dom_before,
            &mob_markers,
            &mob_forbid,
            "CHAOS UI SWARM (Mobile) DOM before_switch",
        )?;
        assert_rendered_dom_causal_order(
            &mob_dom_after,
            &mob_markers,
            &mob_forbid,
            "CHAOS UI SWARM (Mobile) DOM after_switch",
        )?;
        let mob_acp = world
            .acp(acp_server_key)
            .context("CHAOS UI SWARM (Mobile): server acp missing")?;
        let mob_wire_chunks: Vec<String> = mob_acp
            .untainted_emitted_parent_replies()
            .into_iter()
            .filter(|e| {
                e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                    && e.thread_id.as_deref() == Some(steer_raw_tid.as_str())
            })
            .map(|e| e.text)
            .collect();
        ensure!(
            !mob_wire_chunks.is_empty()
                && mob_wire_chunks.iter().any(|t| t.contains(&mob_steer_p1))
                && mob_wire_chunks
                    .iter()
                    .any(|t| t.contains(&mob_steer_reply_a))
                && mob_wire_chunks
                    .iter()
                    .any(|t| t.contains(&mob_steer_reply_b)),
            "CHAOS UI SWARM (Mobile): wire telemetry missing expected steer chunks: {mob_wire_chunks:?}"
        );
        let joined = mob_dom_after.join("\n");
        for chunk in &mob_wire_chunks {
            let trimmed = chunk.trim();
            if trimmed.is_empty() {
                continue;
            }
            ensure!(
                joined.contains(trimmed),
                "CHAOS UI SWARM (Mobile) wire->DOM loss: wire chunk {chunk:?} missing from Mobile DOM"
            );
        }
        mob_acp.state().lock().unwrap().scripted_turns.clear();
        world.hit("chaos.ui_wan_swarm.mobile_steer_causal_order");
        world.hit("chaos.ui_wan_swarm.mobile");
    }

    if client_host != "local" {
        ensure!(
            mid_stream_spiked,
            "CHAOS UI SWARM: mid-stream WAN latency spike did not fire on {client_host}"
        );
        world.stream_fault_policy().clear_for_host(&client_host);
        world.set_link_latency(PRIMARY_CLIENT, &client_host, Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, &client_host, Duration::from_millis(20));
    }
    check_bots_invariants(world)?;
    if client_host != "local" {
        world.hit("chaos.wan.asymmetric_jitter_spike");
    }
    Ok(())
}
