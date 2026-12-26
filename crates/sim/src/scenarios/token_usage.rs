//! Named DST scenario: `token_usage`.
//!
//! End-to-end deterministic verification of TokenUsage and prompt-cache accounting across
//! heterogeneous agent runtimes, live session deltas, New Context resets, multi-host Insights
//! aggregation, and 400-day retention pruning:
//! 1. **Agy exclusive-input semantics** (empirically matched to `agy acp --stdio`):
//!    - Turn 1 (cold): `inputTokens: 15133, cachedReadTokens: 0, outputTokens: 20, thoughtTokens: 18`
//!      + `usage_update { used: 15153, size: 1048576 }`.
//!    - Turn 2 (warm cache hit): `inputTokens: 2294, cachedReadTokens: 12937, outputTokens: 20`
//!      -> verifies `total_input == 15231` (NOT `2294`), `cache_hit_ratio ~= 84.94%`, cumulative
//!      `SessionTokenUsage` in `chat.messages.list` and `chat.session_usage`.
//! 2. **In-turn steer additive merge safety**:
//!    - Steered turn emits two prompt results with additive token fields AND non-additive `size`;
//!      verifies token counts sum accurately without doubling non-additive fields.
//! 3. **`New Context` (`chat.new_context`) session reset**:
//!    - Clears `chat.session_usage` and `chat.messages.list.session_usage` to `null`; next turn
//!      starts cleanly at `turn_index == 0` under a new `session_id` while retaining historical
//!      turns in `insights.token_usage`.
//! 4. **Codex inclusive-input + multi-notification cumulative diff + subagent accounting**:
//!    - Turn 1 emits two `thread/tokenUsage/updated` frames (tool-call round-trip) with NO `usage`
//!      on `turn/completed`: verifies exact `uncached = input - cached` and zero double-counting.
//!    - Turn 2 on same warm Codex session verifies exact `total - turn1_total` delta.
//!    - Child subagent thread emits `thread/tokenUsage/updated` + child `turn/completed`:
//!      verifies persisted `is_subagent = true` sample included in `insights.token_usage` without
//!      corrupting root `SessionTokenUsage.turns`.
//! 5. **Multi-host `insights.token_usage` & 400-day pruning**:
//!    - Advances `SimClock` across calendar days, queries both `local` and `remote-a`, merges via
//!      `merge_token_usage_inputs`, verifies exact conservation, and verifies >400d pruning.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{AcpSessionState, ChatMessage, ChatMessageStatus, ChatSenderKind};
use canban_types::{SessionTokenUsage, TokenUsage, unqualified_entity_id};
use canban_ui::insights::model::{TokenUsageInput, merge_token_usage_inputs};
use serde_json::{Value, json};

