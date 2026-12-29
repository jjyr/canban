//! Retained unit tests for `crates/ui/src/insights/model`.

use super::runs::boundary;
use super::*;
use canban_types::{
    ActivityDetail, ActivityKind, ActivitySegment, Card, Delivery, Event, MergeBatch,
    MergeBatchItem, Project, RuntimeConfig, Snapshot, TerminalEntry, Workflow,
};
use chrono::{Duration, FixedOffset, TimeZone};
use serde_json::json;
use std::collections::BTreeMap;

fn tz_plus_8() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

fn ts_utc8(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> u64 {
    tz_plus_8()
        .with_ymd_and_hms(y, m, d, hh, mm, 0)
        .single()
        .unwrap()
        .timestamp_millis() as u64
}

fn sample_project(id: &str, name: &str) -> Project {
    Project {
        id: id.into(),
        name: name.into(),
        directory: format!("/tmp/{id}"),
        github: None,
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: BTreeMap::new(),
        tags: Vec::new(),
        workflow: Workflow::default(),
        target_branch: Some("main".into()),
        autopilot_card_cap: None,
        created_at: 1,
    }
}

fn sample_card(id: &str, project_id: &str, number: u64, created_at: u64) -> Card {
    serde_json::from_value(json!({
        "id": id,
        "project_id": project_id,
        "number": number,
        "title": format!("Card #{number}"),
        "body": "",
        "stage": "develop",
        "revision": 1,
        "created_at": created_at,
    }))
    .unwrap()
}

#[test]
fn empty_snapshot_produces_clean_zero_metrics() {
    let snap = Snapshot::default();
    let now = ts_utc8(2026, 11, 15, 18, 0);
    let dash = compute(&snap, &[], None, RangeWindow::Days30, now, &tz_plus_8());
    assert_eq!(dash.merged_total, 0);
    assert_eq!(dash.scheduled_total, 0);
    assert_eq!(dash.created_total, 0);
    assert_eq!(dash.net_wip_delta, 0);
    assert_eq!(dash.success_rate_pct, None);
    assert_eq!(dash.median_lead_time_ms, None);
    assert_eq!(dash.median_queue_wait_ms, None);
    assert_eq!(dash.days.len(), 30);
    assert_eq!(dash.heatmap_weeks.len(), 53);
    assert!(!dash.has_any_history);
}

#[test]
fn counts_only_merged_cards_and_excludes_unmerged_archived_or_removed_cards() {
    let mut snap = Snapshot::default();
    snap.projects.push(sample_project("p1", "Canban"));
    let now = ts_utc8(2026, 11, 15, 20, 0);

    let mut c_local = sample_card("c-local", "p1", 1, ts_utc8(2026, 11, 14, 10, 0));
    c_local.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "abc1234".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:c-local".into(),
        merged_at: ts_utc8(2026, 11, 15, 11, 0),
    });
    c_local.archived_at = Some(ts_utc8(2026, 11, 15, 11, 0));
    snap.cards.push(c_local);

    let mut c_pr = sample_card("c-pr", "p1", 2, ts_utc8(2026, 11, 13, 9, 0));
    c_pr.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "def5678".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "github:jjyr/canban#42".into(),
        merged_at: ts_utc8(2026, 11, 15, 0, 30),
    });
    snap.cards.push(c_pr);

    let mut c_archived_unmerged = sample_card("c-unmerged", "p1", 3, ts_utc8(2026, 11, 15, 9, 0));
    c_archived_unmerged.archived_at = Some(ts_utc8(2026, 11, 15, 14, 0));
    snap.cards.push(c_archived_unmerged);

    let mut c_removed = sample_card("c-removed", "p1", 4, ts_utc8(2026, 11, 15, 9, 0));
    c_removed.removed_at = Some(ts_utc8(2026, 11, 15, 15, 0));
    c_removed.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "000".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:removed".into(),
        merged_at: ts_utc8(2026, 11, 15, 12, 0),
    });
    snap.cards.push(c_removed);

    let mut c_manual = sample_card("c-manual", "p1", 5, ts_utc8(2026, 11, 15, 10, 0));
    c_manual.resolution = Some(canban_types::CardResolution {
        resolved_at: ts_utc8(2026, 11, 15, 13, 0),
        kind: "manual".into(),
        reason: Some("Duplicate".into()),
        actor: "user".into(),
    });
    snap.cards.push(c_manual);

    let dash = compute(&snap, &[], None, RangeWindow::Days7, now, &tz_plus_8());
    assert_eq!(dash.merged_total, 3);
    assert_eq!(dash.local_merges, 1);
    assert_eq!(dash.pr_merges, 1);
    assert_eq!(dash.manual_resolutions, 1);
    assert_eq!(dash.created_total, 4);
    assert_eq!(dash.net_wip_delta, 1);
    assert_eq!(dash.pipeline.active_wip, 0);

    let today_bucket = dash.days.last().unwrap();
    assert_eq!(today_bucket.date_key, "2026-11-15");
    assert_eq!(today_bucket.merged_cards, 3);
    assert_eq!(today_bucket.local_merges, 1);
    assert_eq!(today_bucket.pr_merges, 1);
    assert_eq!(today_bucket.manual_resolutions, 1);
}

#[test]
fn excludes_initial_sync_cards_by_default_and_can_include_when_toggled() {
    let mut snap = Snapshot::default();
    snap.projects.push(sample_project("p1", "Fiber"));
    let now = ts_utc8(2026, 11, 18, 18, 0);

    let c_organic = sample_card("c-org", "p1", 1, ts_utc8(2026, 11, 18, 10, 0));
    let c_sync = sample_card("c-sync", "p1", 2, ts_utc8(2026, 11, 18, 10, 5));
    snap.cards.extend([c_organic, c_sync]);
    let events = vec![Event {
        id: "ev-sync".into(),
        project_id: "p1".into(),
        card_id: "c-sync".into(),
        sequence: 1,
        kind: "card.created".into(),
        actor: "github".into(),
        message: "Card created".into(),
        data: json!({"initial_sync": true, "source_kind": "github.issue", "origin": "github"}),
        created_at: ts_utc8(2026, 11, 18, 10, 5),
    }];

    let default_dash = compute(&snap, &events, None, RangeWindow::Today, now, &tz_plus_8());
    assert_eq!(default_dash.created_total, 1);
    assert_eq!(default_dash.initial_sync_period, 1);
    assert_eq!(default_dash.intake.initial_sync, 1);
    assert_eq!(default_dash.intake.local_manual, 1);

    let mut opts = ViewOptions::with_now(now);
    opts.hourly_metric = ActivityMetric::Created;
    opts.exclude_initial_sync = false;
    let inclusive = compute_dashboard(
        &snap,
        &events,
        &ActivityInput::default(),
        None,
        &tz_plus_8(),
        &[],
        opts,
    );
    assert_eq!(inclusive.created_total, 2);
}

