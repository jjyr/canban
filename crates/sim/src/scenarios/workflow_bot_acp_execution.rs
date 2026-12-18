//! Named DST scenario: `workflow_bot_acp_execution`.
//!
//! Verifies Bot/ACP-unified `WorkflowStep::Agent` execution and `agent.open` routing:
//! 1. `WorkflowStep::Agent` automatically dispatches to the resolved Project Bot / `Main` via ACP,
//!    completes, and advances `WorkflowRun` through `Script` -> `Done` with ZERO PTY-Agent terminals.
//! 2. ACP turn failure transitions `WorkflowRun` to `"failed"`, and `card.continue` retries cleanly
//!    to completion.
//! 3. `workflow.stop` cancels an active Bot ACP turn cleanly (`live_agents_terminated == true`).
//! 4. `agent.open` routes directly to the Bot (`routed_to_bot == true`, returns `bot_id` &
//!    `thread_id`, creates 0 PTY-Agent terminals).
use anyhow::{Context, Result, ensure};
use canban_bots::{ChatMessage, ChatMessageStatus};
use canban_types::unqualified_entity_id;
use serde_json::{Value, json};

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::SimShellOutcome,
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

const BOT_ACP_WORKFLOW_YAML: &str = r#"schema: 14
id: bot-acp-flow
name: Bot ACP Agent Flow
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
      instruction: Implement feature via Bot ACP
    next: step_script
  - id: step_script
    uses: script
    run: "sim-bot-acp-check"
    next: finish
  - id: finish
    uses: complete
