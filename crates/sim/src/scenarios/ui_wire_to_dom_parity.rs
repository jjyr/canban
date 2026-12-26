//! Dedicated DST scenario (`ui_wire_to_dom_parity`) for Phase 11:
//! Bug #3 pending placeholder chronological merge order, all-4-ACP-backend (`Agy`, `Codex`,
//! `Claude`, `Pi`) Wire -> DB -> Desktop/Mobile rendered DOM exact content & order parity,
//! and BUG-P5 failed-tool error+output rendering parity.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_types::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, unqualified_entity_id,
};
use canban_ui::chats::state as chats_state;
use nsh_core::{EventKind, EventPayload};
use serde_json::json;

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    oracle_bots::check_bots_invariants,
    scenarios::{
        finalize_digest,
        ui_harness::{
            DesktopSimSession, MobileSimSession, assert_rendered_dom_causal_order,
            bootstrap_devpc_mounted_ui, msg_text,
        },
    },
    world::{PRIMARY_CLIENT, SimWorld, SimWorldConfig, run_with_world},
};

/// Dedicated DST scenario for Phase 11: Bug #3 Pending Placeholder Chronological Merge Order +
/// All-4-ACP-Backend (`Agy`, `Codex`, `Claude`, `Pi`) Wire->DB->Desktop/Mobile Rendered DOM
/// Exact Content & Order Parity + BUG-P5 Failed-Tool Error+Output Rendering Parity.
pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "ui_wire_to_dom_parity");
    cfg.remote_hosts = vec!["devpc".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let mut ui = bootstrap_devpc_mounted_ui(world, seed)?;

        run_phase_11_wire_to_dom_parity_and_placeholder_order(
            world,
            &mut ui.desktop,
            &mut ui.mobile,
            &ui.devpc_proj,
            seed,
        )?;

        oracle.check_final_invariants(world)?;
        check_bots_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

/// Phase 11 — Deterministic Bug #3 Pending Placeholder Chronological Merge Order +
/// All-4-ACP-Backend (`Agy`, `Codex`, `Claude`, `Pi`) Wire-to-DB-to-Rendered-UI-DOM Parity +
/// BUG-P5 Failed-Tool Error+Output Rendering Parity.
fn run_phase_11_wire_to_dom_parity_and_placeholder_order(
    world: &mut SimWorld,
    s: &mut DesktopSimSession,
    ms: &mut MobileSimSession,
    devpc_proj: &str,
    seed: u64,
) -> Result<()> {
    let mut phase11_failures: Vec<String> = Vec::new();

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
            .with_context(|| format!("Phase 11: chat.thread.create({title}) missing thread.id"))?
            .to_owned();
        let raw_tid = unqualified_entity_id(&tid).to_owned();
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

    let create_devpc_bot_thread =
        |w: &mut SimWorld, name: &str, profile_id: &str| -> Result<(String, String)> {
            let bot = w.client_call(
                "bot.create",
                json!({
                    "host_id": "devpc",
                    "name": name,
                    "profile_id": profile_id,
                }),
                None,
            )?;
            let bot_id = bot["bot"]["id"]
                .as_str()
                .with_context(|| format!("Phase 11: bot.create({profile_id}) missing bot.id"))?;
            let raw_tid = format!("thread:bot:{}", unqualified_entity_id(bot_id));
            w.heal_and_quiesce(10_000)?;
            let qualified_tid = w
                .client_merged_snapshot()?
                .chat_threads
                .iter()
                .find(|t| unqualified_entity_id(&t.id) == raw_tid)
                .map(|t| t.id.clone())
                .unwrap_or_else(|| format!("host::devpc::{raw_tid}"));
            Ok((raw_tid, qualified_tid))
        };

    let (_raw_switch_other, q_switch_other) =
        create_devpc_thread(world, &format!("Phase 11 Switch Target {seed}"))?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;

    // =========================================================================
    // Test 11b — All-4-ACP-Backend (`Agy`, `Codex`, `Claude`, `Pi`) Wire -> DB
    //            -> Desktop & Mobile Rendered DOM Exact Content & Order Parity
    //            (Runs before Bug #3 checks so all 4 backends always execute.)
    // =========================================================================
    for (backend_label, profile_id, uses_native_steer) in [
        ("agy", "agy", true),
        ("codex", "codex", true),
        // `canban_runtimes::AcpBackendKind` currently has `Agy`/`Codex`/`Pi`; Claude Code
        // (`claude-agent-acp`) wire frames (`_meta.claudeCode`) run over an ACP v1 session
        // just like `acp_subagent_protocols.rs`.
        ("claude", "agy", true),
        ("pi", "pi", false),
    ] {
        let backend_id = backend_label;
        let (raw_tid, q_tid) = create_devpc_bot_thread(
            world,
            &format!("Phase 11 Parity {backend_id} {seed}"),
            profile_id,
        )?;
        s.sync_world_snapshot(world)?;
        ms.sync_world_snapshot(world)?;
        {
            let tid_d = q_tid.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid_d))?;
            let tid_m = q_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tid_m);
            })?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            let tid = q_tid.clone();
            let init = sess.read(move |ui| {
                ui.chats
                    .threads
                    .with_untracked(|m| m.get(&tid).is_some_and(|st| st.initialized))
            })?;
            Ok(init && sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        let warm_send = format!("P11-{backend_id}-WarmSend-{seed}");
        let warm_thought = format!("P11-{backend_id}-WarmThought-{seed}");
        let warm_tool_id = format!("p11-tc-{backend_id}-{seed}");
        let warm_tool_title = format!("P11-{backend_id}-Tool-{seed}");
        let warm_tool_out = if backend_id == "pi" {
            format!("P11-Pi-Content-{seed}")
        } else {
            format!("P11-{backend_id}-ToolOut-{seed}")
        };
        let warm_reply_a = format!("P11-{backend_id}-WarmReplyA-{seed}-");
        let warm_reply_b = format!("P11-{backend_id}-WarmReplyB-{seed}");
        let warm_reply_full = format!("{warm_reply_a}{warm_reply_b}");

        let steer_send = format!("P11-{backend_id}-SteerSend-{seed}");
        let pre_steer = format!("P11-{backend_id}-PreSteer-{seed}-");
        let never_tail = format!("never-p11-{backend_id}-tail-{seed}");
        let codex_post_steer_cont = format!("P11-codex-PostSteerCont-{seed}");
        let steer_txt = format!("P11-{backend_id}-SteerMid-{seed}");
        let steered_a = format!("P11-{backend_id}-SteeredA-{seed}-");
        let steered_b = format!("P11-{backend_id}-SteeredB-{seed}");
        let expected_steered_reply = if backend_id == "codex" {
            format!("[steered: {steer_txt}]{codex_post_steer_cont}")
        } else {
            format!("{steered_a}{steered_b}")
        };

        clear_devpc_acp(world);
        {
            let acp = world.acp("devpc").context("Phase 11b: devpc acp missing")?;
            let tool_update = if backend_id == "pi" {
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "completed",
                    "content": [{
                        "type": "content",
                        "content": { "type": "text", "text": warm_tool_out }
                    }]
                })
            } else {
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "completed",
                    "rawOutput": { "ok": true, "detail": warm_tool_out }
                })
            };
            let tool_call_frame = if backend_id == "claude" {
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "in_progress",
                    "rawInput": { "backend": backend_id },
                    "_meta": {
                        "claudeCode": {
                            "toolName": "Read"
                        }
                    }
                })
            } else {
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": warm_tool_id,
                    "title": warm_tool_title,
                    "status": "in_progress",
                    "rawInput": { "backend": backend_id }
                })
            };
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": warm_thought }
                    }),
                    tool_call_frame,
                    tool_update,
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": warm_reply_a }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": warm_reply_b }
                    }),
                ],
                inter_chunk_delay_ms: 25,
                ..SimAcpScriptedTurn::default()
            });
            let second_chunk_text = if backend_id == "codex" {
                codex_post_steer_cont.clone()
            } else {
                never_tail.clone()
            };
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": pre_steer }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": second_chunk_text }
                    }),
                ],
                inter_chunk_delay_ms: 4_000,
                ..SimAcpScriptedTurn::default()
            });
            if backend_id != "codex" {
                acp.enqueue_turn(SimAcpScriptedTurn {
                    updates: vec![
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": steered_a }
                        }),
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": steered_b }
                        }),
                    ],
                    inter_chunk_delay_ms: 25,
                    ..SimAcpScriptedTurn::default()
                });
            }
        }

        // Turn 1: Warm multi-part turn driven from Desktop UI.
        {
            let txt = warm_send.clone();
            s.act(move |ui| {
                ui.chats.draft.set(txt);
                chats_state::send_message(ui);
            })?;
        }
        s.pump_until(world, 15_000, true, |sess, w| {
            let list = w.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&warm_reply_full)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&warm_reply_full))
        })?;

        // Turn 2: Start slow turn, wait until pre_steer is rendered in Desktop DOM, then steer!
        {
            let txt = steer_send.clone();
            s.act(move |ui| {
                ui.chats.draft.set(txt);
                chats_state::send_message(ui);
            })?;
        }
        s.pump_until(world, 15_000, true, |sess, w| {
            let phase_ok = if uses_native_steer {
                w.server("devpc")
                    .and_then(|srv| srv.live_acp_session_phase(&raw_tid))
                    .is_some_and(|p| p.can_native_steer())
            } else {
                true
            };
            Ok(phase_ok && sess.mounted.text(&pre_steer))
        })?;
        {
            let tid = q_tid.clone();
            let txt = steer_txt.clone();
            s.act(move |ui| {
                chats_state::send_payload(ui, tid, txt, Vec::new(), "chat.steer", false);
            })?;
        }
        s.pump_until(world, 15_000, true, |sess, w| {
            let list = w.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let done = msgs.iter().any(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&expected_steered_reply)
            });
            Ok(!any_streaming
                && done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        for _ in 0..3 {
            s.step_world(world, true)?;
        }

        // Sync Mobile UI so it receives all live ChatDeltas/snapshots for this thread as well.
        ms.sync_world_snapshot(world)?;
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        for _ in 0..3 {
            ms.step_world(world, true)?;
        }

        let db_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_tid, "limit": 100 }),
            )?["messages"]
                .clone(),
        )?;
        let db_ids: Vec<&str> = db_msgs.iter().map(|m| m.id.as_str()).collect();

        let desk_dom_before = s.mounted.all_visible_texts();
        let mob_dom_before = ms.mounted.all_visible_texts();
        let desk_ids_before: Vec<String> = {
            let tid = q_tid.clone();
            s.read(move |ui| {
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

        // Switch BOTH Desktop and Mobile away to `q_switch_other` and back to `q_tid`.
        {
            let other_d = q_switch_other.clone();
            s.act(move |ui| chats_state::open_thread(ui, other_d))?;
            let other_m = q_switch_other.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(other_m);
            })?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        {
            let tid_d = q_tid.clone();
            s.act(move |ui| {
                chats_state::open_thread(ui, tid_d.clone());
                chats_state::load_thread_messages(ui, tid_d, false);
            })?;
            let tid_m = q_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tid_m);
            })?;
        }
        s.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&expected_steered_reply))
        })?;
        for _ in 0..3 {
            s.step_world(world, true)?;
            ms.step_world(world, true)?;
        }

        let desk_dom_after = s.mounted.all_visible_texts();
        let mob_dom_after = ms.mounted.all_visible_texts();
        let desk_ids_after: Vec<String> = {
            let tid = q_tid.clone();
            s.read(move |ui| {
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
        let mob_ids_after: Vec<String> = {
            let tid = q_tid.clone();
            ms.read(move |ui, _| {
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

        let ordered_markers: Vec<(&str, &str)> = vec![
            ("warm_send", warm_send.as_str()),
            ("warm_reply_full", warm_reply_full.as_str()),
            ("steer_send", steer_send.as_str()),
            ("pre_steer", pre_steer.as_str()),
            ("steer_msg", steer_txt.as_str()),
            ("steered_reply", expected_steered_reply.as_str()),
        ];
        let forbidden: Vec<&str> = if backend_id == "codex" {
            Vec::new()
        } else {
            vec![never_tail.as_str()]
        };
        for (label, dom) in [
            (
                format!("Phase 11b ({backend_id}) Desktop before_switch"),
                &desk_dom_before,
            ),
            (
                format!("Phase 11b ({backend_id}) Desktop after_switch"),
                &desk_dom_after,
            ),
            (
                format!("Phase 11b ({backend_id}) Mobile before_switch"),
                &mob_dom_before,
            ),
            (
                format!("Phase 11b ({backend_id}) Mobile after_switch"),
                &mob_dom_after,
            ),
        ] {
            if let Err(err) =
                assert_rendered_dom_causal_order(dom, &ordered_markers, &forbidden, &label)
            {
                phase11_failures.push(err.to_string());
            }
        }

        let desk_before_refs: Vec<&str> = desk_ids_before.iter().map(String::as_str).collect();
        let desk_after_refs: Vec<&str> = desk_ids_after.iter().map(String::as_str).collect();
        let mob_after_refs: Vec<&str> = mob_ids_after.iter().map(String::as_str).collect();
        if db_ids != desk_before_refs || db_ids != desk_after_refs || db_ids != mob_after_refs {
            phase11_failures.push(format!(
                "Phase 11b ({backend_id}) DB<->Desktop<->Mobile ID order divergence: db={db_ids:?}, desk_before={desk_before_refs:?}, desk_after={desk_after_refs:?}, mob_after={mob_after_refs:?}"
            ));
        }

        // Wire-emitted -> DB -> Desktop DOM -> Mobile DOM completeness check (non-vacuous!).
        // Note: `acp_fake` records completed turns in `untainted_emitted_parent_replies()`; for
        // cancel-then-prompt (`pi`), the cancelled turn's `pre_steer` chunk is already verified in
        // DB & Desktop/Mobile DOM above, while all completed turns' chunks MUST appear here.
        let devpc_acp = world.acp("devpc").context("Phase 11b: devpc acp missing")?;
        let wire_chunks: Vec<String> = devpc_acp
            .untainted_emitted_parent_replies()
            .into_iter()
            .filter(|e| {
                e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                    && e.thread_id.as_deref() == Some(raw_tid.as_str())
            })
            .map(|e| e.text)
            .collect();
        ensure!(
            !wire_chunks.is_empty()
                && wire_chunks.iter().any(|t| t.contains(&warm_reply_a))
                && wire_chunks.iter().any(|t| t.contains(&warm_reply_b))
                && (!uses_native_steer || wire_chunks.iter().any(|t| t.contains(&pre_steer))),
            "Phase 11b ({backend_id}): untainted wire telemetry missing expected warm/pre_steer chunks: {wire_chunks:?}"
        );
        if backend_id == "codex" {
            ensure!(
                wire_chunks
                    .iter()
                    .any(|t| t.contains(&format!("[steered: {steer_txt}]")))
                    && wire_chunks
                        .iter()
                        .any(|t| t.contains(&codex_post_steer_cont)),
                "Phase 11b (codex): wire telemetry missing expected steered chunks: {wire_chunks:?}"
            );
        } else {
            ensure!(
                wire_chunks.iter().any(|t| t.contains(&steered_a))
                    && wire_chunks.iter().any(|t| t.contains(&steered_b)),
                "Phase 11b ({backend_id}): wire telemetry missing expected steered chunks: {wire_chunks:?}"
            );
        }
        let desk_joined = desk_dom_after.join("\n");
        let mob_joined = mob_dom_after.join("\n");
        for chunk in &wire_chunks {
            let trimmed = chunk.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !db_msgs.iter().any(|m| msg_text(m).contains(trimmed)) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) wire->DB loss: wire chunk {chunk:?} missing from DB"
                ));
            }
            if !desk_joined.contains(trimmed) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) wire->Desktop DOM loss: wire chunk {chunk:?} missing from Desktop DOM"
                ));
            }
            if !mob_joined.contains(trimmed) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) wire->Mobile DOM loss: wire chunk {chunk:?} missing from Mobile DOM"
                ));
            }
        }

        // Verify persisted Thinking + ToolCall parts (title, "completed", output/content) in DB
        // AND expand the tool+thought group via real button presses on Desktop & Mobile to verify
        // rendered DOM parity (honestly catching Pi BUG-P2 content loss in DB & UI DOM!).
        let warm_asst_db = db_msgs
            .iter()
            .find(|m| {
                m.sender_kind != ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && msg_text(m).contains(&warm_reply_full)
            })
            .with_context(|| {
                format!("Phase 11b ({backend_id}): warm assistant message missing from DB")
            })?;
        if !warm_asst_db.parts.iter().any(|p| {
            matches!(
                p,
                ChatContentPart::Thinking { text } if text.contains(&warm_thought)
            )
        }) {
            phase11_failures.push(format!(
                "Phase 11b ({backend_id}) DB missing Thinking part {warm_thought:?}: parts={:?}",
                warm_asst_db.parts
            ));
        }
        let db_tc = warm_asst_db.parts.iter().find_map(|p| match p {
            ChatContentPart::ToolCall {
                id,
                name,
                status,
                output,
                ..
            } if id == &warm_tool_id => Some((name.clone(), status.clone(), output.clone())),
            _ => None,
        });
        match db_tc {
            None => {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) DB missing ToolCall '{warm_tool_id}': parts={:?}",
                    warm_asst_db.parts
                ));
            }
            Some((name, status, output)) => {
                if !name.contains(&warm_tool_title) || status != "completed" {
                    phase11_failures.push(format!(
                        "Phase 11b ({backend_id}) DB ToolCall mismatch: name={name:?} (expected {warm_tool_title:?}), status={status:?}"
                    ));
                }
                let out_str = output
                    .as_ref()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default();
                if !out_str.contains(&warm_tool_out) {
                    phase11_failures.push(format!(
                        "Phase 11b ({backend_id}) DB ToolCall output missing {warm_tool_out:?} (BUG-P2 on Pi): output={output:?}"
                    ));
                }
            }
        }
        // Expand `"Ran 1 tool"` group + tool row on Desktop and Mobile via real button presses.
        let desk_group_btn = s.mounted.find_button("Ran 1 tool").with_context(|| {
            format!(
                "Phase 11b ({backend_id}): Desktop missing \"Ran 1 tool\" button | dom={desk_dom_after:?}"
            )
        })?;
        s.event(desk_group_btn, EventKind::Press, &EventPayload::None)?;
        let mob_group_btn = ms.mounted.find_button("Ran 1 tool").with_context(|| {
            format!(
                "Phase 11b ({backend_id}): Mobile missing \"Ran 1 tool\" button | dom={mob_dom_after:?}"
            )
        })?;
        ms.event(mob_group_btn, EventKind::Press, &EventPayload::None)?;
        if let Some(btn) = s.mounted.find_button(&warm_tool_title) {
            s.event(btn, EventKind::Press, &EventPayload::None)?;
        }
        if let Some(btn) = ms.mounted.find_button(&warm_tool_title) {
            ms.event(btn, EventKind::Press, &EventPayload::None)?;
        }
        let desk_expanded_dom = s.mounted.all_visible_texts().join("\n");
        let mob_expanded_dom = ms.mounted.all_visible_texts().join("\n");
        for (surface, expanded_dom) in [
            ("Desktop", &desk_expanded_dom),
            ("Mobile", &mob_expanded_dom),
        ] {
            if !expanded_dom.contains(&warm_thought) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) {surface} expanded DOM missing Thinking {warm_thought:?}"
                ));
            }
            if !expanded_dom.contains(&warm_tool_title) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) {surface} expanded DOM missing ToolCall title {warm_tool_title:?}"
                ));
            }
            if !expanded_dom.contains(&warm_tool_out) {
                phase11_failures.push(format!(
                    "Phase 11b ({backend_id}) {surface} expanded DOM missing ToolCall output {warm_tool_out:?} (BUG-P2 on Pi)"
                ));
            }
        }

        if backend_id == "pi" {
            let pi_swarms = world.server("devpc").unwrap().call(
                "swarm.list",
                json!({ "thread_id": raw_tid, "include_completed": true }),
            )?;
            let pi_runs = world.server("devpc").unwrap().call(
                "agent.runs.list",
                json!({ "thread_id": raw_tid, "include_nested": true }),
            )?;
            let swarms_empty = pi_swarms["swarms"].as_array().is_some_and(Vec::is_empty);
            let runs_empty = pi_runs["runs"].as_array().is_some_and(Vec::is_empty);
            if !swarms_empty || !runs_empty {
                phase11_failures.push(format!(
                    "Phase 11b (pi) subagent negative-gating violated: swarms={pi_swarms}, runs={pi_runs}"
                ));
            }
        }
    }

    // =========================================================================
    // Test 11c — BUG-P5 Desktop vs Mobile Rendering Parity:
    //   1) Failed-Tool `error` + `output` parity: a single failed `tool_call`
    //      carrying BOTH `error` and `rawOutput` MUST render BOTH on Desktop &
    //      Mobile (Mobile `mobile/chats.rs` uses `if let Some(err) ... else if
    //      let Some(out_str) ...`, dropping `output`!).
    //   2) Empty `Plan` (`entries: []`) header parity: neither Desktop nor
    //      Mobile may render an orphan `"Plan"` header (Desktop `chats/view.rs`
    //      renders an empty `"Plan"` header when `steps.is_empty()`!).
    // =========================================================================
    {
        let (raw_p5_tid, q_p5_tid) =
            create_devpc_bot_thread(world, &format!("Phase 11c Tool Parity Pi {seed}"), "pi")?;
        s.sync_world_snapshot(world)?;
        ms.sync_world_snapshot(world)?;
        {
            let td = q_p5_tid.clone();
            s.act(move |ui| chats_state::open_thread(ui, td))?;
            let tm = q_p5_tid.clone();
            ms.act(move |_, st| {
                st.pop();
                st.push_chat(tm);
            })?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        ms.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        let tool_title = format!("P11c Failed Tool {seed}");
        let err_marker = format!("P11C_TOOL_ERROR_DETAIL_{seed}");
        let out_marker = format!("P11C_TOOL_STDOUT_DETAIL_{seed}");
        let final_txt = format!("P11c-After-Failed-Tool-{seed}");
        clear_devpc_acp(world);
        {
            let acp = world.acp("devpc").context("Phase 11c: devpc acp missing")?;
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": format!("p11c-tc-{seed}"),
                        "title": tool_title,
                        "status": "in_progress",
                        "rawInput": { "cmd": "check" }
                    }),
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": format!("p11c-tc-{seed}"),
                        "title": tool_title,
                        "status": "failed",
                        "error": err_marker,
                        "rawOutput": out_marker
                    }),
                    // Empty ACP v1 `plan` update (reproduces Desktop's orphan `"Plan"` header!).
                    json!({
                        "sessionUpdate": "plan",
                        "entries": []
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": final_txt }
                    }),
                ],
                inter_chunk_delay_ms: 20,
                ..SimAcpScriptedTurn::default()
            });
        }
        s.act(move |ui| {
            ui.chats
                .draft
                .set(format!("Trigger failed tool parity {seed}"));
            chats_state::send_message(ui);
        })?;
        s.pump_until(world, 15_000, true, |sess, w| {
            let list = w.server("devpc").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_p5_tid, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            let done = msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed && msg_text(m).contains(&final_txt)
            });
            Ok(done
                && sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&final_txt))
        })?;
        ms.sync_world_snapshot(world)?;
        ms.pump_until(world, 10_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty()
                && sess.driver.lock().requests.is_empty()
                && sess.mounted.text(&final_txt))
        })?;

        // Check empty `Plan` header parity BEFORE/AFTER expanding the failed tool.
        let desk_p5_nodes = s.mounted.all_visible_texts();
        let mob_p5_nodes = ms.mounted.all_visible_texts();
        let mut empty_plan_ok = true;
        if desk_p5_nodes.iter().any(|t| t.trim() == "Plan") {
            empty_plan_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Desktop empty-Plan parity violation: rendered orphan \"Plan\" header for empty Plan steps | dom={desk_p5_nodes:?}"
            ));
        }
        if mob_p5_nodes.iter().any(|t| t.trim() == "Plan") {
            empty_plan_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Mobile empty-Plan parity violation: rendered orphan \"Plan\" header for empty Plan steps | dom={mob_p5_nodes:?}"
            ));
        }
        if empty_plan_ok {
            world.hit("multihost_ui.empty_plan_header_desktop_mobile_parity_verified");
        }

        // Expand the single-tool summary row ("Ran 1 tool (1 failed)") on BOTH Desktop and Mobile
        // via real button press.
        let tool_summary_label = "Ran 1 tool (1 failed)";
        let desk_tool_btn = s
            .mounted
            .find_button(tool_summary_label)
            .with_context(|| {
                format!(
                    "Phase 11c: Desktop missing failed-tool summary button {tool_summary_label:?} | dom={:?}",
                    s.mounted.all_visible_texts()
                )
            })?;
        s.event(desk_tool_btn, EventKind::Press, &EventPayload::None)?;
        let mob_tool_btn = ms
            .mounted
            .find_button(tool_summary_label)
            .with_context(|| {
                format!(
                    "Phase 11c: Mobile missing failed-tool summary button {tool_summary_label:?} | dom={:?}",
                    ms.mounted.all_visible_texts()
                )
            })?;
        ms.event(mob_tool_btn, EventKind::Press, &EventPayload::None)?;
        let desk_p5_dom = s.mounted.all_visible_texts().join("\n");
        let mob_p5_dom = ms.mounted.all_visible_texts().join("\n");
        let mut p5_ok = true;
        if !desk_p5_dom.contains(&err_marker) || !desk_p5_dom.contains(&out_marker) {
            p5_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Desktop failed-tool missing error/output: has_err={}, has_out={}",
                desk_p5_dom.contains(&err_marker),
                desk_p5_dom.contains(&out_marker)
            ));
        }
        if !mob_p5_dom.contains(&err_marker) || !mob_p5_dom.contains(&out_marker) {
            p5_ok = false;
            phase11_failures.push(format!(
                "Phase 11c BUG-P5 Mobile failed-tool parity violation (drops output when error is present): has_err={}, has_out={}",
                mob_p5_dom.contains(&err_marker),
                mob_p5_dom.contains(&out_marker)
            ));
        }
        if p5_ok {
            world.hit("multihost_ui.tool_error_output_desktop_mobile_parity_verified");
        }
    }

    // =========================================================================
    // Test 11a — Bug #3 Deterministic Reproduction: Multiple Pending
    //            `optimistic:*` Placeholders Under Full-Page `chat.messages.list`
    //            Merge (`merge_chat_messages_monotonic`) MUST Preserve
    //            Chronological Insertion Order (NEVER Scramble Into Alphabetical
    //            ID Order!)
    // =========================================================================
    {
        // Sub-case A: Desktop UI — `optimistic:chat-steer-...` (sent FIRST) +
        // `optimistic:chat-send-...` (sent SECOND) while an earlier full-page
        // `chat.messages.list` RPC lands first over high WAN latency!
        let (_raw_b3a, q_b3a) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Steer+Send {seed}"))?;
        s.sync_world_snapshot(world)?;
        {
            let tid = q_b3a.clone();
            s.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        s.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        // Slow the devpc link so an in-flight `chat.messages.list` started at T0
        // returns BEFORE sends started at T0 + 200ms settle!
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(600));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(650));

        let b3a_first = format!("Bug3A-First-Chrono-Steer-{seed}");
        let b3a_second = format!("Bug3A-Second-Chrono-Send-{seed}");
        let list_completed_before = s.completed_rpc_count("chat.messages.list");
        {
            let tid = q_b3a.clone();
            s.act(move |ui| chats_state::load_thread_messages(ui, tid, false))?;
        }
        s.flush_queued_rpcs_to_world(world)?;
        world.advance(Duration::from_millis(200))?;
        {
            let tid = q_b3a.clone();
            let first = b3a_first.clone();
            let second = b3a_second.clone();
            s.act_at_now(move |ui| {
                // First inserted: `optimistic:chat-steer-...` (lexicographically GREATER!)
                chats_state::send_payload(ui, tid.clone(), first, Vec::new(), "chat.steer", false);
                // Second inserted: `optimistic:chat-send-...` (lexicographically SMALLER!)
                chats_state::send_payload(ui, tid, second, Vec::new(), "chat.send", false);
            })?;
        }
        // Verify pre-merge chronological order in BOTH state and mounted DOM.
        let dom_pre_b3a = s.mounted.all_visible_texts();
        assert_rendered_dom_causal_order(
            &dom_pre_b3a,
            &[("first", &b3a_first), ("second", &b3a_second)],
            &[],
            "Phase 11a Bug #3A pre-merge",
        )?;

        // Wait until the earlier full-page `chat.messages.list` RPC lands while BOTH optimistic
        // placeholders are still pending (their send RPCs are still in flight across the WAN!).
        s.flush_queued_rpcs_to_world(world)?;
        s.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.completed_rpc_count("chat.messages.list") > list_completed_before)
        })?;

        let state_after_b3a: Vec<(String, String)> = {
            let tid = q_b3a.clone();
            s.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| (msg.id.clone(), msg_text(msg)))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let dom_after_b3a = s.mounted.all_visible_texts();
        let mut bug3_ok = true;
        let p1_state = state_after_b3a
            .iter()
            .position(|(_, t)| t.contains(&b3a_first));
        let p2_state = state_after_b3a
            .iter()
            .position(|(_, t)| t.contains(&b3a_second));
        if !matches!((p1_state, p2_state), (Some(i1), Some(i2)) if i1 < i2) {
            bug3_ok = false;
            phase11_failures.push(format!(
                "Phase 11a Bug #3A (Desktop steer+send full-page merge) PLACEHOLDER ORDER SCRAMBLED in ui.chats.threads: first={p1_state:?}, second={p2_state:?} | msgs={state_after_b3a:?}"
            ));
        }
        if let Err(err) = assert_rendered_dom_causal_order(
            &dom_after_b3a,
            &[("first", &b3a_first), ("second", &b3a_second)],
            &[],
            "Phase 11a Bug #3A Desktop DOM post-merge",
        ) {
            bug3_ok = false;
            phase11_failures.push(err.to_string());
        }

        // Restore low latency and drain remaining in-flight RPCs cleanly.
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(15));
        s.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        // Sub-case B: Fresh `DesktopSimSession` exercising unpadded counter wrap
        // `optimistic:chat-send-{now_ms}-9` (FIRST) vs `optimistic:chat-send-{now_ms}-10` (SECOND)
        // at the exact same `now_ms`, undergoing full-page `chat.messages.list` merge!
        let (_raw_b3b_scratch, q_b3b_scratch) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Scratch {seed}"))?;
        let (_raw_b3b, q_b3b) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Counter 9-vs-10 {seed}"))?;
        let mut desk_b3 = DesktopSimSession::new(world, seed ^ 0xB063)?;
        {
            let scratch = q_b3b_scratch.clone();
            desk_b3.act(move |ui| chats_state::open_thread(ui, scratch))?;
        }
        desk_b3.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;
        // Advance `desk_b3`'s internal `request_seq` to 8 via 8 queued items on the scratch thread
        // (each `enqueue_current` calls `next_request_key("queue", ...)` without touching ACP!).
        desk_b3.act_at_now(move |ui| {
            for i in 0..8 {
                ui.chats.draft.set(format!("bump-seq-{i}"));
                chats_state::enqueue_current(ui);
            }
        })?;
        {
            let tid = q_b3b.clone();
            desk_b3.act(move |ui| chats_state::open_thread(ui, tid))?;
        }
        desk_b3.pump_until(world, 8_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(600));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(650));

        let b3b_9 = format!("Bug3B-Seq9-First-{seed}");
        let b3b_10 = format!("Bug3B-Seq10-Second-{seed}");
        let b3b_list_before = desk_b3.completed_rpc_count("chat.messages.list");
        {
            let tid = q_b3b.clone();
            desk_b3.act(move |ui| chats_state::load_thread_messages(ui, tid, false))?;
        }
        desk_b3.flush_queued_rpcs_to_world(world)?;
        world.advance(Duration::from_millis(200))?;
        {
            let tid = q_b3b.clone();
            let msg9 = b3b_9.clone();
            let msg10 = b3b_10.clone();
            desk_b3.act_at_now(move |ui| {
                // seq=9 -> `optimistic:chat-send-{t}-9` (FIRST chronologically, GREATER alphabetically!)
                chats_state::send_payload(ui, tid.clone(), msg9, Vec::new(), "chat.send", false);
                // seq=10 -> `optimistic:chat-send-{t}-10` (SECOND chronologically, SMALLER alphabetically!)
                chats_state::send_payload(ui, tid, msg10, Vec::new(), "chat.send", false);
            })?;
        }
        desk_b3.flush_queued_rpcs_to_world(world)?;
        desk_b3.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.completed_rpc_count("chat.messages.list") > b3b_list_before)
        })?;

        let state_after_b3b: Vec<(String, String)> = {
            let tid = q_b3b.clone();
            desk_b3.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| (msg.id.clone(), msg_text(msg)))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let dom_after_b3b = desk_b3.mounted.all_visible_texts();
        let p9 = state_after_b3b.iter().position(|(_, t)| t.contains(&b3b_9));
        let p10 = state_after_b3b
            .iter()
            .position(|(_, t)| t.contains(&b3b_10));
        if !matches!((p9, p10), (Some(i9), Some(i10)) if i9 < i10) {
            bug3_ok = false;
            phase11_failures.push(format!(
                "Phase 11a Bug #3B (Desktop unpadded -9 vs -10 full-page merge) PLACEHOLDER ORDER SCRAMBLED: seq9={p9:?}, seq10={p10:?} | msgs={state_after_b3b:?}"
            ));
        }
        if let Err(err) = assert_rendered_dom_causal_order(
            &dom_after_b3b,
            &[("seq9_first", &b3b_9), ("seq10_second", &b3b_10)],
            &[],
            "Phase 11a Bug #3B Desktop DOM (-9 vs -10) post-merge",
        ) {
            bug3_ok = false;
            phase11_failures.push(err.to_string());
        }

        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(15));
        desk_b3.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        // Sub-case C: Mobile UI (`MobileSimSession`) full-page `chat.messages.list` merge
        // (`mobile/chats.rs` -> `merge_chat_messages_monotonic(..., true)`) with pending
        // `optimistic:chat-steer-...` (FIRST) + `optimistic:chat-send-...` (SECOND).
        let (raw_b3c, q_b3c) =
            create_devpc_thread(world, &format!("Phase 11a Bug3 Mobile Merge {seed}"))?;
        // Seed 1 persisted message directly on `devpc` (simulating another client/bot so
        // `PRIMARY_CLIENT`'s `ReadCache` is cold while `thread.last_sequence == 1`), guaranteeing
        // Mobile issues a real full-page `chat.messages.list` RPC when opening `q_b3c`.
        let _ = world.server("devpc").unwrap().call(
            "chat.send",
            json!({
                "thread_id": raw_b3c,
                "text": format!("Bug3C-Mobile-Seed-{seed}"),
                "client_request_key": format!("p11a-b3c-seed-{seed}"),
                "trigger_turn": false,
            }),
        )?;
        world.heal_and_quiesce(8_000)?;
        ms.sync_world_snapshot(world)?;
        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(600));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(650));

        let b3c_first = format!("Bug3C-Mobile-First-Steer-{seed}");
        let b3c_second = format!("Bug3C-Mobile-Second-Send-{seed}");
        let b3c_list_before = ms.completed_rpc_count("chat.messages.list");
        {
            let tid = q_b3c.clone();
            ms.act(move |ui, st| {
                st.pop();
                st.push_chat(tid.clone());
                chats_state::load_thread_messages(ui, tid, false);
            })?;
        }
        ms.flush_queued_rpcs_to_world(world)?;
        world.advance(Duration::from_millis(200))?;
        {
            let tid = q_b3c.clone();
            let first = b3c_first.clone();
            let second = b3c_second.clone();
            ms.act_at_now(move |ui, _| {
                chats_state::send_payload(ui, tid.clone(), first, Vec::new(), "chat.steer", false);
                chats_state::send_payload(ui, tid, second, Vec::new(), "chat.send", false);
            })?;
        }
        ms.flush_queued_rpcs_to_world(world)?;
        ms.pump_until(world, 5_000, true, |sess, _| {
            Ok(sess.completed_rpc_count("chat.messages.list") > b3c_list_before)
        })?;
        let state_after_b3c: Vec<(String, String)> = {
            let tid = q_b3c.clone();
            ms.read(move |ui, _| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid)
                        .map(|st| {
                            st.messages
                                .iter()
                                .map(|msg| (msg.id.clone(), msg_text(msg)))
                                .collect()
                        })
                        .unwrap_or_default()
                })
            })?
        };
        let dom_after_b3c = ms.mounted.all_visible_texts();
        let pc1 = state_after_b3c
            .iter()
            .position(|(_, t)| t.contains(&b3c_first));
        let pc2 = state_after_b3c
            .iter()
            .position(|(_, t)| t.contains(&b3c_second));
        if !matches!((pc1, pc2), (Some(i1), Some(i2)) if i1 < i2) {
            bug3_ok = false;
            phase11_failures.push(format!(
                "Phase 11a Bug #3C (Mobile full-page merge) PLACEHOLDER ORDER SCRAMBLED: first={pc1:?}, second={pc2:?} | msgs={state_after_b3c:?}"
            ));
        }
        if let Err(err) = assert_rendered_dom_causal_order(
            &dom_after_b3c,
            &[("mob_first", &b3c_first), ("mob_second", &b3c_second)],
            &[],
            "Phase 11a Bug #3C Mobile DOM post-merge",
        ) {
            bug3_ok = false;
            phase11_failures.push(err.to_string());
        }

        world.set_link_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(5));
        world.set_link_max_message_latency(PRIMARY_CLIENT, "devpc", Duration::from_millis(15));
        ms.pump_until(world, 15_000, true, |sess, _| {
            Ok(sess.in_flight.is_empty() && sess.driver.lock().requests.is_empty())
        })?;

        if bug3_ok {
            world.hit("multihost_ui.pending_placeholder_full_page_merge_order_preserved");
        }
    }

    ensure!(
        phase11_failures.is_empty(),
        "Phase 11 reproduced {} production bug(s):\n  - {}",
        phase11_failures.len(),
        phase11_failures.join("\n  - ")
    );
    world.hit("multihost_ui.all_4_acp_backends_wire_to_dom_parity_verified");
    world.heal_and_quiesce(8_000)?;
    Ok(())
}
