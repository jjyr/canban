//! Named DST scenario: `codex_subagent`.
//!
//! Exercises the native Codex (`codex app-server` v0.174) subagent protocol end-to-end over
//! real [`canban_acp::CodexAppServerSession`] + `tokio::io::duplex` + `AppServer` + SQLite +
//! framed JSON-RPC (`serve_local_stream`):
//! 1. **Codex identity invariant**: `spawnAgent` (`item/started` with empty `receiverThreadIds`
//!    followed by `item/completed` with `receiverThreadIds`) -> `sendInput` -> `wait` ->
//!    `closeAgent` targeting the same `receiverThreadId` produces **exactly 1** `AgentRun` row
//!    and **1** inline `ChatContentPart::Subagent` (never 4 cards), preserves `Completed` over
//!    subsequent `closeAgent` (`shutdown`), and ignores dead/nonexistent notifications
//!    (`item/collabAgentToolCall/delta`, `subagent/update`).
//! 2. **`subAgentActivity` streaming & inline cap**: 10 distinct `subAgentActivity` items
//!    (including `item/started` + `item/completed` dedup) stream into `agent_run_items` with
//!    `step_count == 10` while inline `Subagent.steps.len() <= 8` (`MAX_INLINE_SUBAGENT_STEPS`).
//! 3. **On-demand child transcript pagination & fault recovery**: `agent.run.transcript`
//!    (`prefer_live: true`) calls `thread/read` (`includeTurns: false`), `thread/turns/list`,
//!    and paginated `thread/items/list` with monotonic sequences across forward (`after_sequence`)
//!    and backward (`before_sequence`) pages, and handles `acp.subagent.transcript_fetch_fault`
//!    gracefully without corrupting DB state.
//! 4. **Interactive control (`steer`, `interrupt`, `cancel`, `resume`)**: verifies real Codex
//!    v0.174 RPCs (`turn/steer`, `turn/interrupt`, `thread/unsubscribe`, `thread/resume` +
//!    `turn/start`), idempotency on `client_request_key`, and terminal/generation immutability.

use anyhow::{Context, Result, ensure};
use canban_acp::{AgentRunOrigin, AgentRunStatus, SubagentVisibilityTier};
use canban_bots::{
    AgentRunRecord, ChatContentPart, ChatMessage, ChatMessageStatus, ChildTranscriptItem,
    MAX_INLINE_SUBAGENT_STEPS,
};
use canban_types::FailpointAction;
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT, SimAcpScriptedTurn, SimCodexChildThread,
        SimCodexChildTurn,
    },
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

pub const CODEX_SUBAGENT_REQUIRED_COVERAGE: &[&str] = &[
    "codex.subagent_identity_dedup_verified",
    "codex.subagent_activity_bounded_steps_verified",
    "codex.subagent_transcript_pagination_verified",
    "codex.subagent_transcript_fault_recovery_verified",
    "codex.subagent_control_idempotency_and_immutability_verified",
    "codex.subagent_dead_notifications_ignored",
];