#[test]
fn separates_queue_wait_per_provider_and_computes_weekly_wow_trajectory() {
    let mut snap = Snapshot::default();
    snap.projects.push(sample_project("p1", "Canban"));
    let now = ts_utc8(2026, 11, 18, 18, 0);

    let mut c_prev = sample_card("c-prev", "p1", 1, ts_utc8(2026, 11, 10, 9, 0));
    c_prev.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "prev1".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:prev".into(),
        merged_at: ts_utc8(2026, 11, 10, 12, 0),
    });
    snap.cards.push(c_prev);
    let mut events = vec![
        Event {
            id: "ep-1".into(),
            project_id: "p1".into(),
            card_id: "c-prev".into(),
            sequence: 1,
            kind: "execution.started".into(),
            actor: "system".into(),
            message: String::new(),
            data: json!({"terminal_id": "c-prev:merger", "run_number": 1}),
            created_at: ts_utc8(2026, 11, 10, 10, 0),
        },
        Event {
            id: "ep-2".into(),
            project_id: "p1".into(),
            card_id: "c-prev".into(),
            sequence: 2,
            kind: "execution.input_required".into(),
            actor: "herdr".into(),
            message: String::new(),
            data: json!({"terminal_id": "c-prev:merger"}),
            created_at: ts_utc8(2026, 11, 10, 10, 30),
        },
        Event {
            id: "ep-3".into(),
            project_id: "p1".into(),
            card_id: "c-prev".into(),
            sequence: 3,
            kind: "execution.reported".into(),
            actor: "agent:merger".into(),
            message: String::new(),
            data: json!({"terminal_id": "c-prev:merger", "run_number": 1, "state": "completed"}),
            created_at: ts_utc8(2026, 11, 10, 11, 50),
        },
    ];

    for (idx, d, prov, q_sec) in [(2u64, 17u32, "codex", 10u64), (3u64, 18u32, "agy", 40u64)] {
        let cid = format!("c-{idx}");
        let mut c = sample_card(&cid, "p1", idx, ts_utc8(2026, 11, d, 9, 0));
        c.delivery = Some(Delivery {
            target_branch: "main".into(),
            commit: format!("sha{idx}"),
            base_commit: None,
            strategy: None,
            batch_id: None,
            request_key: format!("merge:{cid}"),
            merged_at: ts_utc8(2026, 11, d, 10, 30),
        });
        snap.cards.push(c);
        let tid = format!("{cid}:merger");
        let q_at = ts_utc8(2026, 11, d, 10, 0) - q_sec * 1_000;
        let s_at = ts_utc8(2026, 11, d, 10, 0);
        events.extend([
            Event {
                id: format!("eq-{idx}"),
                project_id: "p1".into(),
                card_id: cid.clone(),
                sequence: 1,
                kind: "execution.queued".into(),
                actor: "system".into(),
                message: String::new(),
                data: json!({"terminal_id": tid, "run_number": 1}),
                created_at: q_at,
            },
            Event {
                id: format!("es-{idx}"),
                project_id: "p1".into(),
                card_id: cid.clone(),
                sequence: 2,
                kind: "execution.started".into(),
                actor: "system".into(),
                message: String::new(),
                data: json!({"terminal_id": tid, "run_number": 1}),
                created_at: s_at,
            },
            Event {
                id: format!("er-{idx}"),
                project_id: "p1".into(),
                card_id: cid.clone(),
                sequence: 3,
                kind: "execution.reported".into(),
                actor: "agent:merger".into(),
                message: String::new(),
                data: json!({"terminal_id": tid, "run_number": 1, "state": "completed"}),
                created_at: s_at + 20 * 60_000,
            },
        ]);
        let entry: TerminalEntry = serde_json::from_value(json!({
            "id": tid,
            "number": idx,
            "name": "merger",
            "created_at": q_at,
            "origin_project_id": "p1",
            "agent": {
                "project_id": "p1",
                "card_id": cid,
                "number": 1,
                "stage": "review",
                "state": "completed",
                "started_at": s_at,
                "updated_at": s_at + 20 * 60_000,
                "completed_at": s_at + 20 * 60_000,
                "connection_state": "closed",
                "profile": {
                    "id": "merger",
                    "preset": prov,
                    "argv": [prov],
                    "exit": {"type": "manual"},
                    "role_instruction": "",
                    "session_instruction": ""
                }
            }
        }))
        .unwrap();
        snap.terminals.push(entry);
    }

    let dash = compute(&snap, &events, None, RangeWindow::Days7, now, &tz_plus_8());
    assert_eq!(dash.profile_stats.len(), 2);
    let codex_row = dash
        .profile_stats
        .iter()
        .find(|p| p.provider == "codex")
        .unwrap();
    let agy_row = dash
        .profile_stats
        .iter()
        .find(|p| p.provider == "agy")
        .unwrap();
    assert_eq!(codex_row.median_queue_wait_ms, Some(10_000));
    assert_eq!(agy_row.median_queue_wait_ms, Some(40_000));
}

#[test]
fn deduplicates_agent_runs_across_queued_continued_interim_working_and_merger_batches() {
    let mut snap = Snapshot::default();
    snap.projects.push(sample_project("p1", "Canban"));
    snap.projects.push(sample_project("p2", "Other"));
    let now = ts_utc8(2026, 11, 15, 20, 0);

    snap.cards
        .push(sample_card("c1", "p1", 10, ts_utc8(2026, 11, 14, 8, 0)));
    snap.cards
        .push(sample_card("c2", "p2", 20, ts_utc8(2026, 11, 15, 8, 0)));

    let mut seq = 0u64;
    let mut events = Vec::new();
    let mut push_ev =
        |pid: &str, cid: &str, kind: &str, actor: &str, ts: u64, data: serde_json::Value| {
            seq += 1;
            events.push(Event {
                id: format!("ev-{seq}"),
                project_id: pid.into(),
                card_id: cid.into(),
                sequence: seq,
                kind: kind.into(),
                actor: actor.into(),
                message: String::new(),
                data,
                created_at: ts,
            });
        };

    push_ev(
        "p1",
        "c1",
        "execution.queued",
        "system",
        ts_utc8(2026, 11, 14, 9, 0),
        json!({"terminal_id": "c1:developer", "run_number": 1, "trigger": "workflow", "workflow_run_id": "wf-1"}),
    );
    push_ev(
        "p1",
        "c1",
        "execution.started",
        "system",
        ts_utc8(2026, 11, 14, 9, 2),
        json!({"terminal_id": "c1:developer", "run_number": 1, "trigger": "workflow", "workflow_run_id": "wf-1"}),
    );
    push_ev(
        "p1",
        "c1",
        "execution.reported",
        "agent:developer",
        ts_utc8(2026, 11, 14, 9, 10),
        json!({"state": "working", "workflow_run_id": "wf-1"}),
    );
    push_ev(
        "p1",
        "c1",
        "execution.reported",
        "agent:developer",
        ts_utc8(2026, 11, 14, 9, 25),
        json!({"state": "completed", "workflow_run_id": "wf-1"}),
    );

    push_ev(
        "p1",
        "c1",
        "execution.queued",
        "user",
        ts_utc8(2026, 11, 15, 10, 0),
        json!({"terminal_id": "c1:reviewer", "run_number": 2, "trigger": "comment:ev-99", "origin": "comment"}),
    );
    push_ev(
        "p1",
        "c1",
        "execution.started",
        "system",
        ts_utc8(2026, 11, 15, 10, 1),
        json!({"terminal_id": "c1:reviewer", "run_number": 2}),
    );
    push_ev(
        "p1",
        "c1",
        "execution.reported",
        "agent:reviewer",
        ts_utc8(2026, 11, 15, 10, 15),
        json!({"state": "blocked"}),
    );

    push_ev(
        "p1",
        "c1",
        "execution.queued",
        "user",
        ts_utc8(2026, 11, 15, 11, 0),
        json!({"terminal_id": "c1:developer", "run_number": 2, "trigger": "comment:ev-105", "origin": "comment"}),
    );
    push_ev(
        "p1",
        "c1",
        "execution.continued",
        "system",
        ts_utc8(2026, 11, 15, 11, 1),
        json!({"terminal_id": "c1:developer", "run_number": 3}),
    );
    push_ev(
        "p1",
        "c1",
        "execution.reported",
        "agent:developer",
        ts_utc8(2026, 11, 15, 11, 20),
        json!({"state": "completed"}),
    );

    snap.merge_batches.push(MergeBatch {
        id: "batch:1".into(),
        project_id: "p1".into(),
        profile_id: "merger".into(),
        provider_session_id: None,
        thread_id: None,
        target_branch: "main".into(),
        target_head: "111".into(),
        strategy: Default::default(),
        sync_upstream: true,
        test_command: None,
        worktree: "/tmp/wt".into(),
        state: "completed".into(),
        failure_kind: None,
        conflict_card_number: Some(10),
        conflict_files: vec!["src/lib.rs".into()],
        test_output: None,
        items: vec![MergeBatchItem {
            card_id: "c1".into(),
            card_number: 10,
            workflow_run_id: "wf-1".into(),
            branch: "canban/10".into(),
            worktree: "/tmp/wt10".into(),
            base_head: "000".into(),
            pre_commit: None,
            integrated_commit: None,
            evicted: false,
        }],
        prompt: "Resolve conflict in src/lib.rs".into(),
        error: None,
        queued_at: Some(ts_utc8(2026, 11, 15, 11, 59)),
        started_at: Some(ts_utc8(2026, 11, 15, 12, 0)),
        crash_retry_count: 0,
        created_at: ts_utc8(2026, 11, 15, 12, 0),
        updated_at: ts_utc8(2026, 11, 15, 12, 10),
    });

    push_ev(
        "p2",
        "c2",
        "execution.queued",
        "user",
        ts_utc8(2026, 11, 15, 13, 0),
        json!({"terminal_id": "c2:planner", "run_number": 1, "trigger": "interactive", "origin": "manual"}),
    );
    push_ev(
        "p2",
        "c2",
        "execution.started",
        "system",
        ts_utc8(2026, 11, 15, 13, 4),
        json!({"terminal_id": "c2:planner", "run_number": 1}),
    );
    push_ev(
        "p2",
        "c2",
        "execution.failed",
        "system",
        ts_utc8(2026, 11, 15, 13, 8),
        json!({"terminal_id": "c2:planner", "run_number": 1}),
    );

    let all = compute(&snap, &events, None, RangeWindow::Days7, now, &tz_plus_8());
    assert_eq!(all.scheduled_total, 5);
    assert_eq!(all.completed_runs, 3);
    assert_eq!(all.blocked_runs, 1);
    assert_eq!(all.failed_runs, 1);
    assert_eq!(all.active_runs, 0);
    assert_eq!(all.success_rate_pct, Some(60));

    let p1_only = compute(
        &snap,
        &events,
        Some("p1"),
        RangeWindow::Days7,
        now,
        &tz_plus_8(),
    );
    assert_eq!(p1_only.scheduled_total, 4);
    assert_eq!(p1_only.completed_runs, 3);
    assert_eq!(p1_only.blocked_runs, 1);
    assert_eq!(p1_only.failed_runs, 0);
    assert_eq!(p1_only.success_rate_pct, Some(75));
    assert_eq!(
        p1_only
            .profile_stats
            .iter()
            .map(|p| (p.profile_id.as_str(), p.total_runs))
            .collect::<Vec<_>>(),
        vec![("developer", 2), ("merger", 1), ("reviewer", 1)]
    );
    assert_eq!(
        p1_only
            .trigger_stats
            .iter()
            .map(|t| (t.kind, t.count))
            .collect::<Vec<_>>(),
        vec![
            (TriggerKind::Workflow, 2),
            (TriggerKind::Mention, 2),
            (TriggerKind::Interactive, 0),
        ]
    );
}

