//! Scenario #14 — Real `crates/workspaces` + `worktrees` + `scripts` (inline & Herdr PTY) + `merge_batch` delivery:
//! Exercises 100% real production worktree, admission, script, agent, and batch merge-queue code
//! paths with `create_worktree: true` backed exclusively by in-process `SimExec` & `SimHerdr`
//! (real on-disk worktree directories inside `TempDir`, ZERO OS child processes spawned):
//! (a) `remote-a` (`ScriptExecutionMode::Auto` / inline): `uses: admit` (`max_agents: 1` gating) +
//!     inline `uses: script` (fail exit 2 -> rework retry -> pass with `$CANBAN_OUTPUT`/`$CANBAN_ENV`)
//!     + `uses: agent` (`create_worktree: true`),
//! (b) `remote-a`: `merge_batch` `test_command` failure -> `@merger` launch in `_merge_queue` ->
//!     `bounce_server` mid-delivery -> `@merger` `batch.report(completed)` re-running `test_command`
//!     (pass) -> clean fast-forward merge & `resolution.kind == "merged"`,
//! (c) `remote-a`: `card.hold_auto_merge` holding Card 2 safely without merging until released,
//!     plus standalone `worktree.create` / `worktree.status` / `worktree.remove`,
//! (d) `remote-a`: true multi-card batch (`items.len() == 2`, `batch_size: 2`) with targeted git
//!     merge conflict on Card 4 (`failure_kind == "conflict"`) -> `@merger` launched via `SimHerdr`
//!     -> `batch.report --evict` evicting conflicting Card 4 while clean Card 3 passes tests and
//!     merges into `main` -> Card 4 reworked and delivered cleanly,
//! (e) `remote-b` (`ScriptExecutionMode::Herdr`): REAL `pump_scripts_herdr()` PTY script execution
//!     launching script terminals through `SimHerdr`, surviving mid-PTY-script `bounce_server`
//!     without duplicate PTY launch, observing PTY output via `terminal.read` `"text"` & exit code
//!     (fail -> rework -> pass with `$CANBAN_OUTPUT`/`$CANBAN_ENV`),
//! (f) `remote-b`: non-fast-forward merge strategies (`strategy: squash` and `strategy: merge`)
//!     with `sync_upstream: true` running real `sync_target` + `squash`/`merge` + `push_target_branch`
//!     against `SimExec`/`SimGitRepo` and verifying remote `origin/main` ref & commit DAG parents!
use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::{SimGitRepo, SimShellOutcome},
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{ScriptExecutionMode, SimWorld, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

const WORKSPACES_DELIVERY_YAML: &str = r#"schema: 12
id: ws-delivery-flow
name: Workspaces & Merge Batch Flow
workspace:
  create_worktree: true
  sync_base: false
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  start:
    event: manual
    start_at: admit_slot
steps:
  - id: admit_slot
    stage: backlog
    uses: admit
    with:
      agent_slot: true
    next: precheck
  - id: precheck
    stage: develop
    uses: script
    with:
      run: echo sim-precheck
    next: implement
    on_failure: script_retry_gate
  - id: script_retry_gate
    stage: develop
    uses: approval
    with:
      title: Review failed precheck script
    next: implement
    on_changes_requested: precheck
  - id: implement
    stage: develop
    uses: agent
    with:
      profile: developer
      instruction: Implement feature inside isolated Git worktree
    next: ship
  - id: ship
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: false
      batch_size: 2
      test_command: sim-cargo-test --workspace
      max_conflict_attempts: 2
    next: done
    on_changes_requested: implement
  - id: done
    stage: review
    uses: complete
"#;

const HERDR_PTY_SQUASH_MERGE_YAML: &str = r#"schema: 12
id: herdr-pty-squash-flow
name: Herdr PTY Script & Upstream Squash/Merge Flow
workspace:
  create_worktree: true
  sync_base: false
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  start_squash:
    event: manual
    start_at: pty_check
  start_merge:
    event: manual
    start_at: implement_merge
steps:
  - id: pty_check
    stage: develop
    uses: script
    with:
      run: echo herdr-pty-check
      timeout_seconds: 600
    next: implement_squash
    on_failure: pty_retry_gate
  - id: pty_retry_gate
    stage: develop
    uses: approval
    with:
      title: Review failed Herdr PTY script
    next: implement_squash
    on_changes_requested: pty_check
  - id: implement_squash
    stage: develop
    uses: agent
    with:
      profile: developer
      instruction: Implement feature for squash upstream delivery
    next: ship_squash
  - id: ship_squash
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: squash
      sync_upstream: true
      batch_size: 2
      test_command: sim-squash-test --workspace
      max_conflict_attempts: 2
    next: done
  - id: implement_merge
    stage: develop
    uses: agent
    with:
      profile: developer
      instruction: Implement feature for no-ff merge upstream delivery
    next: ship_merge
  - id: ship_merge
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: merge
      sync_upstream: true
      batch_size: 2
      test_command: sim-merge-test --workspace
      max_conflict_attempts: 2
    next: done
  - id: done
    stage: review
    uses: complete
"#;

const DELIVERY_EDGES_YAML: &str = r#"schema: 12
id: delivery-edges-flow
name: Delivery Edges & Merge Queue Flow
workspace:
  create_worktree: true
  sync_base: false
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  start_single:
    event: manual
    start_at: work_single
  start_tested:
    event: manual
    start_at: work_tested
steps:
  - id: work_single
    stage: develop
    uses: agent
    with:
      profile: developer
      instruction: Implement single-card delivery edge case
    next: deliver_single
  - id: deliver_single
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: false
      batch_size: 1
      max_conflict_attempts: 2
    next: done
    on_changes_requested: work_single
  - id: work_tested
    stage: develop
    uses: agent
    with:
      profile: developer
      instruction: Implement tested batch delivery card
    next: deliver_tested
  - id: deliver_tested
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: false
      batch_size: 1
      test_command: sim-target-adv-test
      max_conflict_attempts: 2
    next: done
    on_changes_requested: work_tested
  - id: done
    stage: review
    uses: complete
"#;

fn strip_host(id: &str) -> String {
    canban_types::split_qualified_host_id(id)
        .map(|(_, r)| r.to_owned())
        .unwrap_or_else(|| id.to_owned())
}

fn hold_next_bot_turn(world: &SimWorld, host: &str) {
    world.acp(host).unwrap().enqueue_turn(SimAcpScriptedTurn {
        permission_request: Some(SimAcpPermissionSpec::default()),
        ..SimAcpScriptedTurn::default()
    });
}

fn wait_bot_turn_paused(world: &mut SimWorld, host: &str, raw_cid: &str) -> Result<String> {
    if let Err(err) = world.wait_until(12_000, |w| {
        let snap = w.server(host).unwrap().snapshot()?;
        Ok(snap.workflow_runs.iter().any(|r| {
            r.card_id.as_deref() == Some(raw_cid)
                && r.state == "waiting_agent"
                && r.inputs.get("bot_dispatch").is_some()
        }) && !snap.pending_actions.is_empty())
    }) {
        let snap = world.server(host).unwrap().snapshot()?;
        anyhow::bail!(
            "{err:#} | raw_cid={raw_cid} | wf_runs={:?} | acp_sessions={:?} | pending_actions={:?} | merge_batches={:?}",
            snap.workflow_runs
                .iter()
                .map(|r| (&r.id, &r.card_id, &r.state, &r.step, &r.error))
                .collect::<Vec<_>>(),
            snap.acp_sessions
                .iter()
                .map(|s| (&s.id, &s.thread_id, &s.state))
                .collect::<Vec<_>>(),
            snap.pending_actions
                .iter()
                .map(|a| (&a.id, &a.thread_id, &a.status))
                .collect::<Vec<_>>(),
            snap.merge_batches
                .iter()
                .map(|b| (&b.id, &b.state, &b.failure_kind))
                .collect::<Vec<_>>(),
        );
    }
    let snap = world.server(host).unwrap().snapshot()?;
    let action_id = snap
        .pending_actions
        .last()
        .context("expected pending ACP permission action")?
        .id
        .clone();
    Ok(action_id)
}

fn release_bot_turn(world: &mut SimWorld, host: &str, action_id: &str, key: &str) -> Result<()> {
    let client_host = if host == "local-server" {
        "local"
    } else {
        host
    };
    let _ = world.client_call(
        "action.resolve",
        json!({
            "host_id": client_host,
            "action_id": action_id,
            "option_id": "allow_once",
            "resolution_request_key": key,
        }),
        None,
    )?;
    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "workspaces_delivery");
    cfg.remote_hosts = vec!["remote-a".into(), "remote-b".into()];
    cfg.framed_local_transport = true;
    cfg.host_script_execution_modes
        .insert("remote-b".into(), ScriptExecutionMode::Herdr);
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 12;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        verify_workspace_files(world)?;

        // Register deterministic in-process `SimGitRepo`s on `remote-a` and `remote-b` (zero OS git forks!).
        let dir = world.project_dir(&format!("ws-delivery-{seed}"))?;
        let exec = world.exec_runner("remote-a").unwrap();
        exec.register_git_repo(&dir, SimGitRepo::default());
        let initial_main_head = exec
            .head_sha(&dir)
            .expect("SimGitRepo must expose initial HEAD");

        let dir_b = world.project_dir(&format!("ws-pty-squash-{seed}"))?;
        let exec_b = world.exec_runner("remote-b").unwrap();
        exec_b.register_git_repo(&dir_b, SimGitRepo::default());
        let initial_b_head = exec_b
            .head_sha(&dir_b)
            .expect("SimGitRepo(remote-b) must expose initial HEAD");
        ensure!(
            exec_b.remote_ref_sha(&dir_b, "origin", "main").as_deref()
                == Some(initial_b_head.as_str()),
            "Expected initial remote origin/main ref on remote-b"
        );

        // Script outcomes for inline `precheck` on `remote-a`:
        // 1st run (Card 1) -> exit 2 failure -> jumps to `script_retry_gate`
        // 2nd run (Card 1 after rework) -> exit 0 pass + `$CANBAN_OUTPUT` + `$CANBAN_ENV`
        // Default (Card 2+) -> exit 0 pass
        exec.enqueue_script_outcomes(
            "precheck",
            [
                SimShellOutcome::fail(2, "running precheck", "lint check failed on attempt 1\n"),
                SimShellOutcome::ok("precheck passed on attempt 2\n")
                    .with_output("verdict", "green")
                    .with_env("SIM_PRECHECK", "ok"),
            ],
        );
        exec.set_script_default(
            "precheck",
            SimShellOutcome::ok("precheck passed\n").with_output("verdict", "green"),
        );

        // `merge_batch` `test_command` outcomes on `remote-a`:
        // 1st run (Card 1 initial delivery) -> exit 1 failure -> hands off to `@merger`
        // 2nd run (Card 1 after `@merger` `batch.report(completed)`) -> exit 0 pass -> merges!
        // Default (Card 2, Card 3/4 batch) -> exit 0 pass -> merges!
        exec.enqueue_shell_outcomes(
            "sim-cargo-test",
            [
                SimShellOutcome::fail(1, "running batch tests\n", "test_delivery_gate FAILED\n"),
                SimShellOutcome::ok("running batch tests ... 12 passed\n"),
            ],
        );
        exec.set_shell_default(
            "sim-cargo-test",
            SimShellOutcome::ok("all batch tests ok\n"),
        );

        // `merge_batch` `test_command` outcomes on `remote-b`:
        exec_b.set_shell_default(
            "sim-squash-test",
            SimShellOutcome::ok("squash batch tests passed\n"),
        );
        exec_b.set_shell_default(
            "sim-merge-test",
            SimShellOutcome::ok("merge batch tests passed\n"),
        );

        // Create project on `remote-a` with `target_branch: "main"` and `max_agents: 1`
        // so `uses: admit` actively enforces capacity gating!
        let proj = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("Workspaces Proj {seed}"),
                "directory": dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid = proj["id"].as_str().unwrap().to_owned();
        let _ = world.client_call(
            "scheduler.configure",
            json!({ "max_agents": 1 }),
            Some(&pid),
        )?;

        let sources =
            world.client_call("workflow.sources", json!({ "project_id": pid }), Some(&pid))?;
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": sources["revision"],
                "sources": [{ "filename": "ws-delivery-flow.yaml", "source": WORKSPACES_DELIVERY_YAML }],
            }),
            Some(&pid),
        )?;

        // Create Card 1 (script fail -> retry -> worktree -> test fail -> @merger -> bounce -> merge)
        // and Card 2 (admit wait -> hold_auto_merge -> release -> merge).
        let c1 = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": format!("Delivery Feature 1 ({seed})") }),
            Some(&pid),
        )?;
        let cid1 = c1["id"].as_str().unwrap().to_owned();
        let raw_cid1 = strip_host(&cid1);

        let c2 = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": format!("Held Auto-Merge Feature 2 ({seed})") }),
            Some(&pid),
        )?;
        let cid2 = c2["id"].as_str().unwrap().to_owned();
        let raw_cid2 = strip_host(&cid2);
        // Hold auto-merge on Card 2 BEFORE starting its workflow!
        let hold_res = world.client_call(
            "card.hold_auto_merge",
            json!({ "card_id": cid2, "revision": c2["revision"], "hold": true }),
            Some(&pid),
        )?;
        ensure!(
            hold_res["accepted"].as_bool() == Some(true),
            "Expected card.hold_auto_merge accepted=true, got {hold_res}"
        );
        world.wait_until(5_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .any(|c| c.id == raw_cid2 && c.hold_auto_merge))
        })?;

        // ---------------------------------------------------------------------
        // (a) Start Card 1 -> `admit_slot` passes -> `precheck` fails -> rework -> passes -> worktree created!
        // ---------------------------------------------------------------------
        let _ = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "ws-delivery-flow",
                "card_id": cid1,
                "entry": "start",
                "request_key": format!("ws-c1-start-{seed}"),
            }),
            Some(&pid),
        )?;

        // Wait until `precheck` fails on attempt 1 and lands on `script_retry_gate` (`waiting_approval`).
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid1.as_str())
                    && r.state == "waiting_approval"
                    && r.step.as_deref() == Some("script_retry_gate")
            }))
        })?;
        let (wf1_id, wf1_visit, c1_rev, wt1_path) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_cid1.as_str()))
                .unwrap();
            ensure!(
                run.outputs["precheck"]["exit_code"].as_i64() == Some(2)
                    && run.outputs["precheck"]["outcome"].as_str() == Some("failed"),
                "Expected failed precheck output on attempt 1, got {:?}",
                run.outputs
            );
            let card = snap.cards.iter().find(|c| c.id == raw_cid1).unwrap();
            let wt = card
                .worktree
                .clone()
                .expect("Card 1 worktree must be created on disk when create_worktree=true");
            ensure!(
                Path::new(&wt).is_dir(),
                "Card 1 worktree path does not exist on disk: {wt}"
            );
            (run.id.clone(), run.visit, card.revision, wt)
        };
        world.hit("workspaces.worktree_created");

        // Request rework on `script_retry_gate` -> jumps back to `precheck` -> attempt 2 passes!
        // Hold `implement` Bot ACP turn on a permission prompt so Card 1 holds the `max_agents: 1`
        // slot while Card 2 pauses at `admit_slot` (`waiting_capacity`) and Card 1 commits work.
        hold_next_bot_turn(world, "remote-a");
        let q_wf1_id = canban_types::qualify_host_id("remote-a", &wf1_id);
        let _ = world.client_call(
            "workflow.decide",
            json!({
                "run_id": q_wf1_id,
                "visit": wf1_visit,
                "revision": c1_rev,
                "decision": "rework",
                "feedback": "Retry precheck script after fix",
                "request_key": format!("ws-c1-script-retry-{seed}"),
            }),
            Some(&pid),
        )?;

        // Wait for `precheck` to pass and `implement` Bot ACP turn to start inside Card 1's worktree!
        let c1_action_id = wait_bot_turn_paused(world, "remote-a", &raw_cid1)?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let run = snap.workflow_runs.iter().find(|r| r.id == wf1_id).unwrap();
            ensure!(
                run.outputs["precheck"]["outcome"].as_str() == Some("success")
                    && run.outputs["precheck"]["verdict"].as_str() == Some("green"),
                "Expected passing precheck outputs on retry, got {:?}",
                run.outputs
            );
            ensure!(
                run.custom_env_for_step(None)
                    .get("SIM_PRECHECK")
                    .map(String::as_str)
                    == Some("ok"),
                "Expected $CANBAN_ENV export SIM_PRECHECK=ok"
            );
        }
        world.hit("workflow.script_executed");

        // While Card 1 holds the single `max_agents: 1` slot, start Card 2:
        // Card 2 MUST pause at `admit_slot` (`waiting_capacity`)!
        hold_next_bot_turn(world, "remote-a");
        let _ = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "ws-delivery-flow",
                "card_id": cid2,
                "entry": "start",
                "request_key": format!("ws-c2-start-{seed}"),
            }),
            Some(&pid),
        )?;
        world.wait_until(5_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid2.as_str())
                    && r.state == "waiting_capacity"
                    && r.step.as_deref() == Some("admit_slot")
            }))
        })?;
        world.hit("workflow.admit_checked");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // (b) Card 1 commits work -> `deliver` (`merge_batch`) -> `test_command` fails -> `@merger`
        //     -> `bounce_server` mid-delivery -> `batch.report(completed)` -> passing tests -> merged!
        // ---------------------------------------------------------------------
        world
            .acp("remote-a")
            .unwrap()
            .set_hold_merge_queue_turns(true);
        let c1_commit = exec.commit_in_worktree(&wt1_path, "feat: implement card 1")?;
        ensure!(c1_commit != initial_main_head);
        release_bot_turn(
            world,
            "remote-a",
            &c1_action_id,
            &format!("ws-c1-impl-done-{seed}"),
        )?;
        // Increase `max_agents` to 2 so both `@merger` (for Card 1 batch failure) and Card 2's
        // `admit_slot` can proceed cleanly without deadlock!
        let _ = world.client_call(
            "scheduler.configure",
            json!({ "max_agents": 2 }),
            Some(&pid),
        )?;

        // Wait until `merge_batch` executes `sim-cargo-test`, fails attempt 1, and spawns `@merger`!
        let wait_mb = world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.merge_batches.iter().any(|b| {
                b.failure_kind.as_deref() == Some("test_failure")
                    && b.state == "running"
                    && Path::new(&b.worktree).is_dir()
            }))
        });
        if let Err(err) = wait_mb {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            anyhow::bail!(
                "{err:#} | wf_runs={:?} | merge_batches={:?} | pending_actions={:?}",
                snap.workflow_runs
                    .iter()
                    .map(|r| (&r.id, &r.card_id, &r.state, &r.step, &r.error))
                    .collect::<Vec<_>>(),
                snap.merge_batches,
                snap.pending_actions
            );
        }
        let (batch_id, batch_wt) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let b = snap
                .merge_batches
                .iter()
                .find(|b| b.failure_kind.as_deref() == Some("test_failure"))
                .unwrap();
            ensure!(
                b.test_output
                    .as_deref()
                    .is_some_and(|t| t.contains("test_delivery_gate FAILED")),
                "Expected failing batch test output captured on MergeBatch, got {:?}",
                b.test_output
            );
            let expected_tid = format!("thread:merge_batch:{}", b.id);
            ensure!(
                b.thread_id.as_deref() == Some(expected_tid.as_str()),
                "Expected MergeBatch.thread_id == {expected_tid}, got {:?}",
                b.thread_id
            );
            ensure!(
                snap.chat_threads.iter().any(|t| {
                    t.id == expected_tid
                        && matches!(
                            &t.owner,
                            canban_types::ThreadOwner::Resource(r)
                                if r.kind == "merge_batch" && r.id == b.id
                        )
                }),
                "Expected merge_batch ChatThread {expected_tid} in snapshot"
            );
            ensure!(
                snap.acp_sessions
                    .iter()
                    .any(|s| s.thread_id == expected_tid && s.state.is_active()),
                "Expected active ACP session for merge_batch thread {expected_tid}"
            );
            ensure!(
                !snap.terminals.iter().any(|t| t.id == b.id),
                "ACP merge_batch must NOT create a legacy TerminalEntry for {}",
                b.id
            );
            (b.id.clone(), b.worktree.clone())
        };
        oracle.record_committed_merge_batch("remote-a", &batch_id, &pid);
        world.hit("delivery.test_failure_rework");
        oracle.check_step_invariants(world)?;

        // Bounce `remote-a` MID-DELIVERY while the MergeBatch and Card worktrees are active!
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(15_000)?;
        InvariantOracle::check_post_bounce_recovery(world, "remote-a")?;
        InvariantOracle::check_sqlite_integrity(world)?;
        ensure!(
            Path::new(&wt1_path).is_dir() && Path::new(&batch_wt).is_dir(),
            "Card and _merge_queue worktrees must remain intact across server bounce"
        );
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .merge_batches
                .iter()
                .any(|b| b.id == batch_id && b.active()),
            "Active MergeBatch must survive server bounce cleanly"
        );

        // `@merger` fixes the failing test in `_merge_queue` and reports `batch.report(completed)`.
        let _fix_sha = exec.resolve_worktree_and_commit(&batch_wt)?;
        // [B-WORKER] `@merger` server-side worker callback reporting merge batch completion.
        let batch_done = world.server_call(
            "remote-a",
            "batch.report",
            json!({
                "batch_id": batch_id,
                "state": "completed",
                "message": "Fixed failing test in _merge_queue",
                "request_key": format!("ws-batch-done-{seed}"),
            }),
        )?;
        ensure!(
            batch_done["accepted"].as_bool() == Some(true)
                && batch_done["delivered"].as_u64() == Some(1),
            "Unexpected batch.report(completed) reply: {batch_done}"
        );

        // Verify Card 1 is resolved (`merged`), `main` HEAD advanced, and workflow completed!
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            let merged_ok = snap.cards.iter().any(|c| {
                c.id == raw_cid1 && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
            });
            let wf_done = snap
                .workflow_runs
                .iter()
                .any(|r| r.id == wf1_id && r.state == "completed");
            Ok(merged_ok && wf_done)
        })?;
        let main_after_c1 = exec.head_sha(&dir).unwrap();
        ensure!(
            main_after_c1 != initial_main_head,
            "Expected main branch HEAD to fast-forward after Card 1 merge_batch completion"
        );
        world.hit("delivery.merge_batch_passed");

        // ---------------------------------------------------------------------
        // (c) Card 2 was admitted through `admit_slot`, runs `implement` in its own worktree,
        //     enters `ship` -> HELD safely by `hold_auto_merge` -> released -> merges cleanly!
        // ---------------------------------------------------------------------
        // If Card 2 had already entered `waiting_agent` before `bounce_server("remote-a")`,
        // startup reconciliation (`reconcile_startup_db`) intentionally marks the interrupted
        // Bot ACP turn `"failed"` with `"Interrupted by server restart"` and supersedes its
        // orphaned permission action; resume it via `card.continue` (matching `workflow_faults`).
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            if let Some(wf2) = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_cid2.as_str()) && r.state == "failed")
            {
                ensure!(
                    wf2.error.as_deref() == Some("Interrupted by server restart"),
                    "Unexpected Card 2 workflow failure after bounce: {:?}",
                    wf2.error
                );
                let rev2 = snap
                    .cards
                    .iter()
                    .find(|c| c.id == raw_cid2)
                    .unwrap()
                    .revision;
                hold_next_bot_turn(world, "remote-a");
                let _ = world.client_call(
                    "card.continue",
                    json!({
                        "card_id": cid2,
                        "revision": rev2,
                        "request_key": format!("ws-c2-continue-{seed}"),
                    }),
                    Some(&pid),
                )?;
            }
        }
        let c2_action_id = wait_bot_turn_paused(world, "remote-a", &raw_cid2)?;
        let wt2_path = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let card = snap.cards.iter().find(|c| c.id == raw_cid2).unwrap();
            let wt = card
                .worktree
                .clone()
                .expect("Card 2 must have its own worktree");
            ensure!(
                wt != wt1_path && Path::new(&wt).is_dir(),
                "Card 2 worktree must be distinct on disk from Card 1"
            );
            wt
        };
        let _c2_commit = exec.commit_in_worktree(&wt2_path, "feat: implement card 2")?;
        release_bot_turn(
            world,
            "remote-a",
            &c2_action_id,
            &format!("ws-c2-impl-done-{seed}"),
        )?;

        // Because `hold_auto_merge == true`, Card 2 MUST pause in `waiting_approval` at `ship`
        // WITHOUT advancing `main`!
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid2.as_str())
                    && r.state == "waiting_approval"
                    && r.step.as_deref() == Some("ship")
            }))
        })?;
        world.advance(Duration::from_secs(2))?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let card2 = snap.cards.iter().find(|c| c.id == raw_cid2).unwrap();
            ensure!(
                card2.resolution.is_none() && card2.hold_auto_merge,
                "Held Card 2 must NOT auto-merge while hold_auto_merge=true!"
            );
            ensure!(
                exec.head_sha(&dir).as_deref() == Some(main_after_c1.as_str()),
                "main HEAD advanced while Card 2 was held!"
            );
        }
        world.hit("delivery.hold_auto_merge");

        // Release `hold_auto_merge` -> Card 2 automatically resumes into `merge_batch` -> passes tests -> merges!
        let c2_rev_now = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == raw_cid2)
            .unwrap()
            .revision;
        let _ = world.client_call(
            "card.hold_auto_merge",
            json!({ "card_id": cid2, "revision": c2_rev_now, "hold": false }),
            Some(&pid),
        )?;
        world.wait_until(12_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.cards.iter().any(|c| {
                c.id == raw_cid2 && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
            }))
        })?;
        let main_after_c2 = exec.head_sha(&dir).unwrap();
        ensure!(
            main_after_c2 != main_after_c1,
            "Expected main HEAD to advance after releasing Card 2 hold_auto_merge"
        );

        // Exercise standalone `worktree.create` -> `worktree.status` -> `worktree.remove` via `client_call`!
        let wt_create = world.client_call(
            "worktree.create",
            json!({
                "project_id": pid,
                "branch": format!("spike/sim-{seed}"),
                "launch": "none",
            }),
            Some(&pid),
        )?;
        let managed_wt_id = wt_create["worktree"]["id"].as_str().unwrap().to_owned();
        let managed_wt_path = wt_create["worktree"]["path"].as_str().unwrap().to_owned();
        ensure!(
            Path::new(&managed_wt_path).is_dir(),
            "Standalone managed worktree directory missing on disk: {managed_wt_path}"
        );
        let wt_status = world.client_call(
            "worktree.status",
            json!({ "worktree_id": managed_wt_id }),
            Some(&pid),
        )?;
        ensure!(
            wt_status["state"].as_str() == Some("available")
                && wt_status["dirty"].as_bool() == Some(false),
            "Unexpected worktree.status reply: {wt_status}"
        );
        let wt_rm = world.client_call(
            "worktree.remove",
            json!({ "worktree_id": managed_wt_id, "force": false }),
            Some(&pid),
        )?;
        ensure!(
            wt_rm["removed"].as_bool() == Some(true) && !Path::new(&managed_wt_path).exists(),
            "worktree.remove failed to remove managed worktree dir: {wt_rm}"
        );

        // ---------------------------------------------------------------------
        // (d) True Multi-Card Batch (`items.len() == 2`) + Git Merge Conflict on Card 4
        //     -> `@merger` launched via `SimHerdr` -> `batch.report --evict` evicts Card 4
        //     while clean Card 3 passes tests and merges into `main` -> Card 4 reworked!
        // ---------------------------------------------------------------------
        let c3 = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": format!("Multi-Batch Clean Card 3 ({seed})") }),
            Some(&pid),
        )?;
        let cid3 = c3["id"].as_str().unwrap().to_owned();
        let raw_cid3 = strip_host(&cid3);

        let c4 = world.client_call(
            "card.create",
            json!({ "project_id": pid, "title": format!("Multi-Batch Conflict Card 4 ({seed})") }),
            Some(&pid),
        )?;
        let cid4 = c4["id"].as_str().unwrap().to_owned();
        let raw_cid4 = strip_host(&cid4);

        // Temporarily mark the main checkout dirty so the merge queue pauses non-destructively
        // (`DeliveryError::MainCheckoutBusy`) while BOTH Card 3 and Card 4 enter `waiting_delivery`,
        // guaranteeing a deterministic 2-card batch (`items.len() == 2`).
        exec.set_worktree_dirty(&dir, true)?;

        // Start Card 3 -> hold Bot ACP turn -> commit in wt3 -> release -> enters `waiting_delivery`.
        hold_next_bot_turn(world, "remote-a");
        let _ = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "ws-delivery-flow",
                "card_id": cid3,
                "entry": "start",
                "request_key": format!("ws-c3-start-{seed}"),
            }),
            Some(&pid),
        )?;
        let c3_action_id = wait_bot_turn_paused(world, "remote-a", &raw_cid3)?;
        let wt3_path = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == raw_cid3)
            .unwrap()
            .worktree
            .expect("Card 3 worktree");
        ensure!(Path::new(&wt3_path).is_dir(), "Card 3 worktree missing");
        let _c3_commit = exec.commit_in_worktree(&wt3_path, "feat: clean batch card 3")?;
        release_bot_turn(
            world,
            "remote-a",
            &c3_action_id,
            &format!("ws-c3-impl-done-{seed}"),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid3.as_str()) && r.state == "waiting_delivery"
            }))
        })?;

        // Start Card 4 -> hold Bot ACP turn -> commit in wt4 -> release -> enters `waiting_delivery`.
        hold_next_bot_turn(world, "remote-a");
        let _ = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "ws-delivery-flow",
                "card_id": cid4,
                "entry": "start",
                "request_key": format!("ws-c4-start-{seed}"),
            }),
            Some(&pid),
        )?;
        let c4_action_id = wait_bot_turn_paused(world, "remote-a", &raw_cid4)?;
        let (wt4_path, c4_num) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let card4 = snap.cards.iter().find(|c| c.id == raw_cid4).unwrap();
            let wt4 = card4.worktree.clone().expect("Card 4 worktree");
            ensure!(
                wt3_path != wt4 && Path::new(&wt4).is_dir(),
                "Card 3 and Card 4 must have distinct on-disk worktrees"
            );
            (wt4, card4.number)
        };
        let c4_commit = exec.commit_in_worktree(&wt4_path, "feat: conflicting batch card 4")?;
        release_bot_turn(
            world,
            "remote-a",
            &c4_action_id,
            &format!("ws-c4-impl-done-{seed}"),
        )?;

        // Wait until BOTH cards are in `waiting_delivery`.
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            let c3_waiting = snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid3.as_str()) && r.state == "waiting_delivery"
            });
            let c4_waiting = snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid4.as_str()) && r.state == "waiting_delivery"
            });
            Ok(c3_waiting && c4_waiting)
        })?;

        // Inject targeted merge conflict on Card 4's commit ONLY, then unpause the main checkout!
        exec.inject_merge_conflict_for_commit(&dir, &c4_commit, vec!["src/shared_api.rs".into()]);
        exec.set_worktree_dirty(&dir, false)?;

        // Wait for the 2-card MergeBatch (`items.len() == 2`) to conflict on Card 4 and spawn `@merger`!
        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.merge_batches.iter().any(|b| {
                b.items.len() == 2
                    && b.failure_kind.as_deref() == Some("conflict")
                    && b.state == "running"
                    && Path::new(&b.worktree).is_dir()
            }))
        })?;
        let (conflict_batch_id, conflict_batch_wt, c3_integrated_sha) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let b = snap
                .merge_batches
                .iter()
                .find(|b| b.items.len() == 2 && b.failure_kind.as_deref() == Some("conflict"))
                .unwrap();
            ensure!(
                b.items.len() == 2,
                "Expected true 2-card merge batch, got {} items",
                b.items.len()
            );
            ensure!(
                b.conflict_card_number == Some(c4_num)
                    && b.conflict_files == vec!["src/shared_api.rs".to_owned()],
                "Unexpected conflict metadata on 2-card batch: num={:?}, files={:?}",
                b.conflict_card_number,
                b.conflict_files
            );
            let item3 = b.items.iter().find(|i| i.card_id == raw_cid3).unwrap();
            let item4 = b.items.iter().find(|i| i.card_id == raw_cid4).unwrap();
            let sha3 = item3
                .integrated_commit
                .clone()
                .expect("Clean Card 3 must already be integrated before Card 4 conflicts");
            ensure!(
                item4.integrated_commit.is_none(),
                "Conflicting Card 4 must NOT have an integrated_commit"
            );
            // Verify `@merger` ACP conversation & session were genuinely launched via SimAcpTransport
            // (and no legacy TerminalEntry was created for this conflict batch).
            let expected_tid = format!("thread:merge_batch:{}", b.id);
            ensure!(
                b.thread_id.as_deref() == Some(expected_tid.as_str()),
                "Expected conflict MergeBatch.thread_id == {expected_tid}, got {:?}",
                b.thread_id
            );
            ensure!(
                snap.chat_threads.iter().any(|t| {
                    t.id == expected_tid
                        && matches!(
                            &t.owner,
                            canban_types::ThreadOwner::Resource(r)
                                if r.kind == "merge_batch" && r.id == b.id
                        )
                }),
                "Expected merge_batch ChatThread {expected_tid} for conflict batch"
            );
            ensure!(
                snap.acp_sessions
                    .iter()
                    .any(|s| s.thread_id == expected_tid && s.state.is_active()),
                "Expected active ACP session for conflict merge_batch thread {expected_tid}"
            );
            ensure!(
                !snap.terminals.iter().any(|t| t.id == b.id),
                "Conflict merge_batch must NOT create a legacy TerminalEntry for {}",
                b.id
            );
            (b.id.clone(), b.worktree.clone(), sha3)
        };
        oracle.record_committed_merge_batch("remote-a", &conflict_batch_id, &pid);
        world.hit("delivery.multi_card_batch");
        oracle.check_step_invariants(world)?;

        // Safety check: reporting `completed --evict` BEFORE aborting the in-progress cherry-pick
        // conflict inside `_merge_queue` MUST be rejected by `verify_clean_batch_worktree`!
        // [B-WORKER] `@merger` server-side worker callback rejected on dirty worktree.
        let dirty_report = world.server_call(
            "remote-a",
            "batch.report",
            json!({
                "batch_id": conflict_batch_id,
                "state": "completed",
                "evict": [c4_num],
                "message": "Premature report while cherry-pick conflict still active",
                "request_key": format!("ws-conflict-evict-dirty-{seed}"),
            }),
        );
        ensure!(
            dirty_report.is_err(),
            "batch.report(completed) must reject an unresolved cherry-pick inside _merge_queue"
        );

        // `@merger` aborts Card 4's conflicting cherry-pick (leaving `_merge_queue` cleanly at
        // Card 3's integrated commit) and calls `batch.report(completed, evict: [c4_num])`.
        exec.abort_worktree_conflict(&conflict_batch_wt)?;
        // [B-WORKER] `@merger` server-side worker callback reporting evicted batch completion.
        let evict_reply = world.server_call(
            "remote-a",
            "batch.report",
            json!({
                "batch_id": conflict_batch_id,
                "state": "completed",
                "evict": [c4_num],
                "message": "Evicted conflicting Card 4; delivering clean Card 3",
                "request_key": format!("ws-conflict-evict-clean-{seed}"),
            }),
        )?;
        ensure!(
            evict_reply["accepted"].as_bool() == Some(true)
                && evict_reply["delivered"].as_u64() == Some(1)
                && evict_reply["evicted"].as_u64() == Some(1)
                && evict_reply["commit"].as_str() == Some(c3_integrated_sha.as_str()),
            "Unexpected batch.report --evict reply: {evict_reply}"
        );

        // Wait until Card 3 is merged cleanly AND evicted Card 4 is held in `waiting_approval`!
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            let c3_merged = snap.cards.iter().any(|c| {
                c.id == raw_cid3 && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
            });
            let c4_held = snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid4.as_str())
                    && r.state == "waiting_approval"
                    && r.step.as_deref() == Some("ship")
            });
            Ok(c3_merged && c4_held)
        })?;
        let (wf4_id, wf4_visit, c4_rev_held) = {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let card4 = snap.cards.iter().find(|c| c.id == raw_cid4).unwrap();
            let run4 = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_cid4.as_str()))
                .unwrap();
            ensure!(
                card4.resolution.is_none()
                    && card4
                        .human_gate
                        .as_ref()
                        .is_some_and(|g| g.reason.contains("Evicted from merge batch")),
                "Evicted Card 4 must remain unmerged with eviction human_gate, got {:?}",
                card4.human_gate
            );
            (run4.id.clone(), run4.visit, card4.revision)
        };
        let main_after_c3 = exec.head_sha(&dir).unwrap();
        ensure!(
            main_after_c3 == c3_integrated_sha && main_after_c3 != main_after_c2,
            "Expected main HEAD to advance to clean Card 3 integrated commit ({c3_integrated_sha}), got {main_after_c3}"
        );
        // Verify `BatchFinalizeMode::Resolved` stamped exact ancestor-verified batch range on Card 3.
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let c3_del = snap
                .cards
                .iter()
                .find(|c| c.id == raw_cid3)
                .and_then(|c| c.delivery.as_ref())
                .expect("Card 3 must have Delivery after resolved batch");
            ensure!(
                c3_del.base_commit.as_deref() == Some(main_after_c2.as_str())
                    && c3_del.commit == main_after_c3
                    && c3_del.strategy == Some(canban_types::MergeStrategy::Rebase)
                    && c3_del.batch_id.as_deref() == Some(conflict_batch_id.as_str()),
                "Unexpected resolved batch Delivery provenance on Card 3: {c3_del:?}"
            );
            ensure!(
                c3_del.short_range().contains(".."),
                "Expected short_range to format base..head, got {}",
                c3_del.short_range()
            );
            // Verify legacy Delivery JSON without base_commit/strategy/batch_id still deserializes cleanly.
            let legacy: canban_types::Delivery = serde_json::from_value(json!({
                "target_branch": "main",
                "commit": "abcdef1234567890",
                "request_key": "legacy-key",
                "merged_at": 123456
            }))?;
            ensure!(
                legacy.base_commit.is_none()
                    && legacy.strategy.is_none()
                    && legacy.batch_id.is_none()
                    && legacy.short_range() == "abcdef1",
                "Legacy Delivery JSON must deserialize cleanly: {legacy:?}"
            );
        }
        let c4_timeline = world.client_call(
            "timeline.list",
            json!({ "card_id": cid4, "tail": true, "limit": 50, "view": "full" }),
            Some(&pid),
        )?;
        ensure!(
            c4_timeline["events"]
                .as_array()
                .is_some_and(|evs| evs.iter().any(|e| e["kind"] == "review.batch_evicted")),
            "Expected review.batch_evicted timeline event on evicted Card 4: {c4_timeline}"
        );
        world.hit("delivery.conflict_evict");

        // Send evicted Card 4 back to rework (`implement`) -> commit resolved changes -> merge cleanly!
        let q_wf4_id = canban_types::qualify_host_id("remote-a", &wf4_id);
        let _ = world.client_call(
            "workflow.decide",
            json!({
                "run_id": q_wf4_id,
                "visit": wf4_visit,
                "revision": c4_rev_held,
                "decision": "rework",
                "feedback": "Rebase and resolve src/shared_api.rs conflict",
                "request_key": format!("ws-c4-evict-rework-{seed}"),
            }),
            Some(&pid),
        )?;
        hold_next_bot_turn(world, "remote-a");
        let _c4_fix = exec.commit_in_worktree(&wt4_path, "fix: resolve shared_api conflict")?;
        let c4_rework_start = world.elapsed_ms();
        loop {
            let (pending_act_id, reached_delivery) = {
                let snap = world.server("remote-a").unwrap().snapshot()?;
                let act = snap.pending_actions.last().map(|a| a.id.clone());
                let done = snap.workflow_runs.iter().any(|r| {
                    r.card_id.as_deref() == Some(raw_cid4.as_str())
                        && matches!(r.state.as_str(), "waiting_delivery" | "completed")
                });
                (act, done)
            };
            if let Some(act_id) = pending_act_id {
                let _ = release_bot_turn(
                    world,
                    "remote-a",
                    &act_id,
                    &format!("ws-c4-rework-done-{seed}"),
                );
            }
            if reached_delivery {
                break;
            }
            ensure!(
                world.elapsed_ms().saturating_sub(c4_rework_start) < 12_000,
                "timed out waiting for reworked Card 4 to reach waiting_delivery/completed"
            );
            world.advance(Duration::from_millis(50))?;
        }
        world.wait_until(12_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.cards.iter().any(|c| {
                c.id == raw_cid4 && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
            }))
        })?;
        let main_after_c4 = exec.head_sha(&dir).unwrap();
        ensure!(
            main_after_c4 != main_after_c3,
            "Expected main HEAD to advance after reworked Card 4 merged"
        );

        // ---------------------------------------------------------------------
        // (d2) Regression #85-1: Archiving an active `MergeBatch` thread via
        //      `chat.thread.update { archived: true }` MUST NOT deadlock on re-entrant
        //      `thread_lock` and MUST cleanly cancel the active `MergeBatch` & ACP turn!
        // ---------------------------------------------------------------------
        {
            let c5 = world.client_call(
                "card.create",
                json!({ "project_id": pid, "title": format!("Archive Active MergeBatch Card 5 ({seed})") }),
                Some(&pid),
            )?;
            let cid5 = c5["id"].as_str().unwrap().to_owned();
            let raw_cid5 = strip_host(&cid5);

            world
                .acp("remote-a")
                .unwrap()
                .set_hold_merge_queue_turns(true);
            exec.enqueue_shell_outcomes(
                "sim-cargo-test",
                [SimShellOutcome::fail(
                    1,
                    "running batch tests\n",
                    "simulated test failure to trigger active MergeBatch @merger\n",
                )],
            );
            hold_next_bot_turn(world, "remote-a");
            let _ = world.client_call(
                "workflow.start",
                json!({
                    "workflow_id": "ws-delivery-flow",
                    "card_id": cid5,
                    "entry": "start",
                    "request_key": format!("ws-c5-start-{seed}"),
                }),
                Some(&pid),
            )?;
            let c5_action_id = wait_bot_turn_paused(world, "remote-a", &raw_cid5)?;
            let wt5_path = world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .into_iter()
                .find(|c| c.id == raw_cid5)
                .and_then(|c| c.worktree)
                .context("Card 5 worktree missing")?;
            let _c5_commit = exec.commit_in_worktree(&wt5_path, "feat: card 5 for archive test")?;
            release_bot_turn(
                world,
                "remote-a",
                &c5_action_id,
                &format!("ws-c5-impl-done-{seed}"),
            )?;

            // Wait until Card 5 enters an active `MergeBatch` with an active ACP session on its thread!
            let (arch_batch_id, arch_batch_tid) = {
                let mut found: Option<(String, String)> = None;
                world.wait_until(15_000, |w| {
                    let snap = w.server("remote-a").unwrap().snapshot()?;
                    if let Some(b) = snap.merge_batches.iter().find(|b| {
                        b.active()
                            && b.items.iter().any(|it| it.card_id == raw_cid5)
                            && b.thread_id.as_deref().is_some_and(|tid| {
                                snap.acp_sessions
                                    .iter()
                                    .any(|s| s.thread_id == tid && s.state.is_active())
                            })
                    }) {
                        found = Some((b.id.clone(), b.thread_id.clone().unwrap()));
                        return Ok(true);
                    }
                    Ok(false)
                })?;
                found.context("Card 5 active MergeBatch with active ACP session missing")?
            };

            // Archive the active `MergeBatch` thread via `MultiHostClient` — previously deadlocked
            // on re-entrant `std::sync::Mutex` `thread_lock`!
            let arch_res = world.client_call(
                "chat.thread.update",
                json!({
                    "host_id": "remote-a",
                    "thread_id": arch_batch_tid,
                    "archived": true,
                }),
                Some(&pid),
            )?;
            ensure!(
                arch_res["thread"]["archived"].as_bool() == Some(true),
                "REGRESSION #85-1: chat.thread.update archive did not mark MergeBatch thread archived: {arch_res}"
            );
            if let Err(err) = world.wait_until(10_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                let batch_closed = snap.merge_batches.iter().any(|b| {
                    b.id == arch_batch_id
                        && !b.active()
                        && matches!(b.state.as_str(), "cancelled" | "failed")
                });
                let acp_stopped = !snap
                    .acp_sessions
                    .iter()
                    .any(|s| s.thread_id == arch_batch_tid && s.state.is_active());
                Ok(batch_closed && acp_stopped)
            }) {
                let snap = world.server("remote-a").unwrap().snapshot()?;
                let b_state = snap
                    .merge_batches
                    .iter()
                    .find(|b| b.id == arch_batch_id)
                    .map(|b| b.state.clone());
                let acp_states: Vec<_> = snap
                    .acp_sessions
                    .iter()
                    .filter(|s| s.thread_id == arch_batch_tid)
                    .map(|s| (&s.id, &s.state))
                    .collect();
                anyhow::bail!(
                    "REGRESSION #85-1 timeout: {err:#} | batch={arch_batch_id} state={b_state:?} | acp_sessions={acp_states:?}"
                );
            }
            world
                .acp("remote-a")
                .unwrap()
                .set_hold_merge_queue_turns(false);
        }

        // ---------------------------------------------------------------------
        // (e) `remote-b` (`ScriptExecutionMode::Herdr`): REAL `pump_scripts_herdr()` PTY script
        //     execution + mid-PTY-script `bounce_server("remote-b")` crash recovery + `terminal.read`
        //     `"text"` observation + rework retry with `$CANBAN_OUTPUT` / `$CANBAN_ENV`!
        // ---------------------------------------------------------------------
        let proj_b = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-b",
                "name": format!("Herdr PTY Squash Proj {seed}"),
                "directory": dir_b,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_b = proj_b["id"].as_str().unwrap().to_owned();
        let sources_b = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_b }),
            Some(&pid_b),
        )?;
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid_b,
                "revision": sources_b["revision"],
                "sources": [{ "filename": "herdr-pty-squash-flow.yaml", "source": HERDR_PTY_SQUASH_MERGE_YAML }],
            }),
            Some(&pid_b),
        )?;

        let cb1 = world.client_call(
            "card.create",
            json!({ "project_id": pid_b, "title": format!("Herdr PTY + Squash Feature ({seed})") }),
            Some(&pid_b),
        )?;
        let cid_b1 = cb1["id"].as_str().unwrap().to_owned();
        let raw_cid_b1 = strip_host(&cid_b1);

        let _ = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "herdr-pty-squash-flow",
                "card_id": cid_b1,
                "entry": "start_squash",
                "request_key": format!("ws-b1-start-{seed}"),
            }),
            Some(&pid_b),
        )?;

        // Wait until `pump_scripts_herdr()` launches the script PTY in `SimHerdr` and persists `script_terminal`!
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-b").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_cid_b1.as_str())
                    && r.state == "waiting_script"
                    && r.inputs
                        .get("script_terminal")
                        .and_then(|v| v["address"].as_str())
                        .is_some_and(|a| !a.is_empty())
            }))
        })?;
        let (wf_b1_id, pty_addr_1) = {
            let snap = world.server("remote-b").unwrap().snapshot()?;
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_cid_b1.as_str()))
                .unwrap();
            let addr = run.inputs["script_terminal"]["address"]
                .as_str()
                .unwrap()
                .to_owned();
            let herdr_b = world.herdr("remote-b").unwrap();
            let rec = herdr_b
                .terminal_record(&addr)
                .expect("Herdr script PTY must exist in SimHerdr");
            ensure!(
                rec["state"].as_str() == Some("live")
                    && rec["labels"]["canban.script_step"].as_str() == Some("pty_check"),
                "Unexpected Herdr script terminal record: {rec}"
            );
            (run.id.clone(), addr)
        };

        // Bounce `remote-b` MID-PTY-SCRIPT while `pty_addr_1` is live in `SimHerdr`!
        world.bounce_server("remote-b")?;
        world.heal_and_quiesce(15_000)?;
        InvariantOracle::check_post_bounce_recovery(world, "remote-b")?;
        InvariantOracle::check_sqlite_integrity(world)?;
        {
            let snap = world.server("remote-b").unwrap().snapshot()?;
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == wf_b1_id)
                .unwrap();
            ensure!(
                run.state == "waiting_script"
                    && run.inputs["script_terminal"]["address"].as_str()
                        == Some(pty_addr_1.as_str()),
                "Server restart mid-PTY-script must preserve waiting_script and script_terminal binding, got state={} inputs={:?}",
                run.state,
                run.inputs
            );
            let script_terms = world.herdr("remote-b").unwrap().script_terminals();
            ensure!(
                script_terms.len() == 1 && script_terms[0].0 == pty_addr_1,
                "Server restart mid-PTY-script must NOT launch a duplicate script PTY: {script_terms:?}"
            );
        }

        // Complete attempt 1 PTY with exit code 1 + scrollback output -> verify post-crash recovery
        // observes the exit, reads PTY output via `terminal.read` `"text"`, and routes to `pty_retry_gate`!
        world.herdr("remote-b").unwrap().complete_script_terminal(
            &pty_addr_1,
            &[
                "[pty] running herdr precheck",
                "[pty] check failed: missing header",
            ],
            1,
        );
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-b").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.id == wf_b1_id
                    && r.state == "waiting_approval"
                    && r.step.as_deref() == Some("pty_retry_gate")
            }))
        })?;
        let (wf_b1_visit, b1_rev) = {
            let srv_b = world.server("remote-b").unwrap();
            let snap = srv_b.snapshot()?;
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == wf_b1_id)
                .unwrap();
            ensure!(
                run.outputs["pty_check"]["exit_code"].as_i64() == Some(1)
                    && run.outputs["pty_check"]["outcome"].as_str() == Some("failed"),
                "Expected failed Herdr PTY script output on attempt 1, got {:?}",
                run.outputs
            );
            ensure!(
                run.inputs.get("script_terminal").is_none(),
                "script_terminal metadata must be cleared after finalization"
            );
            let log_rel = run.outputs["pty_check"]["path"]
                .as_str()
                .expect("script log path missing");
            let log_text = std::fs::read_to_string(srv_b.home.join(log_rel))?;
            ensure!(
                log_text.contains("[pty] check failed: missing header"),
                "Expected PTY terminal.read scrollback captured in saved log, got: {log_text}"
            );
            let card = snap.cards.iter().find(|c| c.id == raw_cid_b1).unwrap();
            (run.visit, card.revision)
        };
        world.hit("workflow.script_herdr_crash_recovery");

        // Rework `pty_retry_gate` -> launches a fresh 2nd Herdr PTY -> writes `$CANBAN_ENV` +
        // `$CANBAN_OUTPUT` + PTY scrollback -> exits 0 -> proceeds to `implement_squash`!
        let q_wf_b1_id = canban_types::qualify_host_id("remote-b", &wf_b1_id);
        let _ = world.client_call(
            "workflow.decide",
            json!({
                "run_id": q_wf_b1_id,
                "visit": wf_b1_visit,
                "revision": b1_rev,
                "decision": "rework",
                "feedback": "Retry Herdr PTY script after fixing header",
                "request_key": format!("ws-b1-pty-retry-{seed}"),
            }),
            Some(&pid_b),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-b").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.id == wf_b1_id
                    && r.state == "waiting_script"
                    && r.inputs
                        .get("script_terminal")
                        .and_then(|v| v["address"].as_str())
                        .is_some_and(|a| !a.is_empty() && a != pty_addr_1.as_str())
            }))
        })?;
        let (pty_addr_2, pty_env_file, pty_out_file) = {
            let snap = world.server("remote-b").unwrap().snapshot()?;
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == wf_b1_id)
                .unwrap();
            let meta = &run.inputs["script_terminal"];
            (
                meta["address"].as_str().unwrap().to_owned(),
                meta["env_file"].as_str().unwrap().to_owned(),
                meta["output_file"].as_str().unwrap().to_owned(),
            )
        };
        std::fs::write(&pty_env_file, "HERDR_PTY_ENV=recovered\n")?;
        std::fs::write(&pty_out_file, "pty_verdict=passed\n")?;
        hold_next_bot_turn(world, "remote-b");
        world.herdr("remote-b").unwrap().complete_script_terminal(
            &pty_addr_2,
            &["[pty] attempt 2 all green"],
            0,
        );

        // Wait until `implement_squash` Bot ACP turn starts in Card B1's worktree!
        let b1_action_id = wait_bot_turn_paused(world, "remote-b", &raw_cid_b1)?;
        let wt_b1_path = {
            let srv_b = world.server("remote-b").unwrap();
            let snap = srv_b.snapshot()?;
            let run = snap
                .workflow_runs
                .iter()
                .find(|r| r.id == wf_b1_id)
                .unwrap();
            ensure!(
                run.outputs["pty_check"]["outcome"].as_str() == Some("success")
                    && run.outputs["pty_check"]["pty_verdict"].as_str() == Some("passed")
                    && run
                        .custom_env_for_step(None)
                        .get("HERDR_PTY_ENV")
                        .map(String::as_str)
                        == Some("recovered"),
                "Expected passing Herdr PTY script outputs & env, got {:?}",
                run.outputs
            );
            let log_rel = run.outputs["pty_check"]["path"].as_str().unwrap();
            let log_text = std::fs::read_to_string(srv_b.home.join(log_rel))?;
            ensure!(
                log_text.contains("[pty] attempt 2 all green"),
                "Expected attempt 2 PTY scrollback in log: {log_text}"
            );
            let card = snap.cards.iter().find(|c| c.id == raw_cid_b1).unwrap();
            let wt = card
                .worktree
                .clone()
                .expect("Card B1 worktree must exist on disk");
            ensure!(Path::new(&wt).is_dir(), "Card B1 worktree missing: {wt}");
            wt
        };
        world.hit("workflow.script_herdr_pty");
        oracle.check_step_invariants(world)?;

        // ---------------------------------------------------------------------
        // (f) Non-FastForward Merge Strategies (`Squash` and `Merge`) + `sync_upstream: true`
        //     on `remote-b`: exercises real `sync_target` + `squash`/`merge` + `push_target_branch`!
        // ---------------------------------------------------------------------
        // Create 2 commits in Card B1's worktree (to verify Squash collapses them into 1 commit)
        // AND advance upstream `origin/main` so `sync_upstream: true` fast-forwards local `main` first!
        let _b1_c1 = exec_b.commit_in_worktree(&wt_b1_path, "feat: squash commit 1")?;
        let _b1_c2 = exec_b.commit_in_worktree(&wt_b1_path, "feat: squash commit 2")?;
        let upstream_before_b1 = exec_b.advance_remote_ref(&dir_b, "origin", "main")?;
        ensure!(upstream_before_b1 != initial_b_head);
        release_bot_turn(
            world,
            "remote-b",
            &b1_action_id,
            &format!("ws-b1-impl-done-{seed}"),
        )?;

        world.wait_until(12_000, |w| {
            let snap = w.server("remote-b").unwrap().snapshot()?;
            let merged = snap.cards.iter().any(|c| {
                c.id == raw_cid_b1
                    && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
            });
            let done = snap
                .workflow_runs
                .iter()
                .any(|r| r.id == wf_b1_id && r.state == "completed");
            Ok(merged && done)
        })?;

        let main_after_b1 = exec_b.head_sha(&dir_b).unwrap();
        ensure!(
            main_after_b1 != upstream_before_b1,
            "Expected main HEAD on remote-b to advance after Squash delivery"
        );
        ensure!(
            exec_b.commit_parents(&dir_b, &main_after_b1) == Some(vec![upstream_before_b1.clone()]),
            "Squash strategy + sync_upstream must produce 1 commit directly on top of synced upstream ({upstream_before_b1}), got parents={:?}",
            exec_b.commit_parents(&dir_b, &main_after_b1)
        );
        ensure!(
            exec_b.remote_ref_sha(&dir_b, "origin", "main").as_deref()
                == Some(main_after_b1.as_str()),
            "sync_upstream=true must advance remote origin/main via push_target_branch (expected {main_after_b1}, got {:?})",
            exec_b.remote_ref_sha(&dir_b, "origin", "main")
        );
        let b1_timeline = world.client_call(
            "timeline.list",
            json!({ "card_id": cid_b1, "tail": true, "limit": 50, "view": "full" }),
            Some(&pid_b),
        )?;
        ensure!(
            b1_timeline["events"].as_array().is_some_and(|evs| {
                evs.iter()
                    .any(|e| e["kind"] == "review.merged" && e["data"]["synced_upstream"] == true)
            }),
            "Expected review.merged timeline event with synced_upstream=true on Card B1: {b1_timeline}"
        );
        let b_cmds = exec_b.recorded_commands();
        ensure!(
            b_cmds
                .iter()
                .any(|c| c.args.iter().any(|a| a == "--squash"))
                && b_cmds.iter().any(|c| c.args.iter().any(|a| a == "fetch"))
                && b_cmds.iter().any(|c| c.args.iter().any(|a| a == "push")),
            "Expected recorded git merge --squash, git fetch, and git push on remote-b"
        );
        // Verify Card B1 squash AutoMerged Delivery provenance (`base_commit`, `commit`, `strategy`, `batch_id`).
        {
            let snap = world.server("remote-b").unwrap().snapshot()?;
            let b1_del = snap
                .cards
                .iter()
                .find(|c| c.id == raw_cid_b1)
                .and_then(|c| c.delivery.as_ref())
                .expect("Card B1 must have Delivery after squash merge");
            ensure!(
                b1_del.base_commit.as_deref() == Some(upstream_before_b1.as_str())
                    && b1_del.commit == main_after_b1
                    && b1_del.strategy == Some(canban_types::MergeStrategy::Squash)
                    && b1_del.batch_id.is_some(),
                "Unexpected squash Delivery provenance on Card B1: {b1_del:?}"
            );
        }
        world.hit("delivery.squash_or_merge");
        world.hit("delivery.sync_upstream_pushed");

        // Verify clean 2-card `AutoMerged` batch stamps distinct, contiguous per-card commit ranges
        // (`T0 -> C1` on Card 1, `C1 -> C2` on Card 2, NOT the same batch tip SHA on both cards!).
        {
            let main_before_pair = exec.head_sha(&dir).unwrap();
            let p1 = world.client_call(
                "card.create",
                json!({ "project_id": pid, "title": format!("Clean Batch Pair 1 ({seed})") }),
                Some(&pid),
            )?;
            let pid1 = p1["id"].as_str().unwrap().to_owned();
            let raw_p1 = strip_host(&pid1);
            let p2 = world.client_call(
                "card.create",
                json!({ "project_id": pid, "title": format!("Clean Batch Pair 2 ({seed})") }),
                Some(&pid),
            )?;
            let pid2 = p2["id"].as_str().unwrap().to_owned();
            let raw_p2 = strip_host(&pid2);

            exec.set_worktree_dirty(&dir, true)?;
            for (cid, raw, msg, tag) in [
                (&pid1, &raw_p1, "feat: clean pair card 1", "p1"),
                (&pid2, &raw_p2, "feat: clean pair card 2", "p2"),
            ] {
                hold_next_bot_turn(world, "remote-a");
                let _ = world.client_call(
                    "workflow.start",
                    json!({
                        "workflow_id": "ws-delivery-flow",
                        "card_id": cid,
                        "entry": "start",
                        "request_key": format!("ws-pair-{tag}-start-{seed}"),
                    }),
                    Some(&pid),
                )?;
                let act = wait_bot_turn_paused(world, "remote-a", raw)?;
                let wt = world
                    .server("remote-a")
                    .unwrap()
                    .snapshot()?
                    .cards
                    .into_iter()
                    .find(|c| c.id == *raw)
                    .unwrap()
                    .worktree
                    .expect("pair card worktree");
                let _ = exec.commit_in_worktree(&wt, msg)?;
                release_bot_turn(
                    world,
                    "remote-a",
                    &act,
                    &format!("ws-pair-{tag}-done-{seed}"),
                )?;
                world.wait_until(10_000, |w| {
                    let snap = w.server("remote-a").unwrap().snapshot()?;
                    Ok(snap.workflow_runs.iter().any(|r| {
                        r.card_id.as_deref() == Some(raw.as_str()) && r.state == "waiting_delivery"
                    }))
                })?;
            }
            exec.set_worktree_dirty(&dir, false)?;
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                let m1 = snap.cards.iter().any(|c| {
                    c.id == raw_p1
                        && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
                });
                let m2 = snap.cards.iter().any(|c| {
                    c.id == raw_p2
                        && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
                });
                Ok(m1 && m2)
            })?;
            let main_after_pair = exec.head_sha(&dir).unwrap();
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let d1 = snap
                .cards
                .iter()
                .find(|c| c.id == raw_p1)
                .and_then(|c| c.delivery.as_ref())
                .expect("pair card 1 delivery");
            let d2 = snap
                .cards
                .iter()
                .find(|c| c.id == raw_p2)
                .and_then(|c| c.delivery.as_ref())
                .expect("pair card 2 delivery");
            ensure!(
                d1.base_commit.as_deref() == Some(main_before_pair.as_str())
                    && d1.commit != d2.commit
                    && d2.base_commit.as_deref() == Some(d1.commit.as_str())
                    && d2.commit == main_after_pair
                    && d1.strategy == Some(canban_types::MergeStrategy::Rebase)
                    && d2.strategy == Some(canban_types::MergeStrategy::Rebase)
                    && d1.batch_id.is_some()
                    && d1.batch_id == d2.batch_id,
                "Clean 2-card AutoMerged batch must stamp contiguous distinct per-card commit ranges: d1={d1:?} d2={d2:?} before={main_before_pair} after={main_after_pair}"
            );
            world.hit("delivery.per_card_batch_provenance_verified");
        }

        // Also exercise `strategy: merge` (`--no-ff`, 2-parent merge commit) + `sync_upstream: true` on Card B2!
        let cb2 = world.client_call(
            "card.create",
            json!({ "project_id": pid_b, "title": format!("No-FF Merge + Upstream Feature ({seed})") }),
            Some(&pid_b),
        )?;
        let cid_b2 = cb2["id"].as_str().unwrap().to_owned();
        let raw_cid_b2 = strip_host(&cid_b2);
        hold_next_bot_turn(world, "remote-b");
        let _ = world.client_call(
            "workflow.start",
            json!({
                "workflow_id": "herdr-pty-squash-flow",
                "card_id": cid_b2,
                "entry": "start_merge",
                "request_key": format!("ws-b2-start-{seed}"),
            }),
            Some(&pid_b),
        )?;
        let b2_action_id = wait_bot_turn_paused(world, "remote-b", &raw_cid_b2)?;
        let wt_b2_path = world
            .server("remote-b")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == raw_cid_b2)
            .unwrap()
            .worktree
            .expect("Card B2 worktree");
        let b2_commit = exec_b.commit_in_worktree(&wt_b2_path, "feat: no-ff merge card B2")?;
        release_bot_turn(
            world,
            "remote-b",
            &b2_action_id,
            &format!("ws-b2-impl-done-{seed}"),
        )?;
        world.wait_until(12_000, |w| {
            let snap = w.server("remote-b").unwrap().snapshot()?;
            Ok(snap.cards.iter().any(|c| {
                c.id == raw_cid_b2
                    && c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")
            }))
        })?;
        let main_after_b2 = exec_b.head_sha(&dir_b).unwrap();
        ensure!(
            exec_b.commit_parents(&dir_b, &main_after_b2)
                == Some(vec![main_after_b1.clone(), b2_commit.clone()]),
            "Merge strategy must produce a 2-parent merge commit [main_after_b1, b2_commit], got {:?}",
            exec_b.commit_parents(&dir_b, &main_after_b2)
        );
        ensure!(
            exec_b.remote_ref_sha(&dir_b, "origin", "main").as_deref()
                == Some(main_after_b2.as_str()),
            "sync_upstream=true must push Merge commit to origin/main"
        );

        // ---------------------------------------------------------------------
        // (g) Delivery Edges & Worktree GC on `remote-a`:
        //     auto-commit on `execution.report(completed)` + dirty main checkout pause &
        //     `workflow.deliver` manual retry, `settle_grace` wrapup & timeout fallback,
        //     `worktree.gc` (clean vs dirty vs within-retention), main checkout gate release
        //     during `test_command` + `TargetAdvanced` retry, `failed_rebase_conflict` retry
        //     without burning attempts, `failed_merger_retry` joining tail behind active card,
        //     and per-card GitHub PR delivery lock isolation!
        // ---------------------------------------------------------------------
        let edges_dir = world.project_dir(&format!("ws-edges-{seed}"))?;
        exec.register_git_repo(&edges_dir, SimGitRepo::default());
        exec.set_shell_default(
            "sim-target-adv-test",
            SimShellOutcome::ok("target advanced batch tests passed\n"),
        );
        let _ = world.client_call(
            "scheduler.configure",
            json!({ "max_agents": 4 }),
            Some(&pid),
        )?;
        let proj_edges = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("Delivery Edges {seed}"),
                "directory": edges_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_edges = proj_edges["id"].as_str().unwrap().to_owned();
        let raw_pid_edges = strip_host(&pid_edges);
        let edges_sources = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_edges }),
            Some(&pid_edges),
        )?;
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid_edges,
                "revision": edges_sources["revision"],
                "sources": [{ "filename": "delivery-edges.yaml", "source": DELIVERY_EDGES_YAML }],
            }),
            Some(&pid_edges),
        )?;

        let spawn_edges_card =
            |w: &mut crate::world::SimWorld,
             title: &str,
             entry: &str,
             tag: &str|
             -> Result<(String, String, String, String, u64, String, String)> {
                let c = w.client_call(
                    "card.create",
                    json!({ "project_id": pid_edges, "title": title }),
                    Some(&pid_edges),
                )?;
                let cid = c["id"].as_str().unwrap().to_owned();
                let raw_cid = strip_host(&cid);
                hold_next_bot_turn(w, "remote-a");
                let wf = w.client_call(
                    "workflow.start",
                    json!({
                        "workflow_id": "delivery-edges-flow",
                        "card_id": cid,
                        "entry": entry,
                        "request_key": format!("ws-edge-start-{tag}-{seed}"),
                    }),
                    Some(&pid_edges),
                )?;
                let wf_id = strip_host(wf["id"].as_str().unwrap());
                let action_id = wait_bot_turn_paused(w, "remote-a", &raw_cid)?;
                let snap = w.server("remote-a").unwrap().snapshot()?;
                let card = snap.cards.iter().find(|c| c.id == raw_cid).unwrap();
                Ok((
                    cid,
                    raw_cid,
                    wf_id,
                    action_id,
                    card.number,
                    card.worktree.clone().unwrap(),
                    card.branch.clone().unwrap(),
                ))
            };

        // g1: Dirty main checkout pauses non-destructively in `waiting_delivery` ->
        //     clean main -> `workflow.deliver` merges!
        let (cid_g1, raw_g1, wf_g1, act_g1, _num_g1, wt_g1, _br_g1) = spawn_edges_card(
            world,
            "Edge G1 Dirty Main & AutoCommit",
            "start_single",
            "g1",
        )?;
        let _ = exec.commit_in_worktree(&wt_g1, "feat: g1 committed changes")?;
        exec.set_worktree_dirty(&edges_dir, true)?;
        release_bot_turn(
            world,
            "remote-a",
            &act_g1,
            &format!("ws-edge-g1-done-{seed}"),
        )?;
        world.wait_until(8_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.id == wf_g1 && r.state == "waiting_delivery" && r.queue_pause_reason().is_some()
            }))
        })?;
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .iter()
                .find(|c| c.id == raw_g1)
                .unwrap()
                .delivery
                .is_none(),
            "Dirty main checkout must pause delivery without merging"
        );
        exec.set_worktree_dirty(&edges_dir, false)?;
        let g1_rev = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == raw_g1)
            .unwrap()
            .revision;
        let _ = world.client_call(
            "workflow.deliver",
            json!({
                "card_id": cid_g1,
                "revision": g1_rev,
                "request_key": format!("ws-edge-g1-deliver-{seed}"),
            }),
            Some(&pid_edges),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .find(|c| c.id == raw_g1)
                .is_some_and(|c| c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")))
        })?;

        // g2 + g3: Merge G2 (marked dirty before GC) and G3 (clean), jump +10d, merge recent G4,
        //          then verify `worktree.gc` removes clean old (G1, G3), preserves dirty (G2),
        //          and skips recently merged (G4)!
        let (_cid_g2, raw_g2, _wf_g2, act_g2, _num_g2, wt_g2, _br_g2) =
            spawn_edges_card(world, "Edge G2 Dirty GC Preserve", "start_single", "g2")?;
        let _ = exec.commit_in_worktree(&wt_g2, "feat: g2 dirty gc preserve")?;
        release_bot_turn(
            world,
            "remote-a",
            &act_g2,
            &format!("ws-edge-g2-done-{seed}"),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .find(|c| c.id == raw_g2)
                .is_some_and(|c| c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")))
        })?;
        let (_cid_g3, raw_g3, _wf_g3, act_g3, _num_g3, wt_g3, _br_g3) =
            spawn_edges_card(world, "Edge G3 Clean GC Remove", "start_single", "g3")?;
        let _ = exec.commit_in_worktree(&wt_g3, "feat: g3 clean gc remove")?;
        release_bot_turn(
            world,
            "remote-a",
            &act_g3,
            &format!("ws-edge-g3-done-{seed}"),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .find(|c| c.id == raw_g3)
                .is_some_and(|c| c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")))
        })?;

        exec.set_worktree_dirty(&wt_g2, true)?;
        world.servers["remote-a"]
            .clock
            .jump_ms(10 * 24 * 60 * 60 * 1_000);
        let (_cid_g4, raw_g4, _wf_g4, act_g4, _num_g4, wt_g4, _br_g4) =
            spawn_edges_card(world, "Edge G4 Recent Merged", "start_single", "g4")?;
        let _ = exec.commit_in_worktree(&wt_g4, "feat: g4 recent merged")?;
        release_bot_turn(
            world,
            "remote-a",
            &act_g4,
            &format!("ws-edge-g4-done-{seed}"),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .find(|c| c.id == raw_g4)
                .is_some_and(|c| c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")))
        })?;
        let gc_res = world.client_call(
            "worktree.gc",
            json!({ "host_id": "remote-a", "merged_before": "7d", "project_id": pid_edges }),
            Some(&pid_edges),
        )?;
        let gc_removed = gc_res["removed"]
            .as_array()
            .context("worktree.gc removed array")?;
        let gc_dirty = gc_res["dirty"]
            .as_array()
            .context("worktree.gc dirty array")?;
        let gc_skipped = gc_res["skipped"]
            .as_array()
            .context("worktree.gc skipped array")?;
        ensure!(
            gc_removed
                .iter()
                .any(|x| x["card_id"].as_str().map(strip_host) == Some(raw_g1.clone()))
                && gc_removed
                    .iter()
                    .any(|x| x["card_id"].as_str().map(strip_host) == Some(raw_g3.clone())),
            "Expected clean old merged G1 & G3 removed by worktree.gc: {gc_res}"
        );
        ensure!(
            gc_dirty.iter().any(|x| {
                x["card_id"].as_str().map(strip_host) == Some(raw_g2.clone())
                    && x["reason"].as_str() == Some("uncommitted_changes")
            }),
            "Expected dirty merged G2 preserved in dirty with uncommitted_changes: {gc_res}"
        );
        ensure!(
            gc_skipped.iter().any(|x| {
                x["card_id"].as_str().map(strip_host) == Some(raw_g4.clone())
                    && x["reason"].as_str() == Some("merged_within_retention")
            }),
            "Expected recent merged G4 skipped with merged_within_retention: {gc_res}"
        );
        ensure!(!Path::new(&wt_g1).exists() && Path::new(&wt_g2).is_dir());
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            ensure!(
                snap.cards
                    .iter()
                    .find(|c| c.id == raw_g1)
                    .unwrap()
                    .worktree
                    .is_none()
            );
            ensure!(
                snap.cards
                    .iter()
                    .find(|c| c.id == raw_g2)
                    .unwrap()
                    .worktree
                    .is_some()
            );
        }
        exec.set_worktree_dirty(&wt_g2, false)?;

        // g4: Batch `test_command` releases main checkout gate + `TargetAdvanced` retry converges cleanly!
        let (cid_g5, raw_g5, _wf_g5, act_g5, _num_g5, wt_g5, _br_g5) =
            spawn_edges_card(world, "Edge G5 Target Advanced Retry", "start_tested", "g5")?;
        let _ = exec.commit_in_worktree(&wt_g5, "feat: g5 target advanced")?;
        let srv_a = world.server("remote-a").unwrap();
        let proj_edges_obj = srv_a
            .snapshot()?
            .projects
            .into_iter()
            .find(|p| p.id == raw_pid_edges)
            .unwrap();
        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_gate_free = Arc::new(AtomicBool::new(false));
        {
            let srv_hook = srv_a.clone();
            let exec_hook = exec.clone();
            let dir_hook = edges_dir.clone();
            let proj_hook = proj_edges_obj.clone();
            let fired = hook_fired.clone();
            let gate_free = hook_gate_free.clone();
            srv_a.set_on_batch_tests_hook(Some(Arc::new(move |proj_id, _wt| {
                if proj_id == proj_hook.id && !fired.swap(true, Ordering::SeqCst) {
                    if let Ok(_guard) =
                        srv_hook.try_lock_checkout_for_sim(&proj_hook, "sim test-phase probe")
                    {
                        gate_free.store(true, Ordering::SeqCst);
                    }
                    let _ = exec_hook
                        .commit_in_worktree(&dir_hook, "concurrent main advance during tests");
                }
            })));
        }
        release_bot_turn(
            world,
            "remote-a",
            &act_g5,
            &format!("ws-edge-g5-done-{seed}"),
        )?;
        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .cards
                .iter()
                .find(|c| c.id == raw_g5)
                .is_some_and(|c| c.resolution.as_ref().map(|r| r.kind.as_str()) == Some("merged")))
        })?;
        srv_a.set_on_batch_tests_hook(None);
        ensure!(
            hook_fired.load(Ordering::SeqCst) && hook_gate_free.load(Ordering::SeqCst),
            "Main checkout gate must be released during batch test_command"
        );
        let g5_tl = world.client_call(
            "timeline.list",
            json!({ "card_id": cid_g5, "tail": true, "limit": 50, "view": "full" }),
            Some(&pid_edges),
        )?;
        ensure!(
            g5_tl["events"]
                .as_array()
                .is_some_and(|evs| evs.iter().any(|e| e["kind"] == "review.merge_retry")),
            "Expected review.merge_retry timeline event after TargetAdvanced: {g5_tl}"
        );

        // g6: Per-card GitHub PR delivery lock isolation (`github.pr.publish`/`merge` never blocked by
        //     main checkout lock, while per-card lock blocks only same card and leaves other cards free)!
        let iso_repo = "acme/canban-sim";
        world.github.add_repo(iso_repo, 9911, "main");
        world
            .github
            .set_collaborators(iso_repo, vec!["alice".into()]);
        let iso_dir = world.project_dir(&format!("ws-iso-pr-{seed}"))?;
        exec.register_git_repo(&iso_dir, SimGitRepo::default());
        let proj_iso = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("ISO PR {seed}"),
                "directory": iso_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_iso = proj_iso["id"].as_str().unwrap().to_owned();
        let raw_pid_iso = strip_host(&pid_iso);
        let _ = world.client_call(
            "project.github",
            json!({
                "project_id": pid_iso,
                "repository": iso_repo,
                "intake": "off",
                "delivery_mode": "github_pr",
            }),
            Some(&pid_iso),
        )?;
        let stage_iso_card =
            |w: &mut crate::world::SimWorld, title: &str| -> Result<(String, String, String)> {
                let c = w.client_call(
                    "card.create",
                    json!({ "project_id": pid_iso, "title": title }),
                    Some(&pid_iso),
                )?;
                let cid = c["id"].as_str().unwrap().to_owned();
                let raw_cid = strip_host(&cid);
                let sh = w.client_call(
                    "terminal.create",
                    json!({ "host_id": "remote-a", "project_id": pid_iso, "card_id": cid }),
                    Some(&pid_iso),
                )?;
                let _ = w.client_call(
                    "terminal.close",
                    json!({ "host_id": "remote-a", "terminal_id": sh["id"] }),
                    Some(&pid_iso),
                )?;
                let card = w
                    .server("remote-a")
                    .unwrap()
                    .snapshot()?
                    .cards
                    .into_iter()
                    .find(|x| x.id == raw_cid)
                    .unwrap();
                let wt = card.worktree.unwrap();
                let br = card.branch.unwrap();
                let sha = exec.commit_in_worktree(&wt, &format!("feat: {title}"))?;
                w.github.set_branch_head(iso_repo, &br, &sha);
                Ok((cid, raw_cid, sha))
            };
        let (cid_iso1, raw_iso1, sha_iso1) = stage_iso_card(world, "ISO PR Card 1")?;
        let (cid_iso2, raw_iso2, _sha_iso2) = stage_iso_card(world, "ISO PR Card 2")?;
        let proj_iso_obj = srv_a
            .snapshot()?
            .projects
            .into_iter()
            .find(|p| p.id == raw_pid_iso)
            .unwrap();
        // Holding main checkout lock MUST NOT block `github.pr.publish` on Card 1!
        let prev1 = world.client_call(
            "review.preview",
            json!({ "card_id": cid_iso1 }),
            Some(&pid_iso),
        )?;
        let rev1 = srv_a
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == raw_iso1)
            .unwrap()
            .revision;
        {
            let _main_lock = srv_a
                .try_lock_checkout_for_sim(&proj_iso_obj, "sim main checkout holder")
                .expect("acquire main checkout lock");
            let pub1 = world.client_call(
                "github.pr.publish",
                json!({
                    "card_id": cid_iso1,
                    "revision": rev1,
                    "token": prev1["token"],
                    "request_key": format!("iso-pub-1-{seed}"),
                }),
                Some(&pid_iso),
            )?;
            ensure!(pub1["number"].as_u64().unwrap_or(0) >= 1);
        }
        // Holding per-card delivery lock on Card 1 blocks concurrent Card 1 PR action, while Card 2 proceeds!
        let prev2 = world.client_call(
            "review.preview",
            json!({ "card_id": cid_iso2 }),
            Some(&pid_iso),
        )?;
        let rev1_m = srv_a
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == raw_iso1)
            .unwrap()
            .revision;
        let rev2 = srv_a
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == raw_iso2)
            .unwrap()
            .revision;
        {
            let _card1_lock =
                srv_a.try_lock_card_delivery_for_sim(&raw_iso1, "sim card1 delivery")?;
            let blocked_err = world
                .client_call(
                    "github.pr.merge",
                    json!({
                        "card_id": cid_iso1,
                        "revision": rev1_m,
                        "head": sha_iso1,
                        "request_key": format!("iso-merge-blocked-{seed}"),
                    }),
                    Some(&pid_iso),
                )
                .expect_err("Per-card delivery lock must reject concurrent action on same card");
            ensure!(
                format!("{blocked_err:#}")
                    .contains("Another delivery for this Card is in progress"),
                "Unexpected per-card lock error: {blocked_err:#}"
            );
            let pub2 = world.client_call(
                "github.pr.publish",
                json!({
                    "card_id": cid_iso2,
                    "revision": rev2,
                    "token": prev2["token"],
                    "request_key": format!("iso-pub-2-{seed}"),
                }),
                Some(&pid_iso),
            )?;
            ensure!(pub2["number"].as_u64().unwrap_or(0) >= 1);
        }
        // Dropping Card 1's delivery lock allows `github.pr.merge` to succeed immediately!
        let merged_iso1 = world.client_call(
            "github.pr.merge",
            json!({
                "card_id": cid_iso1,
                "revision": rev1_m,
                "head": sha_iso1,
                "request_key": format!("iso-merge-ok-{seed}"),
            }),
            Some(&pid_iso),
        )?;
        ensure!(
            merged_iso1["pull_request"]["merged"] == true
                || srv_a
                    .snapshot()?
                    .cards
                    .iter()
                    .find(|c| c.id == raw_iso1)
                    .is_some_and(|c| c.resolved() && c.delivery.is_some()),
            "Expected Card 1 PR merge to complete after releasing per-card lock: {merged_iso1}"
        );
        world.hit("delivery.manual_deliver_gc_and_target_advanced");

        // Final bounce across BOTH hosts + full quiescent invariants + ZERO blocked OS commands!
        world.bounce_server("remote-a")?;
        world.bounce_server("remote-b")?;
        world.heal_and_quiesce(20_000)?;
        oracle.check_quiescent_invariants(world)?;

        for host in ["local-server", "remote-a", "remote-b"] {
            if let Some(runner) = world.exec_runner(host) {
                ensure!(
                    runner.blocked_commands().is_empty(),
                    "workspaces_delivery leaked unexpected OS commands on {host}: {:?}",
                    runner.blocked_commands()
                );
            }
        }
        Ok(finalize_digest(world))
    })
}

