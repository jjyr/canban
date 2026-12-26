//! Dedicated DST scenario (`ui_stuck_writing_recovery`) for Phase 10:
//! Stuck `"Writing…"` Recovery Regression Suite (RC1–RC5, RC6a/6c/6d/6e),
//! steer/switch causal order, and background unread count parity across mounted Desktop,
//! Mobile, and WebUI sessions.

use anyhow::{Context, Result, ensure};
use canban_client::ClientEvent;
use canban_types::{
    ChatMessage, ChatMessageStatus, ChatSenderKind, MAIN_BOT_ID, unqualified_entity_id,
};
use canban_ui::{
    backend::BackendEvent, chats::state as chats_state, components::composer as composer_ui,
};
use serde_json::{Value, json};

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    oracle::InvariantOracle,
    oracle_bots::check_bots_invariants,
    scenarios::{
        finalize_digest,
        ui_harness::{DesktopSimSession, MobileSimSession, bootstrap_devpc_mounted_ui, msg_text},
    },
    webui_sim::WebUiSimSession,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

/// Dedicated DST scenario for Phase 10: Stuck `"Writing…"` Recovery Regression Suite
/// (RC1–RC5, RC6a/6c/6d/6e, steer/switch causal order, background unread count).
pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "ui_stuck_writing_recovery");
    cfg.remote_hosts = vec!["devpc".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        // Test 10c exercises `MultiHostClient::subscribe_mapped` lag recovery on a secondary
        // `"mobile-client"` connected to `"devpc"`.
        world.add_client("mobile-client", false)?;
        let mut ui = bootstrap_devpc_mounted_ui(world, seed)?;
        let mut web_devpc = WebUiSimSession::new(world, "devpc", seed ^ 0x9E7D, 120, 180)?;

        run_phase_10_stuck_writing_regressions(
            world,
            &mut ui.desktop,
            &mut ui.mobile,
            &mut web_devpc,
            &ui.devpc_proj,
            seed,
        )?;

        oracle.check_final_invariants(world)?;
        check_bots_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

/// Phase 10 — Stuck `"Writing…"` Recovery Regression Suite (RC1–RC5, RC6a/6c/6d/6e).
///
/// Reproduces all 6 fixed stuck-`"Writing…"` failure modes end-to-end through real mounted
/// Desktop (`frame::screen`), Mobile (`mobile::screen`), and WebUI (`WebUiSimSession`) sessions,
/// real `MultiHostClient`, real `canban-web` over `turmoil` TCP, and real `AppServer`.
fn run_phase_10_stuck_writing_regressions(
    world: &mut SimWorld,
    s: &mut DesktopSimSession,
    ms: &mut MobileSimSession,
    web_devpc: &mut WebUiSimSession,
    devpc_proj: &str,
    seed: u64,
) -> Result<()> {
    use canban_types::AppEvent;

    fn strip_host(id: &str) -> &str {
        id.strip_prefix("host::")
            .and_then(|rest| rest.split_once("::").map(|(_, raw)| raw))
            .unwrap_or(id)
    }

    let clear_devpc_acp = |w: &SimWorld| {
        if let Some(acp) = w.acp("devpc") {
            acp.failpoints().clear();
            let mut st = acp.state().lock().unwrap();
            st.scripted_turns.clear();
            st.hold_merge_queue_turns = false;
            st.handshake_delay_ms = 0;
        }
    };

    let create_devpc_thread = |w: &mut SimWorld, title: &str| -> Result<(String, String)> {
        let created = w.client_call(
            "chat.thread.create",
            json!({
                "host_id": "devpc",
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": title,
            }),
            Some(devpc_proj),
        )?;
        let tid = created["thread"]["id"]
            .as_str()
            .with_context(|| format!("Phase 10: chat.thread.create({title}) missing thread.id"))?
            .to_owned();
        let raw_tid = strip_host(&tid).to_owned();
        w.heal_and_quiesce(10_000)?;
        let qualified_tid = w
            .client_merged_snapshot()?
            .chat_threads
            .iter()
            .find(|t| t.title == title)
            .map(|t| t.id.clone())
            .unwrap_or(tid);
        Ok((raw_tid, qualified_tid))
    };

    // -------------------------------------------------------------------------
    // Test 10a — RC1: Mobile & WebUI `push_tx` lag -> `resync` drops terminal
    // `FullMessage(Completed)` while reply text is visible (`last_sequence` UNCHANGED).
    // -------------------------------------------------------------------------
    let (raw_t10a, q_t10a) = create_devpc_thread(world, &format!("Phase 10a RC1 Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    web_devpc.refresh_server_snapshot_world(world)?;
    {
        let tid_m = q_t10a.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
        let tid_w = raw_t10a.clone();
        web_devpc.act(move |_, st| {
            st.pop();
            st.push_chat(tid_w);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    web_devpc.pump_until(world, 8_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending())
    })?;

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10a-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10a-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 600,
            ..SimAcpScriptedTurn::default()
        });
    }
    ms.type_composer(&format!("Phase 10a RC1 prompt {seed}"))?;
    ms.press("Send")?;

    let p10a_part1 = format!("P10a-Part1-{seed}-");
    let p10a_final = format!("P10a-Final-{seed}");
    // Pump both Mobile and WebUI until chunk 1 arrives (`msg.status == Streaming` + `"Writing…"`).
    let start_10a = world.now_ms();
    loop {
        if ms.mounted.text(&p10a_part1)
            && ms.mounted.text("Writing…")
            && web_devpc.mounted.text(&p10a_part1)
            && web_devpc.mounted.text("Writing…")
        {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10a) < 12_000,
            "Test 10a: timed out waiting for streaming chunk 1 + Writing… on Mobile & WebUI (mob_text={}, mob_w={}, web_text={}, web_w={})",
            ms.mounted.text(&p10a_part1),
            ms.mounted.text("Writing…"),
            web_devpc.mounted.text(&p10a_part1),
            web_devpc.mounted.text("Writing…"),
        );
        ms.step_world(world, true)?;
        web_devpc.step_world(world, true)?;
    }

    // [B-ORACLE] Capture server `last_sequence` while assistant message is still Streaming.
    let seq_10a_streaming = world
        .server("devpc")
        .unwrap()
        .snapshot()?
        .chat_threads
        .iter()
        .find(|t| t.id == raw_t10a)
        .map(|t| t.last_sequence)
        .context("Test 10a: thread missing on devpc")?;

    // Pause WebUI WS by taking it offline right before completion so it misses `FullMessage(Completed)`,
    // while advancing `world` until `devpc` finalizes the assistant message in-place.
    web_devpc.set_offline(world, true)?;
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10a, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10a_final)))
    })?;
    world.heal_and_quiesce(8_000)?;

    // [B-ORACLE] Confirm `last_sequence` is UNCHANGED after in-place finalization!
    let seq_10a_completed = world
        .server("devpc")
        .unwrap()
        .snapshot()?
        .chat_threads
        .iter()
        .find(|t| t.id == raw_t10a)
        .map(|t| t.last_sequence)
        .context("Test 10a: thread missing on devpc after completion")?;
    ensure!(
        seq_10a_completed == seq_10a_streaming,
        "Test 10a: expected in-place finalization with unchanged last_sequence ({seq_10a_streaming}), got {seq_10a_completed}"
    );

    // Simulate `push_tx` lag on Mobile: drop queued `FullMessage(Completed)` deltas, then deliver
    // ONLY `StateChanged { topic: "resync" }` + snapshot refresh (`active_acp_state -> None`).
    ms.drop_backend_events();
    ensure!(
        ms.mounted.text("Writing…"),
        "Test 10a: expected Mobile to still render Writing… before resync"
    );
    let mob_lists_before_10a = ms.rpc_count("chat.messages.list");
    ms.sync_world_snapshot(world)?;
    ms.act(|ui, _| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10a_final))
    })?;
    let mob_lists_after_10a = ms.rpc_count("chat.messages.list");
    let mob_10a_completed = {
        let tid = q_t10a.clone();
        let needle = p10a_final.clone();
        ms.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            })
        })?
    };
    ensure!(
        mob_lists_after_10a > mob_lists_before_10a,
        "Test 10a RC1 VIOLATION: Mobile did not issue chat.messages.list on resync (before={mob_lists_before_10a}, after={mob_lists_after_10a})"
    );
    ensure!(
        mob_10a_completed
            && !ms.mounted.text("Writing…")
            && ms.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
            && ms.mounted.node("Send").is_some(),
        "Test 10a RC1 VIOLATION: Mobile stuck after resync (completed={mob_10a_completed}, writing={}, stop={}, send={})",
        ms.mounted.text("Writing…"),
        ms.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
        ms.mounted.node("Send").is_some(),
    );

    // Zero-bandwidth regression check: once non-streaming & caught up, unrelated `ui.chats.epoch`
    // bumps MUST NOT trigger redundant `chat.messages.list` RPCs!
    let mob_lists_idle_10a = ms.rpc_count("chat.messages.list");
    for _ in 0..3 {
        ms.act(|ui, _| {
            ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
        })?;
        ms.step_world(world, true)?;
    }
    ensure!(
        ms.rpc_count("chat.messages.list") == mob_lists_idle_10a,
        "Test 10a RC1 BANDWIDTH VIOLATION: unrelated ui.chats.epoch bumps triggered {} redundant chat.messages.list RPCs",
        ms.rpc_count("chat.messages.list") - mob_lists_idle_10a
    );

    // WebUI RC1 recovery: bring WebUI back online (missed `FullMessage(Completed)` while offline),
    // refresh snapshot (`active_acp_state -> None`) + resync epoch, verify `"Writing…"` clears!
    web_devpc.set_offline(world, false)?;
    let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;
    web_devpc.act(|ui, _| {
        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
    })?;
    web_devpc.pump_until(world, 10_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending() && sess.mounted.text(&p10a_final))
    })?;
    ensure!(
        !web_devpc.mounted.text("Writing…")
            && web_devpc.mounted.node(composer_ui::STOP_TOOLTIP).is_none()
            && web_devpc.mounted.node("Send").is_some(),
        "Test 10a RC1 VIOLATION: WebUI stuck on Writing… after resync (writing={}, stop={}, send={})",
        web_devpc.mounted.text("Writing…"),
        web_devpc.mounted.node(composer_ui::STOP_TOOLTIP).is_some(),
        web_devpc.mounted.node("Send").is_some(),
    );
    world.hit("stuck_writing.mobile_resync_recovered");

    // -------------------------------------------------------------------------
    // Test 10b — RC2: Non-tail `Streaming` message `seq = N` + concurrent
    // `seq = N+1` message -> Desktop AND Mobile cursor rewind (`after_sequence <= N - 1`).
    // -------------------------------------------------------------------------
    let (raw_t10b, q_t10b) = create_devpc_thread(world, &format!("Phase 10b RC2 Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    {
        let tid_d = q_t10b.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
        let tid_m = q_t10b.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10b.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10b-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10b-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 1_500,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10b RC2 prompt {seed}"));
        chats_state::send_message(ui);
    })?;

    let p10b_part1 = format!("P10b-Part1-{seed}-");
    let p10b_final = format!("P10b-Final-{seed}");
    let start_10b = world.now_ms();
    loop {
        if s.mounted.text(&p10b_part1)
            && s.mounted.text("Writing…")
            && ms.mounted.text(&p10b_part1)
            && ms.mounted.text("Writing…")
        {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10b) < 12_000,
            "Test 10b: timed out waiting for msg-A streaming on Desktop & Mobile"
        );
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
    }

    // Identify `msg-A`'s sequence `N` while it is Streaming.
    let msg_a_seq_10b = {
        let tid = q_t10b.clone();
        let needle = p10b_part1.clone();
        s.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).and_then(|st| {
                    st.messages
                        .iter()
                        .find(|msg| {
                            msg.status == ChatMessageStatus::Streaming
                                && msg_text(msg).contains(&needle)
                        })
                        .map(|msg| msg.sequence)
                })
            })
        })?
        .context("Test 10b: streaming msg-A missing on Desktop")?
    };

    // Append a concurrent newer message at `seq = N + 1` while `msg-A` is still Streaming!
    let p10b_n_plus_1 = format!("P10b-Concurrent-N+1-{seed}");
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10b,
            "client_request_key": format!("p10b-n-plus-1-{seed}"),
            "text": p10b_n_plus_1,
            "trigger_turn": false,
        }),
        Some(devpc_proj),
    )?;
    // Pump Desktop & Mobile so BOTH advance `highwater_sequence >= N + 1` while `msg-A` is still Streaming!
    let start_10b_n1 = world.now_ms();
    loop {
        let desk_hw = {
            let tid = q_t10b.clone();
            s.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).map_or(0, |st| st.highwater_sequence))
            })?
        };
        let mob_hw = {
            let tid = q_t10b.clone();
            ms.read(move |ui, _| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).map_or(0, |st| st.highwater_sequence))
            })?
        };
        if desk_hw > msg_a_seq_10b && mob_hw > msg_a_seq_10b {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10b_n1) < 8_000,
            "Test 10b: timed out waiting for N+1 highwater (desk_hw={desk_hw}, mob_hw={mob_hw}, N={msg_a_seq_10b})"
        );
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
    }

    // Advance `world` until `msg-A` is finalized in-place to `Completed` on `devpc` DB,
    // without delivering `msg-A`'s `FullMessage(Completed)` delta to Desktop or Mobile!
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10b, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.sequence == msg_a_seq_10b
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10b_final)
        }))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.drop_backend_events();
    ms.drop_backend_events();

    ensure!(
        s.mounted.text("Writing…") && ms.mounted.text("Writing…"),
        "Test 10b: expected both Desktop and Mobile still showing Writing… before incremental reload"
    );

    let desk_log_before_10b = s.rpc_log.len();
    let mob_log_before_10b = ms.rpc_log.len();
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    s.act(|ui| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    ms.act(|ui, _| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10b_final))
    })?;
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10b_final))
    })?;

    let expected_max_after = msg_a_seq_10b.saturating_sub(1);
    let desk_rewound = s.rpc_log[desk_log_before_10b..].iter().any(|r| {
        r.method == "chat.messages.list"
            && r.params
                .get("after_sequence")
                .and_then(Value::as_u64)
                .is_none_or(|after| after <= expected_max_after)
    });
    let mob_rewound = ms.rpc_log[mob_log_before_10b..].iter().any(|r| {
        r.method == "chat.messages.list"
            && r.params
                .get("after_sequence")
                .and_then(Value::as_u64)
                .is_none_or(|after| after <= expected_max_after)
    });
    ensure!(
        desk_rewound && mob_rewound,
        "Test 10b RC2 VIOLATION: cursor did not rewind to <= {expected_max_after} (desk_rewound={desk_rewound}, mob_rewound={mob_rewound})"
    );

    let (desk_10b_done, desk_10b_reactive) = {
        let tid = q_t10b.clone();
        let needle = p10b_final.clone();
        s.read(move |ui| {
            let done = ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.sequence == msg_a_seq_10b
                            && msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            });
            (done, chats_state::thread_is_streaming_reactive(ui, &tid))
        })?
    };
    let (mob_10b_done, mob_10b_reactive) = {
        let tid = q_t10b.clone();
        let needle = p10b_final.clone();
        ms.read(move |ui, _| {
            let done = ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.sequence == msg_a_seq_10b
                            && msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            });
            (done, chats_state::thread_is_streaming_reactive(ui, &tid))
        })?
    };
    ensure!(
        desk_10b_done
            && !desk_10b_reactive
            && !s.mounted.text("Writing…")
            && mob_10b_done
            && !mob_10b_reactive
            && !ms.mounted.text("Writing…"),
        "Test 10b RC2 VIOLATION: non-tail Streaming message did not recover cleanly (desk_done={desk_10b_done}, desk_reactive={desk_10b_reactive}, desk_w={}, mob_done={mob_10b_done}, mob_reactive={mob_10b_reactive}, mob_w={})",
        s.mounted.text("Writing…"),
        ms.mounted.text("Writing…"),
    );
    world.hit("stuck_writing.non_tail_cursor_rewound");

    // -------------------------------------------------------------------------
    // Test 10c — RC3 & RC4: `MultiHostClient::subscribe_mapped` `RecvError::Lagged`
    // -> deterministic `topic: "resync"` + `plan_backend_events` preserves `topic: "chat"`.
    // -------------------------------------------------------------------------
    let (raw_t10c, q_t10c) = create_devpc_thread(world, &format!("Phase 10c RC3 Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    {
        let tid_d = q_t10c.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10c.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10c-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10c-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 500,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10c RC3 prompt {seed}"));
        chats_state::send_message(ui);
    })?;
    let p10c_part1 = format!("P10c-Part1-{seed}-");
    let p10c_final = format!("P10c-Final-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10c_part1) && sess.mounted.text("Writing…"))
    })?;
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10c, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10c_final)))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.drop_backend_events();

    // Drive REAL `MultiHostClient::subscribe_mapped` `RecvError::Lagged` on `mobile-client`
    // (bursting >2048 non-resync `UtilitiesChanged` events while its runtime is paused!).
    let mobile_client = world
        .client_named("mobile-client")
        .context("Test 10c: mobile-client missing")?;
    let mut lag_rx = mobile_client.subscribe_mapped(|ev| ev);
    {
        use std::pin::Pin;
        use std::task::{Context as TaskContext, Poll, Waker};
        let waker = Waker::noop();
        let mut cx = TaskContext::from_waker(waker);
        for i in 0..2_060u32 {
            let fut = mobile_client.call_routed_async(
                "utilities.configure",
                json!({ "notification_sound": i % 2 == 0 }),
                None,
            );
            let mut fut = std::pin::pin!(fut);
            let poll = Pin::as_mut(&mut fut).poll(&mut cx);
            ensure!(
                matches!(poll, Poll::Ready(Ok(_))),
                "Test 10c: synchronous local utilities.configure burst failed at i={i}"
            );
        }
    }
    world.step_once()?;
    let mut lag_resync_events = Vec::new();
    while let Ok(ev) = lag_rx.try_recv() {
        if let ClientEvent::Host {
            host_id,
            event:
                AppEvent::Changed {
                    topic: "resync",
                    card_id,
                },
        } = ev
        {
            lag_resync_events.push(BackendEvent::Host {
                host_id,
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id,
                },
            });
        }
    }
    ensure!(
        lag_resync_events.iter().any(|ev| matches!(
            ev,
            BackendEvent::Host {
                host_id,
                event: AppEvent::Changed { topic: "resync", .. }
            } if host_id == "devpc"
        )),
        "Test 10c RC3 VIOLATION: MultiHostClient::subscribe_mapped did not synthesize topic=\"resync\" for devpc on RecvError::Lagged (got {} events)",
        lag_resync_events.len()
    );

    // Feed the lag-synthesized `resync` event into Desktop UI and verify `"Writing…"` clears!
    s.sync_world_snapshot(world)?;
    s.act(move |ui| {
        canban_ui::handle_backend_events(ui, lag_resync_events);
    })?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10c_final))
    })?;
    ensure!(
        !s.mounted.text("Writing…"),
        "Test 10c RC3 VIOLATION: Desktop still showing Writing… after lag-synthesized resync"
    );

    // RC4: verify `AppClient`'s real `static_event_topic` mapping preserves `"chat"` (with equal
    // `previous`/`params` so fallback `change_topic` would return `"state"` if broken), then feed
    // its output into `plan_backend_events` (`bump_chat_epoch == true`).
    let same_marker = json!({ "revision": 42 });
    let mapped_chat_topic = canban_app_server::AppClient::map_push_event_topic(
        Some("chat"),
        &same_marker,
        &same_marker,
    );
    ensure!(
        mapped_chat_topic == "chat",
        "Test 10c RC4 VIOLATION: AppClient::map_push_event_topic(Some(\"chat\")) returned {mapped_chat_topic:?}, expected \"chat\""
    );
    let chat_plan = canban_ui::plan_backend_events(
        vec![BackendEvent::Host {
            host_id: "devpc".into(),
            event: AppEvent::Changed {
                topic: mapped_chat_topic,
                card_id: None,
            },
        }],
        true,
    );
    ensure!(
        chat_plan.bump_chat_epoch,
        "Test 10c RC4 VIOLATION: plan_backend_events dropped topic={mapped_chat_topic:?} (bump_chat_epoch=false)"
    );

    // -------------------------------------------------------------------------
    // Test 10d — RC5: Mobile `delta_log` 256-entry rollover recovery.
    // -------------------------------------------------------------------------
    let (raw_t10d, q_t10d) = create_devpc_thread(world, &format!("Phase 10d RC5 Active {seed}"))?;
    let (_raw_t10d_noise, q_t10d_noise) =
        create_devpc_thread(world, &format!("Phase 10d RC5 Noise {seed}"))?;
    ms.sync_world_snapshot(world)?;
    {
        let tid_m = q_t10d.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10d-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10d-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 500,
            ..SimAcpScriptedTurn::default()
        });
    }
    ms.type_composer(&format!("Phase 10d RC5 prompt {seed}"))?;
    ms.press("Send")?;

    let p10d_part1 = format!("P10d-Part1-{seed}-");
    let p10d_final = format!("P10d-Final-{seed}");
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10d_part1) && sess.mounted.text("Writing…"))
    })?;

    // Test 10d-streaming (P0-2): `delta_log` 256-entry rollover DURING an active `Streaming` turn
    // with surviving `AppendText` patches for the active thread MUST NOT double-append chunks.
    let streaming_msg_id_10d = {
        let tid = q_t10d.clone();
        ms.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).and_then(|st| {
                    st.messages
                        .iter()
                        .find(|msg| msg.status == ChatMessageStatus::Streaming)
                        .map(|msg| msg.id.clone())
                })
            })
        })?
        .context("Test 10d-streaming: active Streaming assistant message missing on Mobile")?
    };
    {
        let noise_tid_stream = q_t10d_noise.clone();
        let active_tid_stream = q_t10d.clone();
        let active_msg_id = streaming_msg_id_10d.clone();
        ms.act(move |ui, _| {
            let mut batch_events = Vec::with_capacity(270);
            for i in 0..250u64 {
                let patch = serde_json::to_value(canban_types::ChatDeltaPatch::AppendText {
                    message_id: format!("noise-stream-msg-{seed}"),
                    part_index: 0,
                    delta: format!("ns{i}"),
                })
                .expect("serialize streaming noise ChatDeltaPatch");
                batch_events.push(BackendEvent::ChatDelta {
                    host_id: "devpc".into(),
                    thread_id: noise_tid_stream.clone(),
                    patch: Some(patch),
                    message: None,
                });
            }
            for i in 0..20u64 {
                let patch = serde_json::to_value(canban_types::ChatDeltaPatch::AppendText {
                    message_id: active_msg_id.clone(),
                    part_index: 0,
                    delta: format!(" ROLLCHUNK-{i:02}-{seed}"),
                })
                .expect("serialize active streaming ChatDeltaPatch");
                batch_events.push(BackendEvent::ChatDelta {
                    host_id: "devpc".into(),
                    thread_id: active_tid_stream.clone(),
                    patch: Some(patch),
                    message: None,
                });
            }
            canban_ui::handle_backend_events(ui, batch_events);
        })?;
    }
    let visible_texts_10d = ms.mounted.all_visible_texts();
    for i in 0..20u64 {
        let marker = format!("ROLLCHUNK-{i:02}-{seed}");
        let occurrences: usize = visible_texts_10d
            .iter()
            .map(|t| t.matches(&marker).count())
            .sum();
        ensure!(
            occurrences == 1,
            "Test 10d-streaming P0-2 VIOLATION: Mobile delta_log rollover during active Streaming rendered marker '{marker}' {occurrences} times (expected exactly 1; double-append regression!)"
        );
    }

    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10d, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10d_final)))
    })?;
    world.heal_and_quiesce(8_000)?;
    ms.drop_backend_events();

    // Advance `ui.chats.delta_log` by >256 entries on `q_t10d_noise` in a single batch so
    // Mobile's `delta_log` (capacity 256) rolls over (`first > prev_seq + 1`) before its effect runs!
    let mob_lists_before_10d = ms.rpc_count("chat.messages.list");
    let noise_tid_for_delta = q_t10d_noise.clone();
    ms.act(move |ui, _| {
        let mut noise_events = Vec::with_capacity(260);
        for i in 0..260u64 {
            let patch = serde_json::to_value(canban_types::ChatDeltaPatch::AppendText {
                message_id: format!("noise-msg-{seed}"),
                part_index: 0,
                delta: format!("n{i}"),
            })
            .expect("serialize noise ChatDeltaPatch");
            noise_events.push(BackendEvent::ChatDelta {
                host_id: "devpc".into(),
                thread_id: noise_tid_for_delta.clone(),
                patch: Some(patch),
                message: None,
            });
        }
        canban_ui::handle_backend_events(ui, noise_events);
    })?;
    ms.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10d_final))
    })?;
    let mob_10d_completed = {
        let tid = q_t10d.clone();
        let needle = p10d_final.clone();
        ms.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages.iter().any(|msg| {
                        msg.status == ChatMessageStatus::Completed
                            && msg_text(msg).contains(&needle)
                    })
                })
            })
        })?
    };
    ensure!(
        ms.rpc_count("chat.messages.list") > mob_lists_before_10d
            && mob_10d_completed
            && !ms.mounted.text("Writing…"),
        "Test 10d RC5 VIOLATION: Mobile delta_log 256-entry rollover did not trigger reload & clear Writing… (lists={}->{}, completed={mob_10d_completed}, writing={})",
        mob_lists_before_10d,
        ms.rpc_count("chat.messages.list"),
        ms.mounted.text("Writing…"),
    );
    world.hit("stuck_writing.delta_log_rollover_recovered");

    // -------------------------------------------------------------------------
    // Test 10e — RC6d & RC6e: `settled_turns` concurrent `N+1` vs schedule trigger
    // + Desktop split-pane Right pane recovery.
    // -------------------------------------------------------------------------
    // 10e-1: Concurrent mid-turn `N+1` message must not expose stale `active_acp_state` after settlement.
    let (raw_t10e, q_t10e) = create_devpc_thread(world, &format!("Phase 10e RC6d Thread {seed}"))?;
    s.sync_world_snapshot(world)?;
    {
        let tid_d = q_t10e.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10e.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-T1-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-T1-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 1_500,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10e T1 prompt {seed}"));
        chats_state::send_message(ui);
    })?;
    let p10e_t1_part1 = format!("P10e-T1-Part1-{seed}-");
    let p10e_t1_final = format!("P10e-T1-Final-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_t1_part1) && sess.mounted.text("Writing…"))
    })?;
    let msg1_seq_10e = {
        let tid = q_t10e.clone();
        let needle = p10e_t1_part1.clone();
        s.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid).and_then(|st| {
                    st.messages
                        .iter()
                        .find(|msg| {
                            msg.status == ChatMessageStatus::Streaming
                                && msg_text(msg).contains(&needle)
                        })
                        .map(|msg| msg.sequence)
                })
            })
        })?
        .context("Test 10e-1: streaming msg1 missing on Desktop")?
    };

    // Append concurrent `N+1` message while Turn 1 is still Streaming, then sync Desktop snapshot
    // so Desktop holds stale `active_acp_state == Some(Running)` AND `last_sequence == N + 1`!
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10e,
            "client_request_key": format!("p10e-mid-n1-{seed}"),
            "text": format!("P10e-MidTurn-N+1-{seed}"),
            "trigger_turn": false,
        }),
        Some(devpc_proj),
    )?;
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10e.clone();
        sess.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .is_some_and(|st| st.highwater_sequence > msg1_seq_10e)
            })
        })
    })?;
    s.sync_world_snapshot(world)?;
    let snap_has_active_10e1 = {
        let tid = q_t10e.clone();
        s.read(move |ui| {
            ui.snapshot.with_untracked(|snap| {
                snap.chat_threads
                    .iter()
                    .find(|t| t.id == tid)
                    .is_some_and(|t| t.active_acp_state.is_some())
            })
        })?
    };
    ensure!(
        snap_has_active_10e1,
        "Test 10e-1: expected stale snapshot active_acp_state.is_some() before delivering Turn 1 completion delta"
    );

    // Let Turn 1 complete on `devpc`, then deliver ONLY `ChatDelta` (`include_host_events = false`)
    // so `s.ui.snapshot` retains stale `active_acp_state == Some(Running)` with `last_sequence == N + 1`!
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10e, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.sequence == msg1_seq_10e
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10e_t1_final)
        }))
    })?;
    s.pump_until(world, 8_000, false, |sess, _| {
        Ok(sess.mounted.text(&p10e_t1_final))
    })?;
    let (settled_seq_10e, reactive_10e_stale) = {
        let tid = q_t10e.clone();
        s.read(move |ui| {
            let seq = ui
                .chats
                .settled_turns
                .with_untracked(|m| m.get(&tid).map_or(0, |mk| mk.sequence));
            (seq, chats_state::thread_is_streaming_reactive(ui, &tid))
        })?
    };
    ensure!(
        settled_seq_10e > msg1_seq_10e && !reactive_10e_stale && !s.mounted.text("Writing…"),
        "Test 10e-1 RC6d VIOLATION: concurrent N+1 exposed stale active_acp_state (settled_seq={settled_seq_10e}, expected>={}, reactive={reactive_10e_stale}, writing={})",
        msg1_seq_10e + 1,
        s.mounted.text("Writing…"),
    );

    // 10e-2: Post-settlement `schedule:` / `System` turn trigger at `seq = N + 1` MUST NOT be
    // falsely suppressed (`thread_is_streaming_reactive == true` while Turn 2 runs, then `false`).
    let sched_created = world.client_call(
        "bot.schedule.create",
        json!({
            "host_id": "devpc",
            "bot_id": MAIN_BOT_ID,
            "name": format!("Phase 10e Schedule {seed}"),
            "cron": "0 10 * * *",
            "prompt": format!("Phase 10e scheduled check {seed}"),
            "enabled": true,
        }),
        None,
    )?;
    let sched_id_raw = strip_host(
        sched_created["schedule"]["id"]
            .as_str()
            .context("Test 10e-2: bot.schedule.create missing schedule.id")?,
    )
    .to_owned();
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10e-SchedT1-{seed}") }
            })],
            inter_chunk_delay_ms: 80,
            ..SimAcpScriptedTurn::default()
        });
    }
    let trig1 = world.client_call(
        "bot.schedule.trigger",
        json!({ "host_id": "devpc", "id": sched_id_raw }),
        None,
    )?;
    let sched_tid_raw = strip_host(
        trig1["thread_id"]
            .as_str()
            .context("Test 10e-2: bot.schedule.trigger missing thread_id")?,
    )
    .to_owned();
    let p10e_sched_t1 = format!("P10e-SchedT1-{seed}");
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": sched_tid_raw, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10e_sched_t1)
        }))
    })?;
    world.heal_and_quiesce(8_000)?;
    let q_sched_tid = {
        let snap = world.client_merged_snapshot()?;
        snap.chat_threads
            .iter()
            .find(|t| strip_host(&t.id) == sched_tid_raw && snap.host_of(&t.id) == "devpc")
            .map(|t| t.id.clone())
            .unwrap_or_else(|| format!("host::devpc::{sched_tid_raw}"))
    };
    s.sync_world_snapshot(world)?;
    {
        let tid = q_sched_tid.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t1))
    })?;

    // Run Turn 1b while `q_sched_tid` is open on Desktop so `settled_turns[q_sched_tid]` is
    // populated on Turn 1b's completion before Turn 2's `schedule:` trigger arrives!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT1b-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT1b-Done-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 400,
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "bot.schedule.trigger",
        json!({ "host_id": "devpc", "id": sched_id_raw }),
        None,
    )?;
    let p10e_sched_t1b_p1 = format!("P10e-SchedT1b-Part1-{seed}-");
    let p10e_sched_t1b_done = format!("P10e-SchedT1b-Done-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t1b_p1))
    })?;
    s.sync_world_snapshot(world)?;
    s.pump_until(world, 10_000, false, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t1b_done))
    })?;
    let settled_t1b_seq = {
        let tid = q_sched_tid.clone();
        s.read(move |ui| {
            ui.chats
                .settled_turns
                .with_untracked(|m| m.get(&tid).map(|mk| mk.sequence))
        })?
    };
    let settled_t1b_seq = settled_t1b_seq.context(
        "Test 10e-2: expected settled_turns[q_sched_tid] to be populated after Turn 1b completion",
    )?;
    world.wait_until(10_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(!snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == sched_tid_raw && sess.state.is_active()))
    })?;

    // Trigger Turn 2 via `bot.schedule.trigger` (appends `schedule:` `System` message at `N+1`!).
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT2-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-SchedT2-Done-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 800,
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "bot.schedule.trigger",
        json!({ "host_id": "devpc", "id": sched_id_raw }),
        None,
    )?;
    // Wait until `devpc` has started Turn 2 (`active_acp_state.is_some()` and `last_sequence > settled_t1b_seq`),
    // then drop Turn 2's assistant `Streaming` ChatDelta so `msg_streaming == false` on Desktop!
    // This guarantees `thread_is_streaming_reactive` exercises `settled_turns` /
    // `snapshot_active_suppressed_by_settled` without short-circuiting on `msg_streaming == true`.
    world.wait_until(8_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(snap.chat_threads.iter().any(|t| {
            t.id == sched_tid_raw
                && t.active_acp_state.is_some()
                && t.last_sequence > settled_t1b_seq
        }))
    })?;
    world.wait_until(8_000, |w| {
        let snap = w.client_merged_snapshot()?;
        Ok(snap.chat_threads.iter().any(|t| {
            t.id == q_sched_tid && t.active_acp_state.is_some() && t.last_sequence > settled_t1b_seq
        }))
    })?;
    s.drop_backend_events();
    s.sync_world_snapshot(world)?;
    let (msg_streaming_before_delta_t2, reactive_during_sched_t2) = {
        let tid = q_sched_tid.clone();
        s.read(move |ui| {
            let msg_streaming = ui.chats.threads.with_untracked(|m| {
                m.get(&tid).is_some_and(|st| {
                    st.messages
                        .iter()
                        .any(|msg| msg.status == ChatMessageStatus::Streaming)
                })
            });
            (
                msg_streaming,
                chats_state::thread_is_streaming_reactive(ui, &tid),
            )
        })?
    };
    ensure!(
        !msg_streaming_before_delta_t2 && reactive_during_sched_t2,
        "Test 10e-2 RC6d VIOLATION: post-settlement schedule: trigger check failed (msg_streaming={msg_streaming_before_delta_t2} expected false, reactive={reactive_during_sched_t2} expected true)"
    );
    let p10e_sched_t2_done = format!("P10e-SchedT2-Done-{seed}");
    s.act(|ui| {
        ui.chats.epoch.update(|e| *e = e.wrapping_add(1));
    })?;
    s.pump_until(world, 12_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_sched_t2_done))
    })?;
    world.wait_until(10_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(!snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == sched_tid_raw && sess.state.is_active()))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    s.step_world(world, true)?;
    let reactive_after_sched_t2 = {
        let tid = q_sched_tid.clone();
        s.read(move |ui| chats_state::thread_is_streaming_reactive(ui, &tid))?
    };
    ensure!(
        !reactive_after_sched_t2 && !s.mounted.text("Writing…"),
        "Test 10e-2 RC6d VIOLATION: schedule Turn 2 did not settle cleanly (reactive={reactive_after_sched_t2}, writing={})",
        s.mounted.text("Writing…"),
    );

    // 10e-3: Desktop split-pane (`other_visible_pane()`) Right pane recovery from missed `FullMessage`.
    let right_title = format!("Phase 10e Right Pane {seed}");
    let (raw_t10e_right, q_t10e_right) = create_devpc_thread(world, &right_title)?;
    s.sync_world_snapshot(world)?;
    // Keep Left pane on `q_t10a`, open Right split pane, and open `q_t10e_right` in the Right pane!
    {
        let left_tid = q_t10a.clone();
        s.act(move |ui| {
            chats_state::open_thread(ui, left_tid);
            canban_ui::commands::execute(ui, "open-other-pane");
        })?;
    }
    s.pump()?;
    // Click `right_title` in the mounted sidebar — since Right pane is `focused_pane()`, this opens
    // `q_t10e_right` in the Right pane while Left pane stays on `q_t10a`!
    s.press_enabled_button(&right_title)?;
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10e_right.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    let left_selected_after_split = s.read(|ui| ui.chats.selected_thread.get_untracked())?;
    ensure!(
        left_selected_after_split == q_t10a,
        "Test 10e-3: expected Left pane to remain on {q_t10a}, got {left_selected_after_split}"
    );

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-Right-Part1-{seed}-") }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("P10e-Right-Final-{seed}") }
                }),
            ],
            inter_chunk_delay_ms: 500,
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10e_right,
            "client_request_key": format!("p10e-right-send-{seed}"),
            "text": format!("Phase 10e Right pane prompt {seed}"),
            "trigger_turn": true,
        }),
        Some(devpc_proj),
    )?;
    let p10e_right_part1 = format!("P10e-Right-Part1-{seed}-");
    let p10e_right_final = format!("P10e-Right-Final-{seed}");
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.mounted.text(&p10e_right_part1) && sess.mounted.text("Writing…"))
    })?;
    world.wait_until(12_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10e_right, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10e_right_final)
        }))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.drop_backend_events();
    ensure!(
        s.mounted.text("Writing…"),
        "Test 10e-3: expected Right split pane to still show Writing… before resync"
    );
    s.sync_world_snapshot(world)?;
    s.act(|ui| {
        canban_ui::handle_backend_events(
            ui,
            vec![BackendEvent::Host {
                host_id: "devpc".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            }],
        );
    })?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10e_right_final))
    })?;
    ensure!(
        !s.mounted.text("Writing…"),
        "Test 10e-3 RC6e VIOLATION: Right split pane stayed stuck on Writing… after resync"
    );
    s.act(|ui| canban_ui::commands::execute(ui, "close-pane"))?;
    s.pump()?;
    world.hit("stuck_writing.settled_turns_and_split_pane_verified");

    // -------------------------------------------------------------------------
    // Test 10f — RC6a/6c: Server `cancel_acp_turn` with multiple `acp_sessions` rows
    // + clean `ActiveTurnGuard` termination on Desktop, Mobile, AND WebUI.
    // -------------------------------------------------------------------------
    let (raw_t10f, q_t10f) = create_devpc_thread(world, &format!("Phase 10f RC6a/6c {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    web_devpc.refresh_server_snapshot_world(world)?;
    {
        let tid_d = q_t10f.clone();
        s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
        let tid_m = q_t10f.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
        let tid_w = raw_t10f.clone();
        web_devpc.act(move |_, st| {
            st.pop();
            st.push_chat(tid_w);
        })?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let tid = q_t10f.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
        })
    })?;
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    web_devpc.pump_until(world, 8_000, true, |sess, _| {
        Ok(!sess.has_in_flight_or_pending())
    })?;

    // Turn 1 -> creates first `acp_sessions` row, then `chat.new_context` so Turn 2 creates a 2nd row!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10f-Turn1-{seed}") }
            })],
            ..SimAcpScriptedTurn::default()
        });
    }
    let _ = world.client_call(
        "chat.send",
        json!({
            "host_id": "devpc",
            "thread_id": raw_t10f,
            "client_request_key": format!("p10f-t1-{seed}"),
            "text": format!("Phase 10f Turn 1 {seed}"),
            "trigger_turn": true,
        }),
        Some(devpc_proj),
    )?;
    let p10f_t1 = format!("P10f-Turn1-{seed}");
    world.wait_until(10_000, |w| {
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 50 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Completed && msg_text(m).contains(&p10f_t1)))
    })?;
    let _ = world.client_call(
        "chat.new_context",
        json!({ "host_id": "devpc", "thread_id": raw_t10f }),
        Some(devpc_proj),
    )?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;

    // Turn 2: stays active on a permission request with non-empty text -> `"Writing…"` on all 3 UIs!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10f-Cancel-Part1-{seed}-") }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats
            .draft
            .set(format!("Phase 10f Turn 2 cancel {seed}"));
        chats_state::send_message(ui);
    })?;
    let p10f_cancel_p1 = format!("P10f-Cancel-Part1-{seed}-");
    let start_10f = world.now_ms();
    loop {
        if s.mounted.text(&p10f_cancel_p1)
            && ms.mounted.text(&p10f_cancel_p1)
            && web_devpc.mounted.text(&p10f_cancel_p1)
        {
            break;
        }
        ensure!(
            world.now_ms().saturating_sub(start_10f) < 12_000,
            "Test 10f: timed out waiting for Turn 2 streaming across Desktop/Mobile/WebUI"
        );
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
        web_devpc.step_world(world, true)?;
    }

    // Cancel via REAL mounted Desktop Stop button!
    s.press(composer_ui::STOP_TOOLTIP)?;
    s.pump_until(world, 10_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    world.wait_until(10_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        Ok(!snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == raw_t10f && sess.state.is_active()))
    })?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;
    let _ = web_devpc.refresh_server_snapshot_if_changed_world(world)?;
    for _ in 0..4 {
        s.step_world(world, true)?;
        ms.step_world(world, true)?;
        web_devpc.step_world(world, true)?;
    }

    // [B-ORACLE] Assert multiple `acp_sessions` rows exist (>= 2), ZERO `status == Streaming`
    // messages, and ZERO active `acp_sessions` rows!
    let srv_snap_10f = world.server("devpc").unwrap().snapshot()?;
    let total_sessions_10f = srv_snap_10f
        .acp_sessions
        .iter()
        .filter(|sess| sess.thread_id == raw_t10f)
        .count();
    let active_sessions_10f = srv_snap_10f
        .acp_sessions
        .iter()
        .filter(|sess| sess.thread_id == raw_t10f && sess.state.is_active())
        .count();
    ensure!(
        total_sessions_10f >= 2,
        "Test 10f: expected >= 2 acp_sessions rows for {raw_t10f} to exercise multi-row cancel cleanup, got {total_sessions_10f}"
    );
    // [B-ORACLE] Direct server DB read to verify zero lingering Streaming messages.
    let srv_msgs_10f: Vec<ChatMessage> = serde_json::from_value(
        world.server_call(
            "devpc",
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?["messages"]
            .clone(),
    )?;
    let streaming_msgs_10f = srv_msgs_10f
        .iter()
        .filter(|m| m.status == ChatMessageStatus::Streaming)
        .count();
    ensure!(
        active_sessions_10f == 0
            && streaming_msgs_10f == 0
            && !s.mounted.text("Writing…")
            && !ms.mounted.text("Writing…")
            && !web_devpc.mounted.text("Writing…"),
        "Test 10f RC6a/6c VIOLATION after cancel_acp_turn: active_sessions={active_sessions_10f}, streaming_msgs={streaming_msgs_10f}, desk_w={}, mob_w={}, web_w={}",
        s.mounted.text("Writing…"),
        ms.mounted.text("Writing…"),
        web_devpc.mounted.text("Writing…"),
    );

    // Turn 3: mid-stream EOF -> verify `ActiveTurnGuard` / failure path leaves ZERO Streaming
    // messages and ZERO active `acp_sessions` rows in SQLite AND clears `"Writing…"`!
    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("P10f-Eof-Part1-{seed}-") }
            })],
            inject_mid_stream_eof: true,
            ..SimAcpScriptedTurn::default()
        });
    }
    s.act(move |ui| {
        ui.chats.draft.set(format!("Phase 10f Turn 3 EOF {seed}"));
        chats_state::send_message(ui);
    })?;
    s.flush_queued_rpcs_to_world(world)?;
    world.wait_until(12_000, |w| {
        let snap = w.server("devpc").unwrap().snapshot()?;
        let list = w.server("devpc").unwrap().call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let saw_eof_msg = msgs
            .iter()
            .any(|m| msg_text(m).contains(&format!("P10f-Eof-Part1-{seed}-")));
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let any_active = snap
            .acp_sessions
            .iter()
            .any(|sess| sess.thread_id == raw_t10f && sess.state.is_active());
        Ok(saw_eof_msg && !any_streaming && !any_active)
    })?;
    world.heal_and_quiesce(8_000)?;
    s.sync_world_snapshot(world)?;
    for _ in 0..4 {
        s.step_world(world, true)?;
    }
    ensure!(
        !s.mounted.text("Writing…"),
        "Test 10f RC6c VIOLATION: Desktop stuck on Writing… after mid-stream EOF termination"
    );

    // -------------------------------------------------------------------------
    // Test 10g — Mounted UI live `chat.send("continue")` (after Turn 3 EOF) ->
    // mid-stream `chat.steer` -> agent reply -> switch to another thread and
    // switch back: rendered order BEFORE switch == rendered order AFTER switch
    // == strict causal order `[continue < steer < post_steer_reply]`!
    // -------------------------------------------------------------------------
    let (_raw_t10g_other, q_t10g_other) =
        create_devpc_thread(world, &format!("Phase 10g Switch Target {seed}"))?;
    s.sync_world_snapshot(world)?;

    let p10g_send_text = format!("continue after EOF {seed}");
    let p10g_steer_text = format!("Steer UI order check {seed}");
    let p10g_part1 = format!("P10g-Continue-Part1-{seed}-");
    let p10g_steered = format!("P10g-Steered-Reply-{seed}");

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": p10g_part1 }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-unsteered-tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_200,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": p10g_steered }
            })],
            ..SimAcpScriptedTurn::default()
        });
    }

    {
        let txt = p10g_send_text.clone();
        s.act(move |ui| {
            ui.chats.draft.set(txt);
            chats_state::send_message(ui);
        })?;
    }
    s.pump_until(world, 12_000, true, |sess, w| {
        let phase_ok = w
            .server("devpc")
            .and_then(|srv| srv.live_acp_session_phase(&raw_t10f))
            .is_some_and(|p| p.can_native_steer());
        Ok(phase_ok && sess.mounted.text(&p10g_part1))
    })?;

    // Send live mid-stream `chat.steer` through the real mounted Desktop UI presenter!
    {
        let tid = q_t10f.clone();
        let steer_txt = p10g_steer_text.clone();
        s.act(move |ui| {
            chats_state::send_payload(ui, tid, steer_txt, Vec::new(), "chat.steer", false);
        })?;
    }
    s.pump_until(world, 12_000, true, |sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let completed_steered = msgs.iter().any(|m| {
            m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10g_steered)
        });
        Ok(!any_streaming
            && completed_steered
            && sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10g_steered))
    })?;
    for _ in 0..3 {
        s.step_world(world, true)?;
    }

    type RenderedMsgRow = (String, u64, ChatSenderKind, ChatMessageStatus, String);
    let read_rendered_order =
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

    let rendered_before_switch = read_rendered_order(s, &q_t10f)?;

    // Switch to another thread and switch back (reloading authoritative DB order from server)!
    {
        let other = q_t10g_other.clone();
        s.act(move |ui| chats_state::open_thread(ui, other))?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        let other = q_t10g_other.clone();
        sess.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&other).is_some_and(|st| st.initialized))
        })
    })?;
    {
        let tid = q_t10f.clone();
        s.act(move |ui| {
            chats_state::open_thread(ui, tid.clone());
            chats_state::load_thread_messages(ui, tid, false);
        })?;
    }
    s.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    for _ in 0..3 {
        s.step_world(world, true)?;
    }

    let rendered_after_switch = read_rendered_order(s, &q_t10f)?;

    let find_indices = |list: &[RenderedMsgRow], label: &str| -> Result<(usize, usize, usize)> {
        let send_idx = list
            .iter()
            .position(|(_, _, kind, _, txt)| {
                *kind == ChatSenderKind::User && txt.contains(&p10g_send_text)
            })
            .with_context(|| {
                format!("Test 10g ({label}): send message missing from rendered list: {list:?}")
            })?;
        let steer_idx = list
            .iter()
            .position(|(_, _, kind, _, txt)| {
                *kind == ChatSenderKind::User && txt.contains(&p10g_steer_text)
            })
            .with_context(|| {
                format!("Test 10g ({label}): steer message missing from rendered list: {list:?}")
            })?;
        let reply_idx = list
            .iter()
            .position(|(_, _, kind, status, txt)| {
                *kind != ChatSenderKind::User
                    && *status == ChatMessageStatus::Completed
                    && txt.contains(&p10g_steered)
            })
            .with_context(|| {
                format!("Test 10g ({label}): steered reply missing from rendered list: {list:?}")
            })?;
        Ok((send_idx, steer_idx, reply_idx))
    };

    let (before_send, before_steer, before_reply) =
        find_indices(&rendered_before_switch, "before_switch")?;
    let (after_send, after_steer, after_reply) =
        find_indices(&rendered_after_switch, "after_switch")?;

    ensure!(
        before_send < before_steer && before_steer < before_reply,
        "Test 10g MOUNTED UI CAUSAL ORDER VIOLATION (BEFORE switch): send_idx={before_send}, steer_idx={before_steer}, reply_idx={before_reply} | rendered={rendered_before_switch:?}"
    );
    ensure!(
        after_send < after_steer && after_steer < after_reply,
        "Test 10g MOUNTED UI CAUSAL ORDER VIOLATION (AFTER switch-away & switch-back): send_idx={after_send}, steer_idx={after_steer}, reply_idx={after_reply} | rendered={rendered_after_switch:?}"
    );
    let ids_before: Vec<&str> = rendered_before_switch
        .iter()
        .map(|(id, ..)| unqualified_entity_id(id))
        .collect();
    let ids_after: Vec<&str> = rendered_after_switch
        .iter()
        .map(|(id, ..)| unqualified_entity_id(id))
        .collect();
    ensure!(
        ids_before == ids_after,
        "Test 10g MOUNTED UI THREAD-SWITCH ORDER FLIP: rendered order changed after switching threads!\n  before={rendered_before_switch:?}\n  after={rendered_after_switch:?}"
    );
    world.hit("multihost_ui.steer_switch_thread_causal_order_verified");

    // -------------------------------------------------------------------------
    // Test 10h — Background unread count after mid-stream `chat.steer` + immediate
    // switch-away BEFORE the steered reply completes: because `chat.steer` advances
    // `last_read_sequence` to `steer_user.sequence`, the completed steered reply
    // MUST land at `sequence > steer_user.sequence` and increment `unread_count >= 1`!
    // -------------------------------------------------------------------------
    let p10h_send_text = format!("P10h background send {seed}");
    let p10h_steer_text = format!("P10h background steer {seed}");
    let p10h_pre = format!("P10h-Bg-Pre-{seed}-");
    let p10h_steered_final = format!("P10h-Bg-Steered-Final-{seed}");

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": p10h_pre }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-bg-tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_200,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": p10h_steered_final }
            })],
            pre_first_chunk_delay_ms: 600,
            ..SimAcpScriptedTurn::default()
        });
    }
    {
        let txt = p10h_send_text.clone();
        s.act(move |ui| {
            ui.chats.draft.set(txt);
            chats_state::send_message(ui);
        })?;
    }
    s.pump_until(world, 12_000, true, |sess, w| {
        let phase_ok = w
            .server("devpc")
            .and_then(|srv| srv.live_acp_session_phase(&raw_t10f))
            .is_some_and(|p| p.can_native_steer());
        Ok(phase_ok && sess.mounted.text(&p10h_pre))
    })?;
    {
        let tid = q_t10f.clone();
        let steer_txt = p10h_steer_text.clone();
        s.act(move |ui| {
            chats_state::send_payload(ui, tid, steer_txt, Vec::new(), "chat.steer", false);
        })?;
    }
    // Wait until the steer user message is persisted on devpc (while steered reply is still
    // in its 600ms pre-first-chunk delay), then immediately switch away to `q_t10g_other`!
    s.pump_until(world, 8_000, true, |_sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs.iter().any(|m| {
            m.sender_kind == ChatSenderKind::User && msg_text(m).contains(&p10h_steer_text)
        }))
    })?;
    {
        let other = q_t10g_other.clone();
        s.act(move |ui| chats_state::open_thread(ui, other))?;
    }
    // Wait for the background thread's steered reply to complete while Desktop is viewing `other`.
    s.pump_until(world, 12_000, true, |_sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10f, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let has_final = msgs.iter().any(|m| {
            m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10h_steered_final)
        });
        Ok(!any_streaming && has_final)
    })?;
    let bg_thread_after_steer = world
        .server("devpc")
        .unwrap()
        .snapshot()?
        .chat_threads
        .into_iter()
        .find(|t| t.id == raw_t10f)
        .context("Test 10h background thread missing from devpc snapshot")?;
    ensure!(
        bg_thread_after_steer.unread_count >= 1,
        "Test 10h BACKGROUND UNREAD VIOLATION: switching away before steered reply completed left unread_count={} (expected >= 1; likely inverted <= steer.sequence!)",
        bg_thread_after_steer.unread_count
    );
    world.hit("multihost_ui.steer_background_unread_count_verified");

    // -------------------------------------------------------------------------
    // Test 10i — Native Mobile UI (`crates/ui/src/mobile/chats.rs`) live
    // `chat.send` -> mid-stream Queue + `"Steer now"` (`chat.steer`) -> reply ->
    // switch to another thread and switch back: rendered DOM order BEFORE ==
    // AFTER == strict causal `[send < steer < post_steer_reply]`!
    // -------------------------------------------------------------------------
    let (raw_t10i, q_t10i) = create_devpc_thread(world, &format!("Phase 10i Mobile Steer {seed}"))?;
    ms.sync_world_snapshot(world)?;
    {
        let tid_m = q_t10i.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;

    let p10i_send_text = format!("P10i mobile send {seed}");
    let p10i_steer_text = format!("P10i mobile steer {seed}");
    let p10i_pre = format!("P10i-Mob-Pre-{seed}-");
    let p10i_steered = format!("P10i-Mob-Steered-{seed}");

    clear_devpc_acp(world);
    if let Some(acp) = world.acp("devpc") {
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": p10i_pre }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-mob-steer-tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_500,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": p10i_steered }
            })],
            ..SimAcpScriptedTurn::default()
        });
    }

    ms.type_composer(&p10i_send_text)?;
    ms.press("Send")?;
    ms.pump_until(world, 12_000, true, |sess, w| {
        let phase_ok = w
            .server("devpc")
            .and_then(|srv| srv.live_acp_session_phase(&raw_t10i))
            .is_some_and(|p| p.can_native_steer());
        Ok(phase_ok && sess.mounted.text(&p10i_pre))
    })?;
    ms.type_composer(&p10i_steer_text)?;
    ms.press("Queue")?;
    ms.pump_until(world, 5_000, true, |sess, _| {
        Ok(sess.mounted.node("Steer now").is_some())
    })?;
    ms.press("Steer now")?;
    ms.pump_until(world, 12_000, true, |sess, w| {
        let srv = w.server("devpc").unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_t10i, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        let any_streaming = msgs
            .iter()
            .any(|m| m.status == ChatMessageStatus::Streaming);
        let completed_steered = msgs.iter().any(|m| {
            m.sender_kind != ChatSenderKind::User
                && m.status == ChatMessageStatus::Completed
                && msg_text(m).contains(&p10i_steered)
        });
        Ok(!any_streaming
            && completed_steered
            && sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10i_steered))
    })?;
    for _ in 0..3 {
        ms.step_world(world, true)?;
    }

    let mob_dom_before = ms.mounted.all_visible_texts();
    // Switch Mobile UI away to `q_t10g_other` and switch back to `q_t10i` (reloading from DB).
    {
        let other = q_t10g_other.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(other);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
    })?;
    {
        let tid_m = q_t10i.clone();
        ms.act(move |_, st| {
            st.pop();
            st.push_chat(tid_m);
        })?;
    }
    ms.pump_until(world, 8_000, true, |sess, _| {
        Ok(sess.in_flight.is_empty()
            && sess.driver.lock().requests.is_empty()
            && sess.mounted.text(&p10i_steered))
    })?;
    for _ in 0..3 {
        ms.step_world(world, true)?;
    }
    let mob_dom_after = ms.mounted.all_visible_texts();

    let find_dom_order = |texts: &[String], label: &str| -> Result<(usize, usize, usize)> {
        // Use `rposition` so we match the active chat transcript messages (mounted after the
        // thread-list sidebar, whose row preview also displays the latest reply text).
        let send_i = texts
            .iter()
            .rposition(|t| t.contains(&p10i_send_text))
            .with_context(|| {
                format!("Test 10i ({label}): send text missing from Mobile DOM: {texts:?}")
            })?;
        let steer_i = texts
            .iter()
            .rposition(|t| t.contains(&p10i_steer_text))
            .with_context(|| {
                format!("Test 10i ({label}): steer text missing from Mobile DOM: {texts:?}")
            })?;
        let reply_i = texts
            .iter()
            .rposition(|t| t.contains(&p10i_steered))
            .with_context(|| {
                format!("Test 10i ({label}): steered reply missing from Mobile DOM: {texts:?}")
            })?;
        Ok((send_i, steer_i, reply_i))
    };
    let (mb_send, mb_steer, mb_reply) = find_dom_order(&mob_dom_before, "before_switch")?;
    let (ma_send, ma_steer, ma_reply) = find_dom_order(&mob_dom_after, "after_switch")?;
    ensure!(
        mb_send < mb_steer && mb_steer < mb_reply,
        "Test 10i MOBILE UI CAUSAL ORDER VIOLATION (BEFORE switch): send={mb_send}, steer={mb_steer}, reply={mb_reply} | dom={mob_dom_before:?}"
    );
    ensure!(
        ma_send < ma_steer && ma_steer < ma_reply,
        "Test 10i MOBILE UI CAUSAL ORDER VIOLATION (AFTER switch-away & switch-back): send={ma_send}, steer={ma_steer}, reply={ma_reply} | dom={mob_dom_after:?}"
    );
    world.hit("multihost_ui.mobile_steer_switch_thread_causal_order_verified");

    // Let any trailing `chat.mark_read` from `s.step_world` propagate to `mobile-client` before
    // final universal invariants run.
    world.heal_and_quiesce(8_000)?;
    Ok(())
}