#[test]
fn computes_period_over_period_deltas_and_median_lead_time() {
    let mut snap = Snapshot::default();
    snap.projects.push(sample_project("p1", "Canban"));
    let now = ts_utc8(2026, 11, 15, 18, 0);

    let mut prev_card = sample_card("c-prev", "p1", 1, ts_utc8(2026, 11, 4, 10, 0));
    prev_card.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "111".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "m1".into(),
        merged_at: ts_utc8(2026, 11, 5, 10, 0),
    });
    snap.cards.push(prev_card);
    let mut events = Vec::new();

    for (idx, hours) in [(2u64, 2u64), (3u64, 4u64)] {
        let cid = format!("c-{idx}");
        let created = ts_utc8(2026, 11, 12, 8, 0);
        let work_start = ts_utc8(2026, 11, 12, 10, 0);
        let merged = work_start + hours * 3_600_000;
        let mut c = sample_card(&cid, "p1", idx, created);
        c.delivery = Some(Delivery {
            target_branch: "main".into(),
            commit: format!("sha{idx}"),
            base_commit: None,
            strategy: None,
            batch_id: None,
            request_key: format!("m{idx}"),
            merged_at: merged,
        });
        snap.cards.push(c);
        events.push(Event {
            id: format!("ev-{idx}"),
            project_id: "p1".into(),
            card_id: cid,
            sequence: 1,
            kind: "execution.started".into(),
            actor: "system".into(),
            message: "Agent started".into(),
            data: json!({}),
            created_at: work_start,
        });
    }

    let dash = compute(&snap, &events, None, RangeWindow::Days7, now, &tz_plus_8());
    assert_eq!(dash.merged_total, 2);
    assert_eq!(dash.prev_merged_total, 1);
    assert_eq!(
        format_delta_pct(dash.merged_total, dash.prev_merged_total),
        "+100% vs prev"
    );
    assert_eq!(dash.median_lead_time_ms, Some(3 * 3_600_000));
    assert_eq!(format_duration_compact(3 * 3_600_000), "3h");
}

fn event(events: &mut Vec<Event>, card: &str, profile: &str, kind: &str, at: u64, number: u32) {
    events.push(Event {
        id: format!("event-{}", events.len()),
        project_id: "p1".into(),
        card_id: card.into(),
        sequence: events.len() as u64 + 1,
        kind: kind.into(),
        actor: format!("agent:{profile}"),
        message: String::new(),
        data: json!({"terminal_id":format!("{card}:{profile}"),"run_number":number}),
        created_at: at,
    });
}

fn merged(s: &mut Snapshot, id: &str, at: u64) {
    let mut c = sample_card(id, "p1", s.cards.len() as u64 + 1, at - 60_000);
    c.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: id.into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: format!("merge:{id}"),
        merged_at: at,
    });
    s.cards.push(c);
}

#[test]
fn today_compares_matching_local_time_and_historical_days_are_complete() {
    let tz = tz_plus_8();
    let now = ts_utc8(2026, 11, 17, 15, 30);
    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));
    for (id, d, h) in [
        ("today", 17, 10),
        ("yesterday-am", 16, 10),
        ("yesterday-pm", 16, 20),
        ("last-week-am", 10, 9),
        ("last-week-pm", 10, 18),
    ] {
        merged(&mut s, id, ts_utc8(2026, 11, d, h, 0));
    }
    merged(&mut s, "future", ts_utc8(2026, 11, 17, 20, 0));
    let d = compute(&s, &[], None, RangeWindow::Today, now, &tz);
    assert_eq!(
        (d.created_total, d.merged_total, d.prev_merged_total),
        (1, 1, 1)
    );
    assert_eq!(d.hours[15].current, 1);
    assert!(d.hours[16].future);
    assert_eq!(d.reference_days, 7);
    let mut opts_long = ViewOptions::with_now(now);
    opts_long.trend_days = 30;
    let longer_trend = compute_dashboard(
        &s,
        &[],
        &ActivityInput::default(),
        None,
        &tz,
        &[],
        opts_long,
    );
    assert_eq!(longer_trend.days.len(), 30);
    assert_eq!(longer_trend.merged_total, d.merged_total);
    assert_eq!(longer_trend.prev_merged_total, d.prev_merged_total);
    let mut opts_week = ViewOptions::with_now(now);
    opts_week.comparison = Comparison::LastWeek;
    let week = compute_dashboard(
        &s,
        &[],
        &ActivityInput::default(),
        None,
        &tz,
        &[],
        opts_week,
    );
    assert_eq!(week.prev_merged_total, 1);
    let mut opts_hist = ViewOptions::with_now(now);
    opts_hist.selected = Some(chrono::NaiveDate::from_ymd_opt(2026, 11, 16).unwrap());
    let historical = compute_dashboard(
        &s,
        &[],
        &ActivityInput::default(),
        None,
        &tz,
        &[],
        opts_hist,
    );
    assert_eq!(historical.merged_total, 2);
    assert!(!historical.hours.iter().any(|h| h.future));
    assert_eq!(historical.hours[23].current, 2);
    assert_eq!(
        d.heatmap_weeks,
        historical
            .heatmap_weeks
            .iter()
            .cloned()
            .map(|mut w| {
                for c in &mut w.cells {
                    c.in_range = c.date_key == d.today_key;
                }
                w
            })
            .collect::<Vec<_>>()
    );
}

#[test]
fn midnight_and_timezone_boundaries_do_not_use_rolling_twenty_four_hours() {
    let now = ts_utc8(2026, 11, 17, 0, 0);
    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));
    merged(&mut s, "last-minute", ts_utc8(2026, 11, 16, 23, 59));
    merged(&mut s, "midnight", now);
    let d = compute(&s, &[], None, RangeWindow::Today, now, &tz_plus_8());
    assert_eq!(d.merged_ids, vec!["midnight"]);
    assert_eq!(d.prev_merged_total, 0);
    let utc = compute(&s, &[], None, RangeWindow::Today, now, &chrono::Utc);
    assert_eq!(utc.today_key, "2026-11-16");
    assert_eq!(utc.merged_total, 2);
}

#[test]
fn annual_grid_has_exactly_365_valid_days_and_separate_metric_units() {
    let now = ts_utc8(2028, 3, 1, 18, 0);
    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));
    merged(&mut s, "leap", ts_utc8(2028, 2, 29, 12, 0));
    let mut events = Vec::new();
    event(
        &mut events,
        "leap",
        "codex",
        "execution.started",
        ts_utc8(2028, 2, 29, 11, 0),
        1,
    );
    let d = compute(&s, &events, None, RangeWindow::Days90, now, &tz_plus_8());
    let valid: Vec<_> = d
        .heatmap_weeks
        .iter()
        .flat_map(|w| &w.cells)
        .filter(|c| !c.is_future)
        .collect();
    assert_eq!(valid.len(), 365);
    assert_eq!(valid.first().unwrap().date_key, "2027-03-03");
    let leap = valid.iter().find(|c| c.date_key == "2028-02-29").unwrap();
    assert_eq!((leap.merged_cards, leap.total_runs, leap.level), (1, 1, 1));
    assert_eq!(d.current_streak, 1);
    assert_eq!(d.moving_average.last(), Some(&None));
}

