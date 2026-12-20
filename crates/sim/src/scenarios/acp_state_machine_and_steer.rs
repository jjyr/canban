//! Named DST scenario: `acp_state_machine_and_steer`.
//!
//! End-to-end deterministic verification of Canban task #210:
//! 1. **Steer Zero-Respawn Matrix**:
//!    - Native steer (`turn/steer`) on Codex `app-server` (zero cancel, zero respawn, same turn).
//!    - ACP v1 `session/cancel` with `Ok(StopReason::Cancelled)` (zero respawn, MCP token preserved).
//!    - ACP v1 `session/cancel` with JSON-RPC `-32800` Request Cancelled error (zero respawn, MCP token preserved).
//!    - Pre-prompt steer during `PreparingTurn` (warm process preserved, zero respawn).
//!    - Triple rapid `steer -> steer -> steer` (zero respawn, zero ghost `async_msg_id`).
//!    - Cancel settle timeout fallback (`acp.cancel.drop_wire_notification`) reaping hung process,
//!      revoking old process-scoped MCP token, and cold-spawning replacement cleanly.
//! 2. **Hook Inheritance on `chat.steer`**:
//!    - `WorkflowTurnHook` inherited across steer -> workflow advances cleanly to `completed`.
//!    - `DelegationWriteback` inherited across steer -> caller `Subagent` card converges to `completed`.
//!    - `MergeBatchTurnHook` inherited across steer -> `MergeBatch` remains `running` until reported.
//! 3. **Full-Phase Unexpected Exit Matrix**:
//!    - EOF/crash at `connect`, `initialize`, `session_load`, `set_model`, `prompt`,
//!      `waiting_permission`, and `idle_async`: messages MUST become `Failed` (never `Completed`),
//!      sessions `Failed` with `last_error`, permissions `Superseded`, WorkflowRun `failed` + Card
//!      `attention`, MCP tokens revoked.
//!    - `MergeBatch` unexpected crash auto-retry (`state = "queued"`, `crash_retry_count += 1`)
//!      and bounded retry-cap exhaustion (3 retries then `failed`, freeing `max_agents`).

use anyhow::{Context, Result, ensure};
use canban_bots::{
    AcpSessionRecord, AcpSessionState, AgentRunRecord, AgentRunStatus, ChatContentPart,
    ChatMessage, ChatMessageStatus, PendingAction, SwarmGroupRecord, SwarmStatus,
};
use canban_types::{FailpointAction, unqualified_entity_id};
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR, FP_ACP_EOF_ON_CONNECT, FP_ACP_EOF_ON_INITIALIZE,
        FP_ACP_EOF_ON_SESSION_LOAD, FP_ACP_EOF_ON_SET_MODEL, FP_ACP_EOF_WAITING_PERMISSION,
        FP_ACP_MID_STREAM_EOF, FP_ACP_NATIVE_STEER_REJECT, SimAcpPermissionSpec,
        SimAcpScriptedTurn, SimAcpUnsolicitedAction,
    },
    exec::{SimGitRepo, SimShellOutcome},
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const HOST: &str = "remote-a";

pub const ACP_STATE_MACHINE_REQUIRED_COVERAGE: &[&str] = &[
    "acp_sm.native_steer_zero_respawn",
    "acp_sm.native_steer_reject_fallback_warm_reuse",
    "acp_sm.cancel_ok_steer_zero_respawn",
    "acp_sm.cancel_jsonrpc_err_steer_zero_respawn",
    "acp_sm.pre_prompt_steer_zero_respawn",
    "acp_sm.pre_prompt_cancel_resumes_idle_pump_eof",
    "acp_sm.triple_rapid_steer_zero_respawn",
    "acp_sm.slow_cancel_12s_zero_respawn",
    "acp_sm.cancel_timeout_reap_and_respawn",
    "acp_sm.steer_atomic_slot_no_gap",
    "acp_sm.steer_invalidate_no_starting_clobber",
    "acp_sm.steer_prev_turn_panic_no_starting_clobber",
    "acp_sm.clean_turn_guard_disarmed_back_to_back_send",
    "acp_sm.agy_native_prompt_steer_zero_cancel",
    "acp_sm.agy_rapid_triple_prompt_steer_zero_cancel",
    "acp_sm.agy_rapid_triple_steer_empty_p2_zero_ghost",
    "acp_sm.agy_startup_barrier_prompt_steer_ordered",
    "acp_sm.agy_open_permission_guard_no_concurrent_prompt",
    "acp_sm.agy_prompt_steer_reject_fallback_zero_respawn",
    "acp_sm.agy_active_swarm_steer_zero_cancel",
    "acp_sm.agy_cancel_during_steer_no_resurrection",
    "acp_sm.agy_eof_continue_steer_causal_order",
    "acp_sm.agy_eof_continue_empty_pre_steer_causal_order",
    "acp_sm.workflow_hook_inherited_on_steer",
    "acp_sm.delegation_hook_inherited_on_steer",
    "acp_sm.merge_batch_hook_inherited_on_steer",
    "acp_sm.eof_connect_failed",
    "acp_sm.eof_initialize_failed",
    "acp_sm.eof_session_load_failed",
    "acp_sm.eof_set_model_failed",
    "acp_sm.eof_prompt_workflow_failed",
    "acp_sm.eof_waiting_permission_superseded",
    "acp_sm.eof_idle_async_failed",
    "acp_sm.merge_batch_crash_auto_retry",
    "acp_sm.merge_batch_crash_retry_cap_exhausted",
    "acp_sm.pi_cancel_steer_warm_reuse_and_causal_order",
    "acp_sm.pi_rich_tool_content_status_and_frame_isolation",
    "acp_sm.pi_post_cancel_trailing_frame_no_ghost",
    "acp_sm.flush_and_park_unsolicited_idle_order",
    "oracle.acp_live_db_parity_checked",
    "oracle.acp_mcp_token_ownership_checked",
    "oracle.acp_failed_error_preserved_checked",
    "oracle.acp_no_starting_clobber_checked",
    "oracle.acp_wire_reply_causal_order_checked",
];

const WORKFLOW_STEER_YAML: &str = r#"schema: 14
id: sm-wf-flow
name: State Machine Workflow Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: step_agent
steps:
  - id: step_agent
    uses: agent
    with:
      instruction: Execute step via Bot ACP
    next: step_script
  - id: step_script
    uses: script
    run: "sim-sm-check"
    next: finish
  - id: finish
    uses: complete
"#;

const DELIVER_CRASH_YAML: &str = r#"schema: 14
id: sm-deliver-flow
name: State Machine Deliver Flow
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: step_prep
steps:
  - id: step_prep
    uses: agent
    with:
      instruction: Prepare commit for merge batch
    next: step_deliver
  - id: step_deliver
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: false
      test_command: "sim-deliver-test"
    next: finish
  - id: finish
    uses: complete
"#;

fn remote_call(world: &mut SimWorld, method: &str, mut params: Value) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert_with(|| Value::String(HOST.to_owned()));
    }
    world.client_call(method, params, None)
}

fn wait_remote_connected(world: &mut SimWorld) -> Result<()> {
    world.wait_until(15_000, |w| {
        Ok(w.client_host_summaries()
            .iter()
            .any(|s| s.id == HOST && s.is_connected()))
    })
}

fn list_messages(world: &SimWorld, thread_id: &str) -> Result<Vec<ChatMessage>> {
    let raw_tid = unqualified_entity_id(thread_id).to_owned();
    let val = world.server(HOST).context("host missing")?.call(
        "chat.messages.list",
        json!({ "thread_id": raw_tid, "limit": 200 }),
    )?;
    Ok(serde_json::from_value(val["messages"].clone())?)
}

fn latest_session_for_thread(world: &SimWorld, raw_tid: &str) -> Result<Option<AcpSessionRecord>> {
    let snap = world.server(HOST).context("host missing")?.snapshot()?;
    Ok(snap
        .acp_sessions
        .into_iter()
        .filter(|s| s.thread_id == raw_tid)
        .max_by_key(|s| (s.updated_at, s.created_at, s.generation)))
}

fn combined_text(msg: &ChatMessage) -> String {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            ChatContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn format_thread_tail_summary(msgs: &[ChatMessage]) -> Vec<String> {
    let start = msgs.len().saturating_sub(8);
    msgs[start..]
        .iter()
        .map(|m| {
            format!(
                "seq={} id={} kind={:?} status={:?} text={:?}",
                m.sequence,
                m.id,
                m.sender_kind,
                m.status,
                combined_text(m)
            )
        })
        .collect()
}

fn assert_causal_reply_after(
    msgs: &[ChatMessage],
    trigger_user_msg_id: &str,
    expected_reply_substr: &str,
    ctx: &str,
) -> Result<u64> {
    let raw_trig = unqualified_entity_id(trigger_user_msg_id);
    let trig = msgs
        .iter()
        .find(|m| unqualified_entity_id(&m.id) == raw_trig)
        .with_context(|| {
            format!(
                "{ctx}: trigger user message '{raw_trig}' missing from thread; tail={:?}",
                format_thread_tail_summary(msgs)
            )
        })?;
    if let Some(reply) = msgs.iter().find(|m| {
        m.sender_kind != canban_bots::ChatSenderKind::User
            && m.status == ChatMessageStatus::Completed
            && m.sequence > trig.sequence
            && combined_text(m).contains(expected_reply_substr)
    }) {
        return Ok(reply.sequence);
    }
    if let Some(inverted) = msgs.iter().find(|m| {
        m.sender_kind != canban_bots::ChatSenderKind::User
            && m.status == ChatMessageStatus::Completed
            && m.sequence <= trig.sequence
            && combined_text(m).contains(expected_reply_substr)
    }) {
        anyhow::bail!(
            "{ctx}: CAUSAL MESSAGE ORDER INVERSION: reply containing {expected_reply_substr:?} was persisted in '{}' at seq={} <= trigger user message '{}' at seq={} (tail={:?})",
            inverted.id,
            inverted.sequence,
            trig.id,
            trig.sequence,
            format_thread_tail_summary(msgs)
        );
    }
    anyhow::bail!(
        "{ctx}: expected Completed non-user reply containing {expected_reply_substr:?} after trigger '{}' (seq={}), tail={:?}",
        trig.id,
        trig.sequence,
        format_thread_tail_summary(msgs)
    );
}

fn slow_turn(first: &str, second: &str, delay_ms: u64) -> SimAcpScriptedTurn {
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": first }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": second }
            }),
        ],
        inter_chunk_delay_ms: delay_ms,
        ..SimAcpScriptedTurn::default()
    }
}

