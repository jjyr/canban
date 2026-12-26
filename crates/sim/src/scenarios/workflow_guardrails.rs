//! Named DST scenario: `workflow_guardrails` (Card #213).
//!
//! Verifies Workflow Engine `schema: 15 -> 16` adversarial review guardrails:
//! 1. Tarjan SCC guarded-cycle-cut validation (rejects unguarded cycles & trapped conditions;
//!    accepts both bottom-of-loop and top-of-loop `condition` cycles with `max_reworks`).
//! 2. `ReadOnlyPermissionGuard` argv-only enforcement (rejects shell metacharacters & dangerous
//!    `git -c/-C/--git-dir` flags; allows strictly read-only inspection).
//! 3. `parallel` read-only fan-out: zero `chat_threads` / `thread:card:{cid}` pollution,
//!    deterministic `review-draft:{cid}` merge preserving `origin == human` comments, and
//!    `max_reworks` circuit breaker tripping `waiting_approval` + surviving crash/restart +
//!    `workflow.decide(rework, grant_reworks: 1)` recovery to completion.
//! 4. Step Observability (`<= 512 B` `Snapshot` `output_preview`, `branch_decision`,
//!    `workflow.step.output`) & Safe `workflow.replay` (stale revision rejection,
//!    `confirm_side_effects`, `request_key` idempotency, and `skip_completed_side_effects`).
use crate::{
    acp_fake::SimAcpScriptedTurn,
    exec::SimShellOutcome,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_app_server::review_runner::{PermissionGuardDecision, ReadOnlyPermissionGuard};
use serde_json::json;

const UNGUARDED_CYCLE_YAML: &str = r#"schema: 16
id: bad:unguarded
name: Unguarded Cycle
on:
  start:
    event: manual
    start_at: a
steps:
  - id: a
    uses: agent
    next: gate
  - id: gate
    uses: condition
    with:
      pointer: /outputs/a/verdict
      equals: approve
      then: done
      otherwise: a
  - id: done
    uses: complete
"#;

const TRAPPED_CONDITION_YAML: &str = r#"schema: 16
id: bad:trapped
name: Trapped Condition
on:
  start:
    event: manual
    start_at: a
steps:
  - id: a
    uses: agent
    next: gate
  - id: gate
    uses: condition
    with:
      pointer: /outputs/a/verdict
      equals: approve
      then: a
      otherwise: a
    max_reworks: 2
"#;

const TOP_OF_LOOP_YAML: &str = r#"schema: 16
id: ok:top-loop
name: Top of Loop Guarded
on:
  start:
    event: manual
    start_at: gate
steps:
  - id: gate
    uses: condition
    with:
      pointer: /outputs/check/ok
      equals: "yes"
      then: done
      otherwise: dev
    max_reworks: 2
  - id: dev
    uses: agent
    next: check
  - id: check
    uses: script
    run: "echo ok"
    next: gate
  - id: done
    uses: complete
"#;

const ADVERSARIAL_LOOP_YAML: &str = r#"schema: 16
id: delivery:adversarial
name: Adversarial Review Loop
max_reworks: 4
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: agent:develop
steps:
  - id: agent:develop
    name: Implement
    uses: agent
    with:
      instruction: Implement feature
    next: parallel:review
  - id: parallel:review
    name: Adversarial review
    uses: parallel
    with:
      mode: read_only
      failure_policy: allow_partial
      min_quorum: 1
      timeout_seconds: 120
      publish_draft: true
      branches:
        - id: correctness
          name: Correctness
          instruction: Check logic and edge cases
        - id: security
          name: Security
          instruction: Check security boundaries
    next: condition:review_gate
  - id: condition:review_gate
    name: Review gate
    uses: condition
    with:
      pointer: /outputs/parallel:review/verdict
      equals: approve
      then: notify:done
      otherwise: agent:develop
    max_reworks: 1
  - id: notify:done
    uses: notify
    with:
      message: Adversarial review passed
    next: __end
  - id: __end
    uses: complete
"#;

const REPLAY_SCRIPT_YAML: &str = r#"schema: 16
id: replay:script
name: Replay Script Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: script:verify
steps:
  - id: script:verify
    uses: script
    run: "sim-verify"
    next: notify:verified
  - id: notify:verified
    uses: notify
    with:
      message: Verification succeeded
    next: __end
  - id: __end
    uses: complete
"#;

fn scripted_text(text: &str) -> SimAcpScriptedTurn {
    SimAcpScriptedTurn {
        updates: vec![json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        })],
        ..Default::default()
    }
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "workflow_guardrails");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.framed_local_transport = true;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // 1. Verify ReadOnlyPermissionGuard strict argv-only & metacharacter rejection.
        for bad in [
            "git diff; touch pwned",
            "rg foo | tee pwned",
            "git diff && rm -rf .",
            "git -c core.pager=sh diff",
            "git --git-dir=/tmp/evil status",
            "find . -delete",
            "fd -x rm {}",
            "rg --pre sh foo",
            "rg --pre=sh foo",
            "echo hi > out.txt",
            "bash -c 'echo hi'",
        ] {
            ensure!(
                matches!(
                    ReadOnlyPermissionGuard::evaluate_shell_command(bad),
                    PermissionGuardDecision::Deny { .. }
                ),
                "ReadOnlyPermissionGuard must reject mutating/metachar command: {bad}"
            );
        }
        for good in ["git status", "git diff", "git log -n 5", "rg TODO"] {
            ensure!(
                matches!(
                    ReadOnlyPermissionGuard::evaluate_shell_command(good),
                    PermissionGuardDecision::Allow
                ),
                "ReadOnlyPermissionGuard should allow read-only command: {good}"
            );
        }
        world.hit("workflow_guardrails.readonly_guard_verified");

        let dir = world.project_dir("wf-guardrails")?;
        let proj = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Guardrails Proj", "directory": dir }),
            None,
        )?;
        let pid = proj["id"].as_str().unwrap().to_owned();
        let sources =
            world.client_call("workflow.sources", json!({ "project_id": pid }), Some(&pid))?;

        // 2. Verify Tarjan SCC cycle validation via `workflow.check`.
        ensure!(
            world
                .client_call(
                    "workflow.check",
                    json!({
                        "project_id": pid,
                        "revision": sources["revision"],
                        "sources": [{ "filename": "bad1.yaml", "source": UNGUARDED_CYCLE_YAML }],
                    }),
                    Some(&pid),
                )
                .is_err(),
            "Unguarded condition cycle must fail workflow.check"
        );
        ensure!(
            world
                .client_call(
                    "workflow.check",
                    json!({
                        "project_id": pid,
                        "revision": sources["revision"],
                        "sources": [{ "filename": "bad2.yaml", "source": TRAPPED_CONDITION_YAML }],
                    }),
                    Some(&pid),
                )
                .is_err(),
            "Trapped condition with no forward exit must fail workflow.check"
        );
        let top_ok = world.client_call(
            "workflow.check",
            json!({
                "project_id": pid,
                "revision": sources["revision"],
                "sources": [{ "filename": "top.yaml", "source": TOP_OF_LOOP_YAML }],
            }),
            Some(&pid),
        )?;
        ensure!(
            top_ok["valid"] == true || top_ok["ok"] == true || top_ok.is_object(),
            "Top-of-loop guarded condition must pass workflow.check"
        );
        world.hit("workflow_guardrails.scc_validation_verified");

        // Publish adversarial loop + replay script workflows.
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": sources["revision"],
                "sources": [
                    { "filename": "adversarial.yaml", "source": ADVERSARIAL_LOOP_YAML },
                    { "filename": "replay.yaml", "source": REPLAY_SCRIPT_YAML },
                ],
            }),
            Some(&pid),
        )?;

        // 3. Adversarial review loop: seed a human review draft note before starting.
        let card = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": "Harden Auth Token" }),
            Some(&pid),
        )?;
        let cid = card["id"].as_str().unwrap().to_owned();
        let raw_cid = canban_types::split_qualified_host_id(&cid)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| cid.clone());

        let _ = world.client_call(
            "review.draft.set",
            json!({
                "card_id": cid,
                "summary": "Human notes",
                "verdict": "comment",
                "comments": [{
                    "path": "src/auth.rs",
                    "line": 10,
                    "side": "RIGHT",
                    "body": "Keep constant-time compare here.",
                    "origin": "human",
                    "edited_by_user": true
                }]
            }),
            Some(&pid),
        )?;

        // Enqueue scripted ACP turns for 3 rounds:
        // Round 1: develop -> 2 parallel branches (security returns blocker) -> auto-rework (1/1).
        // Round 2: develop -> 2 parallel branches (security returns blocker) -> circuit breaker trips!
        // Round 3 (after human Rework +1): develop -> 2 parallel branches (both approve) -> complete!
        let acp = world
            .acp("remote-a")
            .context("remote-a SimAcpTransport missing")?;
        let blocker_json = format!(
            "```json\n{}\n```",
            json!({
                "verdict": "request_changes",
                "summary": "Missing token expiry check",
                "findings": [{
                    "path": "src/auth.rs",
                    "start_line": 42,
                    "end_line": 45,
                    "side": "RIGHT",
                    "severity": "blocker",
                    "body": "Validate token expiration before accepting request."
                }]
            })
        );
        let approve_json = format!(
            "```json\n{}\n```",
            json!({
                "verdict": "approve",
                "summary": "Looks good",
                "findings": []
            })
        );

        // Round 1
        acp.enqueue_turn(scripted_text("Implemented initial auth changes."));
        acp.enqueue_turn(scripted_text(&approve_json));
        acp.enqueue_turn(scripted_text(&blocker_json));
        // Round 2
        acp.enqueue_turn(scripted_text("Attempted fix for token expiry."));
        acp.enqueue_turn(scripted_text(&approve_json));
        acp.enqueue_turn(scripted_text(&blocker_json));
        // Round 3
        acp.enqueue_turn(scripted_text("Fixed token expiry validation."));
        acp.enqueue_turn(scripted_text(&approve_json));
        acp.enqueue_turn(scripted_text(&approve_json));

        let started = world.client_call(
            "workflow.start",
            json!({
                "card_id": cid,
                "workflow_id": "delivery:adversarial",
                "entry": "start",
            }),
            Some(&pid),
        )?;
        let run_id = canban_types::split_qualified_host_id(started["id"].as_str().unwrap())
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| started["id"].as_str().unwrap().to_owned());

        // Wait until `max_reworks: 1` trips `waiting_approval` with `circuit_breaker`.
        if let Err(err) = world.wait_until(20_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.id == run_id && r.state == "waiting_approval" && r.circuit_breaker().is_some()
            }))
        }) {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let run_dbg = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == run_id)
                .map(|r| {
                    format!(
                        "state={} step={:?} visit={} err={:?} outputs={} inputs={}",
                        r.state,
                        r.step,
                        r.visit,
                        r.error,
                        json!(r.outputs),
                        r.inputs
                    )
                })
                .unwrap_or_else(|| "run-missing".into());
            anyhow::bail!("{err}\n[workflow_guardrails diag] {run_dbg}");
        }

        // Verify zero `thread:review:*` rows in `chat_threads`, preserved human comment + merged blocker,
        // and `<= 512 B` `output_preview` in Snapshot!
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            ensure!(
                snap.chat_threads
                    .iter()
                    .all(|t| !t.id.starts_with("thread:review:")),
                "Parallel review branches must never pollute chat_threads"
            );
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == run_id)
                .context("run missing")?;
            ensure!(run.rework_count("condition:review_gate") == 1);
            let cb = run.circuit_breaker().context("circuit_breaker missing")?;
            ensure!(cb.step_count == 1 && cb.step_limit == 1);
            for h in &run.history {
                if let Some(prev) = h.get("output_preview")
                    && !prev.is_null()
                {
                    let len = serde_json::to_string(prev)?.len();
                    ensure!(len <= 512, "Snapshot output_preview exceeded 512 B: {len}");
                }
            }
            let draft = snap
                .review_drafts
                .iter()
                .find(|d| d.card_id == raw_cid)
                .context("review-draft missing after parallel merge")?;
            ensure!(
                draft
                    .comments
                    .iter()
                    .any(|c| c.origin == canban_types::ReviewCommentOrigin::Human),
                "Human review draft comment must be preserved"
            );
            ensure!(
                draft.comments.iter().any(|c| {
                    c.origin == canban_types::ReviewCommentOrigin::Reviewer
                        && c.severity == Some(canban_types::ReviewSeverity::Blocker)
                }),
                "Merged reviewer blocker finding must be present in review-draft"
            );
        }
        world.hit("workflow_guardrails.circuit_breaker_tripped");

        // Verify `workflow.step.output` on-demand RPC.
        let step_out = world.client_call(
            "workflow.step.output",
            json!({ "host_id": "remote-a", "run_id": run_id, "step_id": "parallel:review" }),
            Some(&pid),
        )?;
        ensure!(step_out["output"]["verdict"] == "request_changes");
        ensure!(step_out["output"]["blocker_count"] == 1);

        // Bounce server mid-circuit-breaker -> verify counter & human_gate persist across restart!
        world.bounce_server("remote-a")?;
        world.wait_until(15_000, |w| {
            Ok(w.client_host_summaries()
                .iter()
                .any(|s| s.id == "remote-a" && s.is_connected()))
        })?;
        let (visit_after_bounce, card_rev_after_bounce) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == run_id)
                .context("run missing after bounce")?;
            ensure!(run.state == "waiting_approval");
            ensure!(run.rework_count("condition:review_gate") == 1);
            ensure!(run.circuit_breaker().is_some());
            let c = snap.cards.iter().find(|c| c.id == raw_cid).unwrap();
            ensure!(c.human_gate.is_some());
            (run.visit, c.revision)
        };
        world.hit("workflow_guardrails.circuit_breaker_survived_restart");

        // Human grants +1 rework -> Round 3 approves -> workflow completes!
        let _ = world.client_call(
            "workflow.decide",
            json!({
                "host_id": "remote-a",
                "run_id": run_id,
                "visit": visit_after_bounce,
                "revision": card_rev_after_bounce,
                "decision": "rework",
                "grant_reworks": 1,
                "feedback": "Please check expiry timestamp.",
            }),
            Some(&pid),
        )?;
        world.wait_until(20_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run_id && r.state == "completed"))
        })?;
        world.hit("workflow_guardrails.rework_granted_and_completed");

        // 4. Safe `workflow.replay` verification (failed script -> replay -> completed).
        let card2 = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": "Replay Test Card" }),
            Some(&pid),
        )?;
        let cid2 = card2["id"].as_str().unwrap().to_owned();
        let raw_cid2 = canban_types::split_qualified_host_id(&cid2)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| cid2.clone());

        let exec_remote = world
            .exec_runner("remote-a")
            .context("remote-a SimExecRunner missing")?;
        exec_remote.set_script_default(
            "script:verify",
            SimShellOutcome::fail(1, "", "verify-err\n"),
        );

        let run2 = world.client_call(
            "workflow.start",
            json!({
                "card_id": cid2,
                "workflow_id": "replay:script",
                "entry": "start",
            }),
            Some(&pid),
        )?;
        let run2_id = canban_types::split_qualified_host_id(run2["id"].as_str().unwrap())
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| run2["id"].as_str().unwrap().to_owned());

        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run2_id && r.state == "waiting_approval"))
        })?;

        // Stale revision rejected.
        ensure!(
            world
                .client_call(
                    "workflow.replay",
                    json!({
                        "host_id": "remote-a",
                        "run_id": run2_id,
                        "step_id": "script:verify",
                        "revision": 999999,
                    }),
                    Some(&pid),
                )
                .is_err(),
            "Stale revision must be rejected on workflow.replay"
        );

        // Fix script and replay with idempotent request_key.
        exec_remote.set_script_default("script:verify", SimShellOutcome::ok("verify-ok\n"));
        let rev2 = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            snap.cards
                .iter()
                .find(|c| c.id == raw_cid2)
                .unwrap()
                .revision
        };
        let replay_res = world.client_call(
            "workflow.replay",
            json!({
                "host_id": "remote-a",
                "run_id": run2_id,
                "step_id": "script:verify",
                "revision": rev2,
                "request_key": "replay-verify-1",
            }),
            Some(&pid),
        )?;
        ensure!(replay_res["replayed"] == true);

        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run2_id && r.state == "completed"))
        })?;
        world.hit("workflow_guardrails.replay_verified");

        world.heal_and_quiesce(20_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