#[test]
fn agent_usage_includes_cross_midnight_but_not_unstarted_or_report_only_tasks() {
    let now = ts_utc8(2026, 11, 17, 12, 0);
    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));
    s.cards
        .push(sample_card("c1", "p1", 1, ts_utc8(2026, 11, 15, 10, 0)));
    let mut events = Vec::new();
    event(
        &mut events,
        "c1",
        "codex",
        "execution.started",
        ts_utc8(2026, 11, 16, 23, 0),
        1,
    );
    event(
        &mut events,
        "c1",
        "reviewer",
        "execution.started",
        ts_utc8(2026, 11, 17, 9, 0),
        2,
    );
    event(
        &mut events,
        "c1",
        "pending",
        "execution.queued",
        ts_utc8(2026, 11, 17, 10, 0),
        3,
    );
    event(
        &mut events,
        "c1",
        "unobserved",
        "execution.reported",
        ts_utc8(2026, 11, 17, 11, 0),
        4,
    );
    events.last_mut().unwrap().data["state"] = json!("completed");
    events.push(events[1].clone());
    let profiles = vec![
        RuntimeConfig {
            id: "codex".into(),
            preset: Some("codex".into()),
            ..Default::default()
        },
        RuntimeConfig {
            id: "reviewer".into(),
            preset: Some("claude".into()),
            ..Default::default()
        },
    ];
    let d = compute_dashboard(
        &s,
        &events,
        &ActivityInput::default(),
        None,
        &tz_plus_8(),
        &profiles,
        ViewOptions::with_now(now),
    );
    assert_eq!(
        (d.used_profiles, d.providers, d.used_runs, d.scheduled_total),
        (2, 2, 2, 1)
    );
    assert_eq!(d.project_stats[0].cards.len(), 1);
    assert_eq!(d.profile_stats.len(), 2);
    event(
        &mut events,
        "c1",
        "codex",
        "execution.close_requested",
        ts_utc8(2026, 11, 16, 23, 50),
        1,
    );
    let d = compute(&s, &events, None, RangeWindow::Today, now, &tz_plus_8());
    assert_eq!((d.used_profiles, d.used_runs), (1, 1));
}

#[test]
fn missing_merge_or_execution_time_is_never_replaced_by_creation_or_archive() {
    let now = ts_utc8(2026, 11, 17, 18, 0);
    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));
    merged(&mut s, "unknown", now - 60_000);
    s.cards[0].delivery.as_mut().unwrap().merged_at = 0;
    s.cards[0].archived_at = Some(now - 60_000);
    merged(&mut s, "known-merge", now - 120_000);
    let mut events = Vec::new();
    event(
        &mut events,
        "known-merge",
        "developer",
        "execution.queued",
        now - 600_000,
        1,
    );
    let d = compute(&s, &events, None, RangeWindow::Today, now, &tz_plus_8());
    assert_eq!(d.unknown_merge_dates, 1);
    assert_eq!(d.merged_total, 1);
    assert!(d.efficiency.cycle.is_empty());
    event(
        &mut events,
        "known-merge",
        "developer",
        "execution.started",
        now - 300_000,
        1,
    );
    let d = compute(&s, &events, None, RangeWindow::Today, now, &tz_plus_8());
    assert_eq!(d.efficiency.cycle[0].duration, 180_000);
    assert_eq!(d.efficiency.queue[0].duration, 300_000);
}

#[test]
fn unknown_baseline_is_distinct_from_zero_and_percentiles_have_samples() {
    let now = ts_utc8(2026, 11, 17, 15, 0);
    let mut s = Snapshot::default();
    let mut project = sample_project("p1", "New workspace");
    project.created_at = now - 3_600_000;
    s.projects.push(project);
    merged(&mut s, "new", now - 60_000);
    let d = compute(&s, &[], None, RangeWindow::Today, now, &tz_plus_8());
    assert!(!d.baseline_known);
    assert_eq!(d.reference_merged, None);
    assert_eq!(format_delta_pct(2, 0), "+2 vs prev");
    assert_eq!(percentile(&[], 90), None);
    let samples = (1..=10)
        .map(|n| DurationSample {
            card_id: n.to_string(),
            number: n,
            title: String::new(),
            project: String::new(),
            profile: None,
            start: 0,
            end: n,
            duration: n,
        })
        .collect::<Vec<_>>();
    assert_eq!(percentile(&samples, 50), Some(5));
    assert_eq!(percentile(&samples, 90), Some(9));
}

#[cfg(feature = "local-host")]
#[test]
fn local_dst_boundaries_follow_civil_days() {
    if std::env::var_os("CANBAN_INSIGHTS_DST_CHILD").is_none() {
        let child = canban_exec::raw_command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "insights::model::tests::local_dst_boundaries_follow_civil_days",
                "--nocapture",
            ])
            .env("TZ", "America/New_York")
            .env("CANBAN_INSIGHTS_DST_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    let spring = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
    let fall = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    let span = |d| {
        boundary(
            d + Duration::days(1),
            chrono::NaiveTime::MIN,
            &chrono::Local,
        ) - boundary(d, chrono::NaiveTime::MIN, &chrono::Local)
    };
    assert_eq!(span(spring), 23 * 3_600_000);
    assert_eq!(span(fall), 25 * 3_600_000);
}

#[test]
fn stage_queue_and_mention_timings_aggregate_cleanly() {
    let now = ts_utc8(2026, 11, 17, 18, 0);
    let min = 60_000u64;
    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));

    // Card 1: backlog -> develop (20m) -> review (10m) -> develop rework (10m) -> review (15m) -> merge queue (5m)
    // Total develop dwell = 30m, review dwell = 25m (excludes 5m merge queue), merge queue = 5m.
    let c1_merged = ts_utc8(2026, 11, 17, 15, 0);
    merged(&mut s, "c1", c1_merged);
    let mut seq = 1u64;
    let mut events = Vec::new();
    let mut push_ev =
        |card_id: &str, kind: &str, actor: &str, msg: &str, data: serde_json::Value, at: u64| {
            let id = format!("ev-{seq}");
            events.push(Event {
                id: id.clone(),
                project_id: "p1".into(),
                card_id: card_id.into(),
                sequence: seq,
                kind: kind.into(),
                actor: actor.into(),
                message: msg.into(),
                data,
                created_at: at,
            });
            seq += 1;
            id
        };

    push_ev(
        "c1",
        "card.stage_changed",
        "user",
        "backlog → develop",
        json!({"from": "backlog", "to": "develop"}),
        c1_merged - 60 * min,
    );
    push_ev(
        "c1",
        "card.stage_changed",
        "system",
        "develop → review",
        json!({"from": "develop", "to": "review"}),
        c1_merged - 40 * min,
    );
    push_ev(
        "c1",
        "card.stage_changed",
        "user",
        "review → develop",
        json!({"from": "review", "to": "develop"}),
        c1_merged - 30 * min,
    );
    push_ev(
        "c1",
        "card.stage_changed",
        "system",
        "develop → review",
        json!({"from": "develop", "to": "review"}),
        c1_merged - 20 * min,
    );
    push_ev(
        "c1",
        "review.merged",
        "system",
        "Merged batch into main",
        json!({
            "batch_id": "b-clean",
            "batch_size": 2,
            "queued_at": c1_merged - 5 * min,
        }),
        c1_merged,
    );

    // Mention question + reply (2m) for @reviewer
    let comment_id = push_ev(
        "c1",
        "comment.created",
        "user",
        "@reviewer check this",
        json!({"body": "@reviewer check this"}),
        c1_merged - 12 * min,
    );
    s.questions.push(canban_types::Question {
        id: "q1".into(),
        project_id: "p1".into(),
        card_id: "c1".into(),
        profile_id: "reviewer".into(),
        comment_id: comment_id.clone(),
        body: "@reviewer check this".into(),
        terminal_id: Some("c1:reviewer".into()),
        state: "replied".into(),
        error: None,
        reply_path: None,
        created_at: c1_merged - 12 * min,
    });
    push_ev(
        "c1",
        "comment.replied",
        "agent:reviewer",
        "Looks good",
        json!({"question_id": "q1", "reply_to": comment_id}),
        c1_merged - 10 * min,
    );

    // Developer execution (8m) + Reviewer execution (2m)
    push_ev(
        "c1",
        "execution.started",
        "system",
        "Started @developer",
        json!({"terminal_id": "c1:developer", "run_number": 1, "trigger": "workflow"}),
        c1_merged - 58 * min,
    );
    push_ev(
        "c1",
        "execution.reported",
        "agent:developer",
        "Done",
        json!({"terminal_id": "c1:developer", "run_number": 1, "state": "completed"}),
        c1_merged - 50 * min,
    );
    push_ev(
        "c1",
        "execution.started",
        "system",
        "Started @reviewer",
        json!({"terminal_id": "c1:reviewer", "run_number": 1, "trigger": "comment:rev"}),
        c1_merged - 12 * min,
    );
    push_ev(
        "c1",
        "execution.reported",
        "agent:reviewer",
        "Done",
        json!({"terminal_id": "c1:reviewer", "run_number": 1, "state": "completed"}),
        c1_merged - 10 * min,
    );

    // Also add a conflict merge batch in period (6m resolve)
    s.merge_batches.push(MergeBatch {
        id: "b-conflict".into(),
        project_id: "p1".into(),
        profile_id: "merger".into(),
        provider_session_id: None,
        thread_id: None,
        target_branch: "main".into(),
        target_head: "abc".into(),
        strategy: Default::default(),
        sync_upstream: true,
        test_command: None,
        worktree: "/tmp/wt".into(),
        state: "completed".into(),
        failure_kind: Some("conflict".into()),
        conflict_card_number: Some(1),
        conflict_files: vec!["src/lib.rs".into()],
        test_output: None,
        items: vec![MergeBatchItem {
            card_id: "c1".into(),
            card_number: 1,
            workflow_run_id: "wf1".into(),
            branch: "b1".into(),
            worktree: "/tmp/wt1".into(),
            base_head: "def".into(),
            pre_commit: None,
            integrated_commit: None,
            evicted: false,
        }],
        prompt: "Resolve conflict".into(),
        error: None,
        queued_at: Some(c1_merged - 10 * min),
        started_at: Some(c1_merged - 9 * min),
        crash_retry_count: 0,
        created_at: c1_merged - 10 * min,
        updated_at: c1_merged - 4 * min,
    });

    let d = compute(&s, &events, None, RangeWindow::Today, now, &tz_plus_8());
    assert_eq!(d.timings.develop_stage.avg_ms, Some(30 * min));
    assert_eq!(d.timings.develop_stage.samples, 1);
    assert_eq!(d.timings.develop_exec.avg_ms, Some(8 * min));
    assert_eq!(d.timings.review_stage.avg_ms, Some(25 * min));
    assert_eq!(d.timings.merge_queue.avg_ms, Some(5 * min));
    assert_eq!(d.timings.mention_reply.avg_ms, Some(2 * min));
    assert_eq!(d.timings.merge_queue_batches, 2);
    assert_eq!(d.timings.merge_queue_clean_batches, 1);
    assert_eq!(d.timings.merge_queue_conflict_batches, 1);
    assert_eq!(d.timings.clean_merge_rate_pct(), Some(50));
    assert_eq!(d.timings.merge_queue_avg_batch_size, Some(1.5));
    assert_eq!(d.timings.merge_queue_conflict_avg_ms, Some(6 * min));

    let rev = d
        .profile_stats
        .iter()
        .find(|p| p.profile_id == "reviewer")
        .expect("reviewer profile");
    assert_eq!(rev.avg_exec_ms, Some(2 * min));
    assert_eq!(rev.avg_mention_reply_ms, Some(2 * min));
}

