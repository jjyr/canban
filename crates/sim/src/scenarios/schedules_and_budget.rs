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
use canban_bots::{ChatContentPart, ChatMessage, PendingActionStatus};
use canban_types::{
    FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB, FailpointAction, GLOBAL_PROJECT_ID, ScheduleState,
    ScheduledRun, TerminalEntry, TerminalRuntime, unqualified_entity_id,
};
use serde_json::json;
use std::time::Duration;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "schedules_and_budget");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.framed_local_transport = true;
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

        // 1. Global `schedule.{create,list,toggle,delete}` validation.
        let global_card_err = world
            .client_call(
                "schedule.create",
                json!({
                    "host_id": "remote-a",
                    "scope": "global",
                    "name": "Invalid Global Card",
                    "cron": "0 3 * * *",
                    "mode": "card",
                    "card_column": "develop",
                    "request_key": format!("sb-gcard-err-{seed}"),
                }),
                None,
            )
            .expect_err("Global schedule with mode=card must fail");
        ensure!(
            global_card_err
                .to_string()
                .contains("Global schedules cannot create Board Cards"),
            "Unexpected global card schedule error: {global_card_err:#}"
        );

        let g_created = world.client_call(
            "schedule.create",
            json!({
                "host_id": "remote-a",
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
            None,
        )?;
        let g_sched: ScheduleState = serde_json::from_value(g_created["schedule"].clone())?;
        ensure!(
            unqualified_entity_id(&g_sched.project_id) == GLOBAL_PROJECT_ID
                && g_sched.starts_with_script
                && g_sched.enabled,
            "Unexpected global schedule state: {g_sched:?}"
        );
        let g_list = world.client_call(
            "schedule.list",
            json!({ "host_id": "remote-a", "scope": "global" }),
            None,
        )?;
        ensure!(
            g_list["schedules"].as_array().is_some_and(|a| a.len() == 1),
            "Expected 1 global schedule, got {g_list}"
        );
        let g_toggled = world.client_call(
            "schedule.toggle",
            json!({
                "host_id": "remote-a",
                "schedule_id": g_sched.id,
                "enabled": false,
                "request_key": format!("sb-gtog-{seed}"),
            }),
            None,
        )?;
        ensure!(g_toggled["enabled"] == json!(false));

        let g_wf_src = world.client_call(
            "workflow.sources",
            json!({ "host_id": "remote-a", "project_id": GLOBAL_PROJECT_ID }),
            None,
        )?;
        let g_col_err = world
            .client_call(
                "workflow.apply",
                json!({
                    "host_id": "remote-a",
                    "project_id": GLOBAL_PROJECT_ID,
                    "revision": g_wf_src["revision"],
                    "sources": [{
                        "filename": "bad.yaml",
                        "source": "schema: 12\nid: bad\nname: Bad Global\nscope: global\ncolumns:\n  - id: backlog\n    name: Backlog\non:\n  sched:\n    cron: '0 3 * * *'\n    start_at: done\nsteps:\n  - id: done\n    uses: complete\n",
                    }],
                }),
                None,
            )
            .expect_err("Global workflow declaring columns must fail");
        ensure!(
            format!("{g_col_err:#}").contains("Global workflows cannot declare Board `columns`"),
            "Unexpected global workflow columns error: {g_col_err:#}"
        );

        let g_del = world.client_call(
            "schedule.delete",
            json!({ "host_id": "remote-a", "schedule_id": g_sched.id, "request_key": format!("sb-gdel-{seed}") }),
            None,
        )?;
        ensure!(
            g_del["deleted"] == json!(true)
                && world.client_call(
                    "schedule.list",
                    json!({ "host_id": "remote-a", "scope": "global" }),
                    None,
                )?["schedules"]
                    .as_array()
                    .is_some_and(Vec::is_empty),
            "schedule.delete failed to remove global schedule"
        );

        // 2. Missed-tick grace window (`SCHEDULE_LATE_GRACE_MS = 120s`) via virtual clock jump!
        let grace_created = world.client_call(
            "schedule.create",
            json!({
                "host_id": "remote-a",
                "project_id": pid,
                "name": "Grace Window Probe",
                "cron": "*/10 * * * *",
                "timezone": "UTC",
                "overlap": "skip",
                "mode": "agent",
                "profile_id": "developer",
                "instruction": "Grace window test",
                "request_key": format!("sb-grace-create-{seed}"),
            }),
            Some(&pid),
        )?;
        let grace_sched: ScheduleState = serde_json::from_value(grace_created["schedule"].clone())?;
        let raw_grace_sched_id = unqualified_entity_id(&grace_sched.id).to_owned();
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
                .any(|s| s.id == raw_grace_sched_id && s.run_count == 1))
        })?;
        // Complete run #1 cleanly so schedule is idle before testing stale missed tick.
        let grace_run_1 = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .scheduled_runs
            .into_iter()
            .find(|r| r.schedule_id == raw_grace_sched_id)
            .context("Grace run #1 missing")?
            .id;
        // [B-WORKER] Server-side scheduled execution worker reporting run completion.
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
            .find(|s| s.id == raw_grace_sched_id)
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
                .any(|s| s.id == raw_grace_sched_id && s.next_run_at.is_some_and(|t| t > now)))
        })?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let st = snap
                .schedule_states
                .iter()
                .find(|s| s.id == raw_grace_sched_id)
                .unwrap();
            ensure!(
                st.run_count == 1,
                "Stale missed tick past 120s grace window MUST NOT fire! state={st:?}"
            );
        }

        // Disable before bounce, then abruptly crash & bounce `remote-a` to verify ledger durability.
        let _ = world.client_call(
            "schedule.toggle",
            json!({ "host_id": "remote-a", "schedule_id": grace_sched.id, "enabled": false }),
            Some(&pid),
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

        let _ = world.client_call(
            "schedule.delete",
            json!({ "host_id": "remote-a", "schedule_id": grace_sched.id, "request_key": format!("sb-grace-del-{seed}") }),
            Some(&pid),
        )?;
        world.hit("schedules_budget.crud_and_artifact_read");

        // 3. Regression: deleting a schedule cancels active cardless runs & kills live PTYs;
        //    card-mode `failed`/`waiting_approval` runs do not falsely report as active blockers;
        //    pre-existing zombie `unknown` / no-terminal `running` / orphaned `queued` runs recover
        //    cleanly across server bounce so `project.archive` succeeds.
        {
            let arch_dir = world.project_dir(&format!("sched-archive-{seed}"))?;
            let arch_proj = world.client_call(
                "project.create",
                json!({
                    "host_id": "remote-a",
                    "name": format!("Schedules Archive {seed}"),
                    "directory": arch_dir,
                }),
                None,
            )?;
            let arch_pid = arch_proj["id"]
                .as_str()
                .context("arch project id")?
                .to_owned();
            let raw_arch_pid = unqualified_entity_id(&arch_pid).to_owned();

            // (a) Active Cardless Agent run blocks archive, then `schedule.delete` cancels the run,
            //     kills its live PTY, retains durable ScheduledRun history, and clears all blockers.
            let live_created = world.client_call(
                "schedule.create",
                json!({
                    "host_id": "remote-a",
                    "project_id": arch_pid,
                    "name": "Archive Blocker Agent",
                    "cron": "0 4 * * *",
                    "timezone": "UTC",
                    "overlap": "skip",
                    "mode": "agent",
                    "profile_id": "developer",
                    "instruction": "Hold terminal open until deleted",
                    "request_key": format!("sb-arch-live-create-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            let live_sched: ScheduleState =
                serde_json::from_value(live_created["schedule"].clone())?;
            let trig_res = world.client_call(
                "schedule.trigger",
                json!({
                    "host_id": "remote-a",
                    "schedule_id": live_sched.id,
                    "request_key": format!("sb-arch-live-trig-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            let live_run_id =
                unqualified_entity_id(trig_res["id"].as_str().context("live run id")?).to_owned();
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                let run_live = snap.scheduled_runs.iter().any(|r| {
                    r.id == live_run_id && matches!(r.state.as_str(), "running" | "working")
                });
                let term_live = snap.terminals.iter().any(|t| {
                    t.id == live_run_id
                        && t.runtime
                            .as_ref()
                            .is_some_and(|rt| rt.state == "running" && rt.terminal.is_some())
                });
                Ok(run_live && term_live)
            })?;

            let before_del_snap = world.server("remote-a").unwrap().snapshot()?;
            let live_addr = before_del_snap
                .terminals
                .iter()
                .find(|t| t.id == live_run_id)
                .and_then(|t| t.runtime.as_ref())
                .and_then(|rt| rt.terminal.clone())
                .context("live scheduled terminal address missing")?;
            ensure!(
                world.servers["remote-a"]
                    .herdr
                    .terminal_record(&live_addr)
                    .is_some_and(|r| r["state"] != "finished"),
                "Expected real simulated Herdr PTY {live_addr} to be live before delete"
            );
            let before_blockers =
                canban_ui::projects::active_blockers(&before_del_snap, &raw_arch_pid);
            ensure!(
                before_blockers.active_scheduled_runs == 1 && before_blockers.live_terminals >= 1,
                "Expected active cardless run + live terminal to block archive: {before_blockers:?}"
            );
            let arch_err = world
                .client_call(
                    "project.archive",
                    json!({
                        "host_id": "remote-a",
                        "project_id": arch_pid,
                        "request_key": format!("sb-arch-blocked-{seed}"),
                    }),
                    Some(&arch_pid),
                )
                .expect_err("project.archive must fail while active cardless schedule run is live");
            ensure!(
                format!("{arch_err:#}").contains("scheduled run"),
                "Expected scheduled run blocker error, got: {arch_err:#}"
            );

            // Inject a transient `terminal.kill` error on the first `schedule.delete`, then replay
            // the EXACT same `request_key` to prove idempotent replay still kills the live PTY.
            let del_key = format!("sb-arch-live-del-{seed}");
            world.servers["remote-a"]
                .herdr
                .inject_next_kill_error("transient kill error");
            let del_live = world.client_call(
                "schedule.delete",
                json!({
                    "host_id": "remote-a",
                    "schedule_id": live_sched.id,
                    "request_key": del_key,
                }),
                Some(&arch_pid),
            )?;
            ensure!(del_live["deleted"] == json!(true));
            let del_replay = world.client_call(
                "schedule.delete",
                json!({
                    "host_id": "remote-a",
                    "schedule_id": live_sched.id,
                    "request_key": del_key,
                }),
                Some(&arch_pid),
            )?;
            ensure!(del_replay["deleted"] == json!(true));
            ensure!(
                world.servers["remote-a"]
                    .herdr
                    .terminal_record(&live_addr)
                    .is_some_and(|r| r["state"] == "finished"),
                "Herdr PTY {live_addr} MUST be killed after idempotent schedule.delete replay"
            );
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                let run_cancelled = snap.scheduled_runs.iter().any(|r| {
                    r.id == live_run_id && r.state == "cancelled" && r.completed_at.is_some()
                });
                let term_finished = snap.terminals.iter().any(|t| {
                    t.id == live_run_id
                        && t.runtime.as_ref().is_some_and(|rt| rt.state == "finished")
                });
                Ok(run_cancelled && term_finished)
            })?;
            world.heal_and_quiesce(10_000)?;
            let after_del_snap = world.server("remote-a").unwrap().snapshot()?;
            let after_blockers =
                canban_ui::projects::active_blockers(&after_del_snap, &raw_arch_pid);
            ensure!(
                after_blockers.total() == 0,
                "Expected zero archive blockers after deleting schedule: {after_blockers:?}"
            );
            let merged_after_del = world.client_merged_snapshot()?;
            let client_after_blockers =
                canban_ui::projects::active_blockers(&merged_after_del, &arch_pid);
            ensure!(
                client_after_blockers.total() == 0,
                "Expected zero client-merged archive blockers after deleting schedule: {client_after_blockers:?}"
            );

            // (a2) LaunchReceiptUncertain (`FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB`): Herdr spawns
            //      a real PTY while SQLite records `run.state="unknown"`, `rt.state="unknown"`,
            //      `rt.terminal=None`. Deleting the schedule MUST locate and kill the orphan PTY
            //      via Herdr inventory rather than silently marking finished and leaking it.
            let unc_created = world.client_call(
                "schedule.create",
                json!({
                    "host_id": "remote-a",
                    "project_id": arch_pid,
                    "name": "Uncertain Launch Agent",
                    "cron": "0 4 * * *",
                    "timezone": "UTC",
                    "overlap": "skip",
                    "mode": "agent",
                    "profile_id": "developer",
                    "instruction": "Uncertain receipt test",
                    "request_key": format!("sb-arch-unc-create-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            let unc_sched: ScheduleState = serde_json::from_value(unc_created["schedule"].clone())?;
            let fp = world.failpoints("remote-a");
            fp.arm(
                FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB,
                FailpointAction::FailOnce(format!("sb-unc-{seed}")),
            );
            let unc_trig = world.client_call(
                "schedule.trigger",
                json!({
                    "host_id": "remote-a",
                    "schedule_id": unc_sched.id,
                    "request_key": format!("sb-arch-unc-trig-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            let unc_run_id =
                unqualified_entity_id(unc_trig["id"].as_str().context("unc run id")?).to_owned();
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                Ok(snap
                    .scheduled_runs
                    .iter()
                    .any(|r| r.id == unc_run_id && r.state == "unknown"))
            })?;
            fp.disarm(FP_HERDR_AFTER_TERMINAL_RUN_BEFORE_DB);
            let orphan_addr = world.servers["remote-a"]
                .herdr
                .terminal_addresses()
                .into_iter()
                .find(|addr| {
                    world.servers["remote-a"]
                        .herdr
                        .terminal_record(addr)
                        .is_some_and(|v| {
                            v["state"] != "finished"
                                && v["labels"]["canban.schedule_run"].as_str()
                                    == Some(unc_run_id.as_str())
                        })
                })
                .context("Expected real orphan Herdr PTY for LaunchReceiptUncertain run")?;
            let _ = world.client_call(
                "schedule.delete",
                json!({
                    "host_id": "remote-a",
                    "schedule_id": unc_sched.id,
                    "request_key": format!("sb-arch-unc-del-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            ensure!(
                world.servers["remote-a"]
                    .herdr
                    .terminal_record(&orphan_addr)
                    .is_some_and(|r| r["state"] == "finished"),
                "Deleting uncertain-receipt schedule MUST kill orphan Herdr PTY {orphan_addr}"
            );
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                let cancelled = snap
                    .scheduled_runs
                    .iter()
                    .any(|r| r.id == unc_run_id && r.state == "cancelled");
                let finished = snap.terminals.iter().any(|t| {
                    t.id == unc_run_id
                        && t.runtime.as_ref().is_some_and(|rt| rt.state == "finished")
                });
                Ok(cancelled && finished)
            })?;

            // (a3) Removing a schedule via `workflow.apply` while a Cardless run is in
            //      `waiting_bot_ask` cancels the run, cancels the PendingAction, AND updates
            //      the ChatMessage ActionCard status from `"open"` to `"cancelled"`.
            let ask_wf_sources = world.client_call(
                "workflow.sources",
                json!({ "host_id": "remote-a", "project_id": arch_pid }),
                Some(&arch_pid),
            )?;
            let base_sources = ask_wf_sources["sources"]
                .as_array()
                .cloned()
                .context("workflow sources array")?;
            let mut with_ask_sources = base_sources.clone();
            let ask_wf_id = format!("schedule:{raw_arch_pid}:bot-ask-del");
            with_ask_sources.push(json!({
                "filename": "scheduled-bot-ask-del.yaml",
                "source": format!(
                    "schema: 14\nid: {ask_wf_id}\nname: Scheduled Ask Delete\nscope: project\non:\n  ask_rule:\n    cron: '0 6 * * *'\n    start_at: ask_step\nsteps:\n  - id: ask_step\n    uses: bot.ask\n    with:\n      title: Confirm deploy?\n      message: Proceed with release?\n      options:\n        - id: approve\n          label: Approve\n        - id: reject\n          label: Reject\n    next: done\n  - id: done\n    uses: complete\n"
                ),
            }));
            let applied_ask = world.client_call(
                "workflow.apply",
                json!({
                    "host_id": "remote-a",
                    "project_id": arch_pid,
                    "revision": ask_wf_sources["revision"],
                    "sources": with_ask_sources,
                }),
                Some(&arch_pid),
            )?;
            let ask_sched_id = format!("schedule:{raw_arch_pid}:{ask_wf_id}:ask_rule");
            let ask_trig = world.client_call(
                "schedule.trigger",
                json!({
                    "host_id": "remote-a",
                    "schedule_id": ask_sched_id,
                    "request_key": format!("sb-arch-ask-trig-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            let ask_run_id =
                unqualified_entity_id(ask_trig["id"].as_str().context("ask run id")?).to_owned();
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                let paused = snap
                    .scheduled_runs
                    .iter()
                    .any(|r| r.id == ask_run_id && r.state == "waiting_bot_ask");
                let has_open_action = snap.pending_actions.iter().any(|pa| {
                    pa.status == PendingActionStatus::Open
                        && pa
                            .resource_ref
                            .as_ref()
                            .is_some_and(|r| r.kind == "scheduled_run" && r.id == ask_run_id)
                });
                Ok(paused && has_open_action)
            })?;
            let open_action = world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .pending_actions
                .into_iter()
                .find(|pa| {
                    pa.resource_ref
                        .as_ref()
                        .is_some_and(|r| r.kind == "scheduled_run" && r.id == ask_run_id)
                })
                .context("open pending action missing")?;
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "host_id": "remote-a",
                    "project_id": arch_pid,
                    "revision": applied_ask["revision"],
                    "sources": base_sources,
                }),
                Some(&arch_pid),
            )?;
            let after_ask_del = world.server("remote-a").unwrap().snapshot()?;
            ensure!(
                after_ask_del
                    .scheduled_runs
                    .iter()
                    .any(|r| r.id == ask_run_id && r.state == "cancelled"),
                "workflow.apply removing schedule must cancel waiting_bot_ask run"
            );
            ensure!(
                !after_ask_del
                    .pending_actions
                    .iter()
                    .any(|pa| pa.id == open_action.id && pa.status == PendingActionStatus::Open),
                "workflow.apply removing schedule must close open PendingAction"
            );
            let msgs_res = world.client_call(
                "chat.messages.list",
                json!({ "host_id": "remote-a", "thread_id": open_action.thread_id, "limit": 50 }),
                Some(&arch_pid),
            )?;
            let messages: Vec<ChatMessage> = serde_json::from_value(msgs_res["messages"].clone())?;
            let action_card_cancelled = messages.iter().any(|m| {
                m.parts.iter().any(|part| {
                    matches!(
                        part,
                        ChatContentPart::ActionCard(card)
                            if unqualified_entity_id(&card.action_id) == open_action.id
                                && card.status == "cancelled"
                    )
                })
            });
            ensure!(
                action_card_cancelled,
                "Deleting waiting_bot_ask schedule must update ChatMessage ActionCard status to 'cancelled'"
            );

            // (b) Card-mode schedule run whose workflow pauses in `waiting_approval` without a live
            //     terminal reconciles to `"blocked"` (not `"running"`) and never blocks archiving.
            let wf_sources = world.client_call(
                "workflow.sources",
                json!({ "host_id": "remote-a", "project_id": arch_pid }),
                Some(&arch_pid),
            )?;
            let mut next_sources = wf_sources["sources"]
                .as_array()
                .cloned()
                .context("workflow sources array")?;
            let card_wf_id = format!("schedule:{raw_arch_pid}:card-approval");
            next_sources.push(json!({
                "filename": "scheduled-card-approval.yaml",
                "source": format!(
                    "schema: 12\nid: {card_wf_id}\nname: Scheduled Card Gate\nscope: project\non:\n  nightly:\n    cron: '0 5 * * *'\n    start_at: gate\n    card:\n      column: backlog\n      title: 'Scheduled Gate Card'\nsteps:\n  - id: gate\n    uses: approval\n    with:\n      title: Approve\n    next: done\n  - id: done\n    uses: complete\n"
                ),
            }));
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "host_id": "remote-a",
                    "project_id": arch_pid,
                    "revision": wf_sources["revision"],
                    "sources": next_sources,
                }),
                Some(&arch_pid),
            )?;
            let card_sched_id = format!("schedule:{raw_arch_pid}:{card_wf_id}:nightly");
            let card_trig = world.client_call(
                "schedule.trigger",
                json!({
                    "host_id": "remote-a",
                    "schedule_id": card_sched_id,
                    "request_key": format!("sb-arch-card-trig-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            let card_run_id =
                unqualified_entity_id(card_trig["id"].as_str().context("card run id")?).to_owned();
            world.wait_until(15_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                Ok(snap
                    .scheduled_runs
                    .iter()
                    .any(|r| r.id == card_run_id && r.state == "blocked"))
            })?;
            let card_snap = world.server("remote-a").unwrap().snapshot()?;
            let card_blockers = canban_ui::projects::active_blockers(&card_snap, &raw_arch_pid);
            ensure!(
                card_blockers.total() == 0,
                "Card-mode waiting_approval schedule run without live terminal must not block archive: {card_blockers:?}"
            );

            // (c) Seed pre-fix zombie DB records while `remote-a` is stopped, then bounce and verify
            //     `reconcile_startup` + `observe_and_reclaim_cardless_schedules` converge every zombie
            //     without deleting rows, allowing `project.archive` to succeed cleanly!
            let now_seed = world.server("remote-a").unwrap().now_ms();
            world.crash_server("remote-a")?;
            {
                let mut store = canban_storage::Store::open(&world.servers["remote-a"].home)?;
                let make_zombie =
                    |id: &str, schedule_id: &str, state: &str, terminal_id: Option<&str>| {
                        ScheduledRun {
                            host_id: String::new(),
                            id: id.to_owned(),
                            schedule_id: schedule_id.to_owned(),
                            project_id: raw_arch_pid.clone(),
                            workflow_id: format!("schedule:{raw_arch_pid}:zombie"),
                            workflow_name: "Zombie Schedule".into(),
                            filename: "zombie.yaml".into(),
                            rule_id: "schedule".into(),
                            cron: "0 4 * * *".into(),
                            number: 1,
                            trigger_kind: "manual".into(),
                            creates_card: false,
                            card_id: None,
                            card_number: None,
                            workflow_run_id: None,
                            start_step: Some("run".into()),
                            current_step: Some("run".into()),
                            profile_id: None,
                            provider_session_id: None,
                            terminal_id: terminal_id.map(str::to_owned),
                            cwd: arch_dir.clone(),
                            state: state.to_owned(),
                            summary: None,
                            report_path: None,
                            output_path: None,
                            error: None,
                            steps: Vec::new(),
                            scheduled_at: now_seed,
                            started_at: Some(now_seed),
                            completed_at: None,
                            close_requested_at: None,
                            updated_at: now_seed,
                        }
                    };
                let z_unknown_noterm = format!("scheduled:{raw_arch_pid}:z-unknown-noterm");
                let z_script_running = format!("scheduled:{raw_arch_pid}:z-script-running");
                let z_orphan_queued = format!("scheduled:{raw_arch_pid}:z-orphan-queued");
                let z_unknown_finished = format!("scheduled:{raw_arch_pid}:z-unknown-finished");
                let z_orphan_unknown_rt = format!("scheduled:{raw_arch_pid}:z-orphan-unknown-rt");
                store.write(|db| {
                    db.save(&make_zombie(
                        &z_unknown_noterm,
                        &format!("schedule:{raw_arch_pid}:deleted-wf:r1"),
                        "unknown",
                        None,
                    ))?;
                    db.save(&make_zombie(
                        &z_script_running,
                        &card_sched_id,
                        "running",
                        None,
                    ))?;
                    db.save(&make_zombie(
                        &z_orphan_queued,
                        &format!("schedule:{raw_arch_pid}:deleted-wf:r3"),
                        "queued",
                        Some(&z_orphan_queued),
                    ))?;
                    db.save(&TerminalEntry {
                        id: z_orphan_queued.clone(),
                        conversation_id: None,
                        number: db.counter("terminal-number")?,
                        name: Some("Orphan Queued #1".into()),
                        origin_card_id: None,
                        agent_engine: Some("codex".into()),
                        created_at: now_seed,
                        runtime: Some(TerminalRuntime {
                            core_id: None,
                            terminal: None,
                            state: "queued".into(),
                            connection: "connecting".into(),
                            error: None,
                            agent_status: None,
                            agent_turn: None,
                            observed_agent: None,
                            waiting: None,
                            command: None,
                        }),
                        agent: None,
                    })?;
                    db.save(&make_zombie(
                        &z_unknown_finished,
                        &card_sched_id,
                        "unknown",
                        Some(&z_unknown_finished),
                    ))?;
                    db.save(&TerminalEntry {
                        id: z_unknown_finished.clone(),
                        conversation_id: None,
                        number: db.counter("terminal-number")?,
                        name: Some("Finished Unknown #1".into()),
                        origin_card_id: None,
                        agent_engine: Some("codex".into()),
                        created_at: now_seed,
                        runtime: Some(TerminalRuntime {
                            core_id: None,
                            terminal: None,
                            state: "finished".into(),
                            connection: "connected".into(),
                            error: None,
                            agent_status: None,
                            agent_turn: None,
                            observed_agent: None,
                            waiting: None,
                            command: None,
                        }),
                        agent: None,
                    })?;
                    db.save(&make_zombie(
                        &z_orphan_unknown_rt,
                        &format!("schedule:{raw_arch_pid}:deleted-wf:r5"),
                        "unknown",
                        Some(&z_orphan_unknown_rt),
                    ))?;
                    db.save(&TerminalEntry {
                        id: z_orphan_unknown_rt.clone(),
                        conversation_id: None,
                        number: db.counter("terminal-number")?,
                        name: Some("Orphan Unknown Runtime #1".into()),
                        origin_card_id: None,
                        agent_engine: Some("codex".into()),
                        created_at: now_seed,
                        runtime: Some(TerminalRuntime {
                            core_id: None,
                            terminal: None,
                            state: "unknown".into(),
                            connection: "unavailable".into(),
                            error: None,
                            agent_status: None,
                            agent_turn: None,
                            observed_agent: None,
                            waiting: None,
                            command: None,
                        }),
                        agent: None,
                    })?;
                    Ok(())
                })?;
            }
            world.advance(Duration::from_millis(250))?;
            world.bounce_server("remote-a")?;
            world.heal_and_quiesce(20_000)?;

            let recovered = world.server("remote-a").unwrap().snapshot()?;
            for (zid, expected_state) in [
                (
                    format!("scheduled:{raw_arch_pid}:z-unknown-noterm"),
                    "cancelled",
                ),
                (
                    format!("scheduled:{raw_arch_pid}:z-script-running"),
                    "failed",
                ),
                (
                    format!("scheduled:{raw_arch_pid}:z-orphan-queued"),
                    "cancelled",
                ),
                (
                    format!("scheduled:{raw_arch_pid}:z-unknown-finished"),
                    "failed",
                ),
                (
                    format!("scheduled:{raw_arch_pid}:z-orphan-unknown-rt"),
                    "cancelled",
                ),
            ] {
                let run = recovered
                    .scheduled_runs
                    .iter()
                    .find(|r| r.id == zid)
                    .with_context(|| format!("Zombie ScheduledRun {zid} vanished across bounce"))?;
                ensure!(
                    run.state == expected_state && !run.active() && run.completed_at.is_some(),
                    "Expected zombie {zid} to converge to {expected_state:?}, got {run:?}"
                );
            }
            for finished_tid in [
                format!("scheduled:{raw_arch_pid}:z-orphan-queued"),
                format!("scheduled:{raw_arch_pid}:z-orphan-unknown-rt"),
            ] {
                let term = recovered
                    .terminals
                    .iter()
                    .find(|t| t.id == finished_tid)
                    .with_context(|| format!("Zombie terminal {finished_tid} missing"))?;
                ensure!(
                    term.runtime
                        .as_ref()
                        .is_some_and(|rt| rt.state == "finished"),
                    "Zombie terminal {finished_tid} must finish after reconcile: {term:?}"
                );
            }
            let recovered_blockers =
                canban_ui::projects::active_blockers(&recovered, &raw_arch_pid);
            ensure!(
                recovered_blockers.total() == 0,
                "Expected zero archive blockers after zombie recovery: {recovered_blockers:?}"
            );
            let merged_recovered = world.client_merged_snapshot()?;
            let client_recovered_blockers =
                canban_ui::projects::active_blockers(&merged_recovered, &arch_pid);
            ensure!(
                client_recovered_blockers.total() == 0,
                "Expected zero client-merged archive blockers after zombie recovery: {client_recovered_blockers:?}"
            );

            let archived = world.client_call(
                "project.archive",
                json!({
                    "host_id": "remote-a",
                    "project_id": arch_pid,
                    "request_key": format!("sb-arch-ok-{seed}"),
                }),
                Some(&arch_pid),
            )?;
            ensure!(
                archived["archived"] == json!(true),
                "Expected project.archive to succeed after schedule deletion & zombie recovery: {archived}"
            );
            world.hit("schedules_budget.delete_and_archive_reconcile");
        }

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
