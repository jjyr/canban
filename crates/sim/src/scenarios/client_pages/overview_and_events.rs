//! Sections 8–9 of `client_pages`: real UI `overview` classification matrix (review gates,
//! merge conflicts, failed gates, unread prefixes, 1h automatic unreported idle, standalone
//! shells), `plan_backend_events` / `is_runtime_only_event_batch` side-channel guards, draft
//! error watch, legacy `assignee` RPC tolerance, and `default_card_terminal` ranking.

use super::{DesktopFixtures, ProjectionArtifacts};
use crate::{
    oracle::InvariantOracle,
    world::{PRIMARY_CLIENT, SimWorld},
};
use anyhow::{Context, Result, ensure};
use canban_types::{AppEvent, Event, HumanGate, Report, Snapshot};
use canban_ui::{
    BackendRefreshAction,
    backend::BackendEvent,
    is_runtime_only_event_batch,
    overview::{
        Icon, Tone, describe_row_at, describe_standalone_terminal, describe_unread_update,
        running_agents_count_from, standalone_terminal_is_running, standalone_terminal_needs_you,
    },
    plan_backend_events,
    utilities::{
        should_apply_usage_push, should_apply_usage_response, should_apply_utilities_push,
    },
};
use serde_json::json;
use std::{collections::BTreeSet, time::Duration};