#[test]
fn activity_totals_timeline_day_rows_and_model_grouping() {
    use canban_types::{
        ActivityBucket, ActivityDetail, ActivityKind, ActivitySegment, AgentBucketStat,
        AgentWorkData, DwellBucketTotals, DwellData, DwellLane, ProjectActivityTotals,
    };

    let tz = tz_plus_8();
    let now = ts_utc8(2026, 11, 21, 16, 0);
    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));
    s.projects.push(sample_project("p2", "Herdr"));
    let mut c1 = sample_card("c1", "p1", 1, ts_utc8(2026, 11, 21, 8, 30));
    c1.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "abc".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:c1".into(),
        merged_at: ts_utc8(2026, 11, 21, 11, 0),
    });
    s.cards.push(c1);
    // Historical resolved card resting in "review" must not inflate today's funnel
    let mut old_resolved = sample_card("c0", "p1", 99, ts_utc8(2026, 11, 1, 8, 0));
    old_resolved.stage = "review".into();
    old_resolved.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "old".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:c0".into(),
        merged_at: ts_utc8(2026, 11, 1, 10, 0),
    });
    s.cards.push(old_resolved);

    let events = vec![
        Event {
            id: "ev-q".into(),
            project_id: "p1".into(),
            card_id: "c1".into(),
            sequence: 1,
            kind: "execution.queued".into(),
            actor: "system".into(),
            message: String::new(),
            data: json!({"terminal_id": "c1:developer", "run_number": 1, "trigger": "workflow", "provider": "Claude"}),
            created_at: ts_utc8(2026, 11, 21, 9, 5),
        },
        Event {
            id: "ev-s".into(),
            project_id: "p1".into(),
            card_id: "c1".into(),
            sequence: 2,
            kind: "execution.started".into(),
            actor: "system".into(),
            message: String::new(),
            data: json!({"terminal_id": "c1:developer", "run_number": 1, "trigger": "workflow"}),
            created_at: ts_utc8(2026, 11, 21, 9, 10),
        },
    ];

    let profiles = vec![
        RuntimeConfig {
            id: "developer".into(),
            preset: Some("claude".into()),
            model: Some("claude-sonnet-4".into()),
            ..Default::default()
        },
        RuntimeConfig {
            id: "reviewer".into(),
            preset: Some("claude".into()),
            model: Some("claude-sonnet-4".into()),
            ..Default::default()
        },
    ];

    let act = ActivityInput {
        loaded: true,
        host_totals: BTreeMap::new(),
        token_usage: TokenUsageInput::default(),
        task_effort: Default::default(),
        period_segments: vec![
            // Split checkpoint blocks in same Card -> should merge in timeline
            ActivitySegment {
                id: Some(1),
                kind: ActivityKind::Dwell,
                start_ms: ts_utc8(2026, 11, 21, 9, 0),
                end_ms: ts_utc8(2026, 11, 21, 9, 5),
                project_id: Some("p1".into()),
                card_id: Some("c1".into()),
                terminal_id: None,
                open: false,
                data: ActivityDetail::Dwell(DwellData {
                    lane: DwellLane::Card,
                    page: "card".into(),
                }),
            },
            ActivitySegment {
                id: Some(2),
                kind: ActivityKind::Dwell,
                start_ms: ts_utc8(2026, 11, 21, 9, 5),
                end_ms: ts_utc8(2026, 11, 21, 9, 20),
                project_id: Some("p1".into()),
                card_id: Some("c1".into()),
                terminal_id: None,
                open: false,
                data: ActivityDetail::Dwell(DwellData {
                    lane: DwellLane::Card,
                    page: "card".into(),
                }),
            },
            ActivitySegment {
                id: Some(3),
                kind: ActivityKind::Dwell,
                start_ms: ts_utc8(2026, 11, 21, 10, 0),
                end_ms: ts_utc8(2026, 11, 21, 10, 15),
                project_id: Some("p2".into()),
                card_id: None,
                terminal_id: Some("term-2".into()),
                open: false,
                data: ActivityDetail::Dwell(DwellData {
                    lane: DwellLane::Terminal,
                    page: "terminals".into(),
                }),
            },
            ActivitySegment {
                id: Some(4),
                kind: ActivityKind::Agent,
                start_ms: ts_utc8(2026, 11, 21, 9, 10),
                end_ms: ts_utc8(2026, 11, 21, 9, 40),
                project_id: Some("p1".into()),
                card_id: Some("c1".into()),
                terminal_id: Some("c1:developer".into()),
                open: false,
                data: ActivityDetail::Agent(AgentWorkData {
                    profile_id: "developer".into(),
                    provider: "claude".into(),
                    model: "claude-sonnet-4".into(),
                    engine: None,
                    stage: Some("develop".into()),
                    run_number: Some(1),
                    trigger: None,
                    manual: false,
                }),
            },
            ActivitySegment {
                id: Some(5),
                kind: ActivityKind::Agent,
                start_ms: ts_utc8(2026, 11, 21, 10, 10),
                end_ms: ts_utc8(2026, 11, 21, 10, 20),
                project_id: Some("p1".into()),
                card_id: Some("c1".into()),
                terminal_id: Some("c1:reviewer".into()),
                open: true,
                data: ActivityDetail::Agent(AgentWorkData {
                    profile_id: "reviewer".into(),
                    provider: "claude".into(),
                    model: "claude-sonnet-4".into(),
                    engine: None,
                    stage: Some("review".into()),
                    run_number: Some(1),
                    trigger: None,
                    manual: false,
                }),
            },
        ],
        baseline_segments: vec![ActivitySegment {
            id: Some(6),
            kind: ActivityKind::Dwell,
            start_ms: ts_utc8(2026, 11, 20, 9, 0),
            end_ms: ts_utc8(2026, 11, 20, 9, 10),
            project_id: Some("p1".into()),
            card_id: Some("c1".into()),
            terminal_id: None,
            open: false,
            data: ActivityDetail::Dwell(DwellData {
                lane: DwellLane::Card,
                page: "card".into(),
            }),
        }],
        range_buckets: vec![
            // Outside 7D window — must be ignored when computing 7D totals
            ActivityBucket {
                start_ms: ts_utc8(2026, 10, 1, 0, 0),
                end_ms: ts_utc8(2026, 10, 2, 0, 0),
                dwell: DwellBucketTotals {
                    card: 99 * 60_000,
                    terminal: 0,
                    other: 0,
                },
                agent_ms: 88 * 60_000,
                by_project: BTreeMap::from([(
                    "p1".into(),
                    ProjectActivityTotals {
                        dwell_ms: 99 * 60_000,
                        agent_ms: 88 * 60_000,
                    },
                )]),
                by_agent: vec![AgentBucketStat {
                    profile_id: "developer".into(),
                    provider: "claude".into(),
                    model: "claude-sonnet-4".into(),
                    ms: 88 * 60_000,
                }],
            },
            ActivityBucket {
                start_ms: ts_utc8(2026, 11, 21, 0, 0),
                end_ms: ts_utc8(2026, 11, 21, 16, 0),
                dwell: DwellBucketTotals {
                    card: 20 * 60_000,
                    terminal: 15 * 60_000,
                    other: 0,
                },
                agent_ms: 40 * 60_000,
                by_project: BTreeMap::from([(
                    "p1".into(),
                    ProjectActivityTotals {
                        dwell_ms: 20 * 60_000,
                        agent_ms: 40 * 60_000,
                    },
                )]),
                by_agent: vec![
                    AgentBucketStat {
                        profile_id: "developer".into(),
                        provider: "claude".into(),
                        model: "claude-sonnet-4".into(),
                        ms: 30 * 60_000,
                    },
                    AgentBucketStat {
                        profile_id: "reviewer".into(),
                        provider: "claude".into(),
                        model: "claude-sonnet-4".into(),
                        ms: 10 * 60_000,
                    },
                ],
            },
        ],
        baseline_buckets: vec![ActivityBucket {
            start_ms: ts_utc8(2026, 10, 1, 0, 0),
            end_ms: ts_utc8(2026, 10, 2, 0, 0),
            dwell: DwellBucketTotals {
                card: 77 * 60_000,
                terminal: 0,
                other: 0,
            },
            agent_ms: 66 * 60_000,
            ..Default::default()
        }],
        annual_buckets: Vec::new(),
    };

    let opts = ViewOptions::with_now(now);
    let d1 = compute_dashboard(&s, &events, &act, None, &tz, &profiles, opts);
    assert_eq!(d1.time_totals.dwell_total_ms, 35 * 60_000);
    assert_eq!(d1.time_totals.dwell_card_ms, 20 * 60_000);
    assert_eq!(d1.time_totals.dwell_terminal_ms, 15 * 60_000);
    assert_eq!(d1.time_totals.prev_dwell_total_ms, 10 * 60_000);
    assert_eq!(d1.time_totals.agent_total_ms, 40 * 60_000);
    assert_eq!(d1.funnel.reviewed, 1);
    assert_eq!(d1.profile_stats.len(), 2);
    let dev = d1
        .profile_stats
        .iter()
        .find(|p| p.profile_id == "developer")
        .unwrap();
    assert_eq!(dev.total_runs, 1);
    assert_eq!(dev.working_ms, 30 * 60_000);

    // Timeline lanes: 3 Me lanes + 1 Task Agent lane (legacy developer & reviewer collapse cleanly)
    assert_eq!(d1.timeline.lanes.len(), 4);
    assert_eq!(d1.timeline.lanes[0].blocks.len(), 1); // merged checkpoint blocks
    assert_eq!(d1.timeline.lanes[0].total_ms, 20 * 60_000);
    assert_eq!(d1.timeline.merges.len(), 1);
    assert_eq!(d1.timeline.merges[0].card_number, 1);

    // Model grouping collapses developer + reviewer into claude-sonnet-4 (40m)
    let models = group_agents_by_model(&d1.profile_stats, &BTreeMap::new());
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].model, "claude-sonnet-4");
    assert_eq!(models[0].working_ms, 40 * 60_000);
    assert_eq!(d1.model_stats.len(), 1);
    assert_eq!(d1.model_stats[0].model, "claude-sonnet-4");
    assert_eq!(d1.model_stats[0].working_ms, 40 * 60_000);
    assert!(d1.has_any_history);

    // Model timeline merges into 1 agent lane
    let mut opts_model = opts;
    opts_model.agent_group = AgentGroup::Model;
    let d_model = compute_dashboard(&s, &events, &act, None, &tz, &profiles, opts_model);
    assert_eq!(d_model.timeline.lanes.len(), 4);
    assert_eq!(d_model.timeline.lanes[3].label, "claude-sonnet-4");

    // 7D day_rows & totals filter out the out-of-window October bucket cleanly
    let mut opts_7d = opts;
    opts_7d.range = RangeWindow::Days7;
    let d7 = compute_dashboard(&s, &events, &act, None, &tz, &profiles, opts_7d);
    assert_eq!(d7.day_rows.len(), 7);
    assert_eq!(d7.time_totals.dwell_total_ms, 35 * 60_000);
    assert_eq!(d7.time_totals.prev_dwell_total_ms, 0);
    assert_eq!(d7.time_totals.agent_total_ms, 40 * 60_000);
    let p1 = d7.project_stats.iter().find(|p| p.id == "p1").unwrap();
    assert_eq!(p1.dwell_ms, 20 * 60_000);
    assert_eq!(p1.agent_ms, 40 * 60_000);
    let today_row = d7.day_rows.last().unwrap();
    assert!(today_row.is_today);
    assert_eq!(today_row.dwell_total_ms(), 35 * 60_000);
    assert_eq!(today_row.agent_ms, 40 * 60_000);
    assert_eq!(today_row.resolved_cards, 1);
    assert_eq!(d7.funnel.created, 1);
    assert_eq!(d7.funnel.reviewed, 1);
    assert_eq!(d7.funnel.merged, 1);
    assert_eq!(d7.funnel.zero_human_pct(), Some(100));
}