"#;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "workflow_bot_acp_execution");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;

        // [B-SETUP] attach scripted ACP transport and deterministic script runner on remote host
        let acp = world
            .acp(REMOTE_HOST)
            .context("remote-a SimAcpTransport missing")?;

        // Configure deterministic script outcome for `step_script`.
        world
            .exec_runner(REMOTE_HOST)
            .context("remote-a SimExecRunner missing")?
            .set_script_default("step_script", SimShellOutcome::ok("bot-acp-script-ok\n"));

        // Create project on remote-a over MultiHostClient (Noise_XX + zstd + yamux) and apply workflow.
        let dir = world.project_dir("bot-acp-proj")?;
        let proj = remote_call(
            world,
            "project.create",
            json!({ "name": "Bot ACP Proj", "directory": dir }),
        )?;
        let pid = proj["id"].as_str().context("project id")?.to_owned();

        let sources = remote_call(world, "workflow.sources", json!({ "project_id": pid }))?;
        let _ = remote_call(
            world,
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": sources["revision"],
                "sources": [{ "filename": "bot-acp-flow.yaml", "source": BOT_ACP_WORKFLOW_YAML }],
            }),
        )?;

        // Ensure zero PTY-Agent terminals exist at start (server DB and client snapshot).
        let assert_zero_pty_agents = |w: &crate::world::SimWorld, phase: &str| -> Result<()> {
            // [B-ORACLE] authoritative server state check
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            let agent_terms: Vec<_> = snap
                .terminals
                .iter()
                .filter(|t| t.agent.is_some())
                .collect();
            ensure!(
                agent_terms.is_empty(),
                "Expected ZERO PTY-Agent terminals during {phase}, found {}",
                agent_terms.len()
            );
            let client_snap = w.client_merged_snapshot()?;
            ensure!(
                client_snap.terminals.iter().all(|t| t.agent.is_none()),
                "Expected ZERO PTY-Agent terminals in client snapshot during {phase}"
            );
            Ok(())
        };

        // -------------------------------------------------------------------------
        // (a) WorkflowStep::Agent -> Project Bot via ACP -> Script -> Done
        // -------------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Implemented feature cleanly via Bot ACP." }
            })],
            ..SimAcpScriptedTurn::default()
        });

        let card1 = remote_call(
            world,
            "card.create",
            json!({ "project_id": pid, "title": "Bot ACP Happy Path" }),
        )?;
        let cid1 = card1["id"].as_str().context("card1 id")?.to_owned();

        let run1 = remote_call(
            world,
            "workflow.start",
            json!({
                "workflow_id": "bot-acp-flow",
                "card_id": cid1,
                "entry": "start",
                "request_key": format!("bot-acp-happy-{seed}"),
            }),
        )?;
        let run1_id = run1["id"].as_str().context("run1 id")?.to_owned();
        let raw_run1_id = unqualified_entity_id(&run1_id).to_owned();

        let wait1 = world.wait_until(15_000, |w| {
            // [B-ORACLE] poll remote server DB for workflow completion
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            if let Some(r) = snap.workflow_runs.iter().find(|r| r.id == raw_run1_id) {
                ensure!(
                    r.state != "failed",
                    "Phase (a) run1 unexpectedly failed at step={:?} error={:?} inputs={}",
                    r.step,
                    r.error,
                    r.inputs
                );
                return Ok(r.state == "completed");
            }
            Ok(false)
        });
        if let Err(err) = wait1 {
            // [B-ORACLE] failure diagnostics
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            let r1 = snap.workflow_runs.iter().find(|r| r.id == raw_run1_id);
            let acp_state = acp.state().lock().unwrap();
            anyhow::bail!(
                "Phase (a) {err:#} | run1={r1:?} | acp_reqs={:?} | acp_conns={}",
                acp_state.received_requests,
                acp_state.connections
            );
        }

        // Verify client merged snapshot also receives workflow completion over push/sync.
        world.wait_until(10_000, |w| {
            let csnap = w.client_merged_snapshot()?;
            Ok(csnap
                .workflow_runs
                .iter()
                .any(|r| unqualified_entity_id(&r.id) == raw_run1_id && r.state == "completed"))
        })?;

        {
            // [B-ORACLE] verify run1 outputs and history on server DB
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            let r1 = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == raw_run1_id)
                .context("run1 missing")?;
            ensure!(
                r1.outputs.contains_key("step_agent"),
                "Expected step_agent output recorded on run1: {:?}",
                r1.outputs
            );
            ensure!(
                r1.history
                    .iter()
                    .any(|h| h["step"] == "step_agent" && h["event"] == "completed"),
                "Expected step_agent completed in history: {:?}",
                r1.history
            );
            ensure!(
                r1.history
                    .iter()
                    .any(|h| h["step"] == "step_script" && h["event"] == "completed"),
                "Expected step_script completed in history: {:?}",
                r1.history
            );
        }
        assert_zero_pty_agents(world, "phase (a) completed")?;
        world.hit("workflow_bot_acp.completed_verified");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // (b) ACP turn failure -> WorkflowRun "failed" -> card.continue retries -> Done
        // -------------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Partial output before ACP EOF..." }
            })],
            inject_mid_stream_eof: true,
            ..SimAcpScriptedTurn::default()
        });
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Recovered cleanly on retry!" }
            })],
            ..SimAcpScriptedTurn::default()
        });

        let card2 = remote_call(
            world,
            "card.create",
            json!({ "project_id": pid, "title": "Bot ACP Retry Path" }),
        )?;
        let cid2 = card2["id"].as_str().context("card2 id")?.to_owned();
        let raw_cid2 = unqualified_entity_id(&cid2).to_owned();

        let run2 = remote_call(
            world,
            "workflow.start",
            json!({
                "workflow_id": "bot-acp-flow",
                "card_id": cid2,
                "entry": "start",
                "request_key": format!("bot-acp-retry-{seed}"),
            }),
        )?;
        let run2_id = run2["id"].as_str().context("run2 id")?.to_owned();
        let raw_run2_id = unqualified_entity_id(&run2_id).to_owned();

        world.wait_until(15_000, |w| {
            // [B-ORACLE] poll remote server DB for failed run2
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == raw_run2_id && r.state == "failed"))
        })?;
        {
            // [B-ORACLE] check failed step/error on server DB
            let snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
            let r2 = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == raw_run2_id)
                .context("run2 missing")?;
            ensure!(
                r2.step.as_deref() == Some("step_agent"),
                "Expected run2 failed at step_agent, got {:?}",
                r2.step
            );
            ensure!(
                r2.error.is_some(),
                "Expected run2 error populated after ACP failure"
            );
        }

        // Retry via `card.continue` using revision fetched over network RPC.
        let card2_fetched = remote_call(world, "card.get", json!({ "card_id": cid2 }))?;
        let card2_rev = card2_fetched["revision"]
            .as_i64()
            .or_else(|| card2_fetched["card"]["revision"].as_i64())
            .context("card2 revision missing before card.continue")?;
        let _ = raw_cid2;
        let _ = remote_call(
            world,
            "card.continue",
            json!({
                "card_id": cid2,
                "revision": card2_rev,
                "request_key": format!("bot-acp-continue-{seed}"),
            }),
        )?;

        world.wait_until(15_000, |w| {
            // [B-ORACLE] poll remote server DB for retry completion
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == raw_run2_id && r.state == "completed"))
        })?;
        world.wait_until(10_000, |w| {
            let csnap = w.client_merged_snapshot()?;
            Ok(csnap
                .workflow_runs
                .iter()
                .any(|r| unqualified_entity_id(&r.id) == raw_run2_id && r.state == "completed"))
        })?;
        assert_zero_pty_agents(world, "phase (b) retry")?;
        world.hit("workflow_bot_acp.retry_verified");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // (c) workflow.stop cancels active Bot ACP turn cleanly
        // -------------------------------------------------------------------------
        // Hold the ACP turn open on a permission request so `workflow.stop` deterministically
        // cancels an active in-flight turn.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Working on cancellable step..." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });

        let card3 = remote_call(
            world,
            "card.create",
            json!({ "project_id": pid, "title": "Bot ACP Cancel Path" }),
        )?;
        let cid3 = card3["id"].as_str().context("card3 id")?.to_owned();

        let run3 = remote_call(
            world,
            "workflow.start",
            json!({
                "workflow_id": "bot-acp-flow",
                "card_id": cid3,
                "entry": "start",
                "request_key": format!("bot-acp-cancel-{seed}"),
            }),
        )?;
        let run3_id = run3["id"].as_str().context("run3 id")?.to_owned();
        let raw_run3_id = unqualified_entity_id(&run3_id).to_owned();

        // Wait until the Bot ACP turn is actively dispatched and awaiting permission.
        world.wait_until(15_000, |w| {
            // [B-ORACLE] poll remote server DB for waiting_agent + pending permission
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            let dispatched = snap.workflow_runs.iter().any(|r| {
                r.id == raw_run3_id
                    && r.state == "waiting_agent"
                    && r.inputs.get("bot_dispatch").is_some()
            });
            let has_pending_perm = !snap.pending_actions.is_empty();
            Ok(dispatched && has_pending_perm)
        })?;

        let cancels_before = acp.state().lock().unwrap().received_cancels.len();
        let stop_res = remote_call(
            world,
            "workflow.stop",
            json!({
                "run_id": run3_id,
                "request_key": format!("bot-acp-stop-{seed}"),
            }),
        )?;
        ensure!(
            stop_res["stopped"] == true && stop_res["live_agents_terminated"] == true,
            "Expected workflow.stop to terminate active Bot ACP turn, got {stop_res}"
        );

        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote server DB + ACP fake for cancellation
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            let run_cancelled = snap
                .workflow_runs
                .iter()
                .any(|r| r.id == raw_run3_id && r.state == "cancelled");
            let cancel_sent = acp.state().lock().unwrap().received_cancels.len() > cancels_before;
            Ok(run_cancelled && cancel_sent)
        })?;
        assert_zero_pty_agents(world, "phase (c) cancel")?;
        world.hit("workflow_bot_acp.cancel_verified");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // (d) agent.open routes to Bot (routed_to_bot == true, 0 PTY terminals)
        // -------------------------------------------------------------------------
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Direct agent.open prompt handled by Bot." }
            })],
            ..SimAcpScriptedTurn::default()
        });

        let open_res = remote_call(
            world,
            "agent.open",
            json!({
                "card_id": cid1,
                "prompt": "Check card status via agent.open",
            }),
        )?;
        ensure!(
            open_res["ok"] == true && open_res["routed_to_bot"] == true,
            "Expected agent.open routed_to_bot == true, got {open_res}"
        );
        let open_thread_id = open_res["thread_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("agent.open missing thread_id")?
            .to_owned();
        let raw_open_thread_id = unqualified_entity_id(&open_thread_id).to_owned();
        ensure!(
            raw_open_thread_id.starts_with("thread:card:"),
            "card agent.open must route directly to thread:card:<id>, got {open_thread_id}"
        );
        let open_assistant_id = open_res["assistant_message_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("agent.open missing assistant_message_id")?
            .to_owned();
        let raw_open_assistant_id = unqualified_entity_id(&open_assistant_id).to_owned();
        ensure!(
            open_res.get("terminal_id").is_none(),
            "agent.open must not return a legacy terminal_id: {open_res}"
        );

        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll server DB for assistant message completion
            let list = w.server(REMOTE_HOST).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_open_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_open_assistant_id && m.status == ChatMessageStatus::Completed))
        })?;
        // Verify client observes completed reply over network RPC.
        let net_list = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": open_thread_id, "limit": 50 }),
        )?;
        let net_msgs: Vec<ChatMessage> = serde_json::from_value(net_list["messages"].clone())?;
        ensure!(
            net_msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == raw_open_assistant_id
                    && m.status == ChatMessageStatus::Completed
            }),
            "client must observe completed agent.open assistant message over network"
        );
        world.hit("workflow_bot_acp.agent_open_routed_verified");

        assert_zero_pty_agents(world, "final check")?;
        world.hit("workflow_bot_acp.zero_pty_agents_verified");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        Ok(finalize_digest(world))
    })
}