pub(super) fn verify(
    world: &mut SimWorld,
    oracle: &mut InvariantOracle,
    fx: &DesktopFixtures,
    proj: ProjectionArtifacts,
) -> Result<[String; 3]> {
    let dir_local = fx.dir_local.clone();
    let pid_local = fx.pid_local.clone();
    let ProjectionArtifacts {
        cid_wt,
        wt_card,
        applied_blocked,
    } = proj;
    // =========================================================================
    // 8. Real UI `overview` Classification Matrix: Review / Merge Conflict /
    //    Failed Gate / Unread Prefixes / 1h Automatic Unreported Idle / Standalone Shells.
    // =========================================================================
    {
        let mut gate_snap = applied_blocked.clone();
        let wt_tid = gate_snap
            .terminals
            .iter()
            .find(|t| t.agent.as_ref().is_some_and(|a| a.card_id == cid_wt))
            .unwrap()
            .id
            .clone();
        if let Some(t) = gate_snap.terminals.iter_mut().find(|t| t.id == wt_tid)
            && let Some(a) = &mut t.agent
        {
            a.state = "completed".into();
            a.terminal = None;
            a.lifecycle.waiting = None;
        }
        if let Some(c) = gate_snap.cards.iter_mut().find(|c| c.id == cid_wt) {
            c.stage = "review".into();
            c.human_gate = Some(HumanGate {
                reason: "Agent report ready; human review required".into(),
                terminal_id: Some(wt_tid.clone()),
                next_stage: None,
            });
        }
        gate_snap.reports.push(Report {
            id: "sim-rep-1".into(),
            terminal_id: Some(wt_tid.clone()),
            workflow_run_id: None,
            actor: "agent:developer".into(),
            project_id: pid_local.clone(),
            card_id: cid_wt.clone(),
            state: "completed".into(),
            message: "Implemented event-first hierarchy and semantic icons".into(),
            path: None,
            request_key: "sim-rk-1".into(),
            fingerprint: "sim-fp-1".into(),
            created_at: world.now_ms(),
        });
        let r_rows = canban_notifications::overview_at(&gate_snap, world.now_ms());
        let r_row = r_rows.iter().find(|r| r.card.id == cid_wt).unwrap();
        let r_ev = describe_row_at(&gate_snap, r_row, world.now_ms());
        ensure!(
            r_ev.icon == Icon::Eye
                && r_ev.tone == Tone::Attention
                && r_ev.headline == "Ready for review"
                && r_ev.detail.as_deref()
                    == Some("Implemented event-first hierarchy and semantic icons"),
            "review gate describe_row mismatch: {r_ev:?}"
        );

        // Merge conflict gate.
        gate_snap
            .cards
            .iter_mut()
            .find(|c| c.id == cid_wt)
            .unwrap()
            .human_gate
            .as_mut()
            .unwrap()
            .reason = "Merge conflict with main after 2 attempts".into();
        let m_rows = canban_notifications::overview_at(&gate_snap, world.now_ms());
        let m_ev = describe_row_at(
            &gate_snap,
            m_rows.iter().find(|r| r.card.id == cid_wt).unwrap(),
            world.now_ms(),
        );
        ensure!(
            m_ev.icon == Icon::GitMerge
                && m_ev.headline == "Merge conflict"
                && m_ev.detail.as_deref() == Some("Merge conflict with main after 2 attempts"),
            "merge conflict describe_row mismatch: {m_ev:?}"
        );

        // Failed agent gate strips `failed: `.
        gate_snap
            .terminals
            .iter_mut()
            .find(|t| t.id == wt_tid)
            .unwrap()
            .agent
            .as_mut()
            .unwrap()
            .state = "failed".into();
        gate_snap
            .cards
            .iter_mut()
            .find(|c| c.id == cid_wt)
            .unwrap()
            .human_gate
            .as_mut()
            .unwrap()
            .reason = "failed: Build failed due to missing symbol".into();
        let f_rows = canban_notifications::overview_at(&gate_snap, world.now_ms());
        let f_ev = describe_row_at(
            &gate_snap,
            f_rows.iter().find(|r| r.card.id == cid_wt).unwrap(),
            world.now_ms(),
        );
        ensure!(
            f_ev.icon == Icon::TriangleAlert
                && f_ev.tone == Tone::Danger
                && f_ev.headline == "Agent failed"
                && f_ev.detail.as_deref() == Some("Build failed due to missing symbol"),
            "failed gate describe_row mismatch: {f_ev:?}"
        );

        // `describe_unread_update` strips machine prefixes & maps semantic icons.
        let mut rem_snap = Snapshot {
            cards: vec![wt_card.clone()],
            ..Default::default()
        };
        let ev_reply = Event {
            id: "sim-u1".into(),
            project_id: pid_local.clone(),
            card_id: cid_wt.clone(),
            sequence: 1,
            kind: "comment.replied".into(),
            actor: "agent:agy".into(),
            message: "Ready for confirmation".into(),
            data: json!({"question_id": "q1"}),
            created_at: 1,
        };
        rem_snap.reminders =
            canban_notifications::reminders_from_events_at(&rem_snap, &[ev_reply], world.now_ms());
        let u1 = describe_unread_update(canban_notifications::reminders(&rem_snap).first());
        let expected_reply_headline = format!(
            "{} replied",
            canban_ui::sessions::runtime_display_label("agy")
        );
        ensure!(
            u1.icon == Icon::MessageSquare
                && u1.tone == Tone::Info
                && u1.headline == expected_reply_headline
                && u1.detail.as_deref() == Some("Ready for confirmation"),
            "comment.replied describe_unread_update mismatch: {u1:?} (expected {expected_reply_headline:?})"
        );
        let ev_done = Event {
            id: "sim-u2".into(),
            project_id: pid_local.clone(),
            card_id: cid_wt.clone(),
            sequence: 2,
            kind: "execution.reported".into(),
            actor: "agent:developer".into(),
            message: "completed: All checks passed".into(),
            data: json!({"report_id": "r2", "state": "completed"}),
            created_at: 2,
        };
        rem_snap.reminders =
            canban_notifications::reminders_from_events_at(&rem_snap, &[ev_done], world.now_ms());
        let u2 = describe_unread_update(canban_notifications::reminders(&rem_snap).first());
        ensure!(
            u2.icon == Icon::Check
                && u2.tone == Tone::Success
                && u2.headline == "Stage completed · Task Agent"
                && u2.detail.as_deref() == Some("All checks passed"),
            "completed describe_unread_update mismatch: {u2:?}"
        );
        let ev_backlog = Event {
            id: "sim-u3".into(),
            project_id: pid_local.clone(),
            card_id: cid_wt.clone(),
            sequence: 3,
            kind: "execution.reported".into(),
            actor: "agent:developer".into(),
            message: "Returned to Backlog: Already landed".into(),
            data: json!({"report_id": "r3", "state": "backlog"}),
            created_at: 3,
        };
        rem_snap.reminders = canban_notifications::reminders_from_events_at(
            &rem_snap,
            &[ev_backlog],
            world.now_ms(),
        );
        let u3 = describe_unread_update(canban_notifications::reminders(&rem_snap).first());
        ensure!(
            u3.icon == Icon::Undo
                && u3.tone == Tone::Neutral
                && u3.headline == "Returned to Backlog"
                && u3.detail.as_deref() == Some("Already landed"),
            "backlog describe_unread_update mismatch: {u3:?}"
        );

        // Automatic unreported idle suppression until `UNREPORTED_IDLE_ALERT_MS` using deterministic `overview_at`.
        let now_ms = world.now_ms();
        let mut idle_snap = applied_blocked.clone();
        if let Some(t) = idle_snap.terminals.iter_mut().find(|t| t.id == wt_tid)
            && let Some(a) = &mut t.agent
        {
            a.trigger = canban_types::ExecutionTrigger::StageEntry;
            a.state = "running".into();
            a.observed = Some(json!({"state": "live", "turn": 1, "status": {"state": "idle"}}));
            a.lifecycle.waiting = None;
            a.lifecycle.observed_at = Some(now_ms);
            a.lifecycle.idle_since = Some(now_ms.saturating_sub(5 * 60_000));
        }
        let quiet_rows = canban_notifications::overview_at(&idle_snap, now_ms);
        let quiet_row = quiet_rows.iter().find(|r| r.card.id == cid_wt).unwrap();
        let quiet_ev = describe_row_at(&idle_snap, quiet_row, now_ms);
        ensure!(
            quiet_row.group == "Idle"
                && !quiet_row.actionable()
                && quiet_ev.tone == Tone::Neutral
                && quiet_ev.headline == "Idle",
            "automatic unreported idle <1h must stay quiet Idle: row={:?} ev={quiet_ev:?}",
            quiet_row.group
        );
        let later_ms = now_ms + canban_notifications::UNREPORTED_IDLE_ALERT_MS + 1_000;
        if let Some(t) = idle_snap.terminals.iter_mut().find(|t| t.id == wt_tid)
            && let Some(a) = &mut t.agent
        {
            a.lifecycle.observed_at = Some(later_ms);
        }
        let stalled_rows = canban_notifications::overview_at(&idle_snap, later_ms);
        let stalled_row = stalled_rows.iter().find(|r| r.card.id == cid_wt).unwrap();
        let stalled_ev = describe_row_at(&idle_snap, stalled_row, later_ms);
        ensure!(
            stalled_row.group == "Needs attention"
                && stalled_row.actionable()
                && stalled_ev.icon == Icon::TriangleAlert
                && stalled_ev.tone == Tone::Danger
                && stalled_ev.headline == "Stopped before reporting"
                && stalled_ev.detail.as_deref() == Some("Inspect terminal"),
            "automatic unreported idle >1h must surface Stopped before reporting: {stalled_ev:?}"
        );
    }

    // Verify 3 real standalone shells: plain shell, working `claude` shell, and permission-blocked `agy` shell!
    world.wait_until(10_000, |w| {
        let srv = w.server("local-server").unwrap();
        Ok(canban_scheduler::active_count_at(&srv.snapshot()?, srv.now_ms()) == 0)
    })?;
    let sh_plain = world.client_call(
        "terminal.create",
        json!({ "project_id": pid_local, "name": "Plain Shell", "cwd": dir_local }),
        Some(&pid_local),
    )?;
    let sh_claude = world.client_call(
        "terminal.create",
        json!({ "project_id": pid_local, "name": "Manual Claude", "cwd": dir_local }),
        Some(&pid_local),
    )?;
    let sh_agy = world.client_call(
        "terminal.create",
        json!({ "project_id": pid_local, "name": "Manual Agy", "cwd": dir_local }),
        Some(&pid_local),
    )?;
    oracle.record_ui_write_receipt(PRIMARY_CLIENT, "terminal.create", "local", &sh_plain);
    oracle.record_ui_write_receipt(PRIMARY_CLIENT, "terminal.create", "local", &sh_claude);
    oracle.record_ui_write_receipt(PRIMARY_CLIENT, "terminal.create", "local", &sh_agy);
    let id_plain = sh_plain["id"].as_str().unwrap().to_owned();
    let id_claude = sh_claude["id"].as_str().unwrap().to_owned();
    let id_agy = sh_agy["id"].as_str().unwrap().to_owned();
    world.wait_until(10_000, |w| {
        let s = w.server("local-server").unwrap().snapshot()?;
        Ok([&id_plain, &id_claude, &id_agy].iter().all(|tid| {
            s.terminals.iter().any(|t| {
                t.id == **tid
                    && t.runtime
                        .as_ref()
                        .and_then(|r| r.terminal.as_ref())
                        .is_some()
            })
        }))
    })?;
    let srv_terms = world.server("local-server").unwrap().snapshot()?.terminals;
    let addr_of = |tid: &str| -> String {
        srv_terms
            .iter()
            .find(|t| t.id == tid)
            .and_then(|t| t.runtime.as_ref())
            .and_then(|r| r.terminal.clone())
            .unwrap()
    };
    let addr_claude = addr_of(&id_claude);
    let addr_agy = addr_of(&id_agy);
    let local_herdr = world.herdr("local-server").unwrap();
    local_herdr.upsert_terminal(&addr_claude, &dir_local, "working", 1, Some("claude"));
    local_herdr.upsert_terminal(&addr_agy, &dir_local, "blocked", 1, Some("agy"));
    local_herdr.set_status_detailed(
        &addr_agy,
        json!({
            "state": "blocked",
            "app": "agy",
            "kind": "permission",
            "title": "Allow command?",
            "msg": "git status"
        }),
        Some(1),
    );
    world.wait_until(10_000, |w| {
        let s = w.client_merged_snapshot()?;
        let c_ok = s.terminals.iter().any(|t| {
            t.id == id_claude
                && t.runtime.as_ref().is_some_and(|r| {
                    r.observed_agent.as_deref() == Some("claude")
                        && r.agent_status.as_deref() == Some("working")
                })
        });
        let a_ok = s.terminals.iter().any(|t| {
            t.id == id_agy
                && t.runtime.as_ref().is_some_and(|r| {
                    r.observed_agent.as_deref() == Some("agy")
                        && r.agent_status.as_deref() == Some("blocked")
                        && r.waiting.as_ref().is_some_and(|wt| wt.kind == "permission")
                })
        });
        Ok(c_ok && a_ok)
    })?;
    let sh_snap = world.client_merged_snapshot()?;
    ensure!(
        canban_scheduler::active_count_at(&sh_snap, world.now_ms()) == 0,
        "standalone manual shell agents must consume 0 Scheduler slots"
    );
    let sh_entries = canban_ui::terminals::entries(&sh_snap);
    let e_plain = sh_entries.iter().find(|e| e.saved.id == id_plain).unwrap();
    let e_claude = sh_entries.iter().find(|e| e.saved.id == id_claude).unwrap();
    let e_agy = sh_entries.iter().find(|e| e.saved.id == id_agy).unwrap();
    ensure!(
        !standalone_terminal_needs_you(&sh_snap, e_plain)
            && !standalone_terminal_is_running(&sh_snap, e_plain),
        "plain shell must be neither needs_you nor running"
    );
    ensure!(
        !standalone_terminal_needs_you(&sh_snap, e_claude)
            && standalone_terminal_is_running(&sh_snap, e_claude),
        "working claude shell must be running and not needs_you"
    );
    let claude_ev = describe_standalone_terminal(e_claude, false, None, None);
    ensure!(
        claude_ev.headline == "Working" && claude_ev.live,
        "working claude standalone terminal describe mismatch: {claude_ev:?}"
    );
    ensure!(
        standalone_terminal_needs_you(&sh_snap, e_agy)
            && !standalone_terminal_is_running(&sh_snap, e_agy),
        "permission-blocked agy shell must be needs_you and not running"
    );
    let agy_ev = describe_standalone_terminal(e_agy, false, None, None);
    ensure!(
        agy_ev.icon == Icon::ShieldAlert
            && agy_ev.tone == Tone::Attention
            && agy_ev.headline == "Permission required"
            && agy_ev.detail.as_deref() == Some("Allow command? · git status"),
        "blocked agy standalone terminal describe mismatch: {agy_ev:?}"
    );
    let sh_rows = canban_notifications::overview_at(&sh_snap, world.now_ms());
    ensure!(
        running_agents_count_from(&sh_snap, &sh_rows, &sh_entries, Some(&pid_local)) == 1,
        "expected exactly 1 running standalone agent (claude) in local project"
    );

    // =========================================================================
    // 9. Real UI Event-Batch Classification, Side-Channel Guards & Draft Error Watch.
    // =========================================================================
    let real_backend_events: Vec<BackendEvent> = world
        .drain_client_events()
        .into_iter()
        .map(BackendEvent::from_client_event)
        .collect();
    ensure!(
        !real_backend_events.is_empty(),
        "expected real MultiHostClient ClientEvents during desktop scenario"
    );
    let real_plan = plan_backend_events(real_backend_events, true);
    ensure!(
        real_plan.refresh_action != BackendRefreshAction::None,
        "real mixed ClientEvents must schedule a refresh action: {real_plan:?}"
    );

    let host_ev = |host: &str, topic: &'static str| BackendEvent::Host {
        host_id: host.into(),
        event: AppEvent::Changed {
            topic,
            card_id: None,
        },
    };
    ensure!(!is_runtime_only_event_batch(&[]));
    ensure!(is_runtime_only_event_batch(&[host_ev(
        "local",
        "terminals"
    )]));
    ensure!(is_runtime_only_event_batch(&[host_ev("local", "reclaim")]));
    ensure!(is_runtime_only_event_batch(&[
        host_ev("local", "terminals"),
        host_ev("local", "reclaim"),
    ]));
    for non_rt in [
        vec![
            host_ev("local", "terminals"),
            host_ev("local", "application"),
        ],
        vec![host_ev("local", "application")],
        vec![host_ev("local", "review")],
        vec![host_ev("local", "github")],
        vec![host_ev("local", "resync")],
        vec![host_ev("local", "runtime")],
        vec![BackendEvent::UtilitiesChanged {
            host_id: "local".into(),
            state: json!({}),
        }],
    ] {
        ensure!(
            !is_runtime_only_event_batch(&non_rt),
            "batch must not classify as runtime-only: {non_rt:?}"
        );
    }

    // Side-channel routing & optimistic pending guards (`UpdateChanged`, `UtilitiesChanged`, `UsageChanged`).
    let side_plan = plan_backend_events(
        vec![
            BackendEvent::UpdateChanged {
                host_id: "remote-a".into(),
                state: json!({"state": {"phase": "ignored"}}),
            },
            BackendEvent::UpdateChanged {
                host_id: "local".into(),
                state: json!({"state": {"phase": "downloading", "progress": 60}}),
            },
            BackendEvent::UtilitiesChanged {
                host_id: "remote-a".into(),
                state: json!({"preferences": {"theme": "ignored"}}),
            },
            BackendEvent::UtilitiesChanged {
                host_id: "local".into(),
                state: json!({"preferences": {"theme": "nord"}}),
            },
            BackendEvent::UsageChanged {
                host_id: "other-host".into(),
                state: json!({"readings": [{"provider": "ignored"}]}),
            },
            BackendEvent::UsageChanged {
                host_id: "local".into(),
                state: json!({"readings": [{"provider": "codex", "used": 17}]}),
            },
        ],
        true,
    );
    ensure!(
        side_plan.local_update_pushes.len() == 1
            && side_plan.local_update_pushes[0]["state"]["phase"] == "downloading"
            && side_plan.local_utility_pushes.len() == 1
            && side_plan.local_utility_pushes[0]["preferences"]["theme"] == "nord"
            && side_plan.usage_pushes.len() == 2
            && side_plan.refresh_action == BackendRefreshAction::None,
        "side-channel event plan mismatch: {side_plan:?}"
    );
    ensure!(should_apply_utilities_push(&BTreeSet::new()));
    ensure!(!should_apply_utilities_push(&BTreeSet::from([
        "utilities.configure"
    ])));
    ensure!(should_apply_usage_push("local", "local"));
    ensure!(!should_apply_usage_push("local", "other-host"));
    ensure!(!should_apply_usage_push("", ""));
    ensure!(
        !should_apply_usage_response(
            &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}, {"provider": "agy"}], "updated_at": 2000, "busy": false}),
            &json!({"host_id": "remote-a", "readings": [], "updated_at": null, "busy": true}),
            "remote-a",
            "remote-a",
        ),
        "in-flight busy-empty response must not clobber populated usage readings"
    );
    ensure!(
        should_apply_usage_response(
            &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}], "updated_at": 2000, "busy": false}),
            &json!({"host_id": "remote-a", "readings": [], "updated_at": 2500, "busy": true}),
            "remote-a",
            "remote-a",
        ),
        "newer pruned UsageChanged push (updated_at > cur_ts) must apply even while busy=true"
    );
    ensure!(
        !should_apply_usage_response(
            &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}], "updated_at": 2000, "busy": false}),
            &json!({"host_id": "remote-a", "readings": [], "updated_at": 1500, "busy": false}),
            "remote-a",
            "remote-a",
        ),
        "older updated_at payload must not overwrite newer usage readings"
    );
    ensure!(
        should_apply_usage_response(
            &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}], "updated_at": 2000, "busy": false}),
            &json!({"host_id": "remote-a", "readings": [], "updated_at": 3000, "busy": false}),
            "remote-a",
            "remote-a",
        ),
        "newer completed empty probe (signed out) must clear prior usage readings"
    );
    let resync_plan = plan_backend_events(
        vec![
            BackendEvent::Host {
                host_id: "local".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            },
            BackendEvent::Host {
                host_id: "remote-a".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            },
            BackendEvent::Host {
                host_id: "remote-a".into(),
                event: AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                },
            },
        ],
        true,
    );
    ensure!(
        resync_plan.usage_resync_hosts == vec!["local".to_owned(), "remote-a".to_owned()],
        "resync events must collect deduplicated usage_resync_hosts for local and remote hosts: {:?}",
        resync_plan.usage_resync_hosts
    );

    // Deterministic end-to-end `usage.refresh` probe via SimExec covering enabled-runtime
    // gating for Codex/Claude/Antigravity, `agy usage --json` (Gemini weekly summary, disabled
    // 3p-5h bucket, stale timeout, logout, and uninstalled skip), immediate pruning on
    // `toggle_agent` (even while role identities like `developer` keep `preset: "codex"`), and
    // skipping all probes when all three providers are disabled.
    let local_exec = world
        .exec_runner("local-server")
        .context("missing local-server SimExec")?;
    local_exec.register_executable("agy", "/sim/bin/agy");
    let agy_usage_ok_stdout = serde_json::to_vec(&json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.3142279386520386,
                                "reset_time": "2026-12-19T22:19:43Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.8200648427009583,
                                "reset_time": "2026-12-17T18:35:15Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0,
                                "reset_time": "2026-12-19T00:15:42Z"
                            },
                            {
                                "id": "3p-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "disabled": true,
                                "remaining_fraction": 1
                            }
                        ]
                    }
                ]
            }
        }
    }))?;
    local_exec.set_usage_python_response(Ok(canban_exec::ExecOutput {
        status_code: 0,
        stdout: serde_json::to_vec(&json!([
            {
                "provider": "codex",
                "account": "eng@example.com",
                "auth": "present",
                "windows": [
                    {"name": "Weekly", "used": 41.0, "remaining": 59.0, "resets_at": "2026-12-20T00:00:00Z"}
                ],
                "error": null
            },
            {
                "provider": "claude",
                "account": "eng@example.com",
                "auth": "present",
                "windows": [
                    {"name": "Session", "used": 35.0, "remaining": 65.0, "resets_at": "2026-12-18T05:00:00Z"}
                ],
                "error": null
            }
        ]))?,
        stderr: Vec::new(),
    }));
    local_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
        status_code: 0,
        stdout: agy_usage_ok_stdout.clone(),
        stderr: Vec::new(),
    }));

    // Cold-start `sync_initial_config` check on `remote-a` BEFORE any `usage.status`/`refresh`:
    // toggling `agy` on must immediately detect disabled -> enabled and spawn `agy usage --json`.
    let remote_a_exec = world
        .exec_runner("remote-a")
        .context("missing remote-a SimExec")?;
    remote_a_exec.register_executable("agy", "/sim/bin/agy");
    remote_a_exec.set_usage_python_response(Ok(canban_exec::ExecOutput {
        status_code: 0,
        stdout: b"[]".to_vec(),
        stderr: Vec::new(),
    }));
    remote_a_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
        status_code: 0,
        stdout: agy_usage_ok_stdout.clone(),
        stderr: Vec::new(),
    }));
    remote_a_exec.clear_recorded_commands();
    world.client_call(
        "config.agents.save",
        json!({
            "host_id": "remote-a",
            "op": "toggle_agent",
            "id": "agy",
            "enabled": true,
        }),
        None,
    )?;
    let cold_start_cmds = remote_a_exec.recorded_commands();
    ensure!(
        cold_start_cmds
            .iter()
            .any(|c| c.program.ends_with("agy") && c.args == vec!["usage", "--json"]),
        "cold-start toggle_agent(agy=true) before any usage RPC must spawn agy usage --json (sync_initial_config): {cold_start_cmds:?}"
    );
    // Restore remote-a agy to disabled.
    world.client_call(
        "config.agents.save",
        json!({
            "host_id": "remote-a",
            "op": "toggle_agent",
            "id": "agy",
            "enabled": false,
        }),
        None,
    )?;

    // Default config has codex + claude enabled and agy NOT enabled: `usage.refresh` must NOT
    // spawn `agy usage --json` and must NOT return an `agy` reading.
    local_exec.clear_recorded_commands();
    let default_usage_res =
        world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    let default_rows = default_usage_res["readings"]
        .as_array()
        .context("default usage.refresh must return readings array")?;
    ensure!(
        default_rows.iter().any(|r| r["provider"] == "codex")
            && default_rows.iter().any(|r| r["provider"] == "claude")
            && default_rows.iter().all(|r| r["provider"] != "agy"),
        "default config with agy disabled must return codex/claude only: {default_usage_res:?}"
    );
    let default_cmds = local_exec.recorded_commands();
    ensure!(
        default_cmds.iter().all(|c| {
            !c.program.ends_with("agy")
                && !(c.args.first().map(String::as_str) == Some("usage")
                    && c.args.get(1).map(String::as_str) == Some("--json"))
        }),
        "agy usage --json must not be spawned when agy runtime is disabled: {default_cmds:?}"
    );
    ensure!(
        default_cmds.iter().any(|c| {
            c.program.ends_with("python3")
                && c.args
                    .iter()
                    .skip(2)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    == vec!["codex", "claude"]
        }),
        "python usage probe must request only enabled providers [codex, claude]: {default_cmds:?}"
    );

    // Enabling `agy` via `config.agents.save` must immediately bypass the 10m cooldown and
    // 10s request spacing to probe `agy` and populate its reading.
    local_exec.clear_recorded_commands();
    world.client_call(
        "config.agents.save",
        json!({
            "host_id": "local",
            "op": "toggle_agent",
            "id": "agy",
            "enabled": true,
        }),
        None,
    )?;
    let after_enable_cmds = local_exec.recorded_commands();
    ensure!(
        after_enable_cmds
            .iter()
            .any(|c| c.program.ends_with("agy") && c.args == vec!["usage", "--json"]),
        "enabling agy must trigger an immediate agy usage probe bypassing cooldown/spacing: {after_enable_cmds:?}"
    );

    let usage_res = world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
    let usage_rows = usage_res["readings"]
        .as_array()
        .context("usage.status must return readings array")?;
    let agy_row = usage_rows
        .iter()
        .find(|r| r["provider"] == "agy")
        .context("usage.status missing agy provider reading after enabling agy")?;
    let agy_windows = agy_row["windows"]
        .as_array()
        .context("agy reading missing windows")?;
    ensure!(
        agy_windows.len() == 4
            && agy_windows[0]["id"] == "gemini-weekly"
            && agy_windows[0]["name"] == "Gemini · Weekly"
            && agy_windows[0]["remaining"] == 31.42
            && agy_windows[0]["used"] == 68.58
            && agy_windows[0]["summary"] == true
            && agy_windows[1]["id"] == "gemini-5h"
            && agy_windows[1]["remaining"] == 82.01
            && agy_windows[1].get("summary").is_none()
            && agy_windows[2]["id"] == "3p-weekly"
            && agy_windows[2]["remaining"] == 0.0
            && agy_windows[3]["id"] == "3p-5h"
            && agy_windows[3]["disabled"] == true
            && agy_windows[3].get("remaining").is_none()
            && agy_windows[3].get("used").is_none(),
        "unexpected agy usage windows: {agy_windows:?}"
    );
    // 2026-12-17T16:00:00Z
    let tip_now = 1_797_523_200_u64;
    let agy_tip = canban_ui::utilities::usage_tooltip_lines(std::slice::from_ref(agy_row), tip_now);
    ensure!(
        agy_tip
            == vec![
                "Gemini · Weekly: 31% left · 3d",
                "Gemini · 5h: 82% left · 3h",
                "Claude/GPT · Weekly: 0% left · 2d",
                "Claude/GPT · 5h: Disabled",
            ],
        "unexpected agy hover tooltip lines: {agy_tip:?}"
    );
    let codex_row = usage_rows
        .iter()
        .find(|r| r["provider"] == "codex")
        .context("usage.status missing codex provider reading")?;
    let codex_tip =
        canban_ui::utilities::usage_tooltip_lines(std::slice::from_ref(codex_row), tip_now);
    ensure!(
        codex_tip == vec!["Weekly: 59% left · 3d"],
        "unexpected codex hover tooltip lines: {codex_tip:?}"
    );

    // Transient timeout preserves prior agy reading as stale without dropping codex/claude.
    world.advance(Duration::from_secs(11))?;
    local_exec.set_agy_usage_response(Err("Command timed out after 20s".into()));
    let stale_res = world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    let stale_agy = stale_res["readings"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["provider"] == "agy"))
        .context("timed-out agy probe must preserve previous reading as stale")?;
    ensure!(
        stale_agy["stale"] == true
            && stale_agy["error"] == "Usage request timed out"
            && stale_agy["windows"][0]["remaining"] == 31.42,
        "unexpected stale agy reading: {stale_agy:?}"
    );

    // Signed-out CLI error hides agy cleanly (auth: none).
    world.advance(Duration::from_secs(11))?;
    local_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
        status_code: 1,
        stdout: Vec::new(),
        stderr: b"Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.\n".to_vec(),
    }));
    let signed_out_res = world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    ensure!(
        signed_out_res["readings"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "agy")
                && rows.iter().any(|r| r["provider"] == "codex")),
        "signed-out agy must be hidden while codex remains: {signed_out_res:?}"
    );

    // Missing agy executable skips CLI invocation cleanly.
    world.advance(Duration::from_secs(11))?;
    local_exec.unregister_executable("agy");
    let uninstalled_res =
        world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    ensure!(
        uninstalled_res["readings"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "agy")),
        "uninstalled agy must stay hidden: {uninstalled_res:?}"
    );

    // Disabling `codex` (even while built-in `developer` identity still has `preset: "codex"`)
    // must immediately prune `codex` from `usage.status`, publish `UsageChanged`, and omit
    // `"codex"` from subsequent Python usage probes.
    local_exec.register_executable("agy", "/sim/bin/agy");
    local_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
        status_code: 0,
        stdout: agy_usage_ok_stdout,
        stderr: Vec::new(),
    }));
    world.advance(Duration::from_secs(11))?;
    let restored_all = world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    ensure!(
        restored_all["readings"].as_array().is_some_and(|rows| rows
            .iter()
            .any(|r| r["provider"] == "codex")
            && rows.iter().any(|r| r["provider"] == "claude")
            && rows.iter().any(|r| r["provider"] == "agy")),
        "expected all three providers before disabling codex: {restored_all:?}"
    );
    let _ = world.drain_client_events();
    let disabled_codex_cfg = world.client_call(
        "config.agents.save",
        json!({
            "host_id": "local",
            "op": "toggle_agent",
            "id": "codex",
            "enabled": false,
        }),
        None,
    )?;
    ensure!(
        disabled_codex_cfg["runtimes"]
            .as_array()
            .is_some_and(|rts| {
                rts.iter()
                    .all(|r| !canban_types::is_legacy_role_id(r["id"].as_str().unwrap_or("")))
                    && rts
                        .iter()
                        .any(|r| r["id"] == "codex" && r["enabled"] == false)
            })
            && disabled_codex_cfg["default_acp_agent"] != "codex",
        "disabling codex must keep legacy identities absent, mark codex disabled, and shift default_acp_agent away from codex: {disabled_codex_cfg:?}"
    );
    let after_disable_codex =
        world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
    ensure!(
        after_disable_codex["readings"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                && rows.iter().any(|r| r["provider"] == "claude")
                && rows.iter().any(|r| r["provider"] == "agy")),
        "disabling codex must immediately prune codex from usage.status while keeping claude/agy: {after_disable_codex:?}"
    );
    world.advance(Duration::from_millis(100))?;
    let saw_pruned_push = world.drain_client_events().into_iter().any(|ev| {
        matches!(
            ev,
            canban_client::ClientEvent::UsageChanged { host_id, state }
                if host_id == "local"
                    && state["readings"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                            && rows.iter().any(|r| r["provider"] == "claude"))
        )
    });
    ensure!(
        saw_pruned_push,
        "disabling codex must immediately publish UsageChanged without codex"
    );
    world.advance(Duration::from_secs(11))?;
    local_exec.clear_recorded_commands();
    let claude_agy_only =
        world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    ensure!(
        claude_agy_only["readings"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                && rows.iter().any(|r| r["provider"] == "claude")
                && rows.iter().any(|r| r["provider"] == "agy")),
        "usage.refresh with codex disabled must return claude + agy only: {claude_agy_only:?}"
    );
    let claude_only_cmds = local_exec.recorded_commands();
    ensure!(
        claude_only_cmds.iter().any(|c| {
            c.program.ends_with("python3")
                && c.args
                    .iter()
                    .skip(2)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    == vec!["claude"]
        }),
        "python usage probe must only pass enabled provider [claude] when codex is disabled: {claude_only_cmds:?}"
    );

    // Only-`agy` enabled (`codex=false`, `claude=false`, `agy=true`) must skip `python3`
    // completely while still probing `agy usage --json`.
    world.client_call(
        "config.agents.save",
        json!({
            "host_id": "local",
            "op": "toggle_agent",
            "id": "claude",
            "enabled": false,
        }),
        None,
    )?;
    world.advance(Duration::from_secs(11))?;
    local_exec.clear_recorded_commands();
    let agy_only_refresh =
        world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    let agy_only_cmds = local_exec.recorded_commands();
    ensure!(
        agy_only_refresh["readings"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1 && rows[0]["provider"] == "agy")
            && agy_only_cmds
                .iter()
                .any(|c| c.program.ends_with("agy") && c.args == vec!["usage", "--json"])
            && agy_only_cmds
                .iter()
                .all(|c| !c.program.ends_with("python3")),
        "only-agy enabled must spawn agy usage --json without spawning python3: res={agy_only_refresh:?} cmds={agy_only_cmds:?}"
    );

    // Disabling the remaining provider (`agy`) must immediately clear cached readings
    // and skip both Python and agy probes completely.
    world.client_call(
        "config.agents.save",
        json!({
            "host_id": "local",
            "op": "toggle_agent",
            "id": "agy",
            "enabled": false,
        }),
        None,
    )?;
    let all_disabled_status =
        world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
    ensure!(
        all_disabled_status["readings"]
            .as_array()
            .is_some_and(|rows| rows.is_empty()),
        "disabling all usage providers must clear cached readings immediately: {all_disabled_status:?}"
    );
    world.advance(Duration::from_secs(11))?;
    local_exec.clear_recorded_commands();
    let all_disabled_refresh =
        world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
    ensure!(
        all_disabled_refresh["readings"]
            .as_array()
            .is_some_and(|rows| rows.is_empty()),
        "usage.refresh with all providers disabled must stay empty: {all_disabled_refresh:?}"
    );
    let all_disabled_cmds = local_exec.recorded_commands();
    ensure!(
        all_disabled_cmds.is_empty(),
        "usage.refresh with all providers disabled must not spawn python3 or agy: {all_disabled_cmds:?}"
    );

    // Restore default enabled runtimes (codex + claude enabled, agy disabled) and verify
    // `config.reload` also invokes `on_config_changed` to prune disabled providers.
    world.client_call(
        "config.agents.save",
        json!({
            "host_id": "local",
            "op": "toggle_agent",
            "id": "codex",
            "enabled": true,
        }),
        None,
    )?;
    world.client_call(
        "config.agents.save",
        json!({
            "host_id": "local",
            "op": "toggle_agent",
            "id": "claude",
            "enabled": true,
        }),
        None,
    )?;
    let local_agents_path = world
        .server("local-server")
        .context("missing local-server")?
        .home
        .join("config/agents.json");
    let orig_agents_bytes = std::fs::read(&local_agents_path)?;
    let mut reloaded_cfg: canban_types::Config = serde_json::from_slice(&orig_agents_bytes)?;
    for r in &mut reloaded_cfg.runtimes {
        if !r.is_identity() && r.id == "codex" {
            r.enabled = false;
        }
    }
    std::fs::write(
        &local_agents_path,
        serde_json::to_vec_pretty(&reloaded_cfg)?,
    )?;
    world.client_call("config.reload", json!({ "host_id": "local" }), None)?;
    let after_reload_status =
        world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
    ensure!(
        after_reload_status["readings"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                && rows.iter().any(|r| r["provider"] == "claude")),
        "config.reload disabling codex must immediately prune codex from usage.status: {after_reload_status:?}"
    );
    std::fs::write(&local_agents_path, &orig_agents_bytes)?;
    world.client_call("config.reload", json!({ "host_id": "local" }), None)?;

    // `global_env_sync`-only bumps env_sync_epoch without refreshing; `resync` sets all flags;
    // runtime-only escalates to Full when `!snapshot_ready`.
    let env_only_plan = plan_backend_events(vec![host_ev("local", "global_env_sync")], true);
    ensure!(
        env_only_plan.bump_env_sync_epoch
            && env_only_plan.refresh_action == BackendRefreshAction::None
    );
    let rt_ready_plan = plan_backend_events(vec![host_ev("local", "terminals")], true);
    ensure!(rt_ready_plan.refresh_action == BackendRefreshAction::Runtime);
    let rt_unready_plan = plan_backend_events(vec![host_ev("local", "terminals")], false);
    ensure!(rt_unready_plan.refresh_action == BackendRefreshAction::Full);
    let resync_plan = plan_backend_events(vec![host_ev("local", "resync")], true);
    ensure!(
        resync_plan.notification_resync
            && resync_plan.refresh_local_side_channels
            && resync_plan.bump_github_epoch
            && resync_plan.bump_env_sync_epoch
            && resync_plan.refresh_action == BackendRefreshAction::Full
    );

    // Draft persistence error watch wakes subscribers immediately without polling.
    let mut draft_err_rx = canban_ui::drafts::persistence::subscribe_error_epoch();
    let before_err_epoch = *draft_err_rx.borrow();
    canban_ui::drafts::persistence::bump_error_epoch();
    ensure!(
        draft_err_rx.has_changed().unwrap_or(false)
            && *draft_err_rx.borrow_and_update() > before_err_epoch,
        "drafts::persistence error watch must wake consumer immediately on bump"
    );

    // 9. Legacy `assignee` RPC tolerance in Shadow UI `CommittedWrites` + `default_card_terminal` ranking.
    {
        let proj_card = world.client_call(
            "card.create",
            canban_ui::with_ui_projection(
                "card.create",
                json!({
                    "project_id": pid_local,
                    "title": "Shadow UI Legacy Assignee Card",
                    "assignee": "developer",
                }),
            ),
            Some(&pid_local),
        )?;
        ensure!(
            proj_card.get("assignee").is_none(),
            "Legacy assignee must not persist on card.create: {proj_card}"
        );
        let proj_cid = proj_card["id"].as_str().unwrap().to_owned();
        let proj_rev = proj_card["revision"].as_u64().unwrap();
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.create", "local", &proj_card);
        let mut cw = canban_ui::presenter::CommittedWrites::default();
        cw.record("card.create", &proj_card, "local");
        let mut base_snap = world.client_merged_snapshot()?;
        cw.reconcile(&mut base_snap);
        ensure!(
            base_snap
                .cards
                .iter()
                .find(|c| c.id == proj_cid)
                .is_some_and(|c| c.title == "Shadow UI Legacy Assignee Card"),
            "CommittedWrites card.create projection lost title"
        );

        let updated_card = world.client_call(
            "card.update",
            canban_ui::with_ui_projection(
                "card.update",
                json!({
                    "card_id": proj_cid,
                    "revision": proj_rev,
                    "title": "Shadow UI Updated Title",
                    "assignee": "reviewer",
                }),
            ),
            Some(&pid_local),
        )?;
        ensure!(
            updated_card.get("assignee").is_none(),
            "Legacy assignee must not persist on card.update: {updated_card}"
        );
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.update", "local", &updated_card);
        cw.record("card.update", &updated_card, "local");
        cw.reconcile(&mut base_snap);
        ensure!(
            base_snap
                .cards
                .iter()
                .find(|c| c.id == proj_cid)
                .is_some_and(|c| c.title == "Shadow UI Updated Title"),
            "CommittedWrites card.update projection lost updated title"
        );

        // `default_card_terminal` prioritizes working/running Agent (`reviewer` fixture) over shell & idle `developer` fixture.
        let mut tab_snap = Snapshot {
            projects: base_snap.projects.clone(),
            cards: vec![serde_json::from_value(json!({
                "id": "sim-tab-card",
                "project_id": pid_local,
                "number": 900,
                "title": "Tab Ranking Card",
                "body": "",
                "stage": "review",
                "assignee": "developer",
                "revision": 1,
                "created_at": 1
            }))?],
            terminals: serde_json::from_value(json!([
                {
                    "id": "sim-tab-shell",
                    "number": 1,
                    "origin_card_id": "sim-tab-card",
                    "runtime": { "core_id": "core", "state": "running", "connection": "connected", "terminal": "pty-s" },
                    "created_at": 1
                },
                {
                    "id": "sim-tab-card:developer",
                    "conversation_id": "sim-tab-card:developer",
                    "number": 2,
                    "origin_card_id": "sim-tab-card",
                    "runtime": { "core_id": "core", "state": "finished", "connection": "disconnected" },
                    "agent": {
                        "id": "sim-tab-card:developer",
                        "card_id": "sim-tab-card",
                        "project_id": pid_local,
                        "number": 2,
                        "profile": { "id": "developer", "name": "Developer", "provider": "codex", "command": ["codex"] },
                        "prompt": "dev",
                        "state": "completed",
                        "core_id": "core",
                        "created_at": 2
                    },
                    "created_at": 2
                },
                {
                    "id": "sim-tab-card:reviewer",
                    "conversation_id": "sim-tab-card:reviewer",
                    "number": 3,
                    "origin_card_id": "sim-tab-card",
                    "runtime": { "core_id": "core", "state": "running", "connection": "connected", "terminal": "pty-r", "agent_status": "working" },
                    "agent": {
                        "id": "sim-tab-card:reviewer",
                        "card_id": "sim-tab-card",
                        "project_id": pid_local,
                        "number": 3,
                        "profile": { "id": "reviewer", "name": "Reviewer", "provider": "claude", "command": ["claude"] },
                        "prompt": "review",
                        "state": "running",
                        "connection_state": "connected",
                        "core_id": "core",
                        "terminal": "pty-r",
                        "created_at": 3
                    },
                    "created_at": 3
                }
            ]))?,
            ..Default::default()
        };
        ensure!(
            canban_ui::terminals::default_card_terminal(&tab_snap, "sim-tab-card", None).as_deref()
                == Some("sim-tab-card:reviewer"),
            "Expected default_card_terminal to prefer working reviewer fixture over shell & idle developer fixture"
        );
        ensure!(
            canban_ui::terminals::default_card_terminal(
                &tab_snap,
                "sim-tab-card",
                Some("sim-tab-shell"),
            )
            .as_deref()
                == Some("sim-tab-shell"),
            "Expected default_card_terminal to honor still-live recent tab override"
        );
        // When the running reviewer fixture finishes, live shell falls ahead of non-live idle history.
        tab_snap.terminals.pop();
        ensure!(
            canban_ui::terminals::default_card_terminal(&tab_snap, "sim-tab-card", None).as_deref()
                == Some("sim-tab-shell")
        );
    }
    world.hit("client_pages.ui_event_batch_checked");

    Ok([id_plain, id_claude, id_agy])
}