fn verify_workspace_files(world: &mut crate::world::SimWorld) -> Result<()> {
    let local = std::path::PathBuf::from(world.project_dir("file-local")?);
    let remote = std::path::PathBuf::from(world.project_dir("file-remote")?);
    for (root, text) in [(&local, "local\n"), (&remote, "remote\n")] {
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::write(root.join("src/main.rs"), text)?;
        std::fs::create_dir_all(root.join("crates/app"))?;
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
        std::fs::write(root.join("crates/app/Cargo.toml"), "[package]\n")?;
    }
    let found = world.client_call(
        "workspace.file.search",
        json!({"host_id":"remote-a","directory":remote,"query":"main.rs"}),
        None,
    )?;
    ensure!(
        found.as_array().is_some_and(|files| files.len() == 1)
            && found[0]["label"] == "src/main.rs",
        "The remote file search must return the selected worktree's matching source"
    );
    let manifests = world.client_call(
        "workspace.file.search",
        json!({"host_id":"remote-a","directory":remote,"query":"Cargo.toml"}),
        None,
    )?;
    ensure!(
        manifests.as_array().is_some_and(|files| files.len() == 2)
            && manifests[0]["label"] == "Cargo.toml"
            && manifests[1]["label"] == "crates/app/Cargo.toml",
        "Exact root filename match must not hide nested files with the same name"
    );
    let file = world.client_call(
        "workspace.file.read",
        json!({"host_id":"remote-a","directory":remote,"path":"src/main.rs"}),
        None,
    )?;
    ensure!(
        file["text"] == "remote\n",
        "Picked the wrong machine's file"
    );
    ensure!(
        world.client_call(
            "workspace.file.read",
            json!({"host_id":"local","directory":local,"path":"src/main.rs"}),
            None,
        )?["text"]
            == "local\n",
        "Local and remote worktree contents must remain distinct"
    );
    let mut terminal = canban_terminal::model::Model::new(80, 24);
    terminal.write(b" --> src/main.rs:42:3\r\n");
    ensure!(
        terminal
            .link_at(10, 0)
            .is_some_and(|link| link.uri == "canban-path:src/main.rs:42:3"),
        "The real terminal must resolve compiler links with line and column intact"
    );
    let snapshot = world.client_merged_snapshot()?;
    std::fs::write(remote.join("reading.txt"), super::file_editor_ui::fixture())?;
    let reading = world.client_call(
        "workspace.file.read",
        json!({"host_id":"remote-a","directory":remote,"path":"reading.txt"}),
        None,
    )?;
    super::file_editor_ui::verify(world.now_ms(), world.trace.seed(), &snapshot, reading)?;
    world.hit("workspaces.editor_survives_sync");
    world.hit("workspaces.files_host_routed");

    verify_workspace_file_writes(world, &local, &remote, &file)?;
    verify_workspace_file_download(world, &local, &remote)?;
    super::file_editor_ui::verify_workspace_file_list(world, &local, &remote)?;
    Ok(())
}