#[test]
fn prev_merges_and_human_asks_per_resolved_match_classification() {
    let mut snap = Snapshot::default();
    snap.projects.push(sample_project("p1", "Canban"));
    let tz = tz_plus_8();
    let now = ts_utc8(2026, 11, 21, 18, 0);

    // Baseline day (2026-11-20): 1 local merge, 1 PR merge, 1 manual resolution (before 18:00),
    // plus 1 local merge AFTER 18:00 (excluded by same-progress cutoff in 1D, included in 7D? no, 7D prev is 11-08..11-14).
    let mut prev_local = sample_card("prev-local", "p1", 1, ts_utc8(2026, 11, 20, 8, 0));
    prev_local.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "p1a".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:prev-local".into(),
        merged_at: ts_utc8(2026, 11, 20, 11, 0),
    });
    let mut prev_pr = sample_card("prev-pr", "p1", 2, ts_utc8(2026, 11, 20, 9, 0));
    prev_pr.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "p2a".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "github:jjyr/canban#91".into(),
        merged_at: ts_utc8(2026, 11, 20, 14, 0),
    });
    let mut prev_manual = sample_card("prev-manual", "p1", 3, ts_utc8(2026, 11, 20, 9, 30));
    prev_manual.resolution = Some(canban_types::CardResolution {
        resolved_at: ts_utc8(2026, 11, 20, 15, 0),
        kind: "manual".into(),
        reason: None,
        actor: "user".into(),
    });
    let mut prev_late = sample_card("prev-late", "p1", 4, ts_utc8(2026, 11, 20, 10, 0));
    prev_late.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "p4a".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:prev-late".into(),
        merged_at: ts_utc8(2026, 11, 20, 20, 0),
    });

    // Current day (2026-11-21): 2 local merges, 1 PR merge, plus 2 human asks.
    let mut cur_local_1 = sample_card("cur-local-1", "p1", 5, ts_utc8(2026, 11, 21, 9, 0));
    cur_local_1.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "c1a".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:cur-local-1".into(),
        merged_at: ts_utc8(2026, 11, 21, 10, 0),
    });
    let mut cur_local_2 = sample_card("cur-local-2", "p1", 6, ts_utc8(2026, 11, 21, 10, 0));
    cur_local_2.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "c2a".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "merge:cur-local-2".into(),
        merged_at: ts_utc8(2026, 11, 21, 12, 0),
    });
    let mut cur_pr = sample_card("cur-pr", "p1", 7, ts_utc8(2026, 11, 21, 11, 0));
    cur_pr.delivery = Some(Delivery {
        target_branch: "main".into(),
        commit: "c3a".into(),
        base_commit: None,
        strategy: None,
        batch_id: None,
        request_key: "github:jjyr/canban#92".into(),
        merged_at: ts_utc8(2026, 11, 21, 13, 0),
    });

    snap.cards.extend([
        prev_local,
        prev_pr,
        prev_manual,
        prev_late,
        cur_local_1,
        cur_local_2,
        cur_pr,
    ]);
    let events = vec![
        Event {
            id: "ask-1".into(),
            project_id: "p1".into(),
            card_id: "cur-local-1".into(),
            sequence: 1,
            kind: "execution.input_required".into(),
            actor: "agent:developer".into(),
            message: String::new(),
            data: json!({"terminal_id": "cur-local-1:developer"}),
            created_at: ts_utc8(2026, 11, 21, 9, 30),
        },
        Event {
            id: "ask-2".into(),
            project_id: "p1".into(),
            card_id: "cur-pr".into(),
            sequence: 2,
            kind: "review.merge_conflict".into(),
            actor: "system".into(),
            message: String::new(),
            data: json!({}),
            created_at: ts_utc8(2026, 11, 21, 12, 30),
        },
    ];

    let dash = compute(&snap, &events, None, RangeWindow::Today, now, &tz);
    assert_eq!(dash.merged_total, 3);
    assert_eq!(dash.local_merges, 2);
    assert_eq!(dash.pr_merges, 1);
    assert_eq!(dash.prev_merged_total, 3);
    assert_eq!(dash.prev_local_merges, 1);
    assert_eq!(dash.prev_pr_merges, 1);
    let asks_per = dash.funnel.human_asks_per_resolved().unwrap();
    assert!((asks_per - (2.0 / 3.0)).abs() < 1e-9);

    let empty_funnel = AutomationFunnel {
        human_asks: 3,
        merged: 0,
        ..Default::default()
    };
    assert_eq!(empty_funnel.human_asks_per_resolved(), None);
}

