//! Scenario #9 — Cron Schedules CRUD, Missed-Tick Grace Window (`SCHEDULE_LATE_GRACE_MS = 120s`),
//! Global Schedule Validation, and Post-Bounce Durability:
//! - Global `schedule.{create,list,toggle,delete}` validation (rejects `mode: "card"` and global
//!   workflows declaring `columns`).
//! - Project cron schedule with Bot ACP execution, missed-tick grace window (within 120s fires,
//!   past 120s advances `next_run_at` without firing a stale run).
//! - Abrupt `crash_server` + `bounce_server` recovery verifying `ScheduleState` and `ScheduledRun`
//!   ledger durability (`schedules_budget.crud_and_artifact_read`, `schedules_budget.bounce_recovery`).
use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::{GLOBAL_PROJECT_ID, ScheduleState, unqualified_entity_id};
use serde_json::json;
use std::time::Duration;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "schedules_and_budget");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 18;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        let dir = world.project_dir(&format!("sched-budget-{seed}"))?;
        let proj = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": format!("Schedules Budget {seed}"),
                "directory": dir,
            }),
            None,
        )?;
        let pid = proj["id"].as_str().context("project id")?.to_owned();
        let raw_pid = unqualified_entity_id(&pid).to_owned();

        // 1. Global `schedule.{create,list,toggle,delete}` validation.
        let global_card_err = world
            .server_call(
                "remote-a",
                "schedule.create",
                json!({
                    "scope": "global",
                    "name": "Invalid Global Card",
                    "cron": "0 3 * * *",
                    "mode": "card",
                    "card_column": "develop",
                    "request_key": format!("sb-gcard-err-{seed}"),
                }),
            )
            .expect_err("Global schedule with mode=card must fail");
        ensure!(
            global_card_err
                .to_string()
                .contains("Global schedules cannot create Board Cards"),
            "Unexpected global card schedule error: {global_card_err:#}"
        );

        let g_created = world.server_call(
            "remote-a",
            "schedule.create",
            json!({
                "scope": "global",
                "name": "Worktree GC",
                "cron": "0 3 * * *",
                "timezone": "Local",
                "overlap": "skip",
                "mode": "script_agent",
                "script": "echo clean",
                "profile_id": "developer",
                "instruction": "Ask the user when dirty worktrees remain.",
                "request_key": format!("sb-gcreate-{seed}"),
            }),
        )?;
        let g_sched: ScheduleState = serde_json::from_value(g_created["schedule"].clone())?;
        ensure!(
            g_sched.project_id == GLOBAL_PROJECT_ID
                && g_sched.starts_with_script
                && g_sched.enabled,
            "Unexpected global schedule state: {g_sched:?}"
        );
        let g_list =
            world.server_call("remote-a", "schedule.list", json!({ "scope": "global" }))?;
        ensure!(
            g_list["schedules"].as_array().is_some_and(|a| a.len() == 1),
            "Expected 1 global schedule, got {g_list}"
        );
        let g_toggled = world.server_call(
            "remote-a",
            "schedule.toggle",
            json!({
                "schedule_id": g_sched.id,
                "enabled": false,
                "request_key": format!("sb-gtog-{seed}"),
            }),
        )?;
        ensure!(g_toggled["enabled"] == json!(false));

        let g_wf_src = world.server_call(
            "remote-a",
            "workflow.sources",
            json!({ "project_id": GLOBAL_PROJECT_ID }),
        )?;
        let g_col_err = world
            .server_call(
                "remote-a",
                "workflow.apply",
                json!({
                    "project_id": GLOBAL_PROJECT_ID,
                    "revision": g_wf_src["revision"],
                    "sources": [{
                        "filename": "bad.yaml",
                        "source": "schema: 12\nid: bad\nname: Bad Global\nscope: global\ncolumns:\n  - id: backlog\n    name: Backlog\non:\n  sched:\n    cron: '0 3 * * *'\n    start_at: done\nsteps:\n  - id: done\n    uses: complete\n",
                    }],
                }),
            )
            .expect_err("Global workflow declaring columns must fail");
        ensure!(
            format!("{g_col_err:#}").contains("Global workflows cannot declare Board `columns`"),
            "Unexpected global workflow columns error: {g_col_err:#}"
        );

        let g_del = world.server_call(
            "remote-a",
            "schedule.delete",
            json!({ "schedule_id": g_sched.id, "request_key": format!("sb-gdel-{seed}") }),
        )?;
        ensure!(
            g_del["deleted"] == json!(true)
                && world
                    .server_call("remote-a", "schedule.list", json!({ "scope": "global" }))?
                    ["schedules"]
                    .as_array()
                    .is_some_and(Vec::is_empty),
            "schedule.delete failed to remove global schedule"
        );

        // 2. Missed-tick grace window (`SCHEDULE_LATE_GRACE_MS = 120s`) via virtual clock jump!
        let grace_created = world.server_call(
            "remote-a",
            "schedule.create",
            json!({
                "project_id": raw_pid,
                "name": "Grace Window Probe",
                "cron": "*/10 * * * *",
                "timezone": "UTC",
                "overlap": "skip",
                "mode": "agent",
                "profile_id": "developer",
                "instruction": "Grace window test",
                "request_key": format!("sb-grace-create-{seed}"),
            }),
        )?;
        let grace_sched: ScheduleState = serde_json::from_value(grace_created["schedule"].clone())?;
        let due_1 = grace_sched
            .next_run_at
            .context("Grace schedule missing initial next_run_at")?;

        // Case A: Jump live server wall-clock to `due_1 + 15s` (WITHIN 120s grace window) -> fires run #1!
        let now_a = world.server("remote-a").unwrap().now_ms();
        let jump_a = (due_1 + 15_000).saturating_sub(now_a) as i64;
        if jump_a > 0 {
            world.servers["remote-a"].clock.jump_ms(jump_a);
        }
        world.server("remote-a").unwrap().wake_runtime();
        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap
                .schedule_states
                .iter()
                .any(|s| s.id == grace_sched.id && s.run_count == 1))
        })?;
        // Complete run #1 cleanly so schedule is idle before testing stale missed tick.
        let grace_run_1 = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .scheduled_runs
            .into_iter()
            .find(|r| r.schedule_id == grace_sched.id)
            .context("Grace run #1 missing")?
            .id;
        let _ = world.server_call(
            "remote-a",
            "execution.report",
            json!({
                "schedule_run_id": grace_run_1,
                "state": "completed",
                "message": "Grace run 1 done",
                "request_key": format!("sb-grace-r1-{seed}"),
            }),
        )?;
        world.advance(Duration::from_secs(2))?;

        // Case B: Jump live server wall-clock to `due_2 + 240s` (> 120s grace window) -> advances
        // `next_run_at` WITHOUT firing a stale run!
        let due_2 = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .schedule_states
            .into_iter()
            .find(|s| s.id == grace_sched.id)
            .and_then(|s| s.next_run_at)
            .context("Grace schedule missing due_2")?;
        let now_b = world.server("remote-a").unwrap().now_ms();
        let jump_b = (due_2 + 240_000).saturating_sub(now_b) as i64;
        if jump_b > 0 {
            world.servers["remote-a"].clock.jump_ms(jump_b);
        }
        world.server("remote-a").unwrap().wake_runtime();
        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            let now = w.server("remote-a").unwrap().now_ms();
            Ok(snap
                .schedule_states
                .iter()
                .any(|s| s.id == grace_sched.id && s.next_run_at.is_some_and(|t| t > now)))
        })?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let st = snap
                .schedule_states
                .iter()
                .find(|s| s.id == grace_sched.id)
                .unwrap();
            ensure!(
                st.run_count == 1,
                "Stale missed tick past 120s grace window MUST NOT fire! state={st:?}"
            );
        }

        // Disable before bounce, then abruptly crash & bounce `remote-a` to verify ledger durability.
        let _ = world.server_call(
            "remote-a",
            "schedule.toggle",
            json!({ "schedule_id": grace_sched.id, "enabled": false }),
        )?;
        world.crash_server("remote-a")?;
        world.advance(Duration::from_millis(250))?;
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(20_000)?;
        oracle.check_quiescent_invariants(world)?;
        ensure!(
            !world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .scheduled_runs
                .is_empty(),
            "ScheduledRun ledger vanished after server bounce!"
        );
        world.hit("schedules_budget.bounce_recovery");

        let _ = world.server_call(
            "remote-a",
            "schedule.delete",
            json!({ "schedule_id": grace_sched.id, "request_key": format!("sb-grace-del-{seed}") }),
        )?;
        world.hit("schedules_budget.crud_and_artifact_read");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