#[inline(never)]
fn verify_workspace_file_writes(
    world: &mut crate::world::SimWorld,
    local: &std::path::Path,
    remote: &std::path::Path,
    file: &serde_json::Value,
) -> Result<()> {
    let params = json!({
        "host_id": "remote-a", "path": file["path"], "revision": file["revision"], "text": "edited\n"
    });
    let failpoint = "workspace.files.before_replace";
    world.failpoints("remote-a").arm(
        failpoint,
        canban_types::FailpointAction::FailOnce("publication interrupted".into()),
    );
    ensure!(
        world
            .client_call("workspace.file.save", params.clone(), None)
            .is_err(),
        "Expected the staged file publication to fail"
    );
    ensure!(
        std::fs::read_to_string(remote.join("src/main.rs"))? == "remote\n"
            && std::fs::read_dir(remote.join("src"))?.count() == 1,
        "Failed publication must leave the original intact and remove the staging file"
    );
    let saved = world.client_call("workspace.file.save", params.clone(), None)?;
    ensure!(
        saved["state"] == "saved",
        "Retry did not publish the staged file"
    );
    ensure!(
        world.client_call("workspace.file.save", params, None)? == saved,
        "Replaying a committed file save must return the same receipt"
    );
    world.hit("workspaces.files_atomic_retry");

    std::fs::write(remote.join("src/main.rs"), "agent changed this\n")?;
    let changed = world.client_call(
        "workspace.file.save",
        json!({"host_id":"remote-a","path":file["path"],"revision":saved["revision"],"text":"new draft"}),
        None,
    )?;
    ensure!(
        changed["state"] == "changed"
            && changed["file"]["text"] == "agent changed this\n"
            && std::fs::read_to_string(local.join("src/main.rs"))? == "local\n",
        "A stale editor revision must return the remote disk version and preserve both hosts"
    );
    let overwritten = world.client_call(
        "workspace.file.save",
        json!({
            "host_id": "remote-a",
            "path": file["path"],
            "revision": changed["file"]["revision"],
            "text": "new draft",
        }),
        None,
    )?;
    ensure!(
        overwritten["state"] == "saved"
            && std::fs::read_to_string(remote.join("src/main.rs"))? == "new draft",
        "Saving with the returned disk revision must allow explicit conflict overwrite"
    );
    world.hit("workspaces.files_conflict_keeps_disk");

    let save_as_target = remote.join("src/copied.rs");
    let save_as_params = json!({
        "host_id": "remote-a",
        "directory": remote,
        "path": "src/copied.rs",
        "text": "copied v1\n",
        "overwrite": false,
    });
    world.failpoints("remote-a").arm(
        failpoint,
        canban_types::FailpointAction::FailOnce("save_as interrupted".into()),
    );
    ensure!(
        world
            .client_call("workspace.file.save_as", save_as_params.clone(), None)
            .is_err(),
        "Expected staged Save As publication to fail"
    );
    ensure!(
        !save_as_target.exists() && std::fs::read_dir(remote.join("src"))?.count() == 1,
        "Failed Save As must not create the target or leave staging files"
    );
    let created = world.client_call("workspace.file.save_as", save_as_params, None)?;
    ensure!(
        created["state"] == "saved"
            && created["file"]["text"] == "copied v1\n"
            && std::fs::read_to_string(&save_as_target)? == "copied v1\n"
            && !local.join("src/copied.rs").exists(),
        "Save As must create the file on the selected host without touching local"
    );
    let exists = world.client_call(
        "workspace.file.save_as",
        json!({
            "host_id": "remote-a",
            "directory": remote,
            "path": "src/copied.rs",
            "text": "copied v2\n",
            "overwrite": false,
        }),
        None,
    )?;
    ensure!(
        exists["state"] == "exists" && std::fs::read_to_string(&save_as_target)? == "copied v1\n",
        "Save As without overwrite must report exists and preserve the disk file"
    );
    let replaced = world.client_call(
        "workspace.file.save_as",
        json!({
            "host_id": "remote-a",
            "directory": remote,
            "path": "src/copied.rs",
            "text": "copied v2\n",
            "overwrite": true,
        }),
        None,
    )?;
    ensure!(
        replaced["state"] == "saved" && std::fs::read_to_string(&save_as_target)? == "copied v2\n",
        "Save As with overwrite must replace the target atomically"
    );
    ensure!(
        world
            .client_call(
                "workspace.file.save_as",
                json!({
                    "host_id": "remote-a",
                    "directory": remote,
                    "path": "missing/sub/file.rs",
                    "text": "nope\n",
                    "overwrite": true,
                }),
                None,
            )
            .is_err()
            && !remote.join("missing").exists(),
        "Save As must fail when parent directory does not exist without creating directories"
    );
    ensure!(
        world
            .client_call(
                "workspace.file.save_as",
                json!({
                    "host_id": "remote-a",
                    "directory": remote,
                    "path": "src/bin.rs",
                    "text": "a\0b",
                    "overwrite": true,
                }),
                None,
            )
            .is_err()
            && world
                .client_call(
                    "workspace.file.save_as",
                    json!({
                        "host_id": "remote-a",
                        "directory": remote,
                        "path": "src/huge.rs",
                        "text": "x".repeat(1024 * 1024 + 1),
                        "overwrite": true,
                    }),
                    None,
                )
                .is_err()
            && world
                .client_call(
                    "workspace.file.save_as",
                    json!({
                        "host_id": "remote-a",
                        "directory": remote,
                        "path": "src",
                        "text": "dir",
                        "overwrite": true,
                    }),
                    None,
                )
                .is_err(),
        "Save As must reject binary data, >1 MiB payloads, and directory targets"
    );
    world.hit("workspaces.files_save_as");
    Ok(())
}