#[test]
fn visible_hour_window_covers_empty_midday_early_morning_and_late_night() {
    let day_start = ts_utc8(2026, 11, 21, 0, 0);
    let day_end = ts_utc8(2026, 11, 22, 0, 0);
    let hour = 3_600_000u64;
    let min = 60_000u64;

    let empty_lane = TimelineLane {
        kind: TimelineLaneKind::MeCard,
        label: "Me · Card".into(),
        sublabel: None,
        total_ms: 0,
        blocks: Vec::new(),
    };

    // Empty (including empty lanes) -> (8, 20)
    let tl_empty = TimelineData {
        day_start_ms: day_start,
        day_end_ms: day_end,
        active_until_ms: day_end,
        lanes: vec![empty_lane.clone()],
        merges: Vec::new(),
    };
    assert_eq!(tl_empty.visible_hour_window(), (8, 20));

    // Midday burst: 11:15..12:30 -> pad [10, 14] -> expand symmetrically to (8, 16)
    let tl_midday = TimelineData {
        day_start_ms: day_start,
        day_end_ms: day_end,
        active_until_ms: day_end,
        lanes: vec![TimelineLane {
            kind: TimelineLaneKind::MeCard,
            label: "Me · Card".into(),
            sublabel: None,
            total_ms: 75 * min,
            blocks: vec![TimelineBlock {
                start_ms: day_start + 11 * hour + 15 * min,
                end_ms: day_start + 12 * hour + 30 * min,
                active_ms: 75 * min,
                project_id: None,
                card_id: None,
                terminal_id: None,
                label: "Card".into(),
                open: false,
            }],
        }],
        merges: Vec::new(),
    };
    assert_eq!(tl_midday.visible_hour_window(), (8, 16));

    // Early morning: 00:30..02:15 -> pad [0, 4] -> clamped left, expand right to (0, 8)
    let tl_early = TimelineData {
        day_start_ms: day_start,
        day_end_ms: day_end,
        active_until_ms: day_end,
        lanes: vec![TimelineLane {
            kind: TimelineLaneKind::Agent,
            label: "@dev".into(),
            sublabel: None,
            total_ms: 105 * min,
            blocks: vec![TimelineBlock {
                start_ms: day_start + 30 * min,
                end_ms: day_start + 2 * hour + 15 * min,
                active_ms: 105 * min,
                project_id: None,
                card_id: None,
                terminal_id: None,
                label: "Run".into(),
                open: false,
            }],
        }],
        merges: Vec::new(),
    };
    assert_eq!(tl_early.visible_hour_window(), (0, 8));

    // Late night merge-only / block: 21:30..23:15 -> pad [20, 24] -> clamped right, expand left to (16, 24)
    let tl_late = TimelineData {
        day_start_ms: day_start,
        day_end_ms: day_end,
        active_until_ms: day_end,
        lanes: vec![empty_lane],
        merges: vec![
            TimelineMergeMarker {
                timestamp_ms: day_start + 21 * hour + 30 * min,
                project_id: "p1".into(),
                card_id: "c1".into(),
                card_number: 1,
                title: "Early merge".into(),
            },
            TimelineMergeMarker {
                timestamp_ms: day_start + 23 * hour + 15 * min,
                project_id: "p1".into(),
                card_id: "c2".into(),
                card_number: 2,
                title: "Late merge".into(),
            },
        ],
    };
    assert_eq!(tl_late.visible_hour_window(), (16, 24));
}