fn build_child_1_transcript_items(base_ms: u64) -> Vec<Value> {
    vec![
        json!({
            "turnId": "child-turn-1",
            "startedAtMs": base_ms + 10,
            "completedAtMs": base_ms + 15,
            "item": {
                "type": "userMessage",
                "id": "ct1-u1",
                "content": [{ "type": "text", "text": "Audit codex protocol wiring" }]
            }
        }),
        json!({
            "turnId": "child-turn-1",
            "startedAtMs": base_ms + 20,
            "completedAtMs": base_ms + 30,
            "item": {
                "type": "reasoning",
                "id": "ct1-r1",
                "summary": ["Inspecting collabAgentToolCall and subAgentActivity schemas"]
            }
        }),
        json!({
            "turnId": "child-turn-1",
            "startedAtMs": base_ms + 40,
            "completedAtMs": base_ms + 60,
            "item": {
                "type": "commandExecution",
                "id": "ct1-cmd1",
                "command": "codex app-server generate-json-schema",
                "status": "completed",
                "aggregatedOutput": "Generated v2 schemas"
            }
        }),
        json!({
            "turnId": "child-turn-1",
            "startedAtMs": base_ms + 70,
            "completedAtMs": base_ms + 90,
            "item": {
                "type": "fileChange",
                "id": "ct1-fc1",
                "status": "completed",
                "changes": [{ "path": "crates/acp/src/codex_app_server.rs" }]
            }
        }),
        json!({
            "turnId": "child-turn-1",
            "startedAtMs": base_ms + 100,
            "completedAtMs": base_ms + 110,
            "item": {
                "type": "agentMessage",
                "id": "ct1-a1",
                "text": "Verified collabAgentToolCall fan-out per receiverThreadId."
            }
        }),
        json!({
            "turnId": "child-turn-2",
            "startedAtMs": base_ms + 120,
            "completedAtMs": base_ms + 140,
            "item": {
                "type": "commandExecution",
                "id": "ct2-cmd1",
                "command": "cargo check -p canban-acp",
                "status": "completed",
                "aggregatedOutput": "Finished dev profile cleanly"
            }
        }),
        json!({
            "turnId": "child-turn-2",
            "startedAtMs": base_ms + 150,
            "completedAtMs": base_ms + 160,
            "item": {
                "type": "agentMessage",
                "id": "ct2-a2",
                "text": "All 3 schema mismatches verified fixed."
            }
        }),
    ]
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "codex_subagent");
    cfg.remote_hosts = vec![];
    // Route `world.client_call` through the real framed JSON-RPC `AppServer::serve_local_stream`
    // async dispatcher so live Codex RPCs (`agent.run.transcript`, `agent.run.control`) run
    // cooperatively on the deterministic Tokio runtime.
    cfg.framed_local_transport = true;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let acp = world
            .acp("local-server")
            .context("local-server SimAcpTransport missing")?;

        // Create a native Codex conversation thread.
        let conv = world.client_call(
            "chat.thread.create",
            json!({
                "title": "Codex Subagent DST",
                "acp_agent": "codex",
            }),
            None,
        )?;
        let codex_thread_id = conv["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread.id")?
            .to_owned();

        let child_1_tid = format!("thr-codex-child-1-{seed}");
        let child_2_tid = format!("thr-codex-child-2-{seed}");
        let base_ms = world.elapsed_ms().max(1_700_000_000_000);

        acp.register_codex_child_thread(SimCodexChildThread {
            thread_id: child_1_tid.clone(),
            parent_thread_id: None,
            depth: 1,
            agent_role: Some("reviewer".to_owned()),
            agent_nickname: Some("codex-rev".to_owned()),
            agent_path: Some("/root/reviewer".to_owned()),
            model: Some("gpt-5.3-codex".to_owned()),
            reasoning_effort: Some("high".to_owned()),
            status: "idle".to_owned(),
            turns: vec![
                SimCodexChildTurn {
                    id: "child-turn-1".to_owned(),
                    status: "completed".to_owned(),
                },
                SimCodexChildTurn {
                    id: "child-turn-2".to_owned(),
                    status: "completed".to_owned(),
                },
            ],
            items: build_child_1_transcript_items(base_ms),
            ..SimCodexChildThread::default()
        });

        acp.register_codex_child_thread(SimCodexChildThread {
            thread_id: child_2_tid.clone(),
            parent_thread_id: None,
            depth: 1,
            agent_role: Some("implementer".to_owned()),
            agent_nickname: Some("codex-impl".to_owned()),
            agent_path: Some("/root/implementer".to_owned()),
            model: Some("gpt-5.3-codex".to_owned()),
            reasoning_effort: Some("medium".to_owned()),
            status: "active".to_owned(),
            turns: vec![SimCodexChildTurn {
                id: "child2-turn-1".to_owned(),
                status: "inProgress".to_owned(),
            }],
            items: vec![json!({
                "turnId": "child2-turn-1",
                "startedAtMs": base_ms + 200,
                "completedAtMs": base_ms + 210,
                "item": {
                    "type": "userMessage",
                    "id": "c2-u1",
                    "content": [{ "type": "text", "text": "Implement interactive control" }]
                }
            })],
            ..SimCodexChildThread::default()
        });

        // ------------------------------------------------------------------
        // Phase 1: Codex identity dedup (spawnAgent -> sendInput -> wait -> closeAgent)
        //          + 10 subAgentActivity items (bounded inline steps <= 8, step_count == 10)
        //          + dead/nonexistent notifications ignored.
        // ------------------------------------------------------------------
        let mut turn1_updates: Vec<Value> = vec![
            // Dead/nonexistent Codex notification methods MUST be ignored (no spurious AgentRun).
            json!({
                "codexNotification": {
                    "method": "item/collabAgentToolCall/delta",
                    "params": {
                        "itemId": "dead-ghost-1",
                        "subagentId": "dead-ghost-1",
                        "status": "running",
                        "delta": "must be ignored"
                    }
                }
            }),
            json!({
                "codexNotification": {
                    "method": "subagent/update",
                    "params": {
                        "subagentId": "dead-ghost-2",
                        "status": "running"
                    }
                }
            }),
            // 1a. `spawnAgent` item/started BEFORE `receiverThreadIds` is assigned (must stash, not
            //     emit a duplicate AgentRun keyed by `call-spawn-1`).
            json!({
                "codexNotification": {
                    "method": "item/started",
                    "params": {
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "call-spawn-1",
                            "tool": "spawnAgent",
                            "status": "inProgress",
                            "receiverThreadIds": [],
                            "agentsStates": {},
                            "prompt": "Audit codex protocol wiring",
                            "model": "gpt-5.3-codex",
                            "reasoningEffort": "high",
                            "source": {
                                "subAgent": {
                                    "thread_spawn": {
                                        "parent_thread_id": "",
                                        "depth": 1,
                                        "agent_path": "/root/reviewer",
                                        "agent_role": "reviewer",
                                        "agent_nickname": "codex-rev"
                                    }
                                }
                            }
                        }
                    }
                }
            }),
            // 1b. `spawnAgent` item/completed assigning `receiverThreadIds: [child_1_tid]` with
            //     `agentsStates[child_1_tid].status == "pendingInit"` (NOT completed!).
            json!({
                "codexNotification": {
                    "method": "item/completed",
                    "params": {
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "call-spawn-1",
                            "tool": "spawnAgent",
                            "status": "completed",
                            "receiverThreadIds": [child_1_tid],
                            "agentsStates": {
                                &child_1_tid: {
                                    "status": "pendingInit",
                                    "message": "Booting reviewer thread"
                                }
                            },
                            "prompt": "Audit codex protocol wiring",
                            "model": "gpt-5.3-codex",
                            "reasoningEffort": "high"
                        }
                    }
                }
            }),
            // 1c. `sendInput` targeting the SAME `receiverThreadId` (must update the SAME AgentRun,
            //     and must NOT overwrite original `task` or `role`).
            json!({
                "codexNotification": {
                    "method": "item/completed",
                    "params": {
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "call-send-1",
                            "tool": "sendInput",
                            "status": "completed",
                            "receiverThreadIds": [child_1_tid],
                            "agentsStates": {
                                &child_1_tid: {
                                    "status": "running",
                                    "message": "Checking ThreadItem variants"
                                }
                            },
                            "prompt": "Also verify subAgentActivity handling"
                        }
                    }
                }
            }),
        ];

        // 1d. Emit 10 distinct `subAgentActivity` items (first one with both `item/started` and
        //     `item/completed` to prove provider_item_id deduplication).
        turn1_updates.push(json!({
            "codexNotification": {
                "method": "item/started",
                "params": {
                    "item": {
                        "type": "subAgentActivity",
                        "id": "sa-step-1",
                        "agentThreadId": child_1_tid,
                        "agentPath": "/root/reviewer",
                        "kind": "started",
                        "model": "gpt-5.3-codex",
                        "reasoningEffort": "high"
                    }
                }
            }
        }));
        for idx in 1..=10usize {
            let act_kind = if idx == 1 { "started" } else { "interacted" };
            turn1_updates.push(json!({
                "codexNotification": {
                    "method": "item/completed",
                    "params": {
                        "item": {
                            "type": "subAgentActivity",
                            "id": format!("sa-step-{idx}"),
                            "agentThreadId": child_1_tid,
                            "agentPath": "/root/reviewer",
                            "kind": act_kind,
                            "model": "gpt-5.3-codex",
                            "reasoningEffort": "high"
                        }
                    }
                }
            }));
        }

        // 1e. `wait` completes with `agentsStates[child_1_tid].status == "completed"`.
        turn1_updates.push(json!({
            "codexNotification": {
                "method": "item/completed",
                "params": {
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "call-wait-1",
                        "tool": "wait",
                        "status": "completed",
                        "receiverThreadIds": [child_1_tid],
                        "agentsStates": {
                            &child_1_tid: {
                                "status": "completed",
                                "message": "All 3 schema mismatches verified fixed."
                            }
                        }
                    }
                }
            }
        }));

        // 1f. `closeAgent` shuts down the child thread (`agentsStates[child_1_tid].status == "shutdown"`).
        //     Must STILL map to the single canonical AgentRun AND preserve `Completed` via terminal
        //     immutability (never overwrite `Completed` with `Cancelled`!).
        turn1_updates.push(json!({
            "codexNotification": {
                "method": "item/completed",
                "params": {
                    "item": {
                        "type": "collabAgentToolCall",
                        "id": "call-close-1",
                        "tool": "closeAgent",
                        "status": "completed",
                        "receiverThreadIds": [child_1_tid],
                        "agentsStates": {
                            &child_1_tid: {
                                "status": "shutdown"
                            }
                        }
                    }
                }
            }
        }));

        // Final assistant reply.
        turn1_updates.push(json!({
            "codexNotification": {
                "method": "item/agentMessage/delta",
                "params": {
                    "itemId": "msg-codex-1",
                    "delta": "Codex reviewer completed the protocol audit."
                }
            }
        }));

        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: turn1_updates,
            ..SimAcpScriptedTurn::default()
        });

        let send1 = world.client_call(
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "client_request_key": format!("codex-subagent-turn-1-{seed}"),
                "text": "Spawn codex reviewer and audit subagent wiring",
            }),
            None,
        )?;
        let aid1 = send1["assistant_message_id"]
            .as_str()
            .context("chat.send must return assistant_message_id")?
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
                .any(|m| m.id == aid1 && m.status == ChatMessageStatus::Completed))
        })?;

        let runs_res = world.client_call(
            "agent.runs.list",
            json!({
                "thread_id": codex_thread_id,
                "message_id": aid1,
                "include_nested": true,
            }),
            None,
        )?;
        let runs: Vec<AgentRunRecord> = serde_json::from_value(runs_res["runs"].clone())?;
        ensure!(
            runs.len() == 1,
            "Codex identity invariant violated: expected exactly 1 AgentRun for spawnAgent+sendInput+wait+closeAgent (and 0 for dead notifications), got {} runs: {runs:?}",
            runs.len()
        );
        let run1 = &runs[0];
        ensure!(
            run1.provider_run_key == child_1_tid
                && run1.provider_session_id.as_deref() == Some(child_1_tid.as_str())
                && run1.origin == AgentRunOrigin::ChildSession
                && run1.role == "reviewer"
                && run1.roster_name.as_deref() == Some("codex-rev")
                && run1.model.as_deref() == Some("gpt-5.3-codex")
                && run1.task == "Audit codex protocol wiring"
                && run1.status == AgentRunStatus::Completed
                && run1.summary.as_deref() == Some("All 3 schema mismatches verified fixed.")
                && run1.step_count == 10
                && run1.has_transcript
                && run1.visibility_tier == SubagentVisibilityTier::FullTranscript
                && run1.generation == 1
                && run1.finished_at.is_some(),
            "unexpected AgentRunRecord for child_1: {run1:?}"
        );
        world.hit("codex.subagent_identity_dedup_verified");
        world.hit("codex.subagent_dead_notifications_ignored");

        let msgs1: Vec<ChatMessage> = serde_json::from_value(
            world.client_call(
                "chat.messages.list",
                json!({ "thread_id": codex_thread_id, "limit": 20 }),
                None,
            )?["messages"]
                .clone(),
        )?;
        let assistant1 = msgs1
            .iter()
            .find(|m| m.id == aid1)
            .context("assistant1 message missing")?;
        let subagent_parts: Vec<&ChatContentPart> = assistant1
            .parts
            .iter()
            .filter(|p| matches!(p, ChatContentPart::Subagent { .. }))
            .collect();
        ensure!(
            subagent_parts.len() == 1,
            "expected exactly 1 inline Subagent part, got {}: {:?}",
            subagent_parts.len(),
            subagent_parts
        );
        match subagent_parts[0] {
            ChatContentPart::Subagent {
                id,
                steps,
                step_count,
                status,
                has_transcript,
                child_session_id,
                ..
            } => {
                ensure!(
                    id == &child_1_tid
                        && child_session_id.as_deref() == Some(child_1_tid.as_str())
                        && status == "completed"
                        && *has_transcript
                        && *step_count == 10
                        && steps.len() == MAX_INLINE_SUBAGENT_STEPS,
                    "inline Subagent projection mismatch: id={id}, status={status}, step_count={step_count}, inline_steps={}",
                    steps.len()
                );
            }
            _ => unreachable!(),
        }

        // Verify local DB transcript holds all 10 deduplicated `subAgentActivity` items.
        let local_page = world.client_call(
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "limit": 20,
            }),
            None,
        )?;
        ensure!(
            local_page["source"].as_str() == Some("local_db"),
            "expected local_db source when prefer_live is false, got: {local_page}"
        );
        let local_items: Vec<ChildTranscriptItem> =
            serde_json::from_value(local_page["items"].clone())?;
        ensure!(
            local_items.len() == 10,
            "expected 10 subAgentActivity rows in agent_run_items, got {}",
            local_items.len()
        );
        world.hit("codex.subagent_activity_bounded_steps_verified");
        oracle.check_step_invariants(world)?;

        // ------------------------------------------------------------------
        // Phase 2: On-demand live child transcript pagination + fault recovery
        //          (`acp.subagent.transcript_fetch_fault`).
        // ------------------------------------------------------------------
        world.failpoints("local-server").arm(
            FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT,
            FailpointAction::FailOnce("transient codex transcript RPC fault".into()),
        );
        let fault_res = world.client_call(
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "limit": 3,
            }),
            None,
        );
        ensure!(
            fault_res.is_err(),
            "expected agent.run.transcript to surface acp.subagent.transcript_fetch_fault error"
        );
        // Verify local state is completely uncorrupted after the transient fetch fault.
        let runs_after_fault: Vec<AgentRunRecord> = serde_json::from_value(
            world.client_call(
                "agent.runs.list",
                json!({
                    "thread_id": codex_thread_id,
                    "message_id": aid1,
                    "include_nested": true,
                }),
                None,
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            runs_after_fault == runs,
            "transient transcript fetch fault corrupted agent_runs state"
        );
        world.failpoints("local-server").clear();
        world.hit("codex.subagent_transcript_fault_recovery_verified");

        // Now paginate the live child thread transcript (7 items total).
        let reqs_before_transcript = acp.state().lock().unwrap().received_requests.len();
        let page1 = world.client_call(
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "limit": 3,
            }),
            None,
        )?;
        ensure!(
            page1["source"].as_str() == Some("provider_live")
                && page1["has_more"].as_bool() == Some(true),
            "expected provider_live page1 with has_more=true, got: {page1}"
        );
        let p1_items: Vec<ChildTranscriptItem> = serde_json::from_value(page1["items"].clone())?;
        let p1_seqs: Vec<u64> = p1_items.iter().map(|i| i.sequence).collect();
        ensure!(
            p1_seqs == vec![1, 2, 3]
                && p1_items[0].kind == "user_message"
                && p1_items[1].kind == "reasoning"
                && p1_items[2].kind == "command_execution",
            "unexpected page1 items: {p1_items:?}"
        );

        // Verify exact Codex v0.174 RPC sequence (`thread/read` with `includeTurns: false`,
        // `thread/turns/list`, and `thread/items/list`).
        {
            let st = acp.state().lock().unwrap();
            let slice = &st.received_requests[reqs_before_transcript..];
            let has_read_no_turns = slice.iter().any(|(m, p)| {
                m == "thread/read"
                    && p.get("threadId").and_then(Value::as_str) == Some(child_1_tid.as_str())
                    && p.get("includeTurns").and_then(Value::as_bool) == Some(false)
            });
            let has_turns_list = slice.iter().any(|(m, p)| {
                m == "thread/turns/list"
                    && p.get("threadId").and_then(Value::as_str) == Some(child_1_tid.as_str())
            });
            let has_items_list = slice.iter().any(|(m, p)| {
                m == "thread/items/list"
                    && p.get("threadId").and_then(Value::as_str) == Some(child_1_tid.as_str())
            });
            ensure!(
                has_read_no_turns && has_turns_list && has_items_list,
                "expected thread/read(includeTurns=false) + thread/turns/list + thread/items/list, got: {slice:?}"
            );
        }

        // Forward pagination: after_sequence=3 -> [4, 5, 6] (has_more=true)
        let page2 = world.client_call(
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "after_sequence": 3,
                "limit": 3,
            }),
            None,
        )?;
        let p2_items: Vec<ChildTranscriptItem> = serde_json::from_value(page2["items"].clone())?;
        let p2_seqs: Vec<u64> = p2_items.iter().map(|i| i.sequence).collect();
        ensure!(
            page2["source"].as_str() == Some("provider_live")
                && page2["has_more"].as_bool() == Some(true)
                && p2_seqs == vec![4, 5, 6],
            "unexpected page2: {page2}"
        );

        // Forward pagination tail: after_sequence=6 -> [7] (has_more=false)
        let page3 = world.client_call(
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "after_sequence": 6,
                "limit": 3,
            }),
            None,
        )?;
        let p3_items: Vec<ChildTranscriptItem> = serde_json::from_value(page3["items"].clone())?;
        let p3_seqs: Vec<u64> = p3_items.iter().map(|i| i.sequence).collect();
        ensure!(
            page3["source"].as_str() == Some("provider_live")
                && page3["has_more"].as_bool() == Some(false)
                && p3_seqs == vec![7]
                && p3_items[0].text.as_deref() == Some("All 3 schema mismatches verified fixed."),
            "unexpected page3: {page3}"
        );

        // Backward pagination: before_sequence=5, limit=2 -> [3, 4] (has_more=true)
        let back_page = world.client_call(
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "before_sequence": 5,
                "limit": 2,
            }),
            None,
        )?;
        let back_items: Vec<ChildTranscriptItem> =
            serde_json::from_value(back_page["items"].clone())?;
        let back_seqs: Vec<u64> = back_items.iter().map(|i| i.sequence).collect();
        ensure!(
            back_page["source"].as_str() == Some("provider_live")
                && back_page["has_more"].as_bool() == Some(true)
                && back_seqs == vec![3, 4],
            "unexpected backward page: {back_page}"
        );

        world.hit("codex.subagent_transcript_pagination_verified");
        oracle.check_step_invariants(world)?;

        // ------------------------------------------------------------------
        // Phase 3: Interactive control (`steer`, `interrupt`, `cancel`, `resume`),
        //          idempotency on `client_request_key`, and terminal/generation immutability.
        // ------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "codexNotification": {
                        "method": "item/completed",
                        "params": {
                            "item": {
                                "type": "collabAgentToolCall",
                                "id": "call-spawn-2",
                                "tool": "spawnAgent",
                                "status": "completed",
                                "receiverThreadIds": [child_2_tid],
                                "agentsStates": {
                                    &child_2_tid: {
                                        "status": "running",
                                        "message": "Implementing control hooks"
                                    }
                                },
                                "prompt": "Implement interactive control",
                                "model": "gpt-5.3-codex",
                                "reasoningEffort": "medium",
                                "source": {
                                    "subAgent": {
                                        "thread_spawn": {
                                            "parent_thread_id": "",
                                            "depth": 1,
                                            "agent_path": "/root/implementer",
                                            "agent_role": "implementer",
                                            "agent_nickname": "codex-impl"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }),
                json!({
                    "codexNotification": {
                        "method": "item/agentMessage/delta",
                        "params": {
                            "itemId": "msg-codex-2",
                            "delta": "Background implementer is running."
                        }
                    }
                }),
            ],
            ..SimAcpScriptedTurn::default()
        });

        let send2 = world.client_call(
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "client_request_key": format!("codex-subagent-turn-2-{seed}"),
                "text": "Spawn live controllable codex subagent",
            }),
            None,
        )?;
        let aid2 = send2["assistant_message_id"]
            .as_str()
            .context("chat.send turn 2 must return assistant_message_id")?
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
                .any(|m| m.id == aid2 && m.status == ChatMessageStatus::Completed))
        })?;

        let runs2: Vec<AgentRunRecord> = serde_json::from_value(
            world.client_call(
                "agent.runs.list",
                json!({
                    "thread_id": codex_thread_id,
                    "message_id": aid2,
                    "include_nested": true,
                }),
                None,
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            runs2.len() == 1 && runs2[0].status == AgentRunStatus::Running,
            "expected 1 running AgentRun for child_2, got: {runs2:?}"
        );
        let run2_id = runs2[0].id.clone();

        // 3a. `steer` + idempotent replay on `client_request_key`.
        let steer_key = format!("ctrl-steer-{seed}");
        let steer1 = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "steer",
                "text": "Focus on edge cases",
                "client_request_key": steer_key,
            }),
            None,
        )?;
        ensure!(
            steer1["ok"].as_bool() == Some(true)
                && steer1["provider_result"]["method"].as_str() == Some("turn/steer"),
            "unexpected steer1 response: {steer1}"
        );
        let steer1_replay = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "steer",
                "text": "Focus on edge cases",
                "client_request_key": steer_key,
            }),
            None,
        )?;
        ensure!(
            steer1_replay == steer1,
            "steer replay must return identical cached response"
        );
        let c2_after_steer = acp
            .codex_child_thread(&child_2_tid)
            .context("child_2 missing")?;
        ensure!(
            c2_after_steer.steered_messages == vec!["Focus on edge cases".to_owned()],
            "steer idempotency violated: steered_messages={:?}",
            c2_after_steer.steered_messages
        );

        // 3b. `interrupt` + idempotent replay.
        let int_key = format!("ctrl-int-{seed}");
        let int1 = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "interrupt",
                "client_request_key": int_key,
            }),
            None,
        )?;
        ensure!(
            int1["ok"].as_bool() == Some(true)
                && int1["run"]["status"].as_str() == Some("cancelled")
                && int1["run"]["generation"].as_u64() == Some(1)
                && int1["provider_result"]["method"].as_str() == Some("turn/interrupt"),
            "unexpected interrupt response: {int1}"
        );
        let int1_replay = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "interrupt",
                "client_request_key": int_key,
            }),
            None,
        )?;
        ensure!(int1_replay == int1, "interrupt replay must be idempotent");
        ensure!(
            acp.codex_child_thread(&child_2_tid)
                .unwrap()
                .interrupted_count
                == 1,
            "interrupt must not re-fire on idempotent replay"
        );

        // 3c. Terminal immutability checks:
        // - `steer` on terminal `Cancelled` run2 MUST fail.
        let steer_on_term = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "steer",
                "text": "Should fail while cancelled",
                "client_request_key": format!("ctrl-steer-term-{seed}"),
            }),
            None,
        );
        ensure!(
            steer_on_term.is_err(),
            "steer on terminal Cancelled AgentRun must be rejected"
        );
        // - `cancel` on terminal `Completed` run1 MUST preserve `Completed`, `finished_at`, and `generation == 1`.
        let cancel_completed = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "action": "cancel",
                "client_request_key": format!("ctrl-cancel-completed-{seed}"),
            }),
            None,
        )?;
        ensure!(
            cancel_completed["ok"].as_bool() == Some(true)
                && cancel_completed["noop"].as_bool() == Some(true)
                && cancel_completed["run"]["status"].as_str() == Some("completed")
                && cancel_completed["run"]["generation"].as_u64() == Some(1)
                && cancel_completed["run"]["finished_at"].as_u64() == run1.finished_at,
            "cancel on Completed run must preserve terminal immutability: {cancel_completed}"
        );
        ensure!(
            acp.codex_child_thread(&child_1_tid)
                .unwrap()
                .unsubscribed_count
                == 0,
            "noop cancel on terminal Completed run must not invoke thread/unsubscribe"
        );

        // 3d. `resume` bumps `generation` (1 -> 2), clears `finished_at`, restores `Running`, and is idempotent.
        let resume_key = format!("ctrl-resume-{seed}");
        let resume1 = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "resume",
                "text": "Continue with verification",
                "client_request_key": resume_key,
            }),
            None,
        )?;
        ensure!(
            resume1["ok"].as_bool() == Some(true)
                && resume1["run"]["status"].as_str() == Some("running")
                && resume1["run"]["generation"].as_u64() == Some(2)
                && resume1["run"]["finished_at"].is_null()
                && resume1["provider_result"]["method"].as_str() == Some("thread/resume")
                && resume1["provider_result"]["turnId"].as_str().is_some(),
            "unexpected resume response: {resume1}"
        );
        let resume1_replay = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "resume",
                "text": "Continue with verification",
                "client_request_key": resume_key,
            }),
            None,
        )?;
        ensure!(
            resume1_replay == resume1,
            "resume replay must be idempotent"
        );
        ensure!(
            acp.codex_child_thread(&child_2_tid).unwrap().resumed_count == 1,
            "resume must not re-fire on idempotent replay"
        );

        // 3e. `cancel` on active generation 2 sends `turn/interrupt` + `thread/unsubscribe`
        //     and transitions generation 2 to `Cancelled` (idempotently).
        let cancel_key = format!("ctrl-cancel-gen2-{seed}");
        let cancel2 = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "cancel",
                "client_request_key": cancel_key,
            }),
            None,
        )?;
        ensure!(
            cancel2["ok"].as_bool() == Some(true)
                && cancel2["run"]["status"].as_str() == Some("cancelled")
                && cancel2["run"]["generation"].as_u64() == Some(2)
                && cancel2["run"]["finished_at"].is_u64()
                && cancel2["provider_result"]["method"].as_str() == Some("thread/unsubscribe"),
            "unexpected cancel response: {cancel2}"
        );
        let cancel2_replay = world.client_call(
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "cancel",
                "client_request_key": cancel_key,
            }),
            None,
        )?;
        ensure!(
            cancel2_replay == cancel2,
            "cancel replay must be idempotent"
        );
        ensure!(
            acp.codex_child_thread(&child_2_tid)
                .unwrap()
                .unsubscribed_count
                == 1,
            "cancel must not re-fire on idempotent replay"
        );

        world.hit("codex.subagent_control_idempotency_and_immutability_verified");
        oracle.check_step_invariants(world)?;
        world.heal_and_quiesce(5_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
