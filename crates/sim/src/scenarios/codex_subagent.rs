//! Named DST scenario: `codex_subagent`.
//!
//! Exercises the native Codex (`codex app-server` v0.174) subagent protocol end-to-end over
//! real [`canban_acp::CodexAppServerSession`] + `tokio::io::duplex` + `AppServer` + SQLite +
//! framed JSON-RPC (`serve_local_stream`):
//! 1. **Codex identity invariant & authentic v0.174 wire schemas**: real `thread/started`
//!    (`thread.source.subAgent.thread_spawn`) + `spawnAgent` (`item/started` with empty
//!    `receiverThreadIds` followed by `item/completed` with `receiverThreadIds`) -> `sendInput` ->
//!    `wait` -> `closeAgent` targeting the same `receiverThreadId` produces **exactly 1** depth-1
//!    `AgentRun` row and **1** inline `ChatContentPart::Subagent`, preserves `Completed` over
//!    subsequent `closeAgent` (`shutdown`), ignores dead/nonexistent notifications
//!    (`item/collabAgentToolCall/delta`, `subagent/update`), and isolates child `turn/completed`
//!    emitted mid-parent-turn so it never terminates the parent turn.
//! 2. **Nested depth-2 subagent & multi-receiver `collabAgentToolCall` + lifecycle notifications**:
//!    - Depth-1 child spawns a depth-2 grandchild (`senderThreadId == child_1`), preserving
//!      `parent_run_id` + `depth == 2` in DB while incrementing `nested_run_count` on the depth-1
//!      inline `Subagent` part.
//!    - Multi-receiver `wait` (`receiverThreadIds.len() == 3`) verifies `CollabAgentStatus`
//!      `errored`, `interrupted`, and `notFound`, plus `thread/status/changed` and `thread/closed`.
//! 3. **`subAgentActivity` streaming & inline cap**: 10 distinct `subAgentActivity` items
//!    (including `item/started` + `item/completed` dedup) stream into `agent_run_items` with
//!    `step_count == 10` while inline `Subagent.steps.len() <= 8` (`MAX_INLINE_SUBAGENT_STEPS`).
//! 4. **On-demand child transcript pagination & fault recovery**: `agent.run.transcript`
//!    (`prefer_live: true`) calls `thread/read` (`includeTurns: false`), `thread/turns/list`
//!    (initial page), and paginated `thread/items/list` with monotonic sequences across opaque
//!    `next_cursor` replay (`codex:<base>:<wire>`), `after_sequence`, and `before_sequence`, and
//!    handles `acp.subagent.transcript_fetch_fault` gracefully without corrupting DB state.
//! 5. **Interactive control (`steer`, `interrupt`, `cancel`, `resume`), child-stream isolation &
//!    idle-parent backpressure safety**: verifies `turn/steer`, `turn/interrupt` (active-only),
//!    `thread/unsubscribe`, `thread/resume` + `turn/start`, idempotency on `client_request_key`,
//!    terminal/generation immutability, rejection of `resume` on already-`Running`, and a 600-event
//!    resumed-child stream burst while parent is idle (> `EVENT_CHANNEL_CAPACITY = 512`) causing
//!    zero `run_reader` deadlock and zero leakage into parent `ChatMessage`.

use anyhow::{Context, Result, ensure};
use canban_acp::{AgentRunOrigin, AgentRunStatus, SubagentVisibilityTier};
use canban_bots::{
    AgentRunRecord, ChatContentPart, ChatMessage, ChatMessageStatus, ChildTranscriptItem,
    MAX_INLINE_SUBAGENT_STEPS,
};
use canban_types::{FailpointAction, unqualified_entity_id};
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT, SimAcpScriptedTurn, SimCodexChildThread,
        SimCodexChildTurn,
    },
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const REMOTE_HOST: &str = "remote-a";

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