fn fast_turn(text: &str) -> SimAcpScriptedTurn {
    SimAcpScriptedTurn {
        updates: vec![json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        })],
        ..SimAcpScriptedTurn::default()
    }
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "acp_state_machine_and_steer");
    cfg.remote_hosts = vec![HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;

        let acp = world.acp(HOST).context("SimAcpTransport missing")?;

        // =========================================================================
        // PHASE 1A: Native Steer (`turn/steer`) on Codex `app-server` — ZERO respawn
        // =========================================================================
        let codex_bot = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Codex Native Steer Bot",
                "profile_id": "codex",
            }),
        )?;
        let codex_bot_id = codex_bot["bot"]["id"]
            .as_str()
            .context("codex bot id missing")?
            .to_owned();
        let codex_thread_id = format!("thread:bot:{}", unqualified_entity_id(&codex_bot_id));
        let codex_raw_tid = unqualified_entity_id(&codex_thread_id).to_owned();

        acp.enqueue_turn(slow_turn("Codex initial ", "Codex final.", 600));
        let send_codex = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "text": "Start codex work",
                "client_request_key": format!("sm-codex-start-{seed}"),
            }),
        )?;
        let codex_prompt_msg_id = unqualified_entity_id(
            send_codex["message"]["id"]
                .as_str()
                .context("codex prompt message id missing")?,
        )
        .to_owned();
        let codex_asst_id = unqualified_entity_id(
            send_codex["assistant_message_id"]
                .as_str()
                .context("codex assistant_message_id missing")?,
        )
        .to_owned();

        // Wait until live session enters `RunningPrompt` with native steer enabled and first chunk arrives.
        world.wait_until(5_000, |w| {
            let phase_ok = w
                .server(HOST)
                .unwrap()
                .live_acp_session_phase(&codex_raw_tid)
                .is_some_and(|p| p.can_native_steer());
            let msgs = list_messages(w, &codex_thread_id)?;
            let got_chunk = msgs
                .iter()
                .any(|m| m.id == codex_asst_id && combined_text(m).contains("Codex initial"));
            Ok(phase_ok && got_chunk)
        })?;

        let spawns_before_native = acp.process_spawn_count();
        let codex_mcp_token = acp
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .last()
            .and_then(|c| c.mcp_bridge.as_ref())
            .map(|b| b.mcp_token.clone())
            .context("codex mcp token missing")?;

        let native_steer_res = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": codex_thread_id,
                "text": "Focus on determinism",
                "client_request_key": format!("sm-codex-steer-{seed}"),
            }),
        )?;
        ensure!(
            native_steer_res["steered"].as_bool() == Some(true)
                && native_steer_res["native_steer"].as_bool() == Some(true)
                && native_steer_res["cancelled_previous"].as_bool() == Some(false),
            "expected native steer response on Codex, got {native_steer_res}"
        );
        let codex_steer_msg_id = unqualified_entity_id(
            native_steer_res["message"]["id"]
                .as_str()
                .context("codex steer message id missing")?,
        )
        .to_owned();

        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &codex_thread_id)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_steered = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("[steered: Focus on determinism]")
            });
            Ok(!any_streaming && has_steered)
        })?;

        ensure!(
            acp.native_steer_count() == 1,
            "expected native_steer_count == 1, got {}",
            acp.native_steer_count()
        );
        ensure!(
            acp.process_spawn_count() == spawns_before_native,
            "native steer must NOT respawn process: before={spawns_before_native}, after={}",
            acp.process_spawn_count()
        );
        ensure!(
            acp.max_concurrent_processes() == 1,
            "expected max_concurrent_processes == 1, got {}",
            acp.max_concurrent_processes()
        );
        let codex_msgs = list_messages(world, &codex_thread_id)?;
        let codex_prompt_seq = codex_msgs
            .iter()
            .find(|m| m.id == codex_prompt_msg_id)
            .context("codex prompt user message missing")?
            .sequence;
        let codex_steer_seq = codex_msgs
            .iter()
            .find(|m| m.id == codex_steer_msg_id)
            .context("codex steer user message missing")?
            .sequence;
        let codex_steered_reply_seq = assert_causal_reply_after(
            &codex_msgs,
            &codex_steer_msg_id,
            "[steered: Focus on determinism]",
            "Phase 1A Codex native steer",
        )?;
        ensure!(
            codex_prompt_seq < codex_steer_seq && codex_steer_seq < codex_steered_reply_seq,
            "Phase 1A Codex causal sequence violated: prompt={codex_prompt_seq}, steer={codex_steer_seq}, steered_reply={codex_steered_reply_seq}"
        );
        ensure!(
            codex_msgs
                .last()
                .is_some_and(|m| m.id != codex_steer_msg_id),
            "Phase 1A Codex native steer left dangling user steer message at thread tail: {:?}",
            format_thread_tail_summary(&codex_msgs)
        );
        ensure!(
            world
                .server(HOST)
                .unwrap()
                .verify_mcp_token(&codex_mcp_token),
            "codex warm process MCP token must remain valid after native steer"
        );
        world.hit("acp_sm.native_steer_zero_respawn");
        oracle.check_step_invariants(world)?;

        // PHASE 1A-2: Codex `FP_ACP_NATIVE_STEER_REJECT` -> automatic fallback to cancel-then-prompt
        // with warm process reuse (zero respawn, MCP token preserved).
        acp.failpoints().arm(
            FP_ACP_NATIVE_STEER_REJECT,
            FailpointAction::FailOnce("reject native turn/steer".into()),
        );
        world
            .server(HOST)
            .unwrap()
            .failpoints()
            .context("server failpoints missing")?
            .arm(
                "acp.steer.concurrent_competitor_after_cancel",
                FailpointAction::FailOnce("probe native steer fallback slot atomicity".into()),
            );
        acp.enqueue_turn(slow_turn("Codex reject base ", "never", 800));
        acp.enqueue_turn(fast_turn("Codex fallback steered reply."));
        let send_codex_fb = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "text": "Start codex turn before reject",
                "client_request_key": format!("sm-codex-fb-start-{seed}"),
            }),
        )?;
        let codex_fb_asst =
            unqualified_entity_id(send_codex_fb["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(5_000, |w| {
            let phase_ok = w
                .server(HOST)
                .unwrap()
                .live_acp_session_phase(&codex_raw_tid)
                .is_some_and(|p| p.can_native_steer());
            let msgs = list_messages(w, &codex_thread_id)?;
            let got_chunk = msgs
                .iter()
                .any(|m| m.id == codex_fb_asst && combined_text(m).contains("Codex reject base"));
            Ok(phase_ok && got_chunk)
        })?;
        let _fb_steer = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": codex_thread_id,
                "text": "Steer rejected on wire, must fall back",
                "client_request_key": format!("sm-codex-fb-steer-{seed}"),
            }),
        )?;
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &codex_thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Codex fallback steered reply.")
            }))
        })?;
        ensure!(
            acp.process_spawn_count() == spawns_before_native,
            "Codex native-steer reject fallback must reuse warm process (zero respawn): before={spawns_before_native}, after={}",
            acp.process_spawn_count()
        );
        ensure!(
            world
                .server(HOST)
                .unwrap()
                .verify_mcp_token(&codex_mcp_token),
            "codex warm process MCP token must remain valid after native-steer reject fallback"
        );
        world.hit("acp_sm.native_steer_reject_fallback_warm_reuse");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // PHASE 1B: ACP v1 Cancel-Reuse Zero-Respawn Matrix (Ok, JSON-RPC Err,
        //           Pre-Prompt PreparingTurn, Triple Rapid Steer, Cancel Timeout)
        //           Uses a non-native-steer ACP v1 backend (`pi`) to preserve
        //           100% of cancel-reuse and race-regression coverage.
        // =========================================================================
        let agy_bot = remote_call(
            world,
            "bot.create",
            json!({
                "name": "ACP v1 Warm Cancel-Steer Bot",
                "profile_id": "pi",
            }),
        )?;
        let agy_bot_id = agy_bot["bot"]["id"]
            .as_str()
            .context("agy bot id missing")?
            .to_owned();
        let agy_thread_id = format!("thread:bot:{}", unqualified_entity_id(&agy_bot_id));
        let agy_raw_tid = unqualified_entity_id(&agy_thread_id).to_owned();

        // Warm up the Agy process with one turn.
        acp.enqueue_turn(fast_turn("Agy warm ready."));
        let warm0 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Warm up",
                "client_request_key": format!("sm-agy-warm-{seed}"),
            }),
        )?;
        let warm0_asst =
            unqualified_entity_id(warm0["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == warm0_asst && m.status == ChatMessageStatus::Completed))
        })?;
        let agy_spawns_base = acp.process_spawn_count();
        let agy_mcp_token = acp
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .last()
            .and_then(|c| c.mcp_bridge.as_ref())
            .map(|b| b.mcp_token.clone())
            .context("agy mcp token missing")?;

        // 1B-1: Cancel returning Ok(StopReason::Cancelled) -> ZERO respawn
        acp.enqueue_turn(slow_turn("Agy slow 1 ", "never reached 1", 800));
        acp.enqueue_turn(fast_turn("Agy steered after Ok cancel."));
        let send1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run slow 1",
                "client_request_key": format!("sm-agy-s1-{seed}"),
            }),
        )?;
        let asst1 =
            unqualified_entity_id(send1["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == asst1 && combined_text(m).contains("Agy slow 1")))
        })?;

        let steer1 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Steer 1",
                "client_request_key": format!("sm-agy-steer1-{seed}"),
            }),
        )?;
        let steer1_asst =
            unqualified_entity_id(steer1["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer1_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_base,
            "ACP v1 Ok(Cancelled) steer must NOT respawn: base={agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            world.server(HOST).unwrap().verify_mcp_token(&agy_mcp_token),
            "ACP v1 warm process MCP token must survive Ok(Cancelled) steer"
        );
        world.hit("acp_sm.cancel_ok_steer_zero_respawn");

        // 1B-2: Cancel returning JSON-RPC -32800 Request Cancelled error -> ZERO respawn!
        acp.failpoints().arm(
            FP_ACP_CANCEL_RETURNS_JSONRPC_ERROR,
            FailpointAction::FailOnce("cancel jsonrpc error".into()),
        );
        acp.enqueue_turn(slow_turn("Agy slow 2 ", "never reached 2", 800));
        acp.enqueue_turn(fast_turn("Agy steered after JSON-RPC cancel error."));
        let send2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run slow 2",
                "client_request_key": format!("sm-agy-s2-{seed}"),
            }),
        )?;
        let asst2 =
            unqualified_entity_id(send2["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == asst2 && combined_text(m).contains("Agy slow 2")))
        })?;

        let steer2 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Steer 2 jsonrpc err",
                "client_request_key": format!("sm-agy-steer2-{seed}"),
            }),
        )?;
        let steer2_asst =
            unqualified_entity_id(steer2["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer2_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_base,
            "ACP v1 JSON-RPC -32800 cancel steer must NOT respawn: base={agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            world.server(HOST).unwrap().verify_mcp_token(&agy_mcp_token),
            "ACP v1 warm process MCP token must survive JSON-RPC -32800 cancel steer"
        );
        world.hit("acp_sm.cancel_jsonrpc_err_steer_zero_respawn");

        // 1B-3: Pre-prompt steer (PreparingTurn) -> ZERO respawn!
        // Send a turn and steer immediately before `session/prompt` finishes preparing.
        acp.enqueue_turn(fast_turn("Pre-prompt steered turn completed."));
        let _send_pre = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Pre-prompt initial",
                "client_request_key": format!("sm-agy-pre-{seed}"),
            }),
        )?;
        let steer_pre = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Pre-prompt immediate steer",
                "client_request_key": format!("sm-agy-pre-steer-{seed}"),
            }),
        )?;
        let steer_pre_asst =
            unqualified_entity_id(steer_pre["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer_pre_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_base,
            "pre-prompt steer must NOT respawn warm process: base={agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        world.hit("acp_sm.pre_prompt_steer_zero_respawn");

        // 1B-4: Triple rapid `steer -> steer -> steer` -> ZERO respawn, ZERO ghost async_msg_id!
        acp.enqueue_turn(slow_turn("Rapid base ", "never", 800));
        acp.enqueue_turn(fast_turn("Rapid final steer winner."));
        let send_rapid = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Rapid base prompt",
                "client_request_key": format!("sm-agy-rapid0-{seed}"),
            }),
        )?;
        let rapid0_asst =
            unqualified_entity_id(send_rapid["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == rapid0_asst && combined_text(m).contains("Rapid base")))
        })?;
        let _r1 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Rapid steer 1",
                "client_request_key": format!("sm-agy-rapid1-{seed}"),
            }),
        )?;
        let _r2 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Rapid steer 2",
                "client_request_key": format!("sm-agy-rapid2-{seed}"),
            }),
        )?;
        let r3 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Rapid steer 3",
                "client_request_key": format!("sm-agy-rapid3-{seed}"),
            }),
        )?;
        let r3_asst =
            unqualified_entity_id(r3["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == r3_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_base,
            "triple rapid steer must NOT respawn: base={agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            world
                .server(HOST)
                .unwrap()
                .live_acp_session_phase(&agy_raw_tid)
                .is_some_and(|p| p.async_msg_id().is_none()),
            "triple rapid steer must produce ZERO ghost async_msg_id"
        );
        ensure!(
            world.server(HOST).unwrap().verify_mcp_token(&agy_mcp_token),
            "MCP token must remain valid across triple rapid steer"
        );
        world.hit("acp_sm.triple_rapid_steer_zero_respawn");

        // 1B-4b: Slow upstream LLM/network cancellation latency (12s < 30s settle budget)
        // MUST keep the warm process alive without triggering an unnecessary restart.
        let mut slow_cancel_turn = slow_turn("Slow cancel 12s ", "tail", 60_000);
        slow_cancel_turn.cancel_settle_delay_ms = 12_000;
        acp.enqueue_turn(slow_cancel_turn);
        acp.enqueue_turn(fast_turn(
            "Completed after 12s slow cancel with zero respawn.",
        ));
        let send_slow_cancel = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run slow cancel turn",
                "client_request_key": format!("sm-agy-slow-cancel-{seed}"),
            }),
        )?;
        let slow_cancel_asst =
            unqualified_entity_id(send_slow_cancel["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == slow_cancel_asst && combined_text(m).contains("Slow cancel 12s")))
        })?;
        let steer_slow_cancel = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Steer during 12s slow upstream cancel",
                "client_request_key": format!("sm-agy-slow-cancel-steer-{seed}"),
            }),
        )?;
        let steer_slow_cancel_asst =
            unqualified_entity_id(steer_slow_cancel["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(20_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs.iter().any(|m| {
                m.id == steer_slow_cancel_asst && m.status == ChatMessageStatus::Completed
            }))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_base,
            "12s slow cancel within 30s budget must NOT restart warm process: base={agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            world.server(HOST).unwrap().verify_mcp_token(&agy_mcp_token),
            "MCP token must remain valid after 12s slow cancel warm reuse"
        );
        world.hit("acp_sm.slow_cancel_12s_zero_respawn");
        oracle.check_step_invariants(world)?;

        // 1B-5: Cancel settle timeout fallback (`acp.cancel.drop_wire_notification`)
        world
            .server(HOST)
            .unwrap()
            .failpoints()
            .context("server failpoints missing")?
            .arm(
                "acp.cancel.drop_wire_notification",
                FailpointAction::FailOnce("drop cancel wire".into()),
            );
        acp.enqueue_turn(slow_turn("Hung cancel turn ", "never", 60_000));
        acp.enqueue_turn(fast_turn("Recovered after cancel timeout."));
        let send_hung = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run hung turn",
                "client_request_key": format!("sm-agy-hung-{seed}"),
            }),
        )?;
        let hung_asst =
            unqualified_entity_id(send_hung["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == hung_asst && combined_text(m).contains("Hung cancel turn")))
        })?;
        let steer_hung = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Force timeout fallback",
                "client_request_key": format!("sm-agy-hung-steer-{seed}"),
            }),
        )?;
        let steer_hung_asst =
            unqualified_entity_id(steer_hung["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(40_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer_hung_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_base + 1,
            "cancel timeout must reap old process and spawn exactly 1 replacement: base={agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            !world.server(HOST).unwrap().verify_mcp_token(&agy_mcp_token),
            "old hung process MCP token must be revoked after cancel timeout eviction"
        );
        let new_agy_token = acp
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .last()
            .and_then(|c| c.mcp_bridge.as_ref())
            .map(|b| b.mcp_token.clone())
            .context("new agy token missing")?;
        ensure!(
            world.server(HOST).unwrap().verify_mcp_token(&new_agy_token),
            "new replacement process MCP token must be valid"
        );
        world.hit("acp_sm.cancel_timeout_reap_and_respawn");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // PHASE 1C: Steer State-Machine / ActiveTurnGuard / Starting-Clobber Races
        // =========================================================================
        let agy_spawns_1c = acp.process_spawn_count();
        let server_fp = world
            .server(HOST)
            .unwrap()
            .failpoints()
            .cloned()
            .context("server failpoints missing")?;

        // 1C-1: Atomic steer slot reservation (ZERO `active_turns == None` gap while
        // `session/cancel` is in flight) -> competing `try_acquire_active_turn` is rejected
        // as busy and `chat.steer` completes on the exact same warm process with zero respawn.
        acp.enqueue_turn(slow_turn("Atomic steer base ", "never", 800));
        acp.enqueue_turn(fast_turn("Atomic steer completed with zero gap."));
        let send_atomic = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run turn before atomic steer probe",
                "client_request_key": format!("sm-agy-atomic-send-{seed}"),
            }),
        )?;
        let atomic_asst =
            unqualified_entity_id(send_atomic["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == atomic_asst && combined_text(m).contains("Atomic steer base")))
        })?;
        server_fp.arm(
            "acp.steer.concurrent_competitor_after_cancel",
            FailpointAction::FailOnce("probe steer active_turns gap".into()),
        );
        let steer_atomic = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Steer with competing turn probe",
                "client_request_key": format!("sm-agy-atomic-steer-{seed}"),
            }),
        )?;
        let steer_atomic_asst =
            unqualified_entity_id(steer_atomic["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer_atomic_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_1c,
            "atomic steer must preserve warm process: before={agy_spawns_1c}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            world.server(HOST).unwrap().verify_mcp_token(&new_agy_token),
            "warm process MCP token must survive atomic steer"
        );
        world.hit("acp_sm.steer_atomic_slot_no_gap");
        oracle.check_step_invariants(world)?;

        // 1C-2: Armed `ActiveTurnGuard::drop` racing across steer handoff while Turn 2 reuses
        // the exact same `acp_session_id` in `AcpSessionState::Starting`:
        //   (a) Turn 1 settles cleanly to `Idle` and panics right before `turn_guard.disarm()`.
        //       Armed drop must NOT clobber Turn 2's `Starting` session; warm process reused!
        //   (b) Turn 1 panics BEFORE `PromptSettled` while still owning `live_sessions`
        //       (`CancellingPrompt`), firing `TurnGuardDropped` while Turn 2 awaits `cancel_rx`
        //       with `S = Starting`. Turn 2 must NOT get clobbered to `Failed` and must recover.
        let mut panic_after_turn = slow_turn("Panic after settle base ", "never", 800);
        panic_after_turn.cancel_settle_delay_ms = 80;
        acp.enqueue_turn(panic_after_turn);
        acp.enqueue_turn(fast_turn("Turn 2 survived armed drop after settle."));
        let send_pa = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run turn before panic-after-settle",
                "client_request_key": format!("sm-agy-pa-send-{seed}"),
            }),
        )?;
        let pa_asst =
            unqualified_entity_id(send_pa["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == pa_asst && combined_text(m).contains("Panic after settle base")))
        })?;
        server_fp.arm(
            "acp.turn.panic_after_cancel_settle",
            FailpointAction::FailOnce("inject armed ActiveTurnGuard drop after settle".into()),
        );
        let steer_pa = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Steer into panic-after-settle",
                "client_request_key": format!("sm-agy-pa-steer-{seed}"),
            }),
        )?;
        let steer_pa_asst =
            unqualified_entity_id(steer_pa["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer_pa_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_1c,
            "armed drop after clean settle must keep warm process alive: before={agy_spawns_1c}, got={}",
            acp.process_spawn_count()
        );

        let mut panic_before_turn = slow_turn("Panic before settle base ", "never", 800);
        panic_before_turn.cancel_settle_delay_ms = 80;
        acp.enqueue_turn(panic_before_turn);
        acp.enqueue_turn(fast_turn("Turn 2 survived TurnGuardDropped before settle."));
        let send_pb = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run turn before panic-before-settle",
                "client_request_key": format!("sm-agy-pb-send-{seed}"),
            }),
        )?;
        let pb_asst =
            unqualified_entity_id(send_pb["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == pb_asst && combined_text(m).contains("Panic before settle base")))
        })?;
        server_fp.arm(
            "acp.turn.panic_before_cancel_settle",
            FailpointAction::FailOnce("inject TurnGuardDropped before cancel settle".into()),
        );
        let steer_pb = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Steer into panic-before-settle",
                "client_request_key": format!("sm-agy-pb-steer-{seed}"),
            }),
        )?;
        let steer_pb_asst =
            unqualified_entity_id(steer_pb["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(10_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer_pb_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_1c + 1,
            "TurnGuardDropped before settle should evict old process and respawn exactly 1: expected={}, got={}",
            agy_spawns_1c + 1,
            acp.process_spawn_count()
        );
        world.hit("acp_sm.steer_prev_turn_panic_no_starting_clobber");
        oracle.check_step_invariants(world)?;

        // 1C-3: Clean `ActiveTurnGuard::disarm()` on normal completion -> immediate back-to-back
        // `chat.send` succeeds on the warm process even while Turn 1's task has not yet dropped
        // its disarmed guard (zero busy failure, zero respawn, zero `Starting` clobber).
        let agy_spawns_disarm = acp.process_spawn_count();
        server_fp.arm(
            "acp.turn.delay_after_disarm",
            FailpointAction::FailOnce("delay task exit after disarm".into()),
        );
        acp.enqueue_turn(fast_turn("Clean turn 1 before immediate send."));
        acp.enqueue_turn(fast_turn("Back-to-back turn 2 succeeded."));
        let send_d1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Clean turn 1",
                "client_request_key": format!("sm-agy-disarm1-{seed}"),
            }),
        )?;
        let d1_asst =
            unqualified_entity_id(send_d1["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == d1_asst && m.status == ChatMessageStatus::Completed))
        })?;
        // Turn 1's task is still sleeping 300ms in `acp.turn.delay_after_disarm`; immediately
        // launch a non-steer `chat.send` reusing the exact same `acp_session_id` (`Starting`).
        let send_d2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Immediate back-to-back send while turn 1 guard still alive",
                "client_request_key": format!("sm-agy-disarm2-{seed}"),
            }),
        )?;
        let d2_asst =
            unqualified_entity_id(send_d2["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == d2_asst && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.process_spawn_count() == agy_spawns_disarm,
            "back-to-back send after clean disarm must reuse warm process: expected={agy_spawns_disarm}, got={}",
            acp.process_spawn_count()
        );
        world.hit("acp_sm.clean_turn_guard_disarmed_back_to_back_send");
        oracle.check_step_invariants(world)?;

        // 1C-4: Single-threaded natural repro (ZERO failpoints) of `UpdateSessionState`
        // `clear_provider_session_id: true` vs Turn 2 `Starting`:
        // Turn 1 is `RunningPrompt` on `S` -> `chat.steer` reuses `S` (`Starting`) and awaits
        // `cancel_rx` -> `bot.update` invalidates `live_sessions` -> Turn 1 settles with
        // `invalidated: true` and emits `UpdateSessionState(S, Closed, clear_provider_session_id: true)`.
        // `UpdateSessionState` MUST NOT clobber Turn 2's `Starting` row!
        let mut inv_turn = slow_turn("Invalidate steer base ", "never", 800);
        inv_turn.cancel_settle_delay_ms = 200;
        acp.enqueue_turn(inv_turn);
        acp.enqueue_turn(fast_turn(
            "Turn 2 completed despite mid-steer bot invalidation.",
        ));
        let send_inv = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": agy_thread_id,
                "text": "Run turn before mid-steer bot.update invalidation",
                "client_request_key": format!("sm-agy-inv-send-{seed}"),
            }),
        )?;
        let inv_asst =
            unqualified_entity_id(send_inv["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == inv_asst && combined_text(m).contains("Invalidate steer base")))
        })?;
        let steer_inv = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": agy_thread_id,
                "text": "Steer right before bot.update invalidation",
                "client_request_key": format!("sm-agy-inv-steer-{seed}"),
            }),
        )?;
        let steer_inv_asst =
            unqualified_entity_id(steer_inv["assistant_message_id"].as_str().unwrap()).to_owned();
        // Mutate the bot's role_instruction while Turn 1 is still in `CancellingPrompt` and
        // Turn 2 is waiting on `cancel_rx` with `S = Starting`.
        let _ = remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": agy_bot_id,
                "role_instruction": "Updated instruction mid-steer to trigger invalidation",
            }),
        )?;
        world.wait_until(10_000, |w| {
            let msgs = list_messages(w, &agy_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == steer_inv_asst && m.status != ChatMessageStatus::Streaming))
        })?;
        let inv_msg = list_messages(world, &agy_thread_id)?
            .into_iter()
            .find(|m| m.id == steer_inv_asst)
            .context("steer_inv message missing")?;
        ensure!(
            inv_msg.status == ChatMessageStatus::Completed
                && combined_text(&inv_msg)
                    .contains("Turn 2 completed despite mid-steer bot invalidation."),
            "steer_inv turn failed or had unexpected text: status={:?}, text={:?}, session={:?}",
            inv_msg.status,
            combined_text(&inv_msg),
            latest_session_for_thread(world, &agy_raw_tid)?
        );
        world.hit("acp_sm.steer_invalidate_no_starting_clobber");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // PHASE 1D: `AcpBackendKind::Agy` Non-Interrupting Native Prompt-Steer Matrix
        //           (Concurrent `session/prompt` baton-handoff: ZERO `session/cancel`,
        //           ZERO respawn, active `/swarm` preservation, startup ordering barrier,
        //           pending-permission guard, and `-32603` reject fallback)
        // =========================================================================
        let native_agy_bot = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Agy Native Prompt-Steer Bot",
                "profile_id": "agy",
            }),
        )?;
        let native_agy_bot_id = native_agy_bot["bot"]["id"]
            .as_str()
            .context("native agy bot id missing")?
            .to_owned();
        let native_agy_tid = format!("thread:bot:{}", unqualified_entity_id(&native_agy_bot_id));
        let native_agy_raw_tid = unqualified_entity_id(&native_agy_tid).to_owned();

        // Warm up the Agy process with one baseline turn.
        acp.enqueue_turn(fast_turn("Agy native steer warm ready."));
        let agy_warm_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Warm up Agy native steer",
                "client_request_key": format!("sm-agy-native-warm-{seed}"),
            }),
        )?;
        let agy_warm_asst =
            unqualified_entity_id(agy_warm_send["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == agy_warm_asst && m.status == ChatMessageStatus::Completed))
        })?;
        let native_agy_spawns_base = acp.process_spawn_count();
        let native_agy_mcp_token = acp
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .last()
            .and_then(|c| c.mcp_bridge.as_ref())
            .map(|b| b.mcp_token.clone())
            .context("native agy mcp token missing")?;
        let native_agy_provider_sid = latest_session_for_thread(world, &native_agy_raw_tid)?
            .and_then(|s| s.provider_session_id)
            .context("native agy provider_session_id missing")?;

        // 1D-1: `Agy` native prompt-steer (`P1 -> P2` baton-handoff):
        //       ZERO `session/cancel`, ZERO respawn, strict causal sequence order, MCP token preserved!
        let cancels_before_1d1 = acp.cancel_count();
        let prompt_steers_before_1d1 = acp.prompt_steer_count();
        acp.enqueue_turn(slow_turn("Agy P1 initial ", "never reached p1 tail", 800));
        acp.enqueue_turn(fast_turn("Agy P2 steered completion."));
        let send_1d1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Start Agy P1 work",
                "client_request_key": format!("sm-agy-1d1-send-{seed}"),
            }),
        )?;
        let user_1d1_p1 =
            unqualified_entity_id(send_1d1["message"]["id"].as_str().unwrap()).to_owned();
        let asst_1d1 =
            unqualified_entity_id(send_1d1["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            let got_chunk = msgs
                .iter()
                .any(|m| m.id == asst_1d1 && combined_text(m).contains("Agy P1 initial"));
            Ok(got_chunk)
        })?;

        let steer_1d1 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Focus on baton handoff without cancelling",
                "client_request_key": format!("sm-agy-1d1-steer-{seed}"),
            }),
        )?;
        ensure!(
            steer_1d1["steered"].as_bool() == Some(true)
                && steer_1d1["native_steer"].as_bool() == Some(true)
                && steer_1d1["cancelled_previous"].as_bool() == Some(false),
            "expected Agy native prompt-steer response, got {steer_1d1}"
        );
        let user_1d1_steer =
            unqualified_entity_id(steer_1d1["message"]["id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_p2 = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Agy P2 steered completion.")
            });
            Ok(!any_streaming && has_p2)
        })?;
        ensure!(
            acp.cancel_count() == cancels_before_1d1,
            "Agy native prompt-steer MUST send ZERO session/cancel: before={cancels_before_1d1}, after={}",
            acp.cancel_count()
        );
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "Agy native prompt-steer MUST NOT respawn: base={native_agy_spawns_base}, after={}",
            acp.process_spawn_count()
        );
        ensure!(
            acp.prompt_steer_count() == prompt_steers_before_1d1 + 1,
            "expected prompt_steer_count == {}, got {}",
            prompt_steers_before_1d1 + 1,
            acp.prompt_steer_count()
        );
        let msgs_1d1 = list_messages(world, &native_agy_tid)?;
        let p1_user_seq_1d1 = msgs_1d1
            .iter()
            .find(|m| m.id == user_1d1_p1)
            .context("1D-1 P1 user message missing")?
            .sequence;
        let steer_user_seq_1d1 = msgs_1d1
            .iter()
            .find(|m| m.id == user_1d1_steer)
            .context("1D-1 steer user message missing")?
            .sequence;
        let _ = assert_causal_reply_after(
            &msgs_1d1,
            &user_1d1_p1,
            "Agy P1 initial",
            "1D-1 P1 pre-steer reply",
        )?;
        let p2_reply_seq_1d1 = assert_causal_reply_after(
            &msgs_1d1,
            &user_1d1_steer,
            "Agy P2 steered completion.",
            "1D-1 Agy native prompt-steer",
        )?;
        ensure!(
            p1_user_seq_1d1 < steer_user_seq_1d1 && steer_user_seq_1d1 < p2_reply_seq_1d1,
            "1D-1 causal sequence violated: p1_user={p1_user_seq_1d1}, steer_user={steer_user_seq_1d1}, p2_reply={p2_reply_seq_1d1}"
        );
        ensure!(
            msgs_1d1.last().is_some_and(|m| m.id != user_1d1_steer),
            "1D-1 left dangling user steer at thread tail: {:?}",
            format_thread_tail_summary(&msgs_1d1)
        );
        ensure!(
            world
                .server(HOST)
                .unwrap()
                .verify_mcp_token(&native_agy_mcp_token),
            "Agy warm process MCP token must remain valid after native prompt-steer"
        );
        world.hit("acp_sm.agy_native_prompt_steer_zero_cancel");
        oracle.check_step_invariants(world)?;

        // 1D-2: Rapid double/triple `Agy` native prompt-steer (`P1 -> P2 -> P3` back-to-back):
        //       ZERO `session/cancel`, ZERO respawn, strict FIFO causal delivery without hanging!
        let cancels_before_1d2 = acp.cancel_count();
        let prompt_steers_before_1d2 = acp.prompt_steer_count();
        acp.enqueue_turn(slow_turn("Agy triple P1 ", "never1", 800));
        acp.enqueue_turn(slow_turn("Agy triple P2 ", "never2", 800));
        acp.enqueue_turn(fast_turn("Agy triple P3 final."));
        let send_1d2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Start Agy triple P1",
                "client_request_key": format!("sm-agy-1d2-p1-{seed}"),
            }),
        )?;
        let user_1d2_p1 =
            unqualified_entity_id(send_1d2["message"]["id"].as_str().unwrap()).to_owned();
        let asst_1d2 =
            unqualified_entity_id(send_1d2["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == asst_1d2 && combined_text(m).contains("Agy triple P1")))
        })?;
        // Fire P2 and P3 immediately back-to-back with ZERO wait in between!
        let steer_1d2_p2 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Rapid Agy steer P2",
                "client_request_key": format!("sm-agy-1d2-p2-{seed}"),
            }),
        )?;
        let steer_1d2_p3 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Rapid Agy steer P3",
                "client_request_key": format!("sm-agy-1d2-p3-{seed}"),
            }),
        )?;
        for (label, res) in [("P2", &steer_1d2_p2), ("P3", &steer_1d2_p3)] {
            ensure!(
                res["steered"].as_bool() == Some(true)
                    && res["native_steer"].as_bool() == Some(true)
                    && res["cancelled_previous"].as_bool() == Some(false),
                "rapid Agy steer {label} must stay on native prompt-steer: {res}"
            );
        }
        let user_1d2_p2 =
            unqualified_entity_id(steer_1d2_p2["message"]["id"].as_str().unwrap()).to_owned();
        let user_1d2_p3 =
            unqualified_entity_id(steer_1d2_p3["message"]["id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_p3 = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Agy triple P3 final.")
            });
            Ok(!any_streaming && has_p3)
        })?;
        ensure!(
            acp.cancel_count() == cancels_before_1d2,
            "rapid Agy P1->P2->P3 steer MUST send ZERO session/cancel: before={cancels_before_1d2}, after={}",
            acp.cancel_count()
        );
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "rapid Agy P1->P2->P3 steer MUST NOT respawn: base={native_agy_spawns_base}, after={}",
            acp.process_spawn_count()
        );
        ensure!(
            acp.prompt_steer_count() == prompt_steers_before_1d2 + 2,
            "expected prompt_steer_count == {}, got {}",
            prompt_steers_before_1d2 + 2,
            acp.prompt_steer_count()
        );
        let msgs_1d2 = list_messages(world, &native_agy_tid)?;
        let _ = assert_causal_reply_after(
            &msgs_1d2,
            &user_1d2_p1,
            "Agy triple P1",
            "1D-2 rapid triple P1 reply",
        )?;
        let p2_reply_seq_1d2 = assert_causal_reply_after(
            &msgs_1d2,
            &user_1d2_p2,
            "Agy triple P2",
            "1D-2 rapid triple P2 reply",
        )?;
        let p3_reply_seq_1d2 = assert_causal_reply_after(
            &msgs_1d2,
            &user_1d2_p3,
            "Agy triple P3 final.",
            "1D-2 rapid triple P3 reply",
        )?;
        ensure!(
            p2_reply_seq_1d2 <= p3_reply_seq_1d2
                && msgs_1d2.last().is_some_and(|m| m.id != user_1d2_p3),
            "1D-2 rapid triple steer causal tail violated (p2_reply={p2_reply_seq_1d2}, p3_reply={p3_reply_seq_1d2}, tail={:?})",
            format_thread_tail_summary(&msgs_1d2)
        );
        world.hit("acp_sm.agy_rapid_triple_prompt_steer_zero_cancel");
        oracle.check_step_invariants(world)?;

        // 1D-2b: Rapid triple steer (`P1 -> P2 -> P3`) where intermediate `P2` emits ZERO
        //        text/parts before `P3` takes the baton:
        //        ZERO `session/cancel`, ZERO respawn, strict causal order, and ZERO empty
        //        `Completed` ghost message!
        let cancels_before_1d2b = acp.cancel_count();
        acp.enqueue_turn(slow_turn("Agy empty-mid P1 ", "never1", 800));
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "usage_update",
                    "usage": { "inputTokens": 8, "outputTokens": 0 }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-empty-mid-p2-tail" }
                }),
            ],
            inter_chunk_delay_ms: 800,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(fast_turn("Agy empty-mid P3 final."));
        let send_1d2b = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Start Agy empty-mid triple P1",
                "client_request_key": format!("sm-agy-1d2b-p1-{seed}"),
            }),
        )?;
        let user_1d2b_p1 =
            unqualified_entity_id(send_1d2b["message"]["id"].as_str().unwrap()).to_owned();
        let asst_1d2b =
            unqualified_entity_id(send_1d2b["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == asst_1d2b && combined_text(m).contains("Agy empty-mid P1")))
        })?;
        let steer_1d2b_p2 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Rapid Agy empty-mid steer P2",
                "client_request_key": format!("sm-agy-1d2b-p2-{seed}"),
            }),
        )?;
        let steer_1d2b_p3 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Rapid Agy empty-mid steer P3",
                "client_request_key": format!("sm-agy-1d2b-p3-{seed}"),
            }),
        )?;
        for (label, res) in [("P2", &steer_1d2b_p2), ("P3", &steer_1d2b_p3)] {
            ensure!(
                res["steered"].as_bool() == Some(true)
                    && res["native_steer"].as_bool() == Some(true)
                    && res["cancelled_previous"].as_bool() == Some(false),
                "1D-2b rapid Agy steer {label} must stay on native prompt-steer: {res}"
            );
        }
        let user_1d2b_p2 =
            unqualified_entity_id(steer_1d2b_p2["message"]["id"].as_str().unwrap()).to_owned();
        let user_1d2b_p3 =
            unqualified_entity_id(steer_1d2b_p3["message"]["id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_p3 = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Agy empty-mid P3 final.")
            });
            Ok(!any_streaming && has_p3)
        })?;
        ensure!(
            acp.cancel_count() == cancels_before_1d2b,
            "1D-2b rapid triple steer with empty P2 MUST send ZERO session/cancel"
        );
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "1D-2b rapid triple steer with empty P2 MUST NOT respawn"
        );
        let msgs_1d2b = list_messages(world, &native_agy_tid)?;
        let p1_seq_1d2b = msgs_1d2b
            .iter()
            .find(|m| m.id == user_1d2b_p1)
            .context("1D-2b P1 user missing")?
            .sequence;
        let p2_seq_1d2b = msgs_1d2b
            .iter()
            .find(|m| m.id == user_1d2b_p2)
            .context("1D-2b P2 user missing")?
            .sequence;
        let p3_seq_1d2b = msgs_1d2b
            .iter()
            .find(|m| m.id == user_1d2b_p3)
            .context("1D-2b P3 user missing")?
            .sequence;
        let _ = assert_causal_reply_after(
            &msgs_1d2b,
            &user_1d2b_p1,
            "Agy empty-mid P1",
            "1D-2b P1 reply",
        )?;
        let p3_reply_seq_1d2b = assert_causal_reply_after(
            &msgs_1d2b,
            &user_1d2b_p3,
            "Agy empty-mid P3 final.",
            "1D-2b P3 reply after empty P2",
        )?;
        ensure!(
            p1_seq_1d2b < p2_seq_1d2b
                && p2_seq_1d2b < p3_seq_1d2b
                && p3_seq_1d2b < p3_reply_seq_1d2b,
            "1D-2b causal order violated: p1={p1_seq_1d2b}, p2={p2_seq_1d2b}, p3={p3_seq_1d2b}, p3_reply={p3_reply_seq_1d2b}"
        );
        ensure!(
            msgs_1d2b.iter().all(|m| {
                m.sender_kind == canban_bots::ChatSenderKind::User
                    || m.status != ChatMessageStatus::Completed
                    || !m.parts.is_empty()
            }),
            "1D-2b empty P2 left an empty Completed ghost message: {:?}",
            format_thread_tail_summary(&msgs_1d2b)
        );
        world.hit("acp_sm.agy_rapid_triple_steer_empty_p2_zero_ghost");
        oracle.check_step_invariants(world)?;

        // 1D-3: `Agy` prompt-steer startup ordering barrier:
        //       Steer immediately after `PromptStarted` BEFORE `P1` emits its first
        //       `session/update` (200ms pre-first-chunk delay) -> `P2` is held until `P1`'s
        //       first update arrives, then completes cleanly with ZERO cancel and ZERO deadlock!
        let cancels_before_1d3 = acp.cancel_count();
        let telemetry_start_1d3 = acp.prompt_telemetry().len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Agy barrier P1 first " }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never barrier tail" }
                }),
            ],
            pre_first_chunk_delay_ms: 200,
            inter_chunk_delay_ms: 800,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(fast_turn("Agy barrier P2 ordered."));
        let send_1d3 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Start Agy startup barrier P1",
                "client_request_key": format!("sm-agy-1d3-p1-{seed}"),
            }),
        )?;
        let user_1d3_p1 =
            unqualified_entity_id(send_1d3["message"]["id"].as_str().unwrap()).to_owned();
        let asst_1d3 =
            unqualified_entity_id(send_1d3["assistant_message_id"].as_str().unwrap()).to_owned();
        // Wait only until `RunningPrompt` (BEFORE the 200ms pre-first-chunk delay elapses!).
        world.wait_until(5_000, |w| {
            Ok(w.server(HOST)
                .unwrap()
                .live_acp_session_phase(&native_agy_raw_tid)
                .is_some_and(|p| p.can_native_steer()))
        })?;
        let pre_steer_msg_1d3 = list_messages(world, &native_agy_tid)?
            .into_iter()
            .find(|m| m.id == asst_1d3)
            .context("1D-3 message missing before steer")?;
        ensure!(
            !combined_text(&pre_steer_msg_1d3).contains("Agy barrier P1 first"),
            "1D-3 expected P1 to still be pre-first-chunk when immediate steer fires"
        );
        let steer_1d3 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Immediate steer before first update",
                "client_request_key": format!("sm-agy-1d3-p2-{seed}"),
            }),
        )?;
        ensure!(
            steer_1d3["steered"].as_bool() == Some(true)
                && steer_1d3["native_steer"].as_bool() == Some(true)
                && steer_1d3["cancelled_previous"].as_bool() == Some(false),
            "1D-3 immediate steer must use native prompt-steer: {steer_1d3}"
        );
        let user_1d3_steer =
            unqualified_entity_id(steer_1d3["message"]["id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_p2 = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Agy barrier P2 ordered.")
            });
            Ok(!any_streaming && has_p2)
        })?;
        let tel_1d3 = acp.prompt_telemetry();
        let pair_1d3 = &tel_1d3[telemetry_start_1d3..];
        ensure!(
            pair_1d3.len() >= 2
                && !pair_1d3[0].chunk_emitted_at_ms.is_empty()
                && pair_1d3[1].prompt_received_at_ms >= pair_1d3[0].chunk_emitted_at_ms[0],
            "startup ordering barrier MUST hold P2 until P1 emits first session/update: pair={pair_1d3:?}"
        );
        ensure!(
            acp.cancel_count() == cancels_before_1d3,
            "1D-3 startup barrier steer MUST send ZERO session/cancel"
        );
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "1D-3 startup barrier steer MUST NOT respawn"
        );
        let msgs_1d3 = list_messages(world, &native_agy_tid)?;
        let _ = assert_causal_reply_after(
            &msgs_1d3,
            &user_1d3_p1,
            "Agy barrier P1 first",
            "1D-3 startup barrier P1 reply",
        )?;
        let _ = assert_causal_reply_after(
            &msgs_1d3,
            &user_1d3_steer,
            "Agy barrier P2 ordered.",
            "1D-3 startup barrier P2 reply",
        )?;
        ensure!(
            msgs_1d3.last().is_some_and(|m| m.id != user_1d3_steer),
            "1D-3 left dangling steer at tail: {:?}",
            format_thread_tail_summary(&msgs_1d3)
        );
        world.hit("acp_sm.agy_startup_barrier_prompt_steer_ordered");
        oracle.check_step_invariants(world)?;

        // 1D-4: `Agy` open `pending_permission` steer guard:
        //       When `session/request_permission` is unanswered, `try_claim_native_steer` MUST
        //       refuse concurrent `session/prompt` (preventing `-32603` / wedge) and fall back
        //       cleanly with warm process reuse.
        let prompt_steers_before_1d4 = acp.prompt_steer_count();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Agy perm P1 waiting..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": " never perm tail" }
                }),
            ],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(fast_turn("Agy post-permission guarded steer completed."));
        let _send_1d4 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Trigger permission request on Agy",
                "client_request_key": format!("sm-agy-1d4-p1-{seed}"),
            }),
        )?;
        world.wait_until(5_000, |w| {
            let snap = w.server(HOST).unwrap().snapshot()?;
            Ok(snap.pending_actions.iter().any(|a| {
                a.status.is_open() && a.kind == "permission" && a.thread_id == native_agy_raw_tid
            }))
        })?;
        let steer_1d4 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Steer while permission is open",
                "client_request_key": format!("sm-agy-1d4-steer-{seed}"),
            }),
        )?;
        ensure!(
            steer_1d4["steered"].as_bool() == Some(true)
                && steer_1d4["native_steer"].as_bool() != Some(true)
                && steer_1d4["cancelled_previous"].as_bool() == Some(true),
            "Agy steer during open permission MUST NOT use concurrent prompt-steer: {steer_1d4}"
        );
        let asst_1d4 =
            unqualified_entity_id(steer_1d4["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == asst_1d4 && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            acp.prompt_steer_count() == prompt_steers_before_1d4,
            "open permission guard MUST prevent concurrent session/prompt on wire"
        );
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "open permission fallback must keep warm process alive: base={native_agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            world
                .server(HOST)
                .unwrap()
                .verify_mcp_token(&native_agy_mcp_token),
            "MCP token must remain valid after open-permission guarded steer"
        );
        world.hit("acp_sm.agy_open_permission_guard_no_concurrent_prompt");
        oracle.check_step_invariants(world)?;

        // 1D-5: `Agy` prompt-steer wire rejection (`FP_ACP_NATIVE_STEER_REJECT` -> `-32603`):
        //       `session_steer` detects immediate rejection, returns Err without hanging
        //       `session_prompt`, and `spawn_native_steer_or_fallback` recovers via warm
        //       cancel-reuse with ZERO respawn!
        acp.failpoints().arm(
            FP_ACP_NATIVE_STEER_REJECT,
            FailpointAction::FailOnce("reject Agy prompt steer with -32603".into()),
        );
        acp.enqueue_turn(slow_turn("Agy reject P1 ", "never reject tail", 800));
        acp.enqueue_turn(fast_turn("Agy reject fallback warm completion."));
        let send_1d5 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Start Agy turn before -32603 steer reject",
                "client_request_key": format!("sm-agy-1d5-p1-{seed}"),
            }),
        )?;
        let asst_1d5 =
            unqualified_entity_id(send_1d5["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let phase_ok = w
                .server(HOST)
                .unwrap()
                .live_acp_session_phase(&native_agy_raw_tid)
                .is_some_and(|p| p.can_native_steer());
            let msgs = list_messages(w, &native_agy_tid)?;
            let got_chunk = msgs
                .iter()
                .any(|m| m.id == asst_1d5 && combined_text(m).contains("Agy reject P1"));
            Ok(phase_ok && got_chunk)
        })?;
        let _steer_1d5 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Steer rejected with -32603 must fall back cleanly",
                "client_request_key": format!("sm-agy-1d5-p2-{seed}"),
            }),
        )?;
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            Ok(msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Agy reject fallback warm completion.")
            }))
        })?;
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "Agy -32603 reject fallback MUST reuse warm process (zero respawn): base={native_agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        ensure!(
            world
                .server(HOST)
                .unwrap()
                .verify_mcp_token(&native_agy_mcp_token),
            "Agy MCP token must remain valid after -32603 fallback"
        );
        world.hit("acp_sm.agy_prompt_steer_reject_fallback_zero_respawn");
        oracle.check_step_invariants(world)?;

        // 1D-6: `Agy` active `/swarm` steer:
        //       Coordinator `session/prompt` is open waiting on live `/swarm` workers ->
        //       `chat.steer` MUST take native prompt-steer with ZERO `session/cancel`, ZERO
        //       respawn, and ZERO swarm worker cancellations/interruptions!
        let swarm_source = world
            .swarm_source(HOST)
            .context("SimSwarmSource missing for 1D-6")?;
        swarm_source.set_agy_raw_files(
            &native_agy_provider_sid,
            Some(
                json!({
                    "version": 1,
                    "backend": "local",
                    "swarm_id": "sw-agy-steer-live",
                    "created_at": "2026-12-20T08:00:00Z"
                })
                .to_string(),
            ),
            Some(
                json!({
                    "title": "Agy Live Steer Swarm",
                    "members": {
                        "coordinator": {
                            "conversation_id": native_agy_provider_sid,
                            "role": "coordinator",
                            "desired_state": "RUNNING",
                            "phase": "RUNNING",
                            "wake_mode": "working",
                            "killed": false
                        },
                        "worker-alpha": {
                            "conversation_id": "worker-conv-steer-alpha",
                            "role": "worker",
                            "desired_state": "RUNNING",
                            "phase": "RUNNING",
                            "wake_mode": "working",
                            "killed": false
                        },
                        "worker-beta": {
                            "conversation_id": "worker-conv-steer-beta",
                            "role": "worker",
                            "desired_state": "RUNNING",
                            "phase": "STOPPED",
                            "wake_mode": "mentions",
                            "killed": false
                        }
                    }
                })
                .to_string(),
            ),
            Some(format!(
                "{}\n",
                json!({"seq":1,"agent":"coordinator","text":"@worker-alpha Start background analysis","time":"2026-12-20 08:00:01","kind":"brief"})
            )),
            None,
        );
        let cancels_before_1d6 = acp.cancel_count();
        let prompt_steers_before_1d6 = acp.prompt_steer_count();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-sw-steer-title",
                    "title": "swarm",
                    "status": "completed",
                    "rawInput": { "action": "title", "title": "Agy Live Steer Swarm" }
                }),
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-sw-steer-wait",
                    "title": "swarm_wait",
                    "status": "running",
                    "rawInput": { "since": 1 }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Coordinator waiting on swarm workers..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": " never unsteered swarm tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_200,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(fast_turn(
            "Coordinator steered cleanly while swarm workers stayed alive.",
        ));
        let send_1d6 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Run /swarm and coordinate workers",
                "client_request_key": format!("sm-agy-1d6-swarm-{seed}"),
            }),
        )?;
        let user_1d6_send =
            unqualified_entity_id(send_1d6["message"]["id"].as_str().unwrap()).to_owned();
        // Wait until coordinator prompt is open AND swarm observation shows active workers.
        world.wait_until(5_000, |w| {
            let _ = w.server(HOST).unwrap().call(
                "swarm.list",
                json!({ "thread_id": native_agy_raw_tid, "include_completed": false }),
            );
            let runs_val = w.server(HOST).unwrap().call(
                "agent.runs.list",
                json!({ "thread_id": native_agy_raw_tid, "include_nested": true }),
            )?;
            let runs: Vec<AgentRunRecord> = serde_json::from_value(runs_val["runs"].clone())?;
            let worker_live = runs.iter().any(|r| {
                r.roster_name.as_deref() == Some("worker-alpha")
                    && r.status == AgentRunStatus::Running
            });
            let phase_ok = w
                .server(HOST)
                .unwrap()
                .live_acp_session_phase(&native_agy_raw_tid)
                .is_some_and(|p| p.can_native_steer());
            Ok(worker_live && phase_ok)
        })?;
        let steer_1d6 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Reprioritize worker-alpha without interrupting the swarm",
                "client_request_key": format!("sm-agy-1d6-steer-{seed}"),
            }),
        )?;
        ensure!(
            steer_1d6["steered"].as_bool() == Some(true)
                && steer_1d6["native_steer"].as_bool() == Some(true)
                && steer_1d6["cancelled_previous"].as_bool() == Some(false),
            "active /swarm steer on Agy MUST use native prompt-steer: {steer_1d6}"
        );
        let user_1d6_steer =
            unqualified_entity_id(steer_1d6["message"]["id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_reply = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m)
                        .contains("Coordinator steered cleanly while swarm workers stayed alive.")
            });
            Ok(!any_streaming && has_reply)
        })?;
        ensure!(
            acp.cancel_count() == cancels_before_1d6,
            "active /swarm steer on Agy MUST send ZERO session/cancel: before={cancels_before_1d6}, after={}",
            acp.cancel_count()
        );
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "active /swarm steer on Agy MUST NOT respawn: base={native_agy_spawns_base}, after={}",
            acp.process_spawn_count()
        );
        ensure!(
            acp.prompt_steer_count() == prompt_steers_before_1d6 + 1,
            "expected prompt_steer_count increment on active /swarm steer"
        );
        let swarms_after_1d6: Vec<SwarmGroupRecord> = serde_json::from_value(
            world.server(HOST).unwrap().call(
                "swarm.list",
                json!({ "thread_id": native_agy_raw_tid, "include_completed": true }),
            )?["swarms"]
                .clone(),
        )?;
        ensure!(
            swarms_after_1d6
                .iter()
                .any(|s| s.status == SwarmStatus::Active),
            "active /swarm must remain Active (not Cancelled/Interrupted) after Agy steer: {swarms_after_1d6:?}"
        );
        let runs_after_1d6: Vec<AgentRunRecord> = serde_json::from_value(
            world.server(HOST).unwrap().call(
                "agent.runs.list",
                json!({ "thread_id": native_agy_raw_tid, "include_nested": true }),
            )?["runs"]
                .clone(),
        )?;
        ensure!(
            runs_after_1d6.iter().any(|r| {
                r.roster_name.as_deref() == Some("worker-alpha")
                    && r.status == AgentRunStatus::Running
            }) && !runs_after_1d6.iter().any(|r| {
                matches!(r.status, AgentRunStatus::Cancelled | AgentRunStatus::Failed)
            }),
            "active /swarm workers must NOT be cancelled/interrupted by Agy steer: {runs_after_1d6:?}"
        );
        let msgs_1d6 = list_messages(world, &native_agy_tid)?;
        let send_seq_1d6 = msgs_1d6
            .iter()
            .find(|m| m.id == user_1d6_send)
            .context("1D-6 send user message missing")?
            .sequence;
        let steer_seq_1d6 = msgs_1d6
            .iter()
            .find(|m| m.id == user_1d6_steer)
            .context("1D-6 steer user message missing")?
            .sequence;
        let reply_seq_1d6 = assert_causal_reply_after(
            &msgs_1d6,
            &user_1d6_steer,
            "Coordinator steered cleanly while swarm workers stayed alive.",
            "1D-6 active /swarm steer",
        )?;
        ensure!(
            send_seq_1d6 < steer_seq_1d6 && steer_seq_1d6 < reply_seq_1d6,
            "1D-6 causal sequence violated: send={send_seq_1d6}, steer={steer_seq_1d6}, reply={reply_seq_1d6}"
        );
        ensure!(
            msgs_1d6.last().is_some_and(|m| m.id != user_1d6_steer),
            "1D-6 left dangling user steer at tail: {:?}",
            format_thread_tail_summary(&msgs_1d6)
        );
        // Cleanly mark the simulated swarm completed so post-test quiescence stays tidy.
        swarm_source.set_agy_raw_members(
            &native_agy_provider_sid,
            json!({
                "title": "Agy Live Steer Swarm",
                "members": {
                    "coordinator": {
                        "conversation_id": native_agy_provider_sid,
                        "role": "coordinator",
                        "desired_state": "STOPPED",
                        "phase": "STOPPED",
                        "wake_mode": "working",
                        "killed": false
                    },
                    "worker-alpha": {
                        "conversation_id": "worker-conv-steer-alpha",
                        "role": "worker",
                        "desired_state": "KILLED",
                        "phase": "COMPLETED",
                        "wake_mode": "working",
                        "killed": false
                    },
                    "worker-beta": {
                        "conversation_id": "worker-conv-steer-beta",
                        "role": "worker",
                        "desired_state": "STOPPED",
                        "phase": "COMPLETED",
                        "wake_mode": "mentions",
                        "killed": false
                    }
                }
            })
            .to_string(),
        );
        let _ = world.server(HOST).unwrap().call(
            "swarm.list",
            json!({ "thread_id": native_agy_raw_tid, "include_completed": true }),
        );
        world.hit("acp_sm.agy_active_swarm_steer_zero_cancel");
        oracle.check_step_invariants(world)?;

        // 1D-7: Explicit `chat.cancel` during `Agy` native prompt-steer startup barrier MUST NOT
        //       deadlock or resurrect the cancelled turn via `spawn_native_steer_or_fallback`!
        let prompt_count_before_1d7 = acp.prompt_telemetry().len();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Never emitted before cancel " }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never tail" }
                }),
            ],
            pre_first_chunk_delay_ms: 400,
            inter_chunk_delay_ms: 800,
            ..SimAcpScriptedTurn::default()
        });
        let send_1d7 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": native_agy_tid,
                "text": "Start P1 before cancel-during-steer",
                "client_request_key": format!("sm-agy-1d7-p1-{seed}"),
            }),
        )?;
        let asst_1d7 =
            unqualified_entity_id(send_1d7["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            Ok(w.server(HOST)
                .unwrap()
                .live_acp_session_phase(&native_agy_raw_tid)
                .is_some_and(|p| p.can_native_steer()))
        })?;
        // Trigger native steer (blocks on startup ordering barrier), then immediately cancel!
        let _steer_1d7 = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": native_agy_tid,
                "text": "Steer P2 that must NOT resurrect after chat.cancel",
                "client_request_key": format!("sm-agy-1d7-p2-{seed}"),
            }),
        )?;
        let _cancel_1d7 =
            remote_call(world, "chat.cancel", json!({ "thread_id": native_agy_tid }))?;
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &native_agy_tid)?;
            let settled = msgs
                .iter()
                .any(|m| m.id == asst_1d7 && m.status == ChatMessageStatus::Interrupted);
            let idle = w
                .server(HOST)
                .unwrap()
                .live_acp_session_phase(&native_agy_raw_tid)
                .is_some_and(|p| p.can_reuse_warm());
            Ok(settled && idle)
        })?;
        // Advance virtual time to prove no delayed fallback resurrects the cancelled turn.
        world.advance(std::time::Duration::from_millis(800))?;
        let msgs_after_1d7 = list_messages(world, &native_agy_tid)?;
        let pos_1d7 = msgs_after_1d7
            .iter()
            .position(|m| m.id == asst_1d7)
            .context("1D-7 interrupted assistant message missing")?;
        let resurrected = msgs_after_1d7[pos_1d7 + 1..]
            .iter()
            .any(|m| m.sender_kind == canban_bots::ChatSenderKind::Bot);
        ensure!(
            !resurrected,
            "explicit chat.cancel during Agy steer MUST NOT resurrect a fallback turn: {:?}",
            &msgs_after_1d7[pos_1d7..]
        );
        ensure!(
            acp.prompt_telemetry().len() == prompt_count_before_1d7 + 1,
            "cancelled steer P2 must not dispatch a second session/prompt: before={prompt_count_before_1d7}, after={}",
            acp.prompt_telemetry().len()
        );
        ensure!(
            acp.process_spawn_count() == native_agy_spawns_base,
            "cancel-during-steer must keep warm Agy process alive: base={native_agy_spawns_base}, got={}",
            acp.process_spawn_count()
        );
        world.hit("acp_sm.agy_cancel_during_steer_no_resurrection");
        oracle.check_step_invariants(world)?;

        // 1D-8: Exact 6-step user bug reproduction:
        //       1. Agy session executing -> 2. Antigravity unexpected exit (EOF) ->
        //       3. User sends `continue` (`session/load` on same `provider_session_id`) ->
        //       4. While executing, user sends live `chat.steer` ->
        //       5. Agent replies -> 6. Reload from SQLite (`chat.messages.list`) and assert
        //       strict causal sequence order `continue.seq < steer.seq < post_steer_reply.seq`
        //       and zero dangling unanswered steer at the bottom of the thread!
        let repro_bot = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Agy Restart Steer Repro Bot",
                "profile_id": "agy",
            }),
        )?;
        let repro_bot_id = repro_bot["bot"]["id"]
            .as_str()
            .context("repro bot id missing")?
            .to_owned();
        let repro_tid = format!("thread:bot:{}", unqualified_entity_id(&repro_bot_id));
        let repro_raw_tid = unqualified_entity_id(&repro_tid).to_owned();

        // Steps 1 & 2: Executing Agy session suffers unexpected EOF/restart.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Executing Agy turn before unexpected exit..." }
            })],
            inject_mid_stream_eof: true,
            ..SimAcpScriptedTurn::default()
        });
        let repro_crash_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": repro_tid,
                "text": "Run long task",
                "client_request_key": format!("sm-agy-1d8-crash-{seed}"),
            }),
        )?;
        let repro_crash_asst =
            unqualified_entity_id(repro_crash_send["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &repro_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == repro_crash_asst && m.status == ChatMessageStatus::Failed))
        })?;
        let crashed_sess = latest_session_for_thread(world, &repro_raw_tid)?
            .context("1D-8 crashed session missing")?;
        let crashed_provider_sid = crashed_sess
            .provider_session_id
            .clone()
            .context("1D-8 crashed session missing provider_session_id")?;
        ensure!(
            crashed_sess.state == AcpSessionState::Failed,
            "1D-8 expected crashed session Failed before continue, got {crashed_sess:?}"
        );

        // Step 3: User sends `continue` -> reconnects via `session/load` on same `provider_session_id`.
        acp.enqueue_turn(slow_turn(
            "Continuing after Antigravity restart... ",
            "never unsteered continue tail",
            800,
        ));
        acp.enqueue_turn(fast_turn("Post-steer agent reply after restart."));
        let repro_continue = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": repro_tid,
                "text": "continue",
                "client_request_key": format!("sm-agy-1d8-continue-{seed}"),
            }),
        )?;
        let repro_continue_user_id =
            unqualified_entity_id(repro_continue["message"]["id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let phase_ok = w
                .server(HOST)
                .unwrap()
                .live_acp_session_phase(&repro_raw_tid)
                .is_some_and(|p| p.can_native_steer());
            let msgs = list_messages(w, &repro_tid)?;
            let got_chunk = msgs
                .iter()
                .any(|m| combined_text(m).contains("Continuing after Antigravity restart..."));
            Ok(phase_ok && got_chunk)
        })?;

        // Step 4: While executing, user sends live `chat.steer`.
        let cancels_before_1d8 = acp.cancel_count();
        let repro_steer = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": repro_tid,
                "text": "Switch to final verification step",
                "client_request_key": format!("sm-agy-1d8-steer-{seed}"),
            }),
        )?;
        ensure!(
            repro_steer["steered"].as_bool() == Some(true)
                && repro_steer["native_steer"].as_bool() == Some(true)
                && repro_steer["cancelled_previous"].as_bool() == Some(false),
            "1D-8 expected Agy native prompt-steer after continue, got {repro_steer}"
        );
        let repro_steer_user_id =
            unqualified_entity_id(repro_steer["message"]["id"].as_str().unwrap()).to_owned();

        // Step 5: Agent finishes post-steer reply.
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &repro_tid)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_reply = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Post-steer agent reply after restart.")
            });
            Ok(!any_streaming && has_reply)
        })?;
        ensure!(
            acp.cancel_count() == cancels_before_1d8,
            "1D-8 Agy steer after restart MUST send ZERO session/cancel"
        );
        let recovered_sess = latest_session_for_thread(world, &repro_raw_tid)?
            .context("1D-8 recovered session missing")?;
        ensure!(
            recovered_sess.provider_session_id.as_deref() == Some(crashed_provider_sid.as_str()),
            "1D-8 expected continue to reload same provider_session_id '{crashed_provider_sid}', got {:?}",
            recovered_sess.provider_session_id
        );

        // Step 6: Reload full thread from SQLite (`chat.messages.list`, matching thread switch & return)
        //         and assert strict causal order `continue.seq < steer.seq < post_steer_reply.seq`.
        let reloaded_1d8: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": repro_tid, "limit": 100 }),
            )?["messages"]
                .clone(),
        )?;
        let continue_seq_1d8 = reloaded_1d8
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == repro_continue_user_id)
            .context("1D-8 continue user message missing after reload")?
            .sequence;
        let steer_seq_1d8 = reloaded_1d8
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == repro_steer_user_id)
            .context("1D-8 steer user message missing after reload")?
            .sequence;
        let post_steer_reply_seq_1d8 = assert_causal_reply_after(
            &reloaded_1d8,
            &repro_steer_user_id,
            "Post-steer agent reply after restart.",
            "1D-8 Agy EOF -> continue -> steer -> reload",
        )?;
        ensure!(
            continue_seq_1d8 < steer_seq_1d8 && steer_seq_1d8 < post_steer_reply_seq_1d8,
            "1D-8 causal order violated after reload: continue={continue_seq_1d8}, steer={steer_seq_1d8}, post_steer_reply={post_steer_reply_seq_1d8}"
        );
        ensure!(
            reloaded_1d8
                .last()
                .is_some_and(|m| unqualified_entity_id(&m.id) != repro_steer_user_id),
            "1D-8 left dangling unanswered steer message at thread tail after reload: {:?}",
            format_thread_tail_summary(&reloaded_1d8)
        );
        world.hit("acp_sm.agy_eof_continue_steer_causal_order");
        oracle.check_step_invariants(world)?;

        // 1D-8b: Zero-pre-steer-text (`parts = []`) edge case after Agy EOF:
        //        `continue` emits turn-level `usage_update` (satisfying startup barrier while
        //        leaving `msg_A.parts = []`), then `chat.steer` fires BEFORE any text/tool chunk!
        //        Must preserve strict causal order `continue.seq < steer.seq < post_steer_reply.seq`
        //        AND leave ZERO empty `Completed` ghost message at `seq N+1`!
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Executing before second Agy EOF..." }
            })],
            inject_mid_stream_eof: true,
            ..SimAcpScriptedTurn::default()
        });
        let repro_crash2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": repro_tid,
                "text": "Run second task before EOF",
                "client_request_key": format!("sm-agy-1d8b-crash-{seed}"),
            }),
        )?;
        let repro_crash2_asst =
            unqualified_entity_id(repro_crash2["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &repro_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == repro_crash2_asst && m.status == ChatMessageStatus::Failed))
        })?;

        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "usage_update",
                    "usage": { "inputTokens": 12, "outputTokens": 0 }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "never-emitted-empty-continue-tail" }
                }),
            ],
            inter_chunk_delay_ms: 1_200,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(fast_turn("Post-steer reply after zero-part continue."));
        let empty_continue = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": repro_tid,
                "text": "continue",
                "client_request_key": format!("sm-agy-1d8b-continue-{seed}"),
            }),
        )?;
        let empty_continue_user_id =
            unqualified_entity_id(empty_continue["message"]["id"].as_str().unwrap()).to_owned();
        let empty_continue_asst_id =
            unqualified_entity_id(empty_continue["assistant_message_id"].as_str().unwrap())
                .to_owned();
        world.wait_until(5_000, |w| {
            Ok(w.server(HOST)
                .unwrap()
                .live_acp_session_phase(&repro_raw_tid)
                .is_some_and(|p| p.can_native_steer()))
        })?;
        // Confirm `msg_A` truly has `parts = []` when `chat.steer` fires!
        let pre_steer_empty_msg = list_messages(world, &repro_tid)?
            .into_iter()
            .find(|m| m.id == empty_continue_asst_id)
            .context("1D-8b pre-steer assistant message missing")?;
        ensure!(
            pre_steer_empty_msg.parts.is_empty(),
            "1D-8b expected msg_A.parts == [] before steer, got {:?}",
            pre_steer_empty_msg.parts
        );
        let empty_steer = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": repro_tid,
                "text": "Pivot while zero-part prompt is still streaming",
                "client_request_key": format!("sm-agy-1d8b-steer-{seed}"),
            }),
        )?;
        ensure!(
            empty_steer["steered"].as_bool() == Some(true)
                && empty_steer["native_steer"].as_bool() == Some(true)
                && empty_steer["cancelled_previous"].as_bool() == Some(false),
            "1D-8b expected Agy native prompt-steer on zero-part continue: {empty_steer}"
        );
        let empty_steer_user_id =
            unqualified_entity_id(empty_steer["message"]["id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &repro_tid)?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_reply = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains("Post-steer reply after zero-part continue.")
            });
            Ok(!any_streaming && has_reply)
        })?;
        let reloaded_1d8b: Vec<ChatMessage> = serde_json::from_value(
            remote_call(
                world,
                "chat.messages.list",
                json!({ "thread_id": repro_tid, "limit": 100 }),
            )?["messages"]
                .clone(),
        )?;
        let empty_cont_seq = reloaded_1d8b
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == empty_continue_user_id)
            .context("1D-8b continue user message missing")?
            .sequence;
        let empty_steer_seq = reloaded_1d8b
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == empty_steer_user_id)
            .context("1D-8b steer user message missing")?
            .sequence;
        let empty_reply_seq = assert_causal_reply_after(
            &reloaded_1d8b,
            &empty_steer_user_id,
            "Post-steer reply after zero-part continue.",
            "1D-8b Agy EOF -> zero-part continue -> steer -> reload",
        )?;
        ensure!(
            empty_cont_seq < empty_steer_seq && empty_steer_seq < empty_reply_seq,
            "1D-8b causal order violated: continue={empty_cont_seq}, steer={empty_steer_seq}, reply={empty_reply_seq}"
        );
        ensure!(
            reloaded_1d8b.iter().all(|m| {
                m.sender_kind == canban_bots::ChatSenderKind::User
                    || m.status != ChatMessageStatus::Completed
                    || !m.parts.is_empty()
            }),
            "1D-8b left empty Completed ghost message after zero-part pre-steer handoff: {:?}",
            format_thread_tail_summary(&reloaded_1d8b)
        );
        ensure!(
            reloaded_1d8b
                .last()
                .is_some_and(|m| unqualified_entity_id(&m.id) != empty_steer_user_id),
            "1D-8b left dangling steer at tail: {:?}",
            format_thread_tail_summary(&reloaded_1d8b)
        );
        world.hit("acp_sm.agy_eof_continue_empty_pre_steer_causal_order");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // PHASE 2: Hook Inheritance on `chat.steer` (WorkflowTurnHook & DelegationWriteback)
        // =========================================================================
        world
            .exec_runner(HOST)
            .context("SimExecRunner missing")?
            .set_script_default("step_script", SimShellOutcome::ok("sm-script-ok\n"));
        let dir = world.project_dir(&format!("sm-wf-proj-{seed}"))?;
        let proj = remote_call(
            world,
            "project.create",
            json!({ "name": "SM Workflow Proj", "directory": dir }),
        )?;
        let project_id = proj["id"]
            .as_str()
            .context("project id missing")?
            .to_owned();
        let sources = remote_call(
            world,
            "workflow.sources",
            json!({ "project_id": project_id }),
        )?;
        remote_call(
            world,
            "workflow.apply",
            json!({
                "project_id": project_id,
                "revision": sources["revision"],
                "sources": [{ "filename": "sm-wf-flow.yaml", "source": WORKFLOW_STEER_YAML }],
            }),
        )?;
        let card = remote_call(
            world,
            "card.create",
            json!({
                "project_id": project_id,
                "title": "Workflow steer inheritance card",
                "workflow_id": "sm-wf-flow",
            }),
        )?;
        let card_id = card["id"].as_str().context("card id missing")?.to_owned();
        let raw_card_id = unqualified_entity_id(&card_id).to_owned();

        acp.enqueue_turn(slow_turn("WF agent initial ", "never", 800));
        acp.enqueue_turn(fast_turn("WF agent steered completion."));
        remote_call(
            world,
            "workflow.start",
            json!({
                "workflow_id": "sm-wf-flow",
                "card_id": card_id,
                "entry": "start",
                "request_key": format!("sm-wf-start-{seed}"),
            }),
        )?;

        // Wait for WorkflowRun to enter `waiting_agent` and start streaming on its bot thread.
        let wf_thread_id: String = {
            let mut found = None;
            world.wait_until(8_000, |w| {
                let snap = w.server(HOST).unwrap().snapshot()?;
                let active_run = snap.workflow_runs.iter().find(|r| {
                    r.card_id.as_deref() == Some(raw_card_id.as_str()) && r.state == "waiting_agent"
                });
                if let Some(run) = active_run
                    && let Some(tid) = run
                        .inputs
                        .get("bot_dispatch")
                        .and_then(|v| v.get("thread_id"))
                        .and_then(Value::as_str)
                {
                    let msgs = list_messages(w, tid)?;
                    if msgs
                        .iter()
                        .any(|m| combined_text(m).contains("WF agent initial"))
                    {
                        found = Some(tid.to_owned());
                        return Ok(true);
                    }
                }
                Ok(false)
            })?;
            found.context("workflow bot thread not found")?
        };

        // Steer the workflow bot thread -> WorkflowTurnHook MUST be inherited, NOT failed!
        remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": wf_thread_id,
                "text": "Use fast path and finish",
                "client_request_key": format!("sm-wf-steer-{seed}"),
            }),
        )?;

        // Wait for WorkflowRun to advance through `step_script` and reach `completed`!
        world.wait_until(10_000, |w| {
            let snap = w.server(HOST).unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_card_id.as_str()) && r.state == "completed"
            }))
        })?;
        world.hit("acp_sm.workflow_hook_inherited_on_steer");
        oracle.check_step_invariants(world)?;

        // 2B: DelegationWriteback inheritance on `chat.steer` (via real `deliver_routed_bot_message`)
        // Allow concurrent caller + delegated target ACP turns on `HOST`.
        world
            .server(HOST)
            .unwrap()
            .call("scheduler.configure", json!({ "max_agents": 4 }))?;
        let caller_bot = remote_call(
            world,
            "bot.create",
            json!({ "name": "Delegation Caller", "profile_id": "agy" }),
        )?;
        let target_bot = remote_call(
            world,
            "bot.create",
            json!({ "name": "Delegation Target", "profile_id": "pi" }),
        )?;
        let caller_bot_id =
            unqualified_entity_id(caller_bot["bot"]["id"].as_str().unwrap()).to_owned();
        let target_bot_id =
            unqualified_entity_id(target_bot["bot"]["id"].as_str().unwrap()).to_owned();
        let caller_tid = format!("thread:bot:{caller_bot_id}");
        let target_tid = format!("thread:bot:{target_bot_id}");

        // Keep caller bot in an active turn so `deliver_routed_bot_message` attaches a live
        // `Subagent` card + `DelegationWriteback` onto `caller_msg_id`.
        acp.state().lock().unwrap().scripted_turns.clear();
        acp.enqueue_turn(slow_turn(
            "Caller orchestrating ",
            "Caller finished.",
            2_000,
        ));
        acp.enqueue_turn(slow_turn("Target initial ", "never", 800));
        acp.enqueue_turn(fast_turn("Target steered delegated result."));
        let caller_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": caller_tid,
                "text": "Delegate to target",
                "client_request_key": format!("sm-del-caller-{seed}"),
            }),
        )?;
        let caller_msg_id =
            unqualified_entity_id(caller_send["assistant_message_id"].as_str().unwrap()).to_owned();
        if let Err(err) = world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &caller_tid)?;
            Ok(msgs.iter().any(|m| {
                m.id == caller_msg_id && combined_text(m).contains("Caller orchestrating")
            }))
        }) {
            let msgs = list_messages(world, &caller_tid)?;
            anyhow::bail!(
                "Phase 2B caller_send wait failed: {err:#} | caller_msg_id={caller_msg_id} | msgs={msgs:?}"
            );
        }

        let srv = world.server(HOST).unwrap();
        let delivered = srv.deliver_routed_bot_message(
            &target_bot_id,
            &caller_bot_id,
            "Execute delegated task",
            canban_bots::SourceTrust::TrustedOwner,
        )?;
        ensure!(
            delivered["assistant_message_id"].is_string(),
            "deliver_routed_bot_message did not spawn target ACP turn: {delivered}"
        );
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &target_tid)?;
            Ok(msgs
                .iter()
                .any(|m| combined_text(m).contains("Target initial")))
        })?;

        // Steer the target bot thread -> DelegationWriteback MUST be inherited!
        remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": target_tid,
                "text": "Refine delegated output",
                "client_request_key": format!("sm-del-steer-{seed}"),
            }),
        )?;
        world.wait_until(8_000, |w| {
            let msgs = list_messages(w, &caller_tid)?;
            Ok(msgs.iter().any(|m| {
                m.id == caller_msg_id
                    && m.parts.iter().any(|p| {
                        matches!(
                            p,
                            ChatContentPart::Subagent {
                                status,
                                summary: Some(sum),
                                ..
                            } if status == "completed"
                                && sum.contains("Target steered delegated result.")
                        )
                    })
            }))
        })?;
        // Wait for caller turn to finish cleanly before moving on.
        world.wait_until(8_000, |w| {
            let msgs = list_messages(w, &caller_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == caller_msg_id && m.status == ChatMessageStatus::Completed))
        })?;
        world.hit("acp_sm.delegation_hook_inherited_on_steer");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // PHASE 3: Full-Phase Unexpected Exit Matrix
        // =========================================================================
        let eof_bot = remote_call(
            world,
            "bot.create",
            json!({ "name": "EOF Matrix Bot", "profile_id": "agy" }),
        )?;
        let eof_bot_id = unqualified_entity_id(eof_bot["bot"]["id"].as_str().unwrap()).to_owned();
        let eof_tid = format!("thread:bot:{eof_bot_id}");

        // 3.1: EOF on `connect`
        acp.failpoints().arm(
            FP_ACP_EOF_ON_CONNECT,
            FailpointAction::FailOnce("eof connect".into()),
        );
        let s_conn = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Crash connect",
                "client_request_key": format!("sm-eof-conn-{seed}"),
            }),
        )?;
        let conn_asst =
            unqualified_entity_id(s_conn["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == conn_asst && m.status == ChatMessageStatus::Failed))
        })?;
        let sess_conn = latest_session_for_thread(world, &eof_tid)?.context("sess missing")?;
        ensure!(
            sess_conn.state == AcpSessionState::Failed && sess_conn.last_error.is_some(),
            "connect EOF must mark session Failed with last_error: {sess_conn:?}"
        );
        world.hit("acp_sm.eof_connect_failed");

        // 3.2: EOF on `initialize`
        acp.failpoints().arm(
            FP_ACP_EOF_ON_INITIALIZE,
            FailpointAction::FailOnce("eof initialize".into()),
        );
        let s_init = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Crash initialize",
                "client_request_key": format!("sm-eof-init-{seed}"),
            }),
        )?;
        let init_asst =
            unqualified_entity_id(s_init["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == init_asst && m.status == ChatMessageStatus::Failed))
        })?;
        let init_token = acp
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .last()
            .and_then(|c| c.mcp_bridge.as_ref())
            .map(|b| b.mcp_token.clone())
            .context("init token missing")?;
        ensure!(
            !world.server(HOST).unwrap().verify_mcp_token(&init_token),
            "MCP token must be revoked after initialize EOF"
        );
        world.hit("acp_sm.eof_initialize_failed");

        // Establish a persisted `provider_session_id` so `session/load` runs on next cold spawn.
        acp.enqueue_turn(fast_turn("Established provider session."));
        let s_est = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Establish session",
                "client_request_key": format!("sm-eof-est-{seed}"),
            }),
        )?;
        let est_asst =
            unqualified_entity_id(s_est["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == est_asst && m.status == ChatMessageStatus::Completed))
        })?;
        // Evict live session (preserving provider_session_id in DB) so next turn calls `session/load`.
        world.server(HOST).unwrap().evict_live_session(&eof_tid);

        // 3.3: EOF on `session/load`
        acp.failpoints().arm(
            FP_ACP_EOF_ON_SESSION_LOAD,
            FailpointAction::FailOnce("eof session/load".into()),
        );
        let s_load = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Crash session/load",
                "client_request_key": format!("sm-eof-load-{seed}"),
            }),
        )?;
        let load_asst =
            unqualified_entity_id(s_load["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == load_asst && m.status == ChatMessageStatus::Failed))
        })?;
        world.hit("acp_sm.eof_session_load_failed");

        // 3.4: EOF on `session/set_model` (configure explicit model on thread)
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": eof_tid,
                "acp_model": "sim-model-default",
            }),
        )?;
        acp.failpoints().arm(
            FP_ACP_EOF_ON_SET_MODEL,
            FailpointAction::FailOnce("eof set_model".into()),
        );
        let s_model = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Crash set_model",
                "client_request_key": format!("sm-eof-model-{seed}"),
            }),
        )?;
        let model_asst =
            unqualified_entity_id(s_model["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == model_asst && m.status == ChatMessageStatus::Failed))
        })?;
        world.hit("acp_sm.eof_set_model_failed");

        // 3.5: EOF during `waiting_permission` -> msg Failed, open permission Superseded!
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "About to ask permission..." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        acp.failpoints().arm(
            FP_ACP_EOF_WAITING_PERMISSION,
            FailpointAction::FailOnce("eof waiting_permission".into()),
        );
        let s_perm = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Crash waiting permission",
                "client_request_key": format!("sm-eof-perm-{seed}"),
            }),
        )?;
        let perm_asst =
            unqualified_entity_id(s_perm["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == perm_asst && m.status == ChatMessageStatus::Failed))
        })?;
        let actions_val = world
            .server(HOST)
            .unwrap()
            .call("action.list", json!({ "limit": 200 }))?;
        let actions: Vec<PendingAction> = serde_json::from_value(actions_val["actions"].clone())?;
        ensure!(
            !actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission" && a.thread_id == eof_tid),
            "no open permission actions may remain after waiting_permission EOF"
        );
        world.hit("acp_sm.eof_waiting_permission_superseded");

        // 3.6: EOF during `idle_async` -> async_msg MUST be Failed (NEVER Completed!)
        acp.enqueue_turn(fast_turn("Warm before idle async EOF."));
        let s_idle = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Warm for idle async",
                "client_request_key": format!("sm-eof-idle-{seed}"),
            }),
        )?;
        let idle_asst =
            unqualified_entity_id(s_idle["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == idle_asst && m.status == ChatMessageStatus::Completed))
        })?;
        let idle_provider_sid = latest_session_for_thread(world, &eof_tid)?
            .and_then(|s| s.provider_session_id)
            .context("idle provider_session_id missing")?;
        acp.inject_unsolicited_action(
            &idle_provider_sid,
            SimAcpUnsolicitedAction::SessionUpdate(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Unsolicited async work before crash." }
            })),
        )?;
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Streaming
                    && combined_text(m).contains("Unsolicited async work before crash.")
            }))
        })?;
        let async_mid = list_messages(world, &eof_tid)?
            .into_iter()
            .find(|m| combined_text(m).contains("Unsolicited async work before crash."))
            .map(|m| m.id)
            .context("async msg missing")?;
        acp.inject_unsolicited_action(&idle_provider_sid, SimAcpUnsolicitedAction::CloseStream)?;
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == async_mid && m.status == ChatMessageStatus::Failed))
        })?;
        let idle_eof_sess = latest_session_for_thread(world, &eof_tid)?.context("sess missing")?;
        ensure!(
            idle_eof_sess.state == AcpSessionState::Failed && idle_eof_sess.last_error.is_some(),
            "idle_async EOF must mark session Failed with last_error: {idle_eof_sess:?}"
        );
        world.hit("acp_sm.eof_idle_async_failed");

        // 3.6b: Plain `chat.cancel` during `PreparingTurn` MUST resume `PumpMode::Idle`
        // (never leave the pump deaf/parked), so a subsequent idle EOF is detected and converges
        // `AcpSessionRecord` to `Failed` with `last_error`.
        acp.state().lock().unwrap().scripted_turns.clear();
        acp.enqueue_turn(fast_turn("Warm before pre-prompt plain cancel."));
        let s_warm_pc = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Warm for pre-prompt plain cancel",
                "client_request_key": format!("sm-pc-warm-{seed}"),
            }),
        )?;
        let warm_pc_asst =
            unqualified_entity_id(s_warm_pc["assistant_message_id"].as_str().unwrap()).to_owned();
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &eof_tid)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == warm_pc_asst && m.status == ChatMessageStatus::Completed))
        })?;
        let pc_provider_sid = latest_session_for_thread(world, &eof_tid)?
            .and_then(|s| s.provider_session_id)
            .context("pre-prompt plain cancel provider_session_id missing")?;
        let spawns_before_pc = acp.process_spawn_count();
        acp.enqueue_turn(slow_turn("Should be cancelled pre-prompt ", "never", 800));
        let _s_pc = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": eof_tid,
                "text": "Start then plain cancel in PreparingTurn",
                "client_request_key": format!("sm-pc-send-{seed}"),
            }),
        )?;
        let _c_pc = remote_call(world, "chat.cancel", json!({ "thread_id": eof_tid }))?;
        world.wait_until(5_000, |w| {
            Ok(w.server(HOST)
                .unwrap()
                .live_acp_session_phase(&eof_tid)
                .is_some_and(|p| p.can_reuse_warm()))
        })?;
        ensure!(
            acp.process_spawn_count() == spawns_before_pc,
            "plain pre-prompt cancel must keep warm process alive"
        );
        // Inject idle EOF -> pump MUST be in `PumpMode::Idle` (not stuck `Parked`) and detect EOF!
        acp.inject_unsolicited_action(&pc_provider_sid, SimAcpUnsolicitedAction::CloseStream)?;
        world.wait_until(5_000, |w| {
            Ok(!w.server(HOST).unwrap().has_live_acp_session(&eof_tid))
        })?;
        let pc_eof_sess = latest_session_for_thread(world, &eof_tid)?.context("sess missing")?;
        ensure!(
            pc_eof_sess.state == AcpSessionState::Failed && pc_eof_sess.last_error.is_some(),
            "idle EOF after plain pre-prompt cancel must converge session to Failed with last_error: {pc_eof_sess:?}"
        );
        world.hit("acp_sm.pre_prompt_cancel_resumes_idle_pump_eof");

        // 3.7: EOF during `prompt` on WorkflowRun -> WorkflowRun `failed` + Card `attention`
        let wf_crash_card = remote_call(
            world,
            "card.create",
            json!({
                "project_id": project_id,
                "title": "Workflow prompt EOF card",
                "workflow_id": "sm-wf-flow",
            }),
        )?;
        let wf_crash_cid = wf_crash_card["id"]
            .as_str()
            .context("wf crash card id missing")?
            .to_owned();
        let raw_wf_crash_cid = unqualified_entity_id(&wf_crash_cid).to_owned();
        acp.failpoints().arm(
            FP_ACP_MID_STREAM_EOF,
            FailpointAction::FailOnce("eof prompt workflow".into()),
        );
        remote_call(
            world,
            "workflow.start",
            json!({
                "workflow_id": "sm-wf-flow",
                "card_id": wf_crash_cid,
                "entry": "start",
                "request_key": format!("sm-wf-crash-start-{seed}"),
            }),
        )?;
        world.wait_until(8_000, |w| {
            let snap = w.server(HOST).unwrap().snapshot()?;
            let run_failed = snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_wf_crash_cid.as_str()) && r.state == "failed"
            });
            let card_attn = snap
                .cards
                .iter()
                .any(|c| c.id == raw_wf_crash_cid && c.attention.is_some());
            Ok(run_failed && card_attn)
        })?;
        world.hit("acp_sm.eof_prompt_workflow_failed");
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // PHASE 3B: MergeBatch Unexpected Crash Auto-Retry + Retry-Cap Exhaustion
        // =========================================================================
        let deliver_dir = world.project_dir(&format!("sm-deliver-proj-{seed}"))?;
        let exec = world.exec_runner(HOST).unwrap();
        exec.register_git_repo(&deliver_dir, SimGitRepo::default());
        let deliver_proj = remote_call(
            world,
            "project.create",
            json!({ "name": "SM Deliver Proj", "directory": deliver_dir }),
        )?;
        let deliver_pid = deliver_proj["id"]
            .as_str()
            .context("deliver project id missing")?
            .to_owned();
        let deliver_sources = remote_call(
            world,
            "workflow.sources",
            json!({ "project_id": deliver_pid }),
        )?;
        remote_call(
            world,
            "workflow.apply",
            json!({
                "project_id": deliver_pid,
                "revision": deliver_sources["revision"],
                "sources": [{ "filename": "sm-deliver-flow.yaml", "source": DELIVER_CRASH_YAML }],
            }),
        )?;
        // First deliver test fails -> queues `@merger` ACP turn; second (after batch.report) passes.
        world.exec_runner(HOST).unwrap().enqueue_shell_outcomes(
            "sim-deliver-test",
            vec![
                SimShellOutcome::fail(1, "running tests\n", "test failed\n"),
                SimShellOutcome::ok("tests passed\n"),
                SimShellOutcome::fail(1, "running tests\n", "test failed 2\n"),
            ],
        );

        // Batch 1: crashes once on `@merger` -> auto-requeues (`crash_retry_count == 1`) ->
        // steer `@merger` (MergeBatchTurnHook inherited, stays `running`) -> `batch.report` completes!
        let mcard1 = remote_call(
            world,
            "card.create",
            json!({
                "project_id": deliver_pid,
                "title": "MergeBatch auto-retry card",
                "workflow_id": "sm-deliver-flow",
            }),
        )?;
        let mcid1 = mcard1["id"].as_str().unwrap().to_owned();
        let raw_mcid1 = unqualified_entity_id(&mcid1).to_owned();
        acp.state().lock().unwrap().scripted_turns.clear();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Prep card 1 commit." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        remote_call(
            world,
            "workflow.start",
            json!({
                "workflow_id": "sm-deliver-flow",
                "card_id": mcid1,
                "entry": "start",
                "request_key": format!("sm-deliver1-start-{seed}"),
            }),
        )?;
        // Wait for `step_prep` worktree & permission prompt, commit in worktree, then arm EOF for `@merger`.
        let (wt1_path, prep1_action_id): (String, String) = {
            let mut found = None;
            world.wait_until(8_000, |w| {
                let snap = w.server(HOST).unwrap().snapshot()?;
                let wt = snap
                    .cards
                    .iter()
                    .find(|c| c.id == raw_mcid1)
                    .and_then(|c| c.workspace.as_ref())
                    .map(|ws| ws.path.clone());
                let act = snap
                    .pending_actions
                    .iter()
                    .find(|a| a.status.is_open() && a.kind == "permission")
                    .map(|a| a.id.clone());
                if let (Some(wpath), Some(aid)) = (wt, act) {
                    found = Some((wpath, aid));
                    return Ok(true);
                }
                Ok(false)
            })?;
            found.context("step_prep 1 worktree/action not ready")?
        };
        let _ = exec.commit_in_worktree(&wt1_path, "feat: merge batch card 1")?;
        acp.failpoints().arm(
            FP_ACP_MID_STREAM_EOF,
            FailpointAction::FailOnce("eof merge batch retry".into()),
        );
        acp.enqueue_turn(fast_turn("Merger attempt 1 before crash."));
        acp.enqueue_turn(slow_turn("Merger retry 1 running ", "never", 2_000));
        acp.enqueue_turn(slow_turn("Merger steered turn ", "done", 2_000));
        remote_call(
            world,
            "action.resolve",
            json!({
                "id": prep1_action_id,
                "option_id": "allow_once",
                "decision": "approve",
            }),
        )?;

        // Wait until MergeBatch has automatically retried (`crash_retry_count == 1`) and is `running` again!
        let (batch1_id, batch1_tid): (String, String) = {
            let mut found = None;
            world.wait_until(12_000, |w| {
                let snap = w.server(HOST).unwrap().snapshot()?;
                if let Some(b) = snap.merge_batches.iter().find(|b| {
                    b.items.iter().any(|i| i.card_id == raw_mcid1)
                        && b.crash_retry_count == 1
                        && b.state == "running"
                }) && let Some(ref tid) = b.thread_id
                {
                    let msgs = list_messages(w, tid)?;
                    if msgs
                        .iter()
                        .any(|m| combined_text(m).contains("Merger retry 1 running"))
                    {
                        found = Some((b.id.clone(), tid.clone()));
                        return Ok(true);
                    }
                }
                Ok(false)
            })?;
            found.context("batch 1 did not auto-retry to running")?
        };
        // Steer the `@merger` thread -> MergeBatchTurnHook MUST be inherited (batch stays `running`!).
        let merger_steer = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": batch1_tid,
                "text": "Run tests and report batch completed",
                "client_request_key": format!("sm-merger-steer-{seed}"),
            }),
        )?;
        ensure!(
            merger_steer["steered"].as_bool() == Some(true),
            "expected merger chat.steer to succeed: {merger_steer}"
        );
        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &batch1_tid)?;
            Ok(msgs.iter().any(|m| {
                let txt = combined_text(m);
                txt.contains("Merger steered turn")
                    || txt.contains("[steered: Run tests and report batch completed]")
            }))
        })?;
        {
            let snap = world.server(HOST).unwrap().snapshot()?;
            let b1 = snap
                .merge_batches
                .iter()
                .find(|b| b.id == batch1_id)
                .context("batch 1 missing after steer")?;
            ensure!(
                b1.state == "running",
                "MergeBatch must remain running after chat.steer (hook inherited), got state={}",
                b1.state
            );
        }
        world.hit("acp_sm.merge_batch_hook_inherited_on_steer");
        // Report batch 1 completed so it finishes cleanly.
        remote_call(
            world,
            "batch.report",
            json!({
                "batch_id": batch1_id,
                "state": "completed",
                "message": "Resolved after crash auto-retry and steer",
                "request_key": format!("sm-batch1-report-{seed}"),
            }),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server(HOST).unwrap().snapshot()?;
            Ok(snap
                .merge_batches
                .iter()
                .any(|b| b.id == batch1_id && b.state == "completed"))
        })?;
        world.hit("acp_sm.merge_batch_crash_auto_retry");
        oracle.check_step_invariants(world)?;

        // Batch 2: crashes 4 consecutive times -> hits bounded retry cap (3) and transitions to `failed`!
        let mcard2 = remote_call(
            world,
            "card.create",
            json!({
                "project_id": deliver_pid,
                "title": "MergeBatch retry cap exhaustion card",
                "workflow_id": "sm-deliver-flow",
            }),
        )?;
        let mcid2 = mcard2["id"].as_str().unwrap().to_owned();
        let raw_mcid2 = unqualified_entity_id(&mcid2).to_owned();
        acp.state().lock().unwrap().scripted_turns.clear();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Prep card 2 commit." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        remote_call(
            world,
            "workflow.start",
            json!({
                "workflow_id": "sm-deliver-flow",
                "card_id": mcid2,
                "entry": "start",
                "request_key": format!("sm-deliver2-start-{seed}"),
            }),
        )?;
        let (wt2_path, prep2_action_id): (String, String) = {
            let mut found = None;
            world.wait_until(8_000, |w| {
                let snap = w.server(HOST).unwrap().snapshot()?;
                let wt = snap
                    .cards
                    .iter()
                    .find(|c| c.id == raw_mcid2)
                    .and_then(|c| c.workspace.as_ref())
                    .map(|ws| ws.path.clone());
                let act = snap
                    .pending_actions
                    .iter()
                    .find(|a| a.status.is_open() && a.kind == "permission")
                    .map(|a| a.id.clone());
                if let (Some(wpath), Some(aid)) = (wt, act) {
                    found = Some((wpath, aid));
                    return Ok(true);
                }
                Ok(false)
            })?;
            found.context("step_prep 2 worktree/action not ready")?
        };
        let _ = exec.commit_in_worktree(&wt2_path, "feat: merge batch card 2")?;
        acp.failpoints().arm(
            FP_ACP_MID_STREAM_EOF,
            FailpointAction::FailAlways("eof merge batch cap".into()),
        );
        remote_call(
            world,
            "action.resolve",
            json!({
                "id": prep2_action_id,
                "option_id": "allow_once",
                "decision": "approve",
            }),
        )?;

        world.wait_until(15_000, |w| {
            let snap = w.server(HOST).unwrap().snapshot()?;
            Ok(snap.merge_batches.iter().any(|b| {
                b.items.iter().any(|i| i.card_id == raw_mcid2)
                    && b.state == "failed"
                    && b.crash_retry_count == 3
            }))
        })?;
        acp.failpoints().disarm(FP_ACP_MID_STREAM_EOF);
        world.hit("acp_sm.merge_batch_crash_retry_cap_exhausted");

        // =========================================================================
        // PHASE 4A: `Pi` (`pi-acp`) Cancel-Then-Prompt Steer + Warm Reuse +
        //           Causal Order + Cold Respawn `session/load` Replay
        //
        // Per `pi-acp` protocol ground truth:
        // - `Pi` uses cancel-then-prompt (`native_steer == false`,
        //   `cancelled_previous == true`, ZERO Agy-style concurrent `session/prompt`).
        // - Warm process is reused across steer (`process_spawn_count` unchanged).
        // - Strict causal order: `[u1 < a1(Interrupted) < u2 < a2(Completed)]`.
        // - Strict subagent negative-gating: 0 `AgentRunRecord`, 0 `SwarmGroupRecord`.
        // - Cold respawn after EOF runs `session/load` without leaking historical
        //   replay chunks into the new turn.
        // =========================================================================
        let pi_bot = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Pi Wire-Faithful Steer Bot",
                "profile_id": "pi",
            }),
        )?;
        let pi_bot_id = pi_bot["bot"]["id"]
            .as_str()
            .context("Phase 4A Pi bot id missing")?
            .to_owned();
        let pi_tid = format!("thread:bot:{}", unqualified_entity_id(&pi_bot_id));
        let pi_raw_tid = unqualified_entity_id(&pi_tid).to_owned();

        {
            acp.state().lock().unwrap().scripted_turns.clear();
            acp.failpoints().clear();
            acp.enqueue_turn(fast_turn("Pi warm baseline ready."));
            let pi_warm = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": pi_tid,
                    "text": format!("Warm up Pi session ({seed})"),
                    "client_request_key": format!("sm-pi-warm-{seed}"),
                }),
            )?;
            let pi_warm_asst =
                unqualified_entity_id(pi_warm["assistant_message_id"].as_str().unwrap()).to_owned();
            world.wait_until(5_000, |w| {
                let msgs = list_messages(w, &pi_tid)?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == pi_warm_asst && m.status == ChatMessageStatus::Completed))
            })?;

            let pi_spawns_base = acp.process_spawn_count();
            let pi_prompt_steer_base = acp.prompt_steer_count();
            let pi_pre_chunk = format!("Pi-PreSteer-Chunk-{seed}-");
            let pi_never_tail = format!("never-pi-unsteered-tail-{seed}");
            let pi_steer_thought = format!("Pi-Steer-Thought-{seed}");
            let pi_reply_a = format!("Pi-Steered-ReplyA-{seed}-");
            let pi_reply_b = format!("Pi-Steered-ReplyB-{seed}");
            let pi_reply_full = format!("{pi_reply_a}{pi_reply_b}");

            acp.enqueue_turn(slow_turn(&pi_pre_chunk, &pi_never_tail, 2_000));
            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": pi_steer_thought }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": pi_reply_a }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": pi_reply_b }
                    }),
                ],
                inter_chunk_delay_ms: 40,
                ..SimAcpScriptedTurn::default()
            });

            let pi_u1 = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": pi_tid,
                    "text": format!("Pi initial turn ({seed})"),
                    "client_request_key": format!("sm-pi-u1-{seed}"),
                }),
            )?;
            let pi_u1_id =
                unqualified_entity_id(pi_u1["message"]["id"].as_str().unwrap()).to_owned();
            let pi_a1_id =
                unqualified_entity_id(pi_u1["assistant_message_id"].as_str().unwrap()).to_owned();

            world.wait_until(5_000, |w| {
                let msgs = list_messages(w, &pi_tid)?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == pi_a1_id && combined_text(m).contains(&pi_pre_chunk)))
            })?;

            let pi_steer = remote_call(
                world,
                "chat.steer",
                json!({
                    "thread_id": pi_tid,
                    "text": format!("Pi mid-stream steer ({seed})"),
                    "client_request_key": format!("sm-pi-u2-{seed}"),
                }),
            )?;
            ensure!(
                pi_steer["steered"].as_bool() == Some(true)
                    && pi_steer["native_steer"].as_bool() != Some(true)
                    && pi_steer["cancelled_previous"].as_bool() == Some(true),
                "Phase 4A Pi steer must use cancel-then-prompt (native_steer!=true, cancelled_previous=true), got {pi_steer}"
            );
            let pi_u2_id =
                unqualified_entity_id(pi_steer["message"]["id"].as_str().unwrap()).to_owned();
            let pi_a2_id =
                unqualified_entity_id(pi_steer["assistant_message_id"].as_str().unwrap())
                    .to_owned();

            world.wait_until(8_000, |w| {
                let msgs = list_messages(w, &pi_tid)?;
                let any_streaming = msgs
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming);
                let a2_done = msgs.iter().any(|m| {
                    m.id == pi_a2_id
                        && m.status == ChatMessageStatus::Completed
                        && combined_text(m).contains(&pi_reply_full)
                });
                Ok(!any_streaming && a2_done)
            })?;

            ensure!(
                acp.process_spawn_count() == pi_spawns_base,
                "Phase 4A Pi steer must reuse warm process (0 respawn): base={pi_spawns_base}, got={}",
                acp.process_spawn_count()
            );
            ensure!(
                acp.prompt_steer_count() == pi_prompt_steer_base,
                "Phase 4A Pi must NEVER issue concurrent Agy-style session/prompt steer: base={pi_prompt_steer_base}, got={}",
                acp.prompt_steer_count()
            );

            let pi_msgs = list_messages(world, &pi_tid)?;
            let u1 = pi_msgs
                .iter()
                .find(|m| m.id == pi_u1_id)
                .context("Pi u1 missing")?;
            let a1 = pi_msgs
                .iter()
                .find(|m| m.id == pi_a1_id)
                .context("Pi a1 missing")?;
            let u2 = pi_msgs
                .iter()
                .find(|m| m.id == pi_u2_id)
                .context("Pi u2 missing")?;
            let a2 = pi_msgs
                .iter()
                .find(|m| m.id == pi_a2_id)
                .context("Pi a2 missing")?;
            ensure!(
                u1.sequence < a1.sequence && a1.sequence < u2.sequence && u2.sequence < a2.sequence,
                "Phase 4A Pi causal sequence violated: u1={}, a1={}, u2={}, a2={} | tail={:?}",
                u1.sequence,
                a1.sequence,
                u2.sequence,
                a2.sequence,
                format_thread_tail_summary(&pi_msgs)
            );
            ensure!(
                a1.status == ChatMessageStatus::Interrupted
                    && combined_text(a1).contains(&pi_pre_chunk)
                    && !combined_text(a1).contains(&pi_never_tail),
                "Phase 4A Pi a1 must be Interrupted with pre-steer chunk and zero cancelled tail: status={:?} text={:?}",
                a1.status,
                combined_text(a1)
            );
            ensure!(
                a2.status == ChatMessageStatus::Completed
                    && combined_text(a2).contains(&pi_reply_full)
                    && !combined_text(a2).contains(&pi_never_tail),
                "Phase 4A Pi a2 must be Completed with full steered reply: status={:?} text={:?}",
                a2.status,
                combined_text(a2)
            );
            ensure!(
                a2.parts.iter().any(|p| matches!(
                    p,
                    ChatContentPart::Thinking { text } if text.contains(&pi_steer_thought)
                )),
                "Phase 4A Pi a2 missing persisted Thinking part {pi_steer_thought:?}: parts={:?}",
                a2.parts
            );
            // Pi subagent negative-gating: zero AgentRunRecord or SwarmGroupRecord on this thread.
            let pi_swarms: Vec<SwarmGroupRecord> = serde_json::from_value(
                world.server(HOST).unwrap().call(
                    "swarm.list",
                    json!({ "thread_id": pi_raw_tid, "include_completed": true }),
                )?["swarms"]
                    .clone(),
            )?;
            let pi_runs: Vec<AgentRunRecord> = serde_json::from_value(
                world.server(HOST).unwrap().call(
                    "agent.runs.list",
                    json!({ "thread_id": pi_raw_tid, "include_nested": true }),
                )?["runs"]
                    .clone(),
            )?;
            ensure!(
                pi_swarms.is_empty() && pi_runs.is_empty(),
                "Phase 4A Pi must NOT create subagent AgentRuns or SwarmGroups on thread {pi_raw_tid}: swarms={pi_swarms:?}, runs={pi_runs:?}"
            );

            // Wire-to-DB content parity for all untainted completed-turn Pi wire-emitted replies
            // on `pi_raw_tid` (note: `acp_fake` only records completed turns in
            // `emitted_parent_replies`; the cancelled turn's `pi_pre_chunk` was already verified
            // on `a1(Interrupted)` above).
            let pi_wire_texts: Vec<String> = acp
                .untainted_emitted_parent_replies()
                .into_iter()
                .filter(|e| {
                    e.kind == crate::acp_fake::SimAcpEmittedPartKind::Text
                        && e.thread_id.as_deref() == Some(pi_raw_tid.as_str())
                })
                .map(|e| e.text)
                .collect();
            ensure!(
                !pi_wire_texts.is_empty()
                    && pi_wire_texts
                        .iter()
                        .any(|t| t.contains("Pi warm baseline ready."))
                    && pi_wire_texts.iter().any(|t| t.contains(&pi_reply_a))
                    && pi_wire_texts.iter().any(|t| t.contains(&pi_reply_b)),
                "Phase 4A Pi untainted wire telemetry missing expected chunks (warm/reply_a/reply_b): {pi_wire_texts:?}"
            );
            for chunk in &pi_wire_texts {
                ensure!(
                    pi_msgs.iter().any(|m| combined_text(m).contains(chunk)),
                    "Phase 4A Pi wire-to-DB parity violation: wire chunk {chunk:?} missing from DB"
                );
            }

            // Cold respawn `session/load` replay check: drop warm process via CloseStream, then
            // verify the next turn actually calls `session/load` (`load_count == 1`), spawns 0
            // ghost replay messages, and does NOT leak any historical chunks into `a3`.
            let pi_provider_sid = latest_session_for_thread(world, &pi_raw_tid)?
                .and_then(|s| s.provider_session_id)
                .context("Phase 4A Pi provider_session_id missing")?;
            let load_count_before_cold = acp
                .session_record(&pi_provider_sid)
                .map(|r| r.load_count)
                .context("Phase 4A Pi session_record missing before cold respawn")?;
            ensure!(
                load_count_before_cold == 0,
                "Phase 4A Pi warm reuse must perform 0 session/load calls before cold respawn, got {load_count_before_cold}"
            );
            acp.inject_unsolicited_action(&pi_provider_sid, SimAcpUnsolicitedAction::CloseStream)?;
            world.wait_until(5_000, |w| {
                Ok(!w.server(HOST).unwrap().has_live_acp_session(&pi_raw_tid))
            })?;
            let cold_reply = format!("Pi cold respawn reply after session/load ({seed}).");
            acp.enqueue_turn(fast_turn(&cold_reply));
            let pi_u3 = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": pi_tid,
                    "text": format!("Pi cold respawn prompt ({seed})"),
                    "client_request_key": format!("sm-pi-cold-{seed}"),
                }),
            )?;
            let pi_u3_id =
                unqualified_entity_id(pi_u3["message"]["id"].as_str().unwrap()).to_owned();
            let pi_a3_id =
                unqualified_entity_id(pi_u3["assistant_message_id"].as_str().unwrap()).to_owned();
            world.wait_until(8_000, |w| {
                let msgs = list_messages(w, &pi_tid)?;
                Ok(msgs.iter().any(|m| {
                    m.id == pi_a3_id
                        && m.status == ChatMessageStatus::Completed
                        && combined_text(m).contains(&cold_reply)
                }))
            })?;
            ensure!(
                acp.process_spawn_count() == pi_spawns_base + 1,
                "Phase 4A Pi cold respawn must spawn exactly 1 replacement process: expected={}, got={}",
                pi_spawns_base + 1,
                acp.process_spawn_count()
            );
            let load_count_after_cold = acp
                .session_record(&pi_provider_sid)
                .map(|r| r.load_count)
                .context("Phase 4A Pi session_record missing after cold respawn")?;
            ensure!(
                load_count_after_cold == 1,
                "Phase 4A Pi cold respawn must invoke session/load (expected load_count == 1, got {load_count_after_cold})"
            );
            let pi_msgs_cold = list_messages(world, &pi_tid)?;
            ensure!(
                pi_msgs_cold.len() == pi_msgs.len() + 2,
                "Phase 4A Pi cold respawn session/load replay must create exact +2 messages (0 ghost replay rows): before={}, after={} | tail={:?}",
                pi_msgs.len(),
                pi_msgs_cold.len(),
                format_thread_tail_summary(&pi_msgs_cold)
            );
            let a3 = pi_msgs_cold
                .iter()
                .find(|m| m.id == pi_a3_id)
                .context("Phase 4A Pi a3 missing")?;
            let a3_text = combined_text(a3);
            for hist in [
                "Pi warm baseline ready.",
                pi_pre_chunk.as_str(),
                pi_reply_a.as_str(),
                pi_reply_b.as_str(),
            ] {
                ensure!(
                    !a3_text.contains(hist),
                    "Phase 4A Pi cold respawn leaked historical replay chunk {hist:?} into a3={a3_text:?}"
                );
            }
            let _ = assert_causal_reply_after(
                &pi_msgs_cold,
                &pi_u3_id,
                &cold_reply,
                "Phase 4A Pi cold respawn",
            )?;
            world.hit("acp_sm.pi_cancel_steer_warm_reuse_and_causal_order");
        }

        // =========================================================================
        // PHASE 4B & 4C: Production Bug Reproductions (DST-FIRST, Strict Oracles!)
        //
        // Collects all independent bug checks so a single DST run exposes every
        // unfixed production bug clearly without masking downstream reproductions:
        // - BUG-P1: ACP v1 / Pi `tool_call_update` omitting `status` reverts
        //           `"completed"` tool back to `"running"`.
        // - BUG-P2: ACP v1 / Pi `tool_call_update` `content` text & diff blocks
        //           (when `rawOutput` is omitted) are silently dropped (`output: None`).
        // - BUG-P3: Post-cancel trailing `session/update` after plain `chat.cancel`
        //           spawns a ghost async `ChatMessage`.
        // - BUG-P4: Unrecognized `sessionUpdate` (`usage_update`, `user_message_chunk`)
        //           with top-level `"text"` leaks into assistant `ChatContentPart::Text`.
        // - Bug #2: Warm-reuse `FlushAndPark` unsolicited idle summary inversion.
        // =========================================================================
        let mut phase4_failures: Vec<String> = Vec::new();

        // 4B-1: Pi rich turn (BUG-P1 + BUG-P2 + BUG-P4)
        {
            let rich_thought = format!("Pi rich thought ({seed})");
            let rich_content_marker = format!("PI_CONTENT_TEXT_OUTPUT_{seed}");
            let rich_diff_marker = format!("PI_DIFF_NEW_TEXT_{seed}");
            let leaked_usage_marker = format!("LEAKED_USAGE_TEXT_{seed}");
            let leaked_user_marker = format!("LEAKED_USER_REPLAY_{seed}");
            let rich_final = format!("Pi rich final text ({seed}).");
            let tc_id = format!("pi-tc-rich-{seed}");

            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": rich_thought }
                    }),
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": tc_id,
                        "title": "Read pi-acp workspace",
                        "status": "in_progress",
                        "rawInput": { "path": "src/main.rs" }
                    }),
                    // Standard ACP v1 `tool_call_update` carrying `content` (text + diff) with
                    // NO `rawOutput` (reproduces BUG-P2).
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": tc_id,
                        "status": "completed",
                        "content": [
                            {
                                "type": "content",
                                "content": { "type": "text", "text": rich_content_marker }
                            },
                            {
                                "type": "diff",
                                "path": "src/main.rs",
                                "oldText": "let x = 1;",
                                "newText": rich_diff_marker
                            }
                        ]
                    }),
                    // Partial follow-up `tool_call_update` omitting `status` (reproduces BUG-P1:
                    // MUST NOT overwrite `"completed"` back to `"running"`!).
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": tc_id,
                        "locations": [{ "path": "src/main.rs", "line": 42 }]
                    }),
                    // Non-text ACP v1 frames with top-level `"text"` (reproduces BUG-P4:
                    // MUST NOT leak into assistant `ChatContentPart::Text`!).
                    json!({
                        "sessionUpdate": "usage_update",
                        "text": leaked_usage_marker,
                        "usage": { "inputTokens": 42, "outputTokens": 12 }
                    }),
                    json!({
                        "sessionUpdate": "user_message_chunk",
                        "text": leaked_user_marker,
                        "content": { "type": "text", "text": leaked_user_marker }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": rich_final }
                    }),
                ],
                inter_chunk_delay_ms: 20,
                ..SimAcpScriptedTurn::default()
            });

            let rich_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": pi_tid,
                    "text": format!("Pi rich ACP v1 turn ({seed})"),
                    "client_request_key": format!("sm-pi-rich-{seed}"),
                }),
            )?;
            let rich_asst_id =
                unqualified_entity_id(rich_send["assistant_message_id"].as_str().unwrap())
                    .to_owned();
            world.wait_until(8_000, |w| {
                let msgs = list_messages(w, &pi_tid)?;
                Ok(msgs.iter().any(|m| {
                    m.id == rich_asst_id
                        && m.status == ChatMessageStatus::Completed
                        && combined_text(m).contains(&rich_final)
                }))
            })?;

            let rich_msg = list_messages(world, &pi_tid)?
                .into_iter()
                .find(|m| m.id == rich_asst_id)
                .context("Phase 4B rich_msg missing")?;
            let mut rich_ok = true;

            let tc_part = rich_msg.parts.iter().find_map(|p| match p {
                ChatContentPart::ToolCall {
                    id, status, output, ..
                } if id == &tc_id => Some((status.clone(), output.clone())),
                _ => None,
            });
            match tc_part {
                None => {
                    rich_ok = false;
                    phase4_failures.push(format!(
                        "Phase 4B (Pi rich turn): tool_call '{tc_id}' missing from persisted ChatMessage parts={:?}",
                        rich_msg.parts
                    ));
                }
                Some((status, output)) => {
                    if status != "completed" {
                        rich_ok = false;
                        phase4_failures.push(format!(
                            "Phase 4B BUG-P1 (Pi tool_call_update status clobber): status-omitted follow-up update reverted tool '{tc_id}' from \"completed\" to {status:?}"
                        ));
                    }
                    let out_text = output
                        .as_ref()
                        .map(|v| {
                            v.as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .unwrap_or_default();
                    if !out_text.contains(&rich_content_marker)
                        || !out_text.contains(&rich_diff_marker)
                    {
                        rich_ok = false;
                        phase4_failures.push(format!(
                            "Phase 4B BUG-P2 (Pi tool_call_update content/diff dropped): expected output to contain {rich_content_marker:?} and {rich_diff_marker:?}, got output={output:?}"
                        ));
                    }
                }
            }

            let rich_combined_text = combined_text(&rich_msg);
            if rich_combined_text.contains(&leaked_usage_marker)
                || rich_combined_text.contains(&leaked_user_marker)
            {
                rich_ok = false;
                phase4_failures.push(format!(
                    "Phase 4B BUG-P4 (unrecognized sessionUpdate text leak): usage_update/user_message_chunk leaked into assistant text={rich_combined_text:?}"
                ));
            }
            if rich_ok {
                world.hit("acp_sm.pi_rich_tool_content_status_and_frame_isolation");
            }
        }

        // 4B-2: Pi plain `chat.cancel` + post-settle trailing `session/update` (BUG-P3)
        {
            let pi_cancel_pre = format!("Pi-PlainCancel-Pre-{seed}-");
            let pi_cancel_trailing = format!("Pi-Late-PostCancel-Trailing-{seed}");
            acp.enqueue_turn(slow_turn(&pi_cancel_pre, "never-pi-cancel-tail", 2_000));
            let c_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": pi_tid,
                    "text": format!("Pi plain cancel trailing frame check ({seed})"),
                    "client_request_key": format!("sm-pi-cancel-trail-{seed}"),
                }),
            )?;
            let c_asst_id =
                unqualified_entity_id(c_send["assistant_message_id"].as_str().unwrap()).to_owned();
            world.wait_until(5_000, |w| {
                let msgs = list_messages(w, &pi_tid)?;
                Ok(msgs
                    .iter()
                    .any(|m| m.id == c_asst_id && combined_text(m).contains(&pi_cancel_pre)))
            })?;
            let pi_cancel_provider_sid = latest_session_for_thread(world, &pi_raw_tid)?
                .and_then(|s| s.provider_session_id)
                .context("Phase 4B-2 Pi provider_session_id missing")?;

            let _ = remote_call(world, "chat.cancel", json!({ "thread_id": pi_tid }))?;
            world.wait_until(5_000, |w| {
                let msgs = list_messages(w, &pi_tid)?;
                let interrupted = msgs
                    .iter()
                    .any(|m| m.id == c_asst_id && m.status == ChatMessageStatus::Interrupted);
                let warm_idle = w
                    .server(HOST)
                    .unwrap()
                    .live_acp_session_phase(&pi_raw_tid)
                    .is_some_and(|p| p.can_reuse_warm());
                Ok(interrupted && warm_idle)
            })?;

            let count_after_cancel = list_messages(world, &pi_tid)?.len();
            // Inject a late trailing `agent_message_chunk` right after `session/cancel` settled.
            acp.inject_unsolicited_action(
                &pi_cancel_provider_sid,
                SimAcpUnsolicitedAction::SessionUpdate(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": pi_cancel_trailing }
                })),
            )?;
            world.advance(std::time::Duration::from_millis(250))?;
            let msgs_after_trailing = list_messages(world, &pi_tid)?;
            if msgs_after_trailing.len() != count_after_cancel
                || msgs_after_trailing
                    .iter()
                    .any(|m| combined_text(m).contains(&pi_cancel_trailing))
            {
                phase4_failures.push(format!(
                    "Phase 4B-2 BUG-P3 (Pi post-cancel trailing frame ghost message): expected {count_after_cancel} messages after cancel with zero ghost message, got {} | tail={:?}",
                    msgs_after_trailing.len(),
                    format_thread_tail_summary(&msgs_after_trailing)
                ));
            } else {
                world.hit("acp_sm.pi_post_cancel_trailing_frame_no_ghost");
            }
        }

        // 4C: Bug #2 — Warm-Reuse `FlushAndPark` Unsolicited Idle Summary Inversion
        {
            acp.state().lock().unwrap().scripted_turns.clear();
            let fp_bot = remote_call(
                world,
                "bot.create",
                json!({
                    "name": "FlushAndPark Idle Order Bot",
                    "profile_id": "agy",
                }),
            )?;
            let fp_bot_id = fp_bot["bot"]["id"]
                .as_str()
                .context("FlushAndPark bot id missing")?
                .to_owned();
            let fp_tid = format!("thread:bot:{}", unqualified_entity_id(&fp_bot_id));
            let fp_raw_tid = unqualified_entity_id(&fp_tid).to_owned();

            // Warm up the ACP session so it sits in `PumpMode::Idle` with `async_msg_id == None`.
            acp.enqueue_turn(fast_turn("FlushAndPark warm ready."));
            let warm_send = remote_call(
                world,
                "chat.send",
                json!({
                    "thread_id": fp_tid,
                    "text": "Warm up FlushAndPark session",
                    "client_request_key": format!("sm-fp-warm-{seed}"),
                }),
            )?;
            let warm_asst_id =
                unqualified_entity_id(warm_send["assistant_message_id"].as_str().unwrap())
                    .to_owned();
            world.wait_until(5_000, |w| {
                let msgs = list_messages(w, &fp_tid)?;
                let done = msgs
                    .iter()
                    .any(|m| m.id == warm_asst_id && m.status == ChatMessageStatus::Completed);
                let idle_clean = w
                    .server(HOST)
                    .unwrap()
                    .live_acp_session_phase(&fp_raw_tid)
                    .is_some_and(|p| p.can_reuse_warm() && p.async_msg_id().is_none());
                Ok(done && idle_clean)
            })?;

            let fp_provider_sid = latest_session_for_thread(world, &fp_raw_tid)?
                .and_then(|s| s.provider_session_id)
                .context("FlushAndPark provider_session_id missing")?;

            let unsol_marker = format!("Unsolicited idle summary before next send ({seed})");
            let next_reply_marker = format!("FlushAndPark next turn reply ({seed})");
            acp.enqueue_turn(fast_turn(&next_reply_marker));

            // Inject an unsolicited idle final reply and IMMEDIATELY invoke `chat.send` on the
            // server (0ms gap, while `async_msg_id` is still `None`) so the unsolicited update
            // races directly into warm-reuse `FlushAndPark`!
            acp.inject_unsolicited_action(
                &fp_provider_sid,
                SimAcpUnsolicitedAction::SessionUpdate(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": unsol_marker }
                })),
            )?;
            let next_send = world.server(HOST).unwrap().call(
                "chat.send",
                json!({
                    "thread_id": fp_raw_tid,
                    "text": format!("User follow-up right behind unsolicited summary ({seed})"),
                    "client_request_key": format!("sm-fp-race-send-{seed}"),
                }),
            )?;
            let next_user_id = unqualified_entity_id(
                next_send["message"]["id"]
                    .as_str()
                    .context("FlushAndPark next_send user message id missing")?,
            )
            .to_owned();
            let next_asst_id = unqualified_entity_id(
                next_send["assistant_message_id"]
                    .as_str()
                    .context("FlushAndPark next_send assistant_message_id missing")?,
            )
            .to_owned();

            world.wait_until(8_000, |w| {
                let msgs = list_messages(w, &fp_tid)?;
                let any_streaming = msgs
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming);
                let next_done = msgs.iter().any(|m| {
                    m.id == next_asst_id
                        && m.status == ChatMessageStatus::Completed
                        && combined_text(m).contains(&next_reply_marker)
                });
                Ok(!any_streaming && next_done)
            })?;
            world.advance(std::time::Duration::from_millis(100))?;

            let fp_msgs = list_messages(world, &fp_tid)?;
            let next_user_msg = fp_msgs
                .iter()
                .find(|m| m.id == next_user_id)
                .context("FlushAndPark next_user_msg missing")?;
            let next_asst_msg = fp_msgs
                .iter()
                .find(|m| m.id == next_asst_id)
                .context("FlushAndPark next_asst_msg missing")?;
            let unsol_msg = fp_msgs.iter().find(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && combined_text(m).contains(&unsol_marker)
            });
            match unsol_msg {
                None => {
                    phase4_failures.push(format!(
                        "Phase 4C Bug #2 (FlushAndPark): unsolicited idle summary {unsol_marker:?} was SILENTLY DROPPED! tail={:?}",
                        format_thread_tail_summary(&fp_msgs)
                    ));
                }
                Some(unsol_msg) => {
                    if unsol_msg.id == next_asst_msg.id {
                        phase4_failures.push(format!(
                            "Phase 4C Bug #2 (FlushAndPark): old unsolicited idle summary {unsol_marker:?} LEAKED into new turn assistant message '{}' (seq={})! tail={:?}",
                            next_asst_msg.id,
                            next_asst_msg.sequence,
                            format_thread_tail_summary(&fp_msgs)
                        ));
                    } else if unsol_msg.sequence >= next_user_msg.sequence
                        || unsol_msg.sequence >= next_asst_msg.sequence
                    {
                        phase4_failures.push(format!(
                            "Phase 4C Bug #2 (FlushAndPark) CAUSAL ORDER INVERSION: old unsolicited idle summary '{}' persisted at seq={} AFTER new user '{}' (seq={}) / new assistant '{}' (seq={})! tail={:?}",
                            unsol_msg.id,
                            unsol_msg.sequence,
                            next_user_msg.id,
                            next_user_msg.sequence,
                            next_asst_msg.id,
                            next_asst_msg.sequence,
                            format_thread_tail_summary(&fp_msgs)
                        ));
                    } else {
                        ensure!(
                            next_user_msg.sequence < next_asst_msg.sequence,
                            "Phase 4C (FlushAndPark): next_asst seq={} <= next_user seq={}",
                            next_asst_msg.sequence,
                            next_user_msg.sequence
                        );
                        world.hit("acp_sm.flush_and_park_unsolicited_idle_order");
                    }
                }
            }
        }

        ensure!(
            phase4_failures.is_empty(),
            "Phase 4 reproduced {} production bug(s):\n  - {}",
            phase4_failures.len(),
            phase4_failures.join("\n  - ")
        );

        // Allow final server push deltas to converge across the simulated WAN to `ui-client`.
        world.quiesce_natural(5_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
