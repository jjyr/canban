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
use serde_json::json;

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::SimShellOutcome,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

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
    let cfg = SimWorldConfig::desktop_default(seed, "workflow_bot_acp_execution");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let acp = world
            .acp("local-server")
            .context("local-server SimAcpTransport missing")?;

        // Configure deterministic script outcome for `step_script`.
        world
            .exec_runner("local-server")
            .context("local-server SimExecRunner missing")?
            .set_script_default("step_script", SimShellOutcome::ok("bot-acp-script-ok\n"));

        // Create project on local-server and apply workflow.
        let dir = world.project_dir("bot-acp-proj")?;
        let proj = world.server_call(
            "local-server",
            "project.create",
            json!({ "name": "Bot ACP Proj", "directory": dir }),
        )?;
        let pid = proj["id"].as_str().context("project id")?.to_owned();

        let sources = world.server_call(
            "local-server",
            "workflow.sources",
            json!({ "project_id": pid }),
        )?;
        let _ = world.server_call(
            "local-server",
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": sources["revision"],
                "sources": [{ "filename": "bot-acp-flow.yaml", "source": BOT_ACP_WORKFLOW_YAML }],
            }),
        )?;

        // Ensure zero PTY-Agent terminals exist at start.
        let assert_zero_pty_agents = |w: &crate::world::SimWorld, phase: &str| -> Result<()> {
            let snap = w.server("local-server").unwrap().snapshot()?;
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

        let card1 = world.server_call(
            "local-server",
            "card.create",
            json!({ "project_id": pid, "title": "Bot ACP Happy Path" }),
        )?;
        let cid1 = card1["id"].as_str().context("card1 id")?.to_owned();

        let run1 = world.server_call(
            "local-server",
            "workflow.start",
            json!({
                "workflow_id": "bot-acp-flow",
                "card_id": cid1,
                "entry": "start",
                "request_key": format!("bot-acp-happy-{seed}"),
            }),
        )?;
        let run1_id = run1["id"].as_str().context("run1 id")?.to_owned();

        let wait1 = world.wait_until(15_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            if let Some(r) = snap.workflow_runs.iter().find(|r| r.id == run1_id) {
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
            let snap = world.server("local-server").unwrap().snapshot()?;
            let r1 = snap.workflow_runs.iter().find(|r| r.id == run1_id);
            let acp_state = acp.state().lock().unwrap();
            anyhow::bail!(
                "Phase (a) {err:#} | run1={r1:?} | acp_reqs={:?} | acp_conns={}",
                acp_state.received_requests,
                acp_state.connections
            );
        }

        {
            let snap = world.server("local-server").unwrap().snapshot()?;
            let r1 = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == run1_id)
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

        let card2 = world.server_call(
            "local-server",
            "card.create",
            json!({ "project_id": pid, "title": "Bot ACP Retry Path" }),
        )?;
        let cid2 = card2["id"].as_str().context("card2 id")?.to_owned();

        let run2 = world.server_call(
            "local-server",
            "workflow.start",
            json!({
                "workflow_id": "bot-acp-flow",
                "card_id": cid2,
                "entry": "start",
                "request_key": format!("bot-acp-retry-{seed}"),
            }),
        )?;
        let run2_id = run2["id"].as_str().context("run2 id")?.to_owned();

        world.wait_until(15_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run2_id && r.state == "failed"))
        })?;
        {
            let snap = world.server("local-server").unwrap().snapshot()?;
            let r2 = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == run2_id)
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

        // Retry via `card.continue`.
        let card2_rev = world
            .server("local-server")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .find(|c| c.id == cid2)
            .context("card2 missing before card.continue")?
            .revision;
        let _ = world.server_call(
            "local-server",
            "card.continue",
            json!({
                "card_id": cid2,
                "revision": card2_rev,
                "request_key": format!("bot-acp-continue-{seed}"),
            }),
        )?;

        world.wait_until(15_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run2_id && r.state == "completed"))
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

        let card3 = world.server_call(
            "local-server",
            "card.create",
            json!({ "project_id": pid, "title": "Bot ACP Cancel Path" }),
        )?;
        let cid3 = card3["id"].as_str().context("card3 id")?.to_owned();

        let run3 = world.server_call(
            "local-server",
            "workflow.start",
            json!({
                "workflow_id": "bot-acp-flow",
                "card_id": cid3,
                "entry": "start",
                "request_key": format!("bot-acp-cancel-{seed}"),
            }),
        )?;
        let run3_id = run3["id"].as_str().context("run3 id")?.to_owned();

        // Wait until the Bot ACP turn is actively dispatched and awaiting permission.
        world.wait_until(15_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            let dispatched = snap.workflow_runs.iter().any(|r| {
                r.id == run3_id
                    && r.state == "waiting_agent"
                    && r.inputs.get("bot_dispatch").is_some()
            });
            let has_pending_perm = !snap.pending_actions.is_empty();
            Ok(dispatched && has_pending_perm)
        })?;

        let cancels_before = acp.state().lock().unwrap().received_cancels.len();
        let stop_res = world.server_call(
            "local-server",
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
            let snap = w.server("local-server").unwrap().snapshot()?;
            let run_cancelled = snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run3_id && r.state == "cancelled");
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

        let open_res = world.server_call(
            "local-server",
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
        let open_bot_id = open_res["bot_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("agent.open missing bot_id")?
            .to_owned();
        let open_thread_id = open_res["thread_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("agent.open missing thread_id")?
            .to_owned();
        let open_assistant_id = open_res["assistant_message_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("agent.open missing assistant_message_id")?
            .to_owned();
        ensure!(
            open_res.get("terminal_id").is_none(),
            "agent.open must not return a legacy terminal_id: {open_res}"
        );

        world.wait_until(10_000, |w| {
            let list = w.server("local-server").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": open_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == open_assistant_id && m.status == ChatMessageStatus::Completed))
        })?;
        ensure!(
            !open_bot_id.is_empty(),
            "bot_id should be populated from agent.open"
        );
        world.hit("workflow_bot_acp.agent_open_routed_verified");

        assert_zero_pty_agents(world, "final check")?;
        world.hit("workflow_bot_acp.zero_pty_agents_verified");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        Ok(finalize_digest(world))
    })
}
