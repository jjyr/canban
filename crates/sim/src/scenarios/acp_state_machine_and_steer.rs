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
    AcpSessionRecord, AcpSessionState, ChatContentPart, ChatMessage, ChatMessageStatus,
    PendingAction,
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
    "oracle.acp_live_db_parity_checked",
    "oracle.acp_mcp_token_ownership_checked",
    "oracle.acp_failed_error_preserved_checked",
    "oracle.acp_no_starting_clobber_checked",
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
        ensure!(
            unqualified_entity_id(
                native_steer_res["assistant_message_id"]
                    .as_str()
                    .unwrap_or_default()
            ) == codex_asst_id,
            "native steer must keep the same assistant_message_id"
        );

        world.wait_until(5_000, |w| {
            let msgs = list_messages(w, &codex_thread_id)?;
            Ok(msgs
                .iter()
                .any(|m| m.id == codex_asst_id && m.status == ChatMessageStatus::Completed))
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
        let codex_final_msg = list_messages(world, &codex_thread_id)?
            .into_iter()
            .find(|m| m.id == codex_asst_id)
            .context("codex final message missing")?;
        ensure!(
            combined_text(&codex_final_msg).contains("[steered: Focus on determinism]"),
            "codex native steered message missing steered content: {:?}",
            combined_text(&codex_final_msg)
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
        // =========================================================================
        let agy_bot = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Agy Warm Steer Bot",
                "profile_id": "agy",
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
            json!({ "name": "Delegation Target", "profile_id": "agy" }),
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

        // Allow final server push deltas to converge across the simulated WAN to `ui-client`.
        world.quiesce_natural(5_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