#[inline(never)]
fn verify_workspace_file_download(
    world: &mut crate::world::SimWorld,
    local: &std::path::Path,
    remote: &std::path::Path,
) -> Result<()> {
    // Verify stateless chunked binary download (`workspace.file.read_chunk`), policy,
    // failpoints, temp-file hygiene, host isolation, and real atomic local staging.
    let policy = canban_types::RpcPolicy::for_method("workspace.file.read_chunk");
    ensure!(
        policy.read_only && !policy.local_only && !policy.cacheable_read && policy.is_web_allowed(),
        "unexpected RpcPolicy for workspace.file.read_chunk: {policy:?}"
    );
    let read_policy = canban_types::RpcPolicy::for_method("workspace.file.read");
    ensure!(
        read_policy.read_only && !read_policy.local_only && read_policy.is_web_allowed(),
        "unexpected RpcPolicy for workspace.file.read: {read_policy:?}"
    );
    ensure!(
        !canban_types::RpcPolicy::for_method("workspace.file.save").is_web_allowed(),
        "workspace.file.save must remain blocked over WebUI"
    );
    let remote_bin_path = remote.join("src/payload.bin");
    let local_bin_path = local.join("src/payload.bin");
    let mut remote_bin = Vec::with_capacity(40 * 1024);
    for i in 0..(40 * 1024usize) {
        remote_bin.push(match i % 4 {
            0 => 0x00,
            1 => 0xFF,
            2 => 0xFE,
            _ => (i % 251) as u8,
        });
    }
    let local_bin = vec![0x80u8, 0x00, 0x7F, 0xFF, 0x01];
    std::fs::write(&remote_bin_path, &remote_bin)?;
    std::fs::write(&local_bin_path, &local_bin)?;
    std::fs::write(remote.join("src/empty.bin"), [])?;
    std::fs::write(remote.join(".canban-download-hidden-temp"), "temp")?;

    let hidden_search = world.client_call(
        "workspace.file.search",
        json!({"host_id": "remote-a", "directory": remote, "query": "canban-download"}),
        None,
    )?;
    ensure!(
        hidden_search.as_array().is_some_and(Vec::is_empty),
        "workspace.file.search must skip .canban-download-* temp files"
    );

    let mut reassembled = Vec::new();
    let mut offset = 0u64;
    let mut expected_version: Option<String> = None;
    let mut chunk_count = 0usize;
    let mut armed_chunk_fault = false;
    loop {
        if chunk_count == 1 && !armed_chunk_fault {
            armed_chunk_fault = true;
            world.failpoints("remote-a").arm(
                "workspace.files.read_chunk",
                canban_types::FailpointAction::FailOnce("read_chunk interrupted".into()),
            );
            ensure!(
                world
                    .client_call(
                        "workspace.file.read_chunk",
                        json!({
                            "host_id": "remote-a",
                            "directory": remote,
                            "path": "src/payload.bin",
                            "offset": offset,
                            "max_bytes": 16384,
                        }),
                        None,
                    )
                    .is_err(),
                "Expected workspace.files.read_chunk failpoint to fail"
            );
        }
        let chunk: canban_types::WorkspaceFileChunk = serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/payload.bin",
                "offset": offset,
                "max_bytes": 16384,
            }),
            None,
        )?)?;
        ensure!(
            chunk.offset == offset && chunk.total_size == remote_bin.len() as u64,
            "unexpected chunk header: {chunk:?}"
        );
        match &expected_version {
            None => expected_version = Some(chunk.version.clone()),
            Some(v) => ensure!(v == &chunk.version, "version changed unexpectedly"),
        }
        reassembled.extend(super::file_editor_ui::b64_decode(&chunk.data_base64)?);
        offset = chunk.next_offset;
        chunk_count += 1;
        if chunk.eof {
            break;
        }
    }
    ensure!(
        chunk_count == 3 && reassembled == remote_bin,
        "multi-chunk binary download mismatch: chunks={chunk_count}, len={}",
        reassembled.len()
    );

    // Adversarial SimNet sub-case (a): partition `ui-client <-> remote-a` between chunk 0
    // and chunk 1, assert mid-download failure, then heal + reconnect + retry to byte-exact completion.
    let part_chunk0: canban_types::WorkspaceFileChunk =
        serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/payload.bin",
                "offset": 0,
                "max_bytes": 16384,
            }),
            None,
        )?)?;
    ensure!(
        part_chunk0.offset == 0 && !part_chunk0.eof && part_chunk0.next_offset == 16384,
        "unexpected pre-partition chunk 0 header: {part_chunk0:?}"
    );
    world.partition("ui-client", "remote-a");
    world.advance(Duration::from_millis(100))?;
    ensure!(
        world
            .client_call(
                "workspace.file.read_chunk",
                json!({
                    "host_id": "remote-a",
                    "directory": remote,
                    "path": "src/payload.bin",
                    "offset": part_chunk0.next_offset,
                    "max_bytes": 16384,
                }),
                None,
            )
            .is_err(),
        "mid-download chunk 1 must fail while ui-client <-> remote-a is partitioned"
    );
    world.repair("ui-client", "remote-a");
    world.heal_and_quiesce(20_000)?;
    world.wait_until(15_000, |w| {
        Ok(w.client_host_summaries()
            .iter()
            .any(|s| s.id == "remote-a" && s.is_connected()))
    })?;
    let mut retry_reassembled = Vec::new();
    let mut retry_offset = 0u64;
    loop {
        let chunk: canban_types::WorkspaceFileChunk = serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/payload.bin",
                "offset": retry_offset,
                "max_bytes": 16384,
            }),
            None,
        )?)?;
        retry_reassembled.extend(super::file_editor_ui::b64_decode(&chunk.data_base64)?);
        retry_offset = chunk.next_offset;
        if chunk.eof {
            break;
        }
    }
    ensure!(
        retry_reassembled == remote_bin,
        "post-partition retry download mismatch: len={}",
        retry_reassembled.len()
    );

    // Adversarial SimNet sub-case (b): truncate `src/payload.bin` below `offset` between chunk 0
    // and chunk 1, asserting explicit server error.
    let trunc_chunk0: canban_types::WorkspaceFileChunk =
        serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/payload.bin",
                "offset": 0,
                "max_bytes": 16384,
            }),
            None,
        )?)?;
    ensure!(
        trunc_chunk0.next_offset == 16384 && !trunc_chunk0.eof,
        "unexpected pre-truncation chunk 0 header: {trunc_chunk0:?}"
    );
    std::fs::write(&remote_bin_path, &remote_bin[..128])?;
    let trunc_err = world
        .client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/payload.bin",
                "offset": trunc_chunk0.next_offset,
                "max_bytes": 16384,
            }),
            None,
        )
        .err()
        .context("mid-download truncation below offset must fail explicitly")?;
    let trunc_msg = format!("{trunc_err:#}");
    ensure!(
        trunc_msg.contains("Read offset exceeds file size")
            || trunc_msg.contains("File changed during download"),
        "unexpected mid-download truncation error: {trunc_msg}"
    );
    // Restore original payload before subsequent checks.
    std::fs::write(&remote_bin_path, &remote_bin)?;

    let local_chunk: canban_types::WorkspaceFileChunk =
        serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "local",
                "directory": local,
                "path": "src/payload.bin",
                "offset": 0,
                "max_bytes": 1024,
            }),
            None,
        )?)?;
    ensure!(
        local_chunk.eof
            && super::file_editor_ui::b64_decode(&local_chunk.data_base64)? == local_bin,
        "local and remote binary read_chunk results must stay isolated"
    );

    let empty_chunk: canban_types::WorkspaceFileChunk =
        serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/empty.bin",
                "offset": 0,
                "max_bytes": 1024,
            }),
            None,
        )?)?;
    ensure!(
        empty_chunk.total_size == 0
            && empty_chunk.next_offset == 0
            && empty_chunk.data_base64.is_empty()
            && empty_chunk.eof,
        "0-byte file chunk must return eof with empty data"
    );

    let mut mutated_bin = remote_bin.clone();
    mutated_bin.extend_from_slice(b"tail");
    std::fs::write(&remote_bin_path, &mutated_bin)?;
    let mutated_chunk: canban_types::WorkspaceFileChunk =
        serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/payload.bin",
                "offset": 16384,
                "max_bytes": 16384,
            }),
            None,
        )?)?;
    ensure!(
        mutated_chunk.total_size == mutated_bin.len() as u64
            && Some(&mutated_chunk.version) != expected_version.as_ref(),
        "mid-download file mutation must surface a changed total_size/version"
    );
    ensure!(
        world
            .client_call(
                "workspace.file.read_chunk",
                json!({
                    "host_id": "remote-a",
                    "directory": remote,
                    "path": "src/payload.bin",
                    "offset": mutated_bin.len() as u64 + 1,
                    "max_bytes": 1024,
                }),
                None,
            )
            .is_err()
            && world
                .client_call(
                    "workspace.file.read_chunk",
                    json!({
                        "host_id": "remote-a",
                        "directory": remote,
                        "path": "src",
                        "offset": 0,
                        "max_bytes": 1024,
                    }),
                    None,
                )
                .is_err()
            && world
                .client_call(
                    "workspace.file.read_chunk",
                    json!({
                        "host_id": "remote-a",
                        "directory": remote,
                        "path": "src/missing.bin",
                        "offset": 0,
                        "max_bytes": 1024,
                    }),
                    None,
                )
                .is_err()
            && world
                .client_call(
                    "workspace.file.read_chunk",
                    json!({
                        "host_id": "remote-a",
                        "directory": remote,
                        "path": "src/empty.bin",
                        "offset": 0,
                        "max_bytes": 0,
                    }),
                    None,
                )
                .is_err(),
        "read_chunk must reject out-of-range offset, directory, missing file, and max_bytes=0"
    );

    // Read <-> ReadChunk parity & authenticated-user product contract:
    // `workspace.file.read` and `workspace.file.read_chunk` are authenticated user-only RPCs
    // (never exposed to MCP/agents), so any regular file the host user can read via `read`
    // must also be downloadable via `read_chunk`:
    // (a) Relative `../` sibling paths (e.g. monorepo/Markdown/Terminal relative links) ->
    //     allowed consistently by BOTH `workspace.file.read` and `workspace.file.read_chunk`.
    // (b) Absolute paths outside workspace root (Terminal/Chat links, worktrees, or General
    //     conversations with empty `directory`) -> allowed by BOTH `read` and `read_chunk`.
    // (c) Symlinks inside workspace pointing to readable files (e.g., `target -> ~/.cache/...`) ->
    //     allowed consistently by BOTH `read` and `read_chunk`.
    // (d) Relative path without an absolute `directory` -> rejected consistently by BOTH.
    // (e) Invalid `offset` (`-1` and `"bad"`) -> rejected with "Invalid read offset".
    let outside_dir = tempfile::tempdir()?;
    let outside_text_file = outside_dir.path().join("terminal-opened.txt");
    std::fs::write(
        &outside_text_file,
        b"opened from terminal outside workspace\n",
    )?;
    let outside_bin_file = outside_dir.path().join("terminal-artifact.bin");
    let outside_bin_bytes = b"\x00\x89PNG\r\noutside-binary-payload";
    std::fs::write(&outside_bin_file, outside_bin_bytes)?;
    let sibling_file = remote
        .parent()
        .context("remote workspace directory missing parent")?
        .join("sibling-relative.txt");
    std::fs::write(&sibling_file, b"sibling-relative-content\n")?;

    let sibling_read = world.client_call(
        "workspace.file.read",
        json!({
            "host_id": "remote-a",
            "directory": remote,
            "path": "../sibling-relative.txt",
        }),
        None,
    )?;
    let sibling_chunk: canban_types::WorkspaceFileChunk =
        serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "../sibling-relative.txt",
                "offset": 0,
                "max_bytes": 1024,
            }),
            None,
        )?)?;
    let _ = std::fs::remove_file(&sibling_file);
    ensure!(
        sibling_read["text"].as_str() == Some("sibling-relative-content\n")
            && super::file_editor_ui::b64_decode(&sibling_chunk.data_base64)?
                == b"sibling-relative-content\n"
            && sibling_chunk.eof,
        "read and read_chunk must both allow authenticated user relative ../ sibling files"
    );

    // Relative path without an absolute directory must be rejected consistently.
    ensure!(
        world
            .client_call(
                "workspace.file.read",
                json!({
                    "host_id": "remote-a",
                    "directory": "",
                    "path": "src/payload.bin",
                }),
                None,
            )
            .is_err()
            && world
                .client_call(
                    "workspace.file.read_chunk",
                    json!({
                        "host_id": "remote-a",
                        "directory": "",
                        "path": "src/payload.bin",
                        "offset": 0,
                        "max_bytes": 1024,
                    }),
                    None,
                )
                .is_err(),
        "relative paths without an absolute directory must be rejected by both read and read_chunk"
    );

    // Absolute file outside workspace root (Terminal / Chat link) with workspace `directory`:
    // both `workspace.file.read` and `workspace.file.read_chunk` must succeed.
    let outside_read = world.client_call(
        "workspace.file.read",
        json!({
            "host_id": "remote-a",
            "directory": remote,
            "path": outside_text_file,
        }),
        None,
    )?;
    ensure!(
        outside_read["text"].as_str() == Some("opened from terminal outside workspace\n"),
        "workspace.file.read must open absolute terminal file outside workspace root: {outside_read:?}"
    );
    let outside_text_chunk: canban_types::WorkspaceFileChunk =
        serde_json::from_value(world.client_call(
            "workspace.file.read_chunk",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": outside_text_file,
                "offset": 0,
                "max_bytes": 1024,
            }),
            None,
        )?)?;
    ensure!(
        super::file_editor_ui::b64_decode(&outside_text_chunk.data_base64)?
            == b"opened from terminal outside workspace\n"
            && outside_text_chunk.eof,
        "read_chunk must download absolute file readable by workspace.file.read: {outside_text_chunk:?}"
    );

    // Absolute binary file outside workspace root (with project `directory` AND with empty `directory`).
    for dir_val in [json!(remote), json!(""), serde_json::Value::Null] {
        let bin_chunk: canban_types::WorkspaceFileChunk =
            serde_json::from_value(world.client_call(
                "workspace.file.read_chunk",
                json!({
                    "host_id": "remote-a",
                    "directory": dir_val,
                    "path": outside_bin_file,
                    "offset": 0,
                    "max_bytes": 1024,
                }),
                None,
            )?)?;
        ensure!(
            super::file_editor_ui::b64_decode(&bin_chunk.data_base64)? == outside_bin_bytes
                && bin_chunk.eof,
            "read_chunk must download absolute binary file outside workspace root: {bin_chunk:?}"
        );
    }

    #[cfg(unix)]
    {
        let linked_text = remote.join("src/linked-terminal.txt");
        let _ = std::fs::remove_file(&linked_text);
        std::os::unix::fs::symlink(&outside_text_file, &linked_text)?;
        let sym_read = world.client_call(
            "workspace.file.read",
            json!({
                "host_id": "remote-a",
                "directory": remote,
                "path": "src/linked-terminal.txt",
            }),
            None,
        )?;
        let sym_chunk: canban_types::WorkspaceFileChunk =
            serde_json::from_value(world.client_call(
                "workspace.file.read_chunk",
                json!({
                    "host_id": "remote-a",
                    "directory": remote,
                    "path": "src/linked-terminal.txt",
                    "offset": 0,
                    "max_bytes": 1024,
                }),
                None,
            )?)?;
        let _ = std::fs::remove_file(&linked_text);
        ensure!(
            sym_read["text"].as_str() == Some("opened from terminal outside workspace\n")
                && super::file_editor_ui::b64_decode(&sym_chunk.data_base64)?
                    == b"opened from terminal outside workspace\n",
            "read and read_chunk must both succeed on readable workspace symlinks"
        );
    }

    for bad_offset in [json!(-1), json!("bad")] {
        let offset_err = world
            .client_call(
                "workspace.file.read_chunk",
                json!({
                    "host_id": "remote-a",
                    "directory": remote,
                    "path": "src/payload.bin",
                    "offset": bad_offset,
                    "max_bytes": 1024,
                }),
                None,
            )
            .err()
            .with_context(|| format!("read_chunk must reject invalid offset {bad_offset}"))?;
        let offset_msg = format!("{offset_err:#}");
        ensure!(
            offset_msg.contains("Invalid read offset"),
            "expected invalid offset error to contain 'Invalid read offset', got: {offset_msg}"
        );
    }

    // Real atomic local staging & copy verification inside an isolated temp dir.
    let stage_dir = tempfile::tempdir()?;
    let dst = stage_dir.path().join("downloaded.bin");
    let mut staged = canban_ui::files::StagedLocalFile::open(&dst, "t1")?;
    staged.write_all(&local_bin)?;
    staged.commit()?;
    ensure!(
        std::fs::read(&dst)? == local_bin,
        "StagedLocalFile::commit must atomically publish bytes"
    );
    let mut aborted = canban_ui::files::StagedLocalFile::open(&dst, "t2")?;
    aborted.write_all(b"partial")?;
    aborted.abort()?;
    ensure!(
        std::fs::read(&dst)? == local_bin && std::fs::read_dir(stage_dir.path())?.count() == 1,
        "aborted staged download must preserve target and remove temp file"
    );
    {
        let mut dropped = canban_ui::files::StagedLocalFile::open(&dst, "t3")?;
        dropped.write_all(b"dropped")?;
    }
    ensure!(
        std::fs::read(&dst)? == local_bin && std::fs::read_dir(stage_dir.path())?.count() == 1,
        "dropped staged download must preserve target and remove temp file"
    );
    let copied = stage_dir.path().join("copied.bin");
    canban_ui::files::copy_local_atomic(&remote_bin_path, &copied, "c1")?;
    ensure!(
        std::fs::read(&copied)? == mutated_bin,
        "copy_local_atomic must copy binary bytes intact"
    );
    canban_ui::files::copy_local_atomic(&copied, &copied, "c2")?;
    ensure!(
        std::fs::read(&copied)? == mutated_bin,
        "copy_local_atomic self-copy must not truncate source"
    );
    ensure!(
        canban_ui::files::copy_local_atomic(&remote_bin_path, stage_dir.path(), "c3").is_err(),
        "copy_local_atomic must reject directory targets"
    );

    world.hit("workspaces.files_download");
    Ok(())
}