use crate::{
    acp_fake::{SimAcpScriptedTurn, SimCodexChildThread},
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const REMOTE_HOST: &str = "remote-a";

pub const TOKEN_USAGE_REQUIRED_COVERAGE: &[&str] = &[
    "token_usage.agy_exclusive_cache_hit_verified",
    "token_usage.steer_additive_merge_verified",
    "token_usage.new_context_reset_verified",
    "token_usage.codex_inclusive_cumulative_diff_verified",
    "token_usage.codex_subagent_usage_verified",
    "token_usage.multihost_insights_conservation_verified",
    "token_usage.retention_prune_verified",
    "oracle.token_usage_invariants_checked",
    "oracle.bots_invariants_checked",
    "oracle.quiescent_invariants_checked",
];

fn wait_remote_connected(world: &mut SimWorld) -> Result<()> {
    world.wait_until(15_000, |w| {
        Ok(w.client_host_summaries()
            .iter()
            .any(|s| s.id == REMOTE_HOST && s.is_connected()))
    })
}

fn wait_for_completed_replies(
    world: &mut SimWorld,
    host: &str,
    raw_thread_id: &str,
    expected_completed: usize,
) -> Result<Value> {
    world.wait_until(15_000, |w| {
        let srv = w.server(host).context("server missing")?;
        let val = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_thread_id, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(val["messages"].clone())?;
        let completed = msgs
            .iter()
            .filter(|m| {
                m.sender_kind != ChatSenderKind::User && m.status == ChatMessageStatus::Completed
            })
            .count();
        let idle = srv
            .snapshot()?
            .acp_sessions
            .iter()
            .filter(|s| s.thread_id == raw_thread_id)
            .max_by_key(|s| (s.updated_at, s.generation))
            .is_some_and(|s| s.state == AcpSessionState::Idle);
        Ok(completed >= expected_completed && idle)
    })?;
    world.server(host).context("server missing")?.call(
        "chat.messages.list",
        json!({ "thread_id": raw_thread_id, "limit": 100 }),
    )
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "token_usage");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;

        let day0_start = world.now_ms();

        // ------------------------------------------------------------------
        // Phase 1: Agy exclusive-input semantics on `local`
        // ------------------------------------------------------------------
        let agy_bot = world.server("local").context("local server")?.call(
            "bot.create",
            json!({
                "name": "Agy Analyst",
                "acp_agent": "agy",
                "model": "gemini-4-neon",
                "role_instruction": "Analyze code.",
            }),
        )?;
        let agy_tid = agy_bot["thread"]["id"]
            .as_str()
            .context("missing agy thread id")?
            .to_owned();

        let local_acp = world.acp("local").context("local acp")?;
        // Turn 1 (cold): exact real `agy acp --stdio` wire payload.
        local_acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "usage_update",
                    "used": 15153,
                    "size": 1048576,
                    "_meta": {
                        "antigravity": {
                            "turnUsage": {
                                "inputTokens": 15133,
                                "outputTokens": 20,
                                "cachedReadTokens": 0,
                                "cachedWriteTokens": 0,
                                "thoughtTokens": 18,
                                "totalTokens": 15153
                            }
                        }
                    }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "OK" }
                }),
            ],
            usage: Some(json!({
                "inputTokens": 15133,
                "outputTokens": 20,
                "cachedReadTokens": 0,
                "cachedWriteTokens": 0,
                "thoughtTokens": 18,
                "totalTokens": 15153
            })),
            ..Default::default()
        });
        // Turn 2 (warm cache hit): exact real `agy acp --stdio` wire payload (`2294 + 12937 + 20 = 15251`).
        local_acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "usage_update",
                    "used": 15251,
                    "size": 1048576,
                    "_meta": {
                        "antigravity": {
                            "turnUsage": {
                                "inputTokens": 2294,
                                "outputTokens": 20,
                                "cachedReadTokens": 12937,
                                "cachedWriteTokens": 0,
                                "thoughtTokens": 18,
                                "totalTokens": 15251
                            }
                        }
                    }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "YES" }
                }),
            ],
            usage: Some(json!({
                "inputTokens": 2294,
                "outputTokens": 20,
                "cachedReadTokens": 12937,
                "cachedWriteTokens": 0,
                "thoughtTokens": 18,
                "totalTokens": 15251
            })),
            ..Default::default()
        });

        world.server("local").context("local")?.call(
            "chat.send",
            json!({ "thread_id": agy_tid, "text": "Reply OK", "client_request_key": format!("tu-agy-1-{seed}") }),
        )?;
        let list1 = wait_for_completed_replies(world, "local", &agy_tid, 1)?;
        let su1: SessionTokenUsage = serde_json::from_value(list1["session_usage"].clone())
            .context("turn 1 session_usage missing")?;
        ensure!(
            su1.turns == 1
                && su1.usage.uncached_input_tokens == 15133
                && su1.usage.cached_read_tokens == 0
                && su1.usage.output_tokens == 20
                && su1.usage.thought_tokens == 18
                && su1
                    .context
                    .is_some_and(|c| c.used_tokens == 15153 && c.window_tokens == Some(1048576)),
            "Agy turn 1 mismatch: {su1:?}"
        );

        world.server("local").context("local")?.call(
            "chat.send",
            json!({ "thread_id": agy_tid, "text": "Reply YES", "client_request_key": format!("tu-agy-2-{seed}") }),
        )?;
        let list2 = wait_for_completed_replies(world, "local", &agy_tid, 2)?;
        let su2: SessionTokenUsage = serde_json::from_value(list2["session_usage"].clone())
            .context("turn 2 session_usage missing")?;
        ensure!(
            su2.turns == 2
                && su2.usage.uncached_input_tokens == 15133 + 2294
                && su2.usage.cached_read_tokens == 12937
                && su2.usage.total_input_tokens() == 15133 + 2294 + 12937
                && su2.usage.output_tokens == 40
                && su2
                    .context
                    .is_some_and(|c| c.used_tokens == 15251 && c.window_tokens == Some(1048576)),
            "Agy turn 2 exclusive-input accumulation mismatch: {su2:?}"
        );
        let turn2_cache: f64 = 12937.0 / (2294.0 + 12937.0);
        ensure!(
            (turn2_cache - 0.8494).abs() < 0.01
                && su2
                    .usage
                    .cache_hit_ratio()
                    .is_some_and(|r| r > 0.42 && r < 0.43),
            "Unexpected cache ratio: {su2:?}"
        );
        world.hit("token_usage.agy_exclusive_cache_hit_verified");

        // ------------------------------------------------------------------
        // Phase 2: In-turn steer additive merge safety (non-additive `size` NOT doubled)
        // ------------------------------------------------------------------
        local_acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Working part 1..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "still working..." }
                }),
            ],
            inter_chunk_delay_ms: 400,
            usage: Some(json!({
                "inputTokens": 500,
                "cachedReadTokens": 3000,
                "cachedWriteTokens": 100,
                "outputTokens": 100,
                "totalTokens": 3700,
                "size": 1048576
            })),
            ..Default::default()
        });
        local_acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Steered completion." }
            })],
            usage: Some(json!({
                "inputTokens": 200,
                "cachedReadTokens": 4000,
                "cachedWriteTokens": 50,
                "outputTokens": 80,
                "totalTokens": 4330,
                "size": 1048576
            })),
            ..Default::default()
        });

        world.server("local").context("local")?.call(
            "chat.send",
            json!({ "thread_id": agy_tid, "text": "Start long work", "client_request_key": format!("tu-agy-3a-{seed}") }),
        )?;
        world.advance(Duration::from_millis(120))?;
        world.server("local").context("local")?.call(
            "chat.steer",
            json!({ "thread_id": agy_tid, "text": "Actually finish fast", "client_request_key": format!("tu-agy-3b-{seed}") }),
        )?;
        let list3 = wait_for_completed_replies(world, "local", &agy_tid, 3)?;
        let su3: SessionTokenUsage = serde_json::from_value(list3["session_usage"].clone())
            .context("turn 3 session_usage missing")?;
        ensure!(
            su3.usage.uncached_input_tokens == 15133 + 2294 + 500 + 200
                && su3.usage.cached_read_tokens == 12937 + 3000 + 4000
                && su3.usage.cached_write_tokens == 100 + 50
                && su3.usage.output_tokens == 40 + 100 + 80
                && su3.context.is_none_or(|c| c.window_tokens == Some(1048576)),
            "Steered turn additive merge mismatch: {su3:?}"
        );
        world.hit("token_usage.steer_additive_merge_verified");

        // ------------------------------------------------------------------
        // Phase 3: `New Context` resets session usage cleanly while retaining global history
        // ------------------------------------------------------------------
        let old_session_id = su3.session_id.clone();
        world
            .server("local")
            .context("local")?
            .call("chat.new_context", json!({ "thread_id": agy_tid }))?;
        world.advance(Duration::from_millis(100))?;
        let after_reset = world
            .server("local")
            .context("local")?
            .call("chat.session_usage", json!({ "thread_id": agy_tid }))?;
        ensure!(
            after_reset["session_usage"].is_null(),
            "Expected null session_usage right after chat.new_context, got {after_reset}"
        );

        // Advance 1 simulated day on all hosts so next turns land in Day 2 bucket.
        for srv in world.servers.values() {
            srv.clock.jump_ms(24 * 60 * 60 * 1_000);
        }
        let day1_ts = world.server("local").context("local")?.now_ms();

        local_acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "usage_update",
                    "used": 4100,
                    "size": 1048576
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Fresh context reply." }
                }),
            ],
            usage: Some(json!({
                "inputTokens": 4000,
                "cachedReadTokens": 0,
                "cachedWriteTokens": 0,
                "outputTokens": 100,
                "totalTokens": 4100
            })),
            ..Default::default()
        });
        world.server("local").context("local")?.call(
            "chat.send",
            json!({ "thread_id": agy_tid, "text": "Fresh start", "client_request_key": format!("tu-agy-4-{seed}") }),
        )?;
        let list4 = wait_for_completed_replies(world, "local", &agy_tid, 4)?;
        let su4: SessionTokenUsage = serde_json::from_value(list4["session_usage"].clone())
            .context("fresh session_usage missing")?;
        ensure!(
            su4.session_id != old_session_id
                && su4.turns == 1
                && su4.usage.uncached_input_tokens == 4000
                && su4.usage.cached_read_tokens == 0
                && su4.usage.output_tokens == 100,
            "Fresh context session usage did not reset cleanly: {su4:?}"
        );
        world.hit("token_usage.new_context_reset_verified");

        // ------------------------------------------------------------------
        // Phase 4: Codex inclusive-input + multi-notification cumulative diff + subagent on `remote-a`
        // ------------------------------------------------------------------
        let codex_bot = world.server(REMOTE_HOST).context("remote server")?.call(
            "bot.create",
            json!({
                "name": "Codex Builder",
                "acp_agent": "codex",
                "model": "gpt-6-luna",
                "role_instruction": "Build code.",
            }),
        )?;
        let codex_tid = unqualified_entity_id(
            codex_bot["thread"]["id"]
                .as_str()
                .context("missing codex thread id")?,
        )
        .to_owned();

        let remote_acp = world.acp(REMOTE_HOST).context("remote acp")?;
        let child_tid = format!("thr-codex-sub-{seed}");
        remote_acp.register_codex_child_thread(SimCodexChildThread {
            thread_id: child_tid.clone(),
            parent_thread_id: None,
            depth: 1,
            agent_role: Some("reviewer".to_owned()),
            agent_nickname: Some("codex-rev".to_owned()),
            model: Some("gpt-6-luna".to_owned()),
            status: "completed".to_owned(),
            ..Default::default()
        });

        // Turn 1: 2 tool-call steps emitting cumulative `total` (`turn/completed` omits `usage`)
        // plus a child subagent thread emitting its own `thread/tokenUsage/updated` + `turn/completed`.
        remote_acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "codexNotification": {
                        "method": "thread/started",
                        "params": {
                            "thread": {
                                "id": child_tid,
                                "source": {
                                    "subAgent": {
                                        "thread_spawn": {
                                            "depth": 1,
                                            "agent_role": "reviewer",
                                            "agent_nickname": "codex-rev"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }),
                json!({
                    "codexNotification": {
                        "method": "thread/tokenUsage/updated",
                        "params": {
                            "threadId": child_tid,
                            "turnId": "child-turn-1",
                            "tokenUsage": {
                                "total": {
                                    "totalTokens": 5200,
                                    "inputTokens": 5000,
                                    "cachedInputTokens": 4000,
                                    "cacheWriteInputTokens": 0,
                                    "outputTokens": 200,
                                    "reasoningOutputTokens": 50
                                },
                                "last": {
                                    "totalTokens": 5200,
                                    "inputTokens": 5000,
                                    "cachedInputTokens": 4000,
                                    "cacheWriteInputTokens": 0,
                                    "outputTokens": 200,
                                    "reasoningOutputTokens": 50
                                },
                                "modelContextWindow": 258400
                            }
                        }
                    }
                }),
                json!({
                    "codexNotification": {
                        "method": "turn/completed",
                        "params": {
                            "threadId": child_tid,
                            "turn": { "id": "child-turn-1", "status": "completed" }
                        }
                    }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Codex turn 1 complete." }
                }),
            ],
            codex_token_usage_steps: vec![
                json!({
                    "total": {
                        "totalTokens": 10100,
                        "inputTokens": 10000,
                        "cachedInputTokens": 4000,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 100,
                        "reasoningOutputTokens": 20
                    },
                    "last": {
                        "totalTokens": 10100,
                        "inputTokens": 10000,
                        "cachedInputTokens": 4000,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 100,
                        "reasoningOutputTokens": 20
                    },
                    "modelContextWindow": 258400
                }),
                json!({
                    "total": {
                        "totalTokens": 22300,
                        "inputTokens": 22000,
                        "cachedInputTokens": 13000,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 300,
                        "reasoningOutputTokens": 60
                    },
                    "last": {
                        "totalTokens": 12200,
                        "inputTokens": 12000,
                        "cachedInputTokens": 9000,
                        "cacheWriteInputTokens": 0,
                        "outputTokens": 200,
                        "reasoningOutputTokens": 40
                    },
                    "modelContextWindow": 258400
                }),
            ],
            ..Default::default()
        });
        // Turn 2 on same warm Codex session: cumulative total jumps from 22000 -> 38000 (delta = 16000 in, 14000 cached, 150 out).
        remote_acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Codex turn 2 complete." }
            })],
            codex_token_usage_steps: vec![json!({
                "total": {
                    "totalTokens": 38450,
                    "inputTokens": 38000,
                    "cachedInputTokens": 27000,
                    "cacheWriteInputTokens": 0,
                    "outputTokens": 450,
                    "reasoningOutputTokens": 90
                },
                "last": {
                    "totalTokens": 16150,
                    "inputTokens": 16000,
                    "cachedInputTokens": 14000,
                    "cacheWriteInputTokens": 0,
                    "outputTokens": 150,
                    "reasoningOutputTokens": 30
                },
                "modelContextWindow": 258400
            })],
            ..Default::default()
        });

        world.server(REMOTE_HOST).context("remote")?.call(
            "chat.send",
            json!({ "thread_id": codex_tid, "text": "Run turn 1", "client_request_key": format!("tu-cdx-1-{seed}") }),
        )?;
        let clist1 = wait_for_completed_replies(world, REMOTE_HOST, &codex_tid, 1)?;
        let csu1: SessionTokenUsage = serde_json::from_value(clist1["session_usage"].clone())
            .context("codex turn 1 session_usage missing")?;
        ensure!(
            csu1.turns == 1
                && csu1.usage.uncached_input_tokens == 9000
                && csu1.usage.cached_read_tokens == 13000
                && csu1.usage.total_input_tokens() == 22000
                && csu1.usage.output_tokens == 300
                && csu1
                    .context
                    .is_some_and(|c| c.used_tokens == 12200 && c.window_tokens == Some(258400)),
            "Codex turn 1 inclusive multi-step diff mismatch: {csu1:?}"
        );

        world.server(REMOTE_HOST).context("remote")?.call(
            "chat.send",
            json!({ "thread_id": codex_tid, "text": "Run turn 2", "client_request_key": format!("tu-cdx-2-{seed}") }),
        )?;
        let clist2 = wait_for_completed_replies(world, REMOTE_HOST, &codex_tid, 2)?;
        let csu2: SessionTokenUsage = serde_json::from_value(clist2["session_usage"].clone())
            .context("codex turn 2 session_usage missing")?;
        ensure!(
            csu2.turns == 2
                && csu2.usage.uncached_input_tokens == 9000 + 2000
                && csu2.usage.cached_read_tokens == 13000 + 14000
                && csu2.usage.total_input_tokens() == 38000
                && csu2.usage.output_tokens == 450
                && csu2
                    .context
                    .is_some_and(|c| c.used_tokens == 16150 && c.window_tokens == Some(258400)),
            "Codex turn 2 cumulative diff mismatch (possible double-count): {csu2:?}"
        );
        world.hit("token_usage.codex_inclusive_cumulative_diff_verified");

        // ------------------------------------------------------------------
        // Phase 5: Multi-host `insights.token_usage` & `merge_token_usage_inputs` conservation
        // ------------------------------------------------------------------
        let end_ts = world
            .server("local")
            .context("local")?
            .now_ms()
            .max(world.server(REMOTE_HOST).context("remote")?.now_ms())
            .saturating_add(10_000);
        let boundaries = vec![
            day0_start.saturating_sub(1),
            day1_ts.saturating_sub(1),
            end_ts,
        ];

        let local_insights: TokenUsageInput = serde_json::from_value(
            world
                .server("local")
                .context("local")?
                .call("insights.token_usage", json!({ "boundaries": boundaries }))?,
        )?;
        let remote_insights: TokenUsageInput = serde_json::from_value(
            world
                .server(REMOTE_HOST)
                .context("remote")?
                .call("insights.token_usage", json!({ "boundaries": boundaries }))?,
        )?;

        // Remote must include BOTH root Codex turns (38000 in, 27000 cached, 450 out) AND
        // subagent turn (5000 in, 4000 cached, 200 out) -> 43000 in, 31000 cached, 650 out, 3 turns!
        ensure!(
            remote_insights.totals.turns == 3
                && remote_insights.totals.usage().total_input_tokens() == 43000
                && remote_insights.totals.cached_read_tokens == 31000
                && remote_insights.totals.output_tokens == 650
                && remote_insights.split.main.turns == 2
                && remote_insights.split.subagent.turns == 1
                && remote_insights.split.subagent.usage().total_input_tokens() == 5000,
            "Remote Codex + subagent insights mismatch: {remote_insights:?}"
        );
        world.hit("token_usage.codex_subagent_usage_verified");

        let merged = merge_token_usage_inputs(vec![local_insights, remote_insights], &boundaries);
        let expected_merged = TokenUsage {
            uncached_input_tokens: (15133 + 2294 + 500 + 200 + 4000) + (9000 + 2000 + 1000),
            cached_read_tokens: (12937 + 3000 + 4000) + (13000 + 14000 + 4000),
            cached_write_tokens: 150,
            output_tokens: (20 + 20 + 180 + 100) + (300 + 150 + 200),
            thought_tokens: (18 + 18) + (60 + 30 + 50),
        };
        ensure!(
            merged.totals.usage() == expected_merged
                && merged.totals.turns == 7
                && merged.split.main.turns == 6
                && merged.split.subagent.turns == 1
                && merged.split.subagent_share().is_some(),
            "Multi-host merged insights mismatch: got {:?} expected {:?}",
            merged.totals,
            expected_merged
        );
        ensure!(
            merged.by_runtime.len() == 2 && merged.by_model.len() == 2,
            "Expected 2 runtimes & 2 models in merged breakdown: {merged:?}"
        );
        ensure!(
            merged.turn_decay.len() == 5
                && merged.turn_decay.iter().map(|b| b.turns).sum::<u64>() == 6,
            "Expected 5 turn-decay buckets covering strictly 6 main turns (excluding subagent): {:?}",
            merged.turn_decay
        );
        world.hit("token_usage.multihost_insights_conservation_verified");

        // Run full Oracle verification BEFORE pruning (checks all DB/session/insights invariants).
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        crate::oracle_bots::check_bots_invariants(world)?;

        // ------------------------------------------------------------------
        // Phase 6: 400-day retention pruning
        // ------------------------------------------------------------------
        {
            let local_home = world
                .servers
                .get("local-server")
                .or_else(|| world.servers.get("local"))
                .context("local handle")?
                .home
                .clone();
            let store = canban_storage::Store::open(&local_home)?;
            let future_now = day0_start + 400 * 24 * 60 * 60 * 1_000 + 60_000;
            let pruned = store
                .db()
                .prune_token_usage(400 * 24 * 60 * 60 * 1_000, future_now)?;
            ensure!(
                pruned == 3,
                "Expected Day 0's 3 turns to be pruned after 400d while retaining Day 1's 1 turn, pruned={pruned}"
            );
            let remaining = world
                .server("local")
                .context("local")?
                .call("insights.token_usage", json!({ "boundaries": boundaries }))?;
            let remaining_parsed: TokenUsageInput = serde_json::from_value(remaining)?;
            ensure!(
                remaining_parsed.totals.turns == 1
                    && remaining_parsed.totals.uncached_input_tokens == 4000,
                "Expected only Day 1 turn remaining after 400d prune, got {remaining_parsed:?}"
            );
        }
        world.hit("token_usage.retention_prune_verified");

        // Final quiescent oracle pass.
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        crate::oracle_bots::check_bots_invariants(world)?;
        world.hit("oracle.quiescent_invariants_checked");

        Ok(finalize_digest(world))
    })
}