pub const CODEX_SUBAGENT_REQUIRED_COVERAGE: &[&str] = &[
    "codex.subagent_identity_dedup_verified",
    "codex.subagent_activity_bounded_steps_verified",
    "codex.subagent_nested_and_multi_receiver_verified",
    "codex.subagent_transcript_pagination_verified",
    "codex.subagent_transcript_fault_recovery_verified",
    "codex.subagent_control_idempotency_and_immutability_verified",
    "codex.subagent_child_stream_isolation_verified",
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
    cfg.remote_hosts = vec![REMOTE_HOST.into()];

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;
        // [B-SETUP] attach scripted Codex transport on remote-a
        let acp = world
            .acp(REMOTE_HOST)
            .context("remote-a SimAcpTransport missing")?;

        // Create a native Codex conversation thread on remote-a over Noise_XX + zstd + yamux.
        let conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Codex Subagent DST",
                "acp_agent": "codex",
            }),
        )?;
        let codex_thread_id = conv["thread"]["id"]
            .as_str()
            .context("chat.thread.create must return thread.id")?
            .to_owned();
        let raw_codex_thread_id = unqualified_entity_id(&codex_thread_id).to_owned();

        let child_1_tid = format!("thr-codex-child-1-{seed}");
        let grandchild_1_tid = format!("thr-codex-grandchild-1-{seed}");
        let child_2_tid = format!("thr-codex-child-2-{seed}");
        let child_3_tid = format!("thr-codex-child-idle-{seed}");
        let child_err_tid = format!("thr-codex-err-{seed}");
        let child_int_tid = format!("thr-codex-int-{seed}");
        let child_nf_tid = format!("thr-codex-nf-{seed}");
        let child_closed_tid = format!("thr-codex-closed-{seed}");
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
            // Emit 600 child-thread notifications (> EVENT_CHANNEL_CAPACITY = 512) when resumed
            // while parent is idle to prove zero `run_reader` deadlock and zero parent leakage.
            emit_stream_burst_on_start: 600,
            ..SimCodexChildThread::default()
        });

        // Child 3 has only a completed turn (no inProgress turn) to verify active-only `Interrupt`.
        acp.register_codex_child_thread(SimCodexChildThread {
            thread_id: child_3_tid.clone(),
            parent_thread_id: None,
            depth: 1,
            agent_role: Some("observer".to_owned()),
            model: Some("gpt-5.3-codex".to_owned()),
            status: "idle".to_owned(),
            turns: vec![SimCodexChildTurn {
                id: "child3-turn-1".to_owned(),
                status: "completed".to_owned(),
            }],
            items: Vec::new(),
            ..SimCodexChildThread::default()
        });

        // ------------------------------------------------------------------
        // Phase 1: Authentic Codex v0.174 wire schemas (`thread/started` + `collabAgentToolCall`
        //          with NO fictional `source` field) + identity dedup + 10 `subAgentActivity`
        //          items + depth-2 nested child + child `turn/completed` isolation + dead
        //          notifications ignored.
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
            //     emit a duplicate AgentRun keyed by `call-spawn-1`). Strictly real v0.174 fields.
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
                            "reasoningEffort": "high"
                        }
                    }
                }
            }),
            // 1b. Real Codex v0.174 `thread/started` carrying `source.subAgent.thread_spawn`.
            json!({
                "codexNotification": {
                    "method": "thread/started",
                    "params": {
                        "thread": {
                            "id": child_1_tid,
                            "parentThreadId": "",
                            "agentRole": "reviewer",
                            "agentNickname": "codex-rev",
                            "model": "gpt-5.3-codex",
                            "reasoningEffort": "high",
                            "status": { "type": "notLoaded" },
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
            // 1c. `spawnAgent` item/completed assigning `receiverThreadIds: [child_1_tid]` with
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
            // 1d. `sendInput` targeting the SAME `receiverThreadId` (must update the SAME AgentRun,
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
            // 1e. Child-thread `item/agentMessage/delta` & `item/started` commandExecution emitted
            //     mid-parent-turn MUST NOT leak into parent `ChatMessage`.
            json!({
                "codexNotification": {
                    "method": "item/agentMessage/delta",
                    "params": {
                        "threadId": child_1_tid,
                        "turnId": "child-turn-1",
                        "itemId": "child-leak-msg-1",
                        "delta": "LEAKED_CHILD_TEXT_MUST_NOT_APPEAR_IN_PARENT"
                    }
                }
            }),
            json!({
                "codexNotification": {
                    "method": "item/started",
                    "params": {
                        "threadId": child_1_tid,
                        "turnId": "child-turn-1",
                        "item": {
                            "type": "commandExecution",
                            "id": "child-leak-cmd-1",
                            "command": "LEAKED_CHILD_CMD"
                        }
                    }
                }
            }),
            // 1f. Depth-2 nested subagent spawned BY `child_1_tid` (`senderThreadId == child_1_tid`
            //     and `params.threadId == child_1_tid`). Verifies M3 (`parentThreadId` preserved!).
            json!({
                "codexNotification": {
                    "method": "item/completed",
                    "params": {
                        "threadId": child_1_tid,
                        "turnId": "child-turn-1",
                        "item": {
                            "type": "collabAgentToolCall",
                            "id": "call-spawn-grandchild-1",
                            "tool": "spawnAgent",
                            "status": "completed",
                            "senderThreadId": child_1_tid,
                            "receiverThreadIds": [grandchild_1_tid],
                            "agentsStates": {
                                &grandchild_1_tid: {
                                    "status": "completed",
                                    "message": "Grandchild schema cross-check done"
                                }
                            },
                            "prompt": "Verify nested depth-2 correlation",
                            "model": "gpt-5.3-codex"
                        }
                    }
                }
            }),
        ];

        // 1g. Emit 10 distinct `subAgentActivity` items (first one with both `item/started` and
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

        // 1h. Child `turn/completed` emitted MID-parent-turn MUST NOT prematurely complete the
        //     parent turn (the subsequent `wait`, `closeAgent`, and final reply must still land!).
        turn1_updates.push(json!({
            "codexNotification": {
                "method": "turn/completed",
                "params": {
                    "threadId": child_1_tid,
                    "turn": {
                        "id": "child-turn-2",
                        "status": "completed"
                    }
                }
            }
        }));

        // 1i. `wait` completes with `agentsStates[child_1_tid].status == "completed"`.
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

        // 1j. `closeAgent` shuts down the child thread (`agentsStates[child_1_tid].status == "shutdown"`).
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

        // Final assistant reply AFTER child `turn/completed` to prove parent turn stayed alive.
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

        let send1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "client_request_key": format!("codex-subagent-turn-1-{seed}"),
                "text": "Spawn codex reviewer and audit subagent wiring",
            }),
        )?;
        let aid1 = send1["assistant_message_id"]
            .as_str()
            .context("chat.send must return assistant_message_id")?
            .to_owned();
        let raw_aid1 = unqualified_entity_id(&aid1).to_owned();

        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for turn 1 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_codex_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid1 && m.status == ChatMessageStatus::Completed))
        })?;

        // Check depth-1 runs (`include_nested: false`) -> MUST be exactly 1 (child_1_tid).
        let top_runs_res = remote_call(
            world,
            "agent.runs.list",
            json!({
                "thread_id": codex_thread_id,
                "message_id": aid1,
                "include_nested": false,
            }),
        )?;
        let top_runs: Vec<AgentRunRecord> = serde_json::from_value(top_runs_res["runs"].clone())?;
        ensure!(
            top_runs.len() == 1,
            "Codex identity invariant violated: expected exactly 1 depth-1 AgentRun for spawnAgent+sendInput+wait+closeAgent (and 0 for dead notifications), got {}: {top_runs:?}",
            top_runs.len()
        );
        let run1 = &top_runs[0];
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
                && run1.depth == 1
                && run1.parent_run_id.is_none()
                && run1.generation == 1
                && run1.finished_at.is_some(),
            "unexpected AgentRunRecord for child_1: {run1:?}"
        );

        // Check all runs (`include_nested: true`) -> MUST be exactly 2 (child_1 + depth-2 grandchild_1).
        let all_runs_res = remote_call(
            world,
            "agent.runs.list",
            json!({
                "thread_id": codex_thread_id,
                "message_id": aid1,
                "include_nested": true,
            }),
        )?;
        let all_runs: Vec<AgentRunRecord> = serde_json::from_value(all_runs_res["runs"].clone())?;
        ensure!(
            all_runs.len() == 2,
            "expected exactly 2 runs (child_1 + nested grandchild_1), got {}: {all_runs:?}",
            all_runs.len()
        );
        let grandchild_run = all_runs
            .iter()
            .find(|r| r.provider_run_key == grandchild_1_tid)
            .context("depth-2 grandchild AgentRun missing")?;
        ensure!(
            grandchild_run.depth == 2
                && grandchild_run
                    .parent_run_id
                    .as_deref()
                    .map(unqualified_entity_id)
                    == Some(unqualified_entity_id(&run1.id))
                && grandchild_run.status == AgentRunStatus::Completed
                && grandchild_run.summary.as_deref() == Some("Grandchild schema cross-check done"),
            "unexpected depth-2 grandchild run: {grandchild_run:?}"
        );
        world.hit("codex.subagent_identity_dedup_verified");
        world.hit("codex.subagent_dead_notifications_ignored");

        let msgs1: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": codex_thread_id, "limit": 20 }),
            )?["messages"]
                .clone(),
        )?;
        let assistant1 = msgs1
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_aid1)
            .context("assistant1 message missing")?;
        // Verify child stream isolation & parent turn survival past child `turn/completed`.
        let assistant1_json = serde_json::to_string(&assistant1.parts)?;
        ensure!(
            assistant1_json.contains("Codex reviewer completed the protocol audit.")
                && !assistant1_json.contains("LEAKED_CHILD_TEXT")
                && !assistant1_json.contains("LEAKED_CHILD_CMD"),
            "parent message leaked child stream or missed final reply: {assistant1_json}"
        );
        let subagent_parts: Vec<&ChatContentPart> = assistant1
            .parts
            .iter()
            .filter(|p| matches!(p, ChatContentPart::Subagent { .. }))
            .collect();
        ensure!(
            subagent_parts.len() == 1,
            "expected exactly 1 flat inline Subagent part, got {}: {:?}",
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
                nested_run_count,
                ..
            } => {
                ensure!(
                    id == &child_1_tid
                        && child_session_id.as_deref() == Some(child_1_tid.as_str())
                        && status == "completed"
                        && *has_transcript
                        && *step_count == 10
                        && steps.len() == MAX_INLINE_SUBAGENT_STEPS
                        && *nested_run_count == 1,
                    "inline Subagent projection mismatch: id={id}, status={status}, step_count={step_count}, inline_steps={}, nested={nested_run_count}",
                    steps.len()
                );
            }
            _ => unreachable!(),
        }

        // Verify local DB transcript holds all 10 deduplicated `subAgentActivity` items.
        let local_page = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "limit": 20,
            }),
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
        // Phase 2: On-demand live child transcript pagination (opaque `next_cursor` replay +
        //          `after_sequence` + `before_sequence`) & `acp.subagent.transcript_fetch_fault`.
        // ------------------------------------------------------------------
        // [B-SETUP] arm transcript fetch fault on remote-a
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SUBAGENT_TRANSCRIPT_FETCH_FAULT,
            FailpointAction::FailOnce("transient codex transcript RPC fault".into()),
        );
        let fault_res = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "limit": 3,
            }),
        );
        ensure!(
            fault_res.is_err(),
            "expected agent.run.transcript to surface acp.subagent.transcript_fetch_fault error"
        );
        let runs_after_fault: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({
                    "thread_id": codex_thread_id,
                    "message_id": aid1,
                    "include_nested": true,
                }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            runs_after_fault == all_runs,
            "transient transcript fetch fault corrupted agent_runs state"
        );
        world.failpoints(REMOTE_HOST).clear();
        world.hit("codex.subagent_transcript_fault_recovery_verified");

        // Page 1 (initial): verifies `thread/read(includeTurns=false)` + `thread/turns/list` + `thread/items/list`.
        let reqs_before_transcript = acp.state().lock().unwrap().received_requests.len();
        let page1 = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "limit": 3,
            }),
        )?;
        let p1_cursor = page1["next_cursor"]
            .as_str()
            .context("page1 must return next_cursor")?
            .to_owned();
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

        // Page 2 via opaque `next_cursor` replay -> MUST yield monotonic `[4, 5, 6]` (NOT `[1, 2, 3]`)
        // AND must NOT issue a redundant `thread/turns/list` RPC.
        let reqs_before_cursor_p2 = acp.state().lock().unwrap().received_requests.len();
        let page2_cur = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "cursor": p1_cursor,
                "limit": 3,
            }),
        )?;
        let p2_cur_items: Vec<ChildTranscriptItem> =
            serde_json::from_value(page2_cur["items"].clone())?;
        let p2_cur_seqs: Vec<u64> = p2_cur_items.iter().map(|i| i.sequence).collect();
        let p2_cursor = page2_cur["next_cursor"]
            .as_str()
            .context("page2_cur must return next_cursor")?
            .to_owned();
        ensure!(
            page2_cur["source"].as_str() == Some("provider_live")
                && page2_cur["has_more"].as_bool() == Some(true)
                && p2_cur_seqs == vec![4, 5, 6],
            "opaque cursor page2 failed monotonic sequence invariant: {page2_cur}"
        );
        {
            let st = acp.state().lock().unwrap();
            let slice = &st.received_requests[reqs_before_cursor_p2..];
            ensure!(
                !slice.iter().any(|(m, _)| m == "thread/turns/list"),
                "paginated cursor fetch must not issue redundant thread/turns/list: {slice:?}"
            );
        }

        // Page 3 via opaque `next_cursor` replay -> `[7]`, `has_more == false`, `next_cursor == null`.
        let page3_cur = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "cursor": p2_cursor,
                "limit": 3,
            }),
        )?;
        let p3_cur_items: Vec<ChildTranscriptItem> =
            serde_json::from_value(page3_cur["items"].clone())?;
        let p3_cur_seqs: Vec<u64> = p3_cur_items.iter().map(|i| i.sequence).collect();
        ensure!(
            page3_cur["source"].as_str() == Some("provider_live")
                && page3_cur["has_more"].as_bool() == Some(false)
                && page3_cur["next_cursor"].is_null()
                && p3_cur_seqs == vec![7]
                && p3_cur_items[0].text.as_deref()
                    == Some("All 3 schema mismatches verified fixed."),
            "opaque cursor page3 mismatch: {page3_cur}"
        );

        // Sequence-anchored pagination: `after_sequence=3` -> `[4, 5, 6]` and `before_sequence=5` -> `[3, 4]`.
        let after_page = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "after_sequence": 3,
                "limit": 3,
            }),
        )?;
        let after_seqs: Vec<u64> =
            serde_json::from_value::<Vec<ChildTranscriptItem>>(after_page["items"].clone())?
                .into_iter()
                .map(|i| i.sequence)
                .collect();
        ensure!(
            after_seqs == vec![4, 5, 6] && after_page["has_more"].as_bool() == Some(true),
            "after_sequence pagination mismatch: {after_page}"
        );

        let back_page = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "before_sequence": 5,
                "limit": 2,
            }),
        )?;
        let back_seqs: Vec<u64> =
            serde_json::from_value::<Vec<ChildTranscriptItem>>(back_page["items"].clone())?
                .into_iter()
                .map(|i| i.sequence)
                .collect();
        ensure!(
            back_page["source"].as_str() == Some("provider_live")
                && back_page["has_more"].as_bool() == Some(true)
                && back_seqs == vec![3, 4],
            "unexpected backward page: {back_page}"
        );

        // Beyond-end `after_sequence` must return empty items with `has_more == false` and `next_cursor == null`.
        let past_end = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "prefer_live": true,
                "after_sequence": 5000,
                "limit": 3,
            }),
        )?;
        ensure!(
            past_end["items"].as_array().is_some_and(Vec::is_empty)
                && past_end["has_more"].as_bool() == Some(false)
                && past_end["next_cursor"].is_null(),
            "past-end after_sequence must not return has_more=true with empty items: {past_end}"
        );

        world.hit("codex.subagent_transcript_pagination_verified");
        oracle.check_step_invariants(world)?;

        // ------------------------------------------------------------------
        // Phase 3: Multi-receiver `collabAgentToolCall` (`errored`, `interrupted`, `notFound`),
        //          `thread/status/changed`, `thread/closed`, and spawning controllable children.
        // ------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                // Real `thread/started` for child_2 (running) and child_3 (idle) and child_closed.
                json!({
                    "codexNotification": {
                        "method": "thread/started",
                        "params": {
                            "thread": {
                                "id": child_2_tid,
                                "parentThreadId": "",
                                "agentRole": "implementer",
                                "agentNickname": "codex-impl",
                                "model": "gpt-5.3-codex",
                                "reasoningEffort": "medium",
                                "status": { "type": "active", "activeFlags": [] },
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
                                "reasoningEffort": "medium"
                            }
                        }
                    }
                }),
                // child_3 transitions active -> idle via `thread/status/changed` -> `Waiting`.
                json!({
                    "codexNotification": {
                        "method": "thread/started",
                        "params": {
                            "thread": {
                                "id": child_3_tid,
                                "parentThreadId": "",
                                "agentRole": "observer",
                                "model": "gpt-5.3-codex",
                                "status": { "type": "active", "activeFlags": [] },
                                "source": {
                                    "subAgent": {
                                        "thread_spawn": {
                                            "parent_thread_id": "",
                                            "depth": 1,
                                            "agent_role": "observer"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }),
                json!({
                    "codexNotification": {
                        "method": "thread/status/changed",
                        "params": {
                            "threadId": child_3_tid,
                            "status": { "type": "idle" }
                        }
                    }
                }),
                // child_closed transitions active -> `thread/closed` -> `Cancelled`.
                json!({
                    "codexNotification": {
                        "method": "thread/started",
                        "params": {
                            "thread": {
                                "id": child_closed_tid,
                                "parentThreadId": "",
                                "agentRole": "cleaner",
                                "status": { "type": "active", "activeFlags": [] },
                                "source": {
                                    "subAgent": {
                                        "thread_spawn": {
                                            "parent_thread_id": "",
                                            "depth": 1,
                                            "agent_role": "cleaner"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }),
                json!({
                    "codexNotification": {
                        "method": "thread/closed",
                        "params": {
                            "threadId": child_closed_tid
                        }
                    }
                }),
                // Multi-receiver `wait` covering `errored`, `interrupted`, and `notFound` in 1 call.
                json!({
                    "codexNotification": {
                        "method": "item/completed",
                        "params": {
                            "item": {
                                "type": "collabAgentToolCall",
                                "id": "call-wait-multi",
                                "tool": "wait",
                                "status": "completed",
                                "receiverThreadIds": [child_err_tid, child_int_tid, child_nf_tid],
                                "agentsStates": {
                                    &child_err_tid: {
                                        "status": "errored",
                                        "message": "Child compilation failed"
                                    },
                                    &child_int_tid: {
                                        "status": "interrupted"
                                    },
                                    &child_nf_tid: {
                                        "status": "notFound",
                                        "message": "Worker thread expired"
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

        let send2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "client_request_key": format!("codex-subagent-turn-2-{seed}"),
                "text": "Spawn live controllable codex subagents and multi-receiver fanout",
            }),
        )?;
        let aid2 = send2["assistant_message_id"]
            .as_str()
            .context("chat.send turn 2 must return assistant_message_id")?
            .to_owned();
        let raw_aid2 = unqualified_entity_id(&aid2).to_owned();

        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for turn 2 completion
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_codex_thread_id, "limit": 20 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid2 && m.status == ChatMessageStatus::Completed))
        })?;

        let runs2: Vec<AgentRunRecord> = serde_json::from_value(
            remote_call(
                world,
                "agent.runs.list",
                json!({
                    "thread_id": codex_thread_id,
                    "message_id": aid2,
                    "include_nested": true,
                }),
            )?["runs"]
                .clone(),
        )?;
        let find_run = |key: &str| -> Result<&AgentRunRecord> {
            runs2
                .iter()
                .find(|r| r.provider_run_key == key)
                .with_context(|| format!("missing AgentRun for key '{key}' in {runs2:?}"))
        };
        let run2 = find_run(&child_2_tid)?;
        let run3 = find_run(&child_3_tid)?;
        let run_closed = find_run(&child_closed_tid)?;
        let run_err = find_run(&child_err_tid)?;
        let run_int = find_run(&child_int_tid)?;
        let run_nf = find_run(&child_nf_tid)?;
        ensure!(
            run2.status == AgentRunStatus::Running
                && run3.status == AgentRunStatus::Waiting
                && run_closed.status == AgentRunStatus::Cancelled
                && run_err.status == AgentRunStatus::Failed
                && run_err.error.as_deref() == Some("Child compilation failed")
                && run_int.status == AgentRunStatus::Cancelled
                && run_nf.status == AgentRunStatus::Failed
                && run_nf.error.as_deref() == Some("Worker thread expired"),
            "multi-receiver / status / closed mapping mismatch: runs2={runs2:?}"
        );
        world.hit("codex.subagent_nested_and_multi_receiver_verified");
        let run2_id = run2.id.clone();
        let run3_id = run3.id.clone();

        // ------------------------------------------------------------------
        // Phase 4: Interactive control (`steer`, `interrupt`, `cancel`, `resume`),
        //          idempotency, terminal/generation immutability, active-only interrupt,
        //          and 600-notification child stream burst while parent is idle.
        // ------------------------------------------------------------------

        // 4a. `resume` on an already-`Running` run MUST be rejected without bumping generation.
        let resume_while_running = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "resume",
                "client_request_key": format!("ctrl-resume-running-{seed}"),
            }),
        );
        ensure!(
            resume_while_running.is_err(),
            "resume on already-Running AgentRun must be rejected"
        );

        // 4b. `interrupt` on idle `child_3` (no `inProgress` turn) returns `noop: true` without
        //     sending a bogus `turn/interrupt` for a completed turn.
        let int_idle = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run3_id,
                "action": "interrupt",
                "client_request_key": format!("ctrl-int-idle-{seed}"),
            }),
        )?;
        ensure!(
            int_idle["ok"].as_bool() == Some(true)
                && int_idle["provider_result"]["noop"].as_bool() == Some(true)
                && acp
                    .codex_child_thread(&child_3_tid)
                    .unwrap()
                    .interrupted_count
                    == 0,
            "interrupt on idle child must be provider noop without calling turn/interrupt: {int_idle}"
        );

        // 4c. `steer` + idempotent replay on `client_request_key`.
        let steer_key = format!("ctrl-steer-{seed}");
        let steer1 = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "steer",
                "text": "Focus on edge cases",
                "client_request_key": steer_key,
            }),
        )?;
        ensure!(
            steer1["ok"].as_bool() == Some(true)
                && steer1["provider_result"]["method"].as_str() == Some("turn/steer"),
            "unexpected steer1 response: {steer1}"
        );
        let steer1_replay = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "steer",
                "text": "Focus on edge cases",
                "client_request_key": steer_key,
            }),
        )?;
        ensure!(
            steer1_replay == steer1,
            "steer replay must return identical cached response"
        );
        // Verify Codex `turn/steer` forwarded `_meta.canban.client_request_key` into
        // `SimAcpSteerTelemetry` (making global zero-duplicate steer oracle non-vacuous for Codex).
        let codex_steers = acp.steer_telemetry();
        let matching_steers = codex_steers
            .iter()
            .filter(|s| {
                s.child_session_id == child_2_tid
                    && s.client_request_key.as_deref() == Some(steer_key.as_str())
            })
            .count();
        ensure!(
            matching_steers == 1,
            "expected exactly 1 Codex turn/steer telemetry with client_request_key='{steer_key}' (got {matching_steers}, total={})",
            codex_steers.len()
        );
        // Conflicting payload with the same `client_request_key` must be rejected.
        let steer1_conflict = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "steer",
                "text": "Different payload",
                "client_request_key": steer_key,
            }),
        );
        ensure!(
            steer1_conflict.is_err(),
            "conflicting client_request_key payload must be rejected"
        );
        let c2_after_steer = acp
            .codex_child_thread(&child_2_tid)
            .context("child_2 missing")?;
        ensure!(
            c2_after_steer.steered_messages == vec!["Focus on edge cases".to_owned()],
            "steer idempotency violated: steered_messages={:?}",
            c2_after_steer.steered_messages
        );

        // 4d. `interrupt` + idempotent replay.
        let int_key = format!("ctrl-int-{seed}");
        let int1 = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "interrupt",
                "client_request_key": int_key,
            }),
        )?;
        ensure!(
            int1["ok"].as_bool() == Some(true)
                && int1["run"]["status"].as_str() == Some("cancelled")
                && int1["run"]["generation"].as_u64() == Some(1)
                && int1["provider_result"]["method"].as_str() == Some("turn/interrupt"),
            "unexpected interrupt response: {int1}"
        );
        let int1_replay = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "interrupt",
                "client_request_key": int_key,
            }),
        )?;
        ensure!(int1_replay == int1, "interrupt replay must be idempotent");
        ensure!(
            acp.codex_child_thread(&child_2_tid)
                .unwrap()
                .interrupted_count
                == 1,
            "interrupt must not re-fire on idempotent replay"
        );

        // 4e. Terminal immutability checks:
        let steer_on_term = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "steer",
                "text": "Should fail while cancelled",
                "client_request_key": format!("ctrl-steer-term-{seed}"),
            }),
        );
        ensure!(
            steer_on_term.is_err(),
            "steer on terminal Cancelled AgentRun must be rejected"
        );
        let cancel_completed = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run1.id,
                "action": "cancel",
                "client_request_key": format!("ctrl-cancel-completed-{seed}"),
            }),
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

        // 4f. `resume` bumps `generation` (1 -> 2), triggers 600 child streaming notifications while
        //     parent is idle (> EVENT_CHANNEL_CAPACITY = 512), and must NOT deadlock `run_reader`
        //     or leak into parent chat!
        let resume_key = format!("ctrl-resume-{seed}");
        let resume1 = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "resume",
                "text": "Continue with verification",
                "client_request_key": resume_key,
            }),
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
        // Step the simulation so all 600 child streaming notifications flow into `run_reader`
        // while the parent session has no active turn draining `event_rx`.
        for _ in 0..10 {
            world.step_once()?;
        }
        let resume1_replay = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "resume",
                "text": "Continue with verification",
                "client_request_key": resume_key,
            }),
        )?;
        ensure!(
            resume1_replay == resume1,
            "resume replay must be idempotent"
        );
        ensure!(
            acp.codex_child_thread(&child_2_tid).unwrap().resumed_count == 1,
            "resume must not re-fire on idempotent replay"
        );

        // Prove `run_reader` is NOT deadlocked after 600 idle-parent child notifications:
        // both live `agent.run.transcript` and `agent.run.control(Cancel)` succeed immediately!
        let c2_live_transcript = remote_call(
            world,
            "agent.run.transcript",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "prefer_live": true,
                "limit": 20,
            }),
        )?;
        ensure!(
            c2_live_transcript["source"].as_str() == Some("provider_live")
                && c2_live_transcript["items"]
                    .as_array()
                    .is_some_and(|arr| arr.len() >= 3),
            "expected live child_2 transcript to remain responsive after 600-event child burst: {c2_live_transcript}"
        );

        // 4g. `cancel` on active generation 2 sends `turn/interrupt` + `thread/unsubscribe`
        //     and transitions generation 2 to `Cancelled` (idempotently).
        let cancel_key = format!("ctrl-cancel-gen2-{seed}");
        let cancel2 = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "cancel",
                "client_request_key": cancel_key,
            }),
        )?;
        ensure!(
            cancel2["ok"].as_bool() == Some(true)
                && cancel2["run"]["status"].as_str() == Some("cancelled")
                && cancel2["run"]["generation"].as_u64() == Some(2)
                && cancel2["run"]["finished_at"].is_u64()
                && cancel2["provider_result"]["method"].as_str() == Some("thread/unsubscribe"),
            "unexpected cancel response: {cancel2}"
        );
        let cancel2_replay = remote_call(
            world,
            "agent.run.control",
            json!({
                "thread_id": codex_thread_id,
                "run_id": run2_id,
                "action": "cancel",
                "client_request_key": cancel_key,
            }),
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

        // Verify ZERO child streaming notifications leaked into any parent message.
        let final_msgs = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": codex_thread_id, "limit": 20 }),
        )?;
        let final_msgs_str = serde_json::to_string(&final_msgs)?;
        ensure!(
            !final_msgs_str.contains("child-stream-chunk-")
                && !final_msgs_str.contains("echo child-isolated")
                && !final_msgs_str.contains("child private plan"),
            "resumed child notifications leaked into parent chat messages"
        );

        world.hit("codex.subagent_child_stream_isolation_verified");
        world.hit("codex.subagent_control_idempotency_and_immutability_verified");
        oracle.check_step_invariants(world)?;
        world.heal_and_quiesce(5_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