#[test]
fn timeline_excludes_automated_terminals_filters_short_dwell_and_coalesces_within_five_minutes() {
    use canban_types::{
        ActivityDetail, ActivityKind, ActivitySegment, AgentRun, AgentWorkData, DwellData,
        DwellLane, TerminalEntry,
    };

    let tz = tz_plus_8();
    let now = ts_utc8(2026, 11, 22, 15, 0);
    let t0 = ts_utc8(2026, 11, 22, 10, 0);
    let sec = 1_000u64;
    let min = 60_000u64;

    let mut s = Snapshot::default();
    s.projects.push(sample_project("p1", "Canban"));
    s.terminals.push(TerminalEntry {
        id: "shell-1".into(),
        conversation_id: None,
        number: 1,
        name: Some("Dev Shell".into()),
        origin_card_id: None,
        agent_engine: None,
        runtime: None,
        agent: None,
        created_at: t0,
    });
    s.terminals.push(TerminalEntry {
        id: "card-1:developer".into(),
        conversation_id: None,
        number: 2,
        name: None,
        origin_card_id: Some("c1".into()),
        agent_engine: None,
        runtime: None,
        agent: Some(
            serde_json::from_value::<AgentRun>(serde_json::json!({
                "card_id": "c1",
                "project_id": "p1",
                "state": "running",
                "profile": { "id": "developer" }
            }))
            .unwrap(),
        ),
        created_at: t0,
    });

    let dwell_term = |id: i64, start: u64, end: u64, tid: &str| ActivitySegment {
        id: Some(id),
        kind: ActivityKind::Dwell,
        start_ms: start,
        end_ms: end,
        project_id: Some("p1".into()),
        card_id: None,
        terminal_id: Some(tid.into()),
        open: false,
        data: ActivityDetail::Dwell(DwellData {
            lane: DwellLane::Terminal,
            page: "terminals".into(),
        }),
    };

    let act = ActivityInput {
        loaded: true,
        host_totals: BTreeMap::new(),
        token_usage: TokenUsageInput::default(),
        task_effort: Default::default(),
        period_segments: vec![
            // 1. Automated / managed terminals -> must be excluded from Me · Terminal and KPI totals
            dwell_term(1, t0, t0 + 3 * min, "card-1:developer"),
            dwell_term(
                2,
                t0 + 5 * min,
                t0 + 7 * min,
                "configuration:p1:workflows:dev",
            ),
            dwell_term(3, t0 + 8 * min, t0 + 10 * min, "merge-queue:p1:1234"),
            dwell_term(4, t0 + 11 * min, t0 + 13 * min, "scheduled:p1:abcd"),
            dwell_term(5, t0 + 14 * min, t0 + 16 * min, "historical-managed-agent"),
            ActivitySegment {
                id: Some(6),
                kind: ActivityKind::Agent,
                start_ms: t0 + 14 * min,
                end_ms: t0 + 14 * min + 15 * sec, // short 15s Agent run must stay visible
                project_id: Some("p1".into()),
                card_id: None,
                terminal_id: Some("historical-managed-agent".into()),
                open: false,
                data: ActivityDetail::Agent(AgentWorkData {
                    profile_id: "reviewer".into(),
                    provider: "claude".into(),
                    model: "claude-sonnet-4".into(),
                    engine: None,
                    stage: None,
                    run_number: None,
                    trigger: None,
                    manual: false,
                }),
            },
            // 2. Manual shell-1: 2m active, 10s transient pass-through on shell-2, 3m active within 5m gap -> coalesces into 1 block with 5m active_ms
            dwell_term(10, t0 + 20 * min, t0 + 22 * min, "shell-1"),
            dwell_term(11, t0 + 23 * min, t0 + 23 * min + 10 * sec, "shell-2"),
            dwell_term(12, t0 + 25 * min, t0 + 28 * min, "shell-1"),
            // 3. Gap > 5m (6m gap: 28m -> 34m) on shell-1 -> separate block, built from two 20s segments (40s >= 30s)
            dwell_term(13, t0 + 34 * min, t0 + 34 * min + 20 * sec, "shell-1"),
            dwell_term(14, t0 + 35 * min, t0 + 35 * min + 20 * sec, "shell-1"),
            // 4. Isolated transient 12s dwell on shell-3 -> filtered from Timeline blocks
            dwell_term(15, t0 + 50 * min, t0 + 50 * min + 12 * sec, "shell-3"),
        ],
        ..Default::default()
    };

    let dash = compute_dashboard(&s, &[], &act, None, &tz, &[], ViewOptions::with_now(now));
    let me_term = dash
        .timeline
        .lanes
        .iter()
        .find(|l| l.kind == TimelineLaneKind::MeTerminal)
        .expect("Me · Terminal lane");

    // Exact cumulative active duration of all manual terminal dwell (excludes automated terminals and idle gaps):
    // 2m + 10s + 3m + 20s + 20s + 12s = 5m + 62s = 362s
    let expected_manual_ms = 2 * min + 10 * sec + 3 * min + 20 * sec + 20 * sec + 12 * sec;
    assert_eq!(dash.time_totals.dwell_terminal_ms, expected_manual_ms);
    assert_eq!(me_term.total_ms, expected_manual_ms);

    // Timeline blocks:
    // Block 0: shell-1 coalesced across the dropped 10s shell-2 pass-through (20m..28m, active 5m)
    // Block 1: shell-1 after 6m gap, coalesced from two 20s segments (34m..35m20s, active 40s)
    // shell-3 (12s) and shell-2 (10s) are filtered out; all automated terminals are excluded.
    assert_eq!(me_term.blocks.len(), 2);
    assert_eq!(me_term.blocks[0].terminal_id.as_deref(), Some("shell-1"));
    assert_eq!(me_term.blocks[0].start_ms, t0 + 20 * min);
    assert_eq!(me_term.blocks[0].end_ms, t0 + 28 * min);
    assert_eq!(me_term.blocks[0].active_ms, 5 * min);

    assert_eq!(me_term.blocks[1].terminal_id.as_deref(), Some("shell-1"));
    assert_eq!(me_term.blocks[1].start_ms, t0 + 34 * min);
    assert_eq!(me_term.blocks[1].end_ms, t0 + 35 * min + 20 * sec);
    assert_eq!(me_term.blocks[1].active_ms, 40 * sec);

    // Short 15s Agent run must remain visible on Agent lane
    let agent_lane = dash
        .timeline
        .lanes
        .iter()
        .find(|l| l.kind == TimelineLaneKind::Agent)
        .expect("Agent lane");
    assert_eq!(agent_lane.blocks.len(), 1);
    assert_eq!(agent_lane.blocks[0].active_ms, 15 * sec);
}

#[test]
fn multi_host_dashboard_computes_host_stats_scopes_by_host_and_disambiguates_duplicate_projects() {
    use canban_types::{DwellData, DwellLane, HostConnectionState, HostSummary};
    let tz = tz_plus_8();
    let t0 = ts_utc8(2026, 11, 15, 9, 0);
    let now = t0 + 2 * 3_600_000;
    let min = 60_000;

    let mut local = Snapshot::default();
    local.projects.push(sample_project("fiber", "fiber"));
    local.register_host_entities("local");
    local.client.host_summaries.insert(
        "local".into(),
        HostSummary {
            id: "local".into(),
            name: crate::platform::LOCAL_HOST_NAME.into(),
            is_local: true,
            transport_label: "Local socket".into(),
            endpoint_label: "~/.canban/app.sock".into(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 0,
                api_version: 1,
                version: "1".into(),
                platform: "macos".into(),
            },
            active_agents: 0,
            max_agents: 4,
            project_count: 1,
            reconnect_count: 0,
            last_synced_at: None,
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );

    let mut devpc = Snapshot::default();
    devpc.projects.push(sample_project("fiber", "fiber"));
    local.merge_remote_snapshot(
        devpc,
        HostSummary {
            id: "devpc".into(),
            name: "devpc".into(),
            is_local: false,
            transport_label: "SSH".into(),
            endpoint_label: "devpc".into(),
            ssh_target: Some("devpc".into()),
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 8,
                api_version: 1,
                version: "1".into(),
                platform: "linux".into(),
            },
            active_agents: 0,
            max_agents: 4,
            project_count: 1,
            reconnect_count: 0,
            last_synced_at: None,
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );
    local.merge_remote_snapshot(
        Snapshot::default(),
        HostSummary {
            id: "gpu-box".into(),
            name: "GPU Box".into(),
            is_local: false,
            transport_label: "SSH".into(),
            endpoint_label: "gpu-box".into(),
            ssh_target: Some("gpu-box".into()),
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Offline {
                error: "Offline".into(),
                cached_at: None,
            },
            active_agents: 0,
            max_agents: 4,
            project_count: 0,
            reconnect_count: 0,
            last_synced_at: None,
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );

    let rem_fiber_id = canban_types::qualify_host_id("devpc", "fiber");
    let act = ActivityInput {
        loaded: true,
        host_totals: BTreeMap::from([
            ("local".into(), (10 * min, 20 * min)),
            ("devpc".into(), (5 * min, 15 * min)),
        ]),
        period_segments: vec![
            ActivitySegment {
                id: Some(1),
                kind: ActivityKind::Dwell,
                start_ms: t0,
                end_ms: t0 + 10 * min,
                project_id: Some("fiber".into()),
                card_id: None,
                terminal_id: None,
                open: false,
                data: ActivityDetail::Dwell(DwellData {
                    lane: DwellLane::Other,
                    page: "board".into(),
                }),
            },
            ActivitySegment {
                id: Some(2),
                kind: ActivityKind::Dwell,
                start_ms: t0 + 20 * min,
                end_ms: t0 + 25 * min,
                project_id: Some(rem_fiber_id.clone()),
                card_id: None,
                terminal_id: None,
                open: false,
                data: ActivityDetail::Dwell(DwellData {
                    lane: DwellLane::Other,
                    page: "board".into(),
                }),
            },
        ],
        ..Default::default()
    };

    let all_dash = compute_dashboard_scoped(
        &local,
        &[],
        &act,
        DashboardScope::default(),
        &tz,
        &[],
        ViewOptions::with_now(now),
    );
    assert_eq!(all_dash.project_stats.len(), 2);
    let local_p = all_dash
        .project_stats
        .iter()
        .find(|p| p.id == "fiber")
        .unwrap();
    let devpc_p = all_dash
        .project_stats
        .iter()
        .find(|p| p.id == rem_fiber_id)
        .unwrap();
    assert_eq!(
        local_p.host_badge.as_deref(),
        Some(crate::platform::LOCAL_HOST_NAME)
    );
    assert_eq!(devpc_p.host_badge.as_deref(), Some("devpc"));
    assert_eq!(all_dash.host_stats.len(), 3);
    let gpu = all_dash
        .host_stats
        .iter()
        .find(|h| h.id == "gpu-box")
        .unwrap();
    assert!(gpu.offline);

    let devpc_dash = compute_dashboard_scoped(
        &local,
        &[],
        &act,
        DashboardScope::new(None, Some("devpc")),
        &tz,
        &[],
        ViewOptions::with_now(now),
    );
    assert_eq!(devpc_dash.project_stats.len(), 1);
    assert_eq!(devpc_dash.project_stats[0].id, rem_fiber_id);
    assert_eq!(devpc_dash.time_totals.dwell_total_ms, 5 * min);
}
