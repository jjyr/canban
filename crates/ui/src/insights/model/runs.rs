//! Pure agent-run reconstruction, stage-dwell analytics, trigger/intake classification,
//! parallel-interval sweep, and chart-point downsampling.
//!
//! Keeps event-log reconstruction isolated from top-level dashboard assembly.

use super::{ChartPoint, IntakeKind, OutcomeKind, TimingStat, TriggerKind};
use canban_types::{Card, CardContent, Event, ExecutionTrigger, Snapshot};
use chrono::{Datelike, Duration, NaiveDate, TimeZone};
use std::collections::BTreeMap;

pub(super) fn compute_peak_parallel(intervals: &[(u64, u64)]) -> usize {
    let mut points: Vec<(u64, i32)> = Vec::with_capacity(intervals.len() * 2);
    for &(s, e) in intervals {
        if e > s {
            points.push((s, 1));
            points.push((e, -1));
        }
    }
    points.sort_by_key(|&(t, d)| (t, d));
    let mut cur = 0i32;
    let mut peak = 0i32;
    for (_, d) in points {
        cur += d;
        if cur > peak {
            peak = cur;
        }
    }
    peak.max(0) as usize
}

pub(super) fn downsample_bars(raw: &[u64], max_bars: usize) -> Vec<u64> {
    if raw.len() <= max_bars || max_bars == 0 {
        return raw.to_vec();
    }
    let mut out = vec![0u64; max_bars];
    let n = raw.len();
    for (i, &val) in raw.iter().enumerate() {
        let slot = (i * max_bars) / n;
        out[slot] = out[slot].saturating_add(val);
    }
    out
}

pub(super) fn build_chart_points(
    start: NaiveDate,
    range_days: i64,
    time_by_day: Option<&BTreeMap<NaiveDate, (u64, u64)>>,
    tasks_by_day: Option<&BTreeMap<NaiveDate, u64>>,
    max_slots: usize,
) -> Vec<ChartPoint> {
    let n = range_days.max(1) as usize;
    let slots = n.min(max_slots.max(1));
    let mut first_day: Vec<Option<NaiveDate>> = vec![None; slots];
    let mut last_day: Vec<Option<NaiveDate>> = vec![None; slots];
    let mut pts = vec![ChartPoint::default(); slots];

    for i in 0..n {
        let d = start + Duration::days(i as i64);
        let slot = (i * slots) / n;
        if first_day[slot].is_none() {
            first_day[slot] = Some(d);
        }
        last_day[slot] = Some(d);
        if let Some((agent_ms, dwell_ms)) = time_by_day.and_then(|m| m.get(&d).copied()) {
            pts[slot].agent_ms = pts[slot].agent_ms.saturating_add(agent_ms);
            pts[slot].dwell_ms = pts[slot].dwell_ms.saturating_add(dwell_ms);
        }
        if let Some(tasks) = tasks_by_day.and_then(|m| m.get(&d).copied()) {
            pts[slot].tasks = pts[slot].tasks.saturating_add(tasks);
        }
    }

    for slot in 0..slots {
        pts[slot].label = match (first_day[slot], last_day[slot]) {
            (Some(a), Some(b)) if a == b => a.format("%b %-d").to_string(),
            (Some(a), Some(b)) if a.month() == b.month() => {
                format!("{}–{}", a.format("%b %-d"), b.day())
            }
            (Some(a), Some(b)) => format!("{}–{}", a.format("%b %-d"), b.format("%b %-d")),
            _ => String::new(),
        };
    }
    pts
}

#[derive(Clone, Debug)]
pub(super) struct ReconstructedRun {
    pub(super) terminal_id: String,
    pub(super) run_number: u32,
    pub(super) card_ids: Vec<String>,
    pub(super) project_id: String,
    pub(super) ended_at: Option<u64>,
    pub(super) profile_id: String,
    pub(super) explicit_provider: Option<String>,
    pub(super) trigger: TriggerKind,
    pub(super) queued_at: Option<u64>,
    pub(super) started_at: Option<u64>,
    pub(super) scheduled_at: u64,
    pub(super) outcome: OutcomeKind,
    pub(super) cancelled_before_start: bool,
}

pub(super) fn local_date<Tz: TimeZone>(ms: u64, tz: &Tz) -> NaiveDate {
    let secs = i64::try_from(ms / 1000).unwrap_or(0);
    let nsecs = ((ms % 1000) * 1_000_000) as u32;
    tz.timestamp_opt(secs, nsecs)
        .single()
        .or_else(|| tz.timestamp_opt(secs, 0).single())
        .or_else(|| tz.timestamp_opt(0, 0).single())
        .map(|dt| dt.date_naive())
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).unwrap())
}

pub(super) fn weekday_short(d: NaiveDate) -> &'static str {
    match d.weekday() {
        chrono::Weekday::Mon => "Mon",
        chrono::Weekday::Tue => "Tue",
        chrono::Weekday::Wed => "Wed",
        chrono::Weekday::Thu => "Thu",
        chrono::Weekday::Fri => "Fri",
        chrono::Weekday::Sat => "Sat",
        chrono::Weekday::Sun => "Sun",
    }
}

pub(super) fn month_short(month: u32) -> &'static str {
    match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        12 => "Dec",
        _ => "",
    }
}

pub(super) fn classify_trigger(
    raw_trigger: Option<&str>,
    raw_origin: Option<&str>,
    has_workflow_run: bool,
) -> TriggerKind {
    if let Some(t) = raw_trigger {
        let parsed = ExecutionTrigger::parse(t);
        if parsed.is_comment() {
            return TriggerKind::Mention;
        }
        if matches!(parsed, ExecutionTrigger::Interactive) && !has_workflow_run {
            return TriggerKind::Interactive;
        }
        if parsed.is_automatic() || has_workflow_run {
            return TriggerKind::Workflow;
        }
    }
    match raw_origin.unwrap_or_default() {
        "comment" => TriggerKind::Mention,
        "manual" | "interactive" if !has_workflow_run => TriggerKind::Interactive,
        _ => TriggerKind::Workflow,
    }
}

pub(super) fn median_u64(mut values: Vec<u64>) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some(values[mid - 1] / 2 + values[mid] / 2 + (values[mid - 1] % 2 + values[mid] % 2) / 2)
    }
}

pub(super) fn mean_u64(values: &[u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let sum: u128 = values.iter().map(|&v| u128::from(v)).sum();
    Some((sum / values.len() as u128) as u64)
}

pub(super) fn build_timing_stat(current: Vec<u64>, previous: Vec<u64>) -> TimingStat {
    let samples = current.len();
    let avg_ms = mean_u64(&current);
    let p50_ms = median_u64(current);
    let prev_avg_ms = mean_u64(&previous);
    TimingStat {
        avg_ms,
        p50_ms,
        samples,
        prev_avg_ms,
    }
}

pub(super) fn parse_stage_transition(ev: &Event) -> Option<(String, String)> {
    let from = ev.data["from"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let to = ev.data["to"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(f), Some(t)) = (from, to) {
        return Some((f.to_ascii_lowercase(), t.to_ascii_lowercase()));
    }
    if let Some((lhs, rhs)) = ev
        .message
        .split_once('→')
        .or_else(|| ev.message.split_once("->"))
    {
        let f = lhs.trim();
        let t = rhs.trim();
        if !f.is_empty() && !t.is_empty() {
            return Some((f.to_ascii_lowercase(), t.to_ascii_lowercase()));
        }
    }
    if let Some(t) = to {
        return Some((String::new(), t.to_ascii_lowercase()));
    }
    None
}

/// Computes total dwell time (accumulating rework visits) and the last exit timestamp
/// for `target_stage` on a single card. `terminal_at` closes an open interval when the
/// card resolves or enters delivery without emitting an explicit stage exit.
pub(super) fn compute_stage_dwell(
    events: &[&Event],
    target_stage: &str,
    terminal_at: Option<u64>,
) -> Option<(u64, u64)> {
    let mut entered_at: Option<u64> = None;
    let mut total_ms: u64 = 0;
    let mut last_exit_at: Option<u64> = None;

    for ev in events {
        if ev.kind != "card.stage_changed" || ev.created_at == 0 {
            continue;
        }
        let Some((from, to)) = parse_stage_transition(ev) else {
            continue;
        };
        if let Some(start) = entered_at {
            if to != target_stage && ev.created_at >= start {
                total_ms = total_ms.saturating_add(ev.created_at - start);
                last_exit_at = Some(ev.created_at);
                entered_at = None;
            }
        } else if to == target_stage && from != target_stage {
            entered_at = Some(ev.created_at);
        }
    }

    if let (Some(start), Some(end)) = (entered_at, terminal_at)
        && end >= start
    {
        total_ms = total_ms.saturating_add(end - start);
        last_exit_at = Some(end);
    }

    last_exit_at.map(|exit_ts| (total_ms, exit_ts))
}

pub(super) fn card_is_pr_merge(card: &Card) -> bool {
    card.is_github_pr()
        || card.pull_request.as_ref().is_some_and(|pr| pr.number > 0)
        || card
            .delivery
            .as_ref()
            .is_some_and(|d| d.request_key.starts_with("github:"))
}

pub(super) fn classify_card_intake(card: &Card, card_events: Option<&Vec<&Event>>) -> IntakeKind {
    let created_ev = card_events.and_then(|evs| evs.iter().find(|e| e.kind == "card.created"));
    if let Some(ev) = created_ev {
        if ev.data["initial_sync"].as_bool() == Some(true) {
            return IntakeKind::InitialSync;
        }
        match ev.data["source_kind"].as_str().unwrap_or_default() {
            "github.pr" => return IntakeKind::GitHubPr,
            "github.issue" => return IntakeKind::GitHubIssue,
            _ => {}
        }
    }
    match &card.content {
        CardContent::GitHubPr { .. } => IntakeKind::GitHubPr,
        CardContent::GitHubIssue { .. } => IntakeKind::GitHubIssue,
        CardContent::Local => {
            if card.pull_request.as_ref().is_some_and(|pr| pr.number > 0)
                && card.created_by.is_empty()
            {
                IntakeKind::GitHubPr
            } else {
                IntakeKind::LocalManual
            }
        }
    }
}

pub(super) fn resolve_merged_at(card: &Card, card_events: Option<&Vec<&Event>>) -> Option<u64> {
    if let Some(ts) = card.resolved_at() {
        return Some(ts);
    }
    if let Some(events) = card_events
        && let Some(ts) = events
            .iter()
            .rev()
            .find(|e| {
                matches!(
                    e.kind.as_str(),
                    "review.merged"
                        | "github.pr_merged"
                        | "github.pr_delivered"
                        | "github.pr.merged"
                        | "card.resolved"
                )
            })
            .map(|e| e.created_at)
            .filter(|&t| t > 0)
    {
        return Some(ts);
    }
    None
}

pub(super) fn resolve_work_started_at(
    _card: &Card,
    merged_at: u64,
    card_events: Option<&Vec<&Event>>,
) -> Option<u64> {
    card_events?
        .iter()
        .filter(|ev| {
            ev.created_at > 0
                && ev.created_at <= merged_at
                && matches!(
                    ev.kind.as_str(),
                    "execution.started" | "execution.continued"
                )
        })
        .map(|ev| ev.created_at)
        .min()
}

pub(super) fn extract_profile_from_terminal_or_actor<'a>(
    card_id: &str,
    terminal_id: &'a str,
    actor: &'a str,
) -> String {
    if let Some(rest) = terminal_id.strip_prefix(card_id)
        && let Some(profile) = rest.strip_prefix(':')
        && !profile.is_empty()
    {
        return profile.to_owned();
    }
    if let Some((_, profile)) = terminal_id.rsplit_once(':')
        && !profile.is_empty()
    {
        return profile.to_owned();
    }
    if let Some(profile) = actor.strip_prefix("agent:")
        && !profile.is_empty()
    {
        return profile.to_owned();
    }
    "task_agent".into()
}

pub(super) fn reconstruct_runs(
    snapshot: &Snapshot,
    in_scope_project: impl Fn(&str) -> bool,
    valid_cards: &BTreeMap<&str, &Card>,
    events_by_card: &BTreeMap<&str, Vec<&Event>>,
) -> Vec<ReconstructedRun> {
    let mut by_terminal: BTreeMap<String, BTreeMap<u32, ReconstructedRun>> = BTreeMap::new();
    let mut synthetic_seq: u32 = 1_000_000;

    let mut sorted_events: Vec<&Event> = events_by_card
        .values()
        .flat_map(|evs| evs.iter().copied())
        .filter(|ev| {
            matches!(
                ev.kind.as_str(),
                "execution.queued"
                    | "execution.retry_queued"
                    | "execution.started"
                    | "execution.continued"
                    | "execution.reported"
                    | "execution.failed"
                    | "execution.missing"
                    | "execution.close_requested"
                    | "execution.idle_closed"
            )
        })
        .collect();
    sorted_events.sort_by_key(|ev| (ev.created_at, ev.sequence));

    for ev in sorted_events {
        if ev.kind == "execution.retry_queued"
            && ev.data["queued_for_delivery"].as_bool() == Some(true)
        {
            continue;
        }

        let terminal_id = ev.data["terminal_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                ev.actor
                    .strip_prefix("agent:")
                    .filter(|s| !s.is_empty())
                    .map(|p| format!("{}:{p}", ev.card_id))
            })
            .unwrap_or_else(|| format!("{}:task_agent", ev.card_id));
        let profile_id =
            extract_profile_from_terminal_or_actor(&ev.card_id, &terminal_id, &ev.actor);
        let explicit_num = ev.data["run_number"].as_u64().unwrap_or(0) as u32;
        let has_wf = ev.data["workflow_run_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty());
        let trigger = classify_trigger(
            ev.data["trigger"].as_str(),
            ev.data["origin"].as_str(),
            has_wf,
        );

        let runs = by_terminal.entry(terminal_id.clone()).or_default();

        match ev.kind.as_str() {
            "execution.queued" | "execution.retry_queued" => {
                let key = if explicit_num > 0 {
                    explicit_num
                } else {
                    synthetic_seq += 1;
                    synthetic_seq
                };
                let entry = runs.entry(key).or_insert_with(|| ReconstructedRun {
                    terminal_id: terminal_id.clone(),
                    run_number: explicit_num,
                    card_ids: vec![ev.card_id.clone()],
                    project_id: ev.project_id.clone(),
                    ended_at: None,
                    profile_id,
                    explicit_provider: None,
                    trigger,
                    queued_at: Some(ev.created_at),
                    started_at: None,
                    scheduled_at: ev.created_at,
                    outcome: OutcomeKind::Active,
                    cancelled_before_start: false,
                });
                if entry.queued_at.is_none() {
                    entry.queued_at = Some(ev.created_at);
                }
                if ev.created_at > 0
                    && (entry.scheduled_at == 0 || ev.created_at < entry.scheduled_at)
                {
                    entry.scheduled_at = ev.created_at;
                }
            }
            "execution.started" => {
                let target_key = if explicit_num > 0 && runs.contains_key(&explicit_num) {
                    explicit_num
                } else if explicit_num > 0 {
                    if let Some((&old_k, _)) = runs.iter().find(|(k, r)| {
                        **k >= 1_000_000
                            && r.started_at.is_none()
                            && r.outcome == OutcomeKind::Active
                    }) {
                        let mut moved = runs.remove(&old_k).unwrap();
                        moved.run_number = explicit_num;
                        moved.started_at = Some(ev.created_at);
                        runs.insert(explicit_num, moved);
                        continue;
                    }
                    explicit_num
                } else if let Some((&open_k, _)) = runs
                    .iter()
                    .rev()
                    .find(|(_, r)| r.started_at.is_none() && r.outcome == OutcomeKind::Active)
                {
                    open_k
                } else {
                    synthetic_seq += 1;
                    synthetic_seq
                };
                let entry = runs.entry(target_key).or_insert_with(|| ReconstructedRun {
                    terminal_id: terminal_id.clone(),
                    run_number: explicit_num,
                    card_ids: vec![ev.card_id.clone()],
                    project_id: ev.project_id.clone(),
                    ended_at: None,
                    profile_id,
                    explicit_provider: None,
                    trigger,
                    queued_at: None,
                    started_at: Some(ev.created_at),
                    scheduled_at: ev.created_at,
                    outcome: OutcomeKind::Active,
                    cancelled_before_start: false,
                });
                if entry.started_at.is_none() {
                    entry.started_at = Some(ev.created_at);
                }
            }
            "execution.continued" => {
                if explicit_num > 0 && !runs.contains_key(&explicit_num) {
                    let pending_key = runs
                        .iter()
                        .find(|(k, r)| {
                            (**k < explicit_num || **k >= 1_000_000)
                                && r.started_at.is_none()
                                && r.outcome == OutcomeKind::Active
                        })
                        .map(|(&k, _)| k);
                    if let Some(old_k) = pending_key {
                        let mut moved = runs.remove(&old_k).unwrap();
                        moved.run_number = explicit_num;
                        moved.started_at = Some(ev.created_at);
                        runs.insert(explicit_num, moved);
                        continue;
                    }
                }
                let key = if explicit_num > 0 {
                    explicit_num
                } else {
                    synthetic_seq += 1;
                    synthetic_seq
                };
                let entry = runs.entry(key).or_insert_with(|| ReconstructedRun {
                    terminal_id: terminal_id.clone(),
                    run_number: explicit_num,
                    card_ids: vec![ev.card_id.clone()],
                    project_id: ev.project_id.clone(),
                    ended_at: None,
                    profile_id,
                    explicit_provider: None,
                    trigger,
                    queued_at: None,
                    started_at: Some(ev.created_at),
                    scheduled_at: ev.created_at,
                    outcome: OutcomeKind::Active,
                    cancelled_before_start: false,
                });
                if entry.started_at.is_none() {
                    entry.started_at = Some(ev.created_at);
                }
            }
            "execution.reported" => {
                let state = ev.data["state"].as_str().unwrap_or_default();
                let mapped = match state {
                    "completed" | "backlog" => Some(OutcomeKind::Completed),
                    "blocked" => Some(OutcomeKind::Blocked),
                    "failed" => Some(OutcomeKind::Failed),
                    _ => None,
                };
                let target_key = if explicit_num > 0 && runs.contains_key(&explicit_num) {
                    Some(explicit_num)
                } else {
                    runs.iter()
                        .rev()
                        .find(|(_, r)| {
                            r.outcome == OutcomeKind::Active && r.scheduled_at <= ev.created_at
                        })
                        .or_else(|| {
                            runs.iter()
                                .rev()
                                .find(|(_, r)| r.scheduled_at <= ev.created_at)
                        })
                        .map(|(&k, _)| k)
                };
                if let Some(k) = target_key {
                    if let Some(out) = mapped
                        && let Some(r) = runs.get_mut(&k)
                    {
                        r.outcome = out;
                        r.ended_at = Some(ev.created_at);
                    }
                } else if state != "working" {
                    let key = if explicit_num > 0 {
                        explicit_num
                    } else {
                        synthetic_seq += 1;
                        synthetic_seq
                    };
                    runs.insert(
                        key,
                        ReconstructedRun {
                            terminal_id: terminal_id.clone(),
                            run_number: explicit_num,
                            card_ids: vec![ev.card_id.clone()],
                            project_id: ev.project_id.clone(),
                            ended_at: None,
                            profile_id,
                            explicit_provider: None,
                            trigger,
                            queued_at: None,
                            started_at: None,
                            scheduled_at: ev.created_at,
                            outcome: mapped.unwrap_or(OutcomeKind::Active),
                            cancelled_before_start: false,
                        },
                    );
                }
            }
            "execution.failed"
            | "execution.missing"
            | "execution.close_requested"
            | "execution.idle_closed" => {
                let target_key = if explicit_num > 0 && runs.contains_key(&explicit_num) {
                    Some(explicit_num)
                } else {
                    runs.iter()
                        .rev()
                        .find(|(_, r)| {
                            r.outcome == OutcomeKind::Active && r.scheduled_at <= ev.created_at
                        })
                        .map(|(&k, _)| k)
                };
                if let Some(k) = target_key
                    && let Some(r) = runs.get_mut(&k)
                    && r.outcome != OutcomeKind::Completed
                {
                    r.outcome = OutcomeKind::Failed;
                    r.ended_at = Some(ev.created_at);
                }
            }
            _ => {}
        }
    }

    for entry in &snapshot.terminals {
        let Some(agent) = &entry.agent else {
            continue;
        };
        if !in_scope_project(&agent.project_id) || !valid_cards.contains_key(agent.card_id.as_str())
        {
            continue;
        }
        let runs = by_terminal.entry(entry.id.clone()).or_default();
        let key = if agent.number > 0 {
            agent.number
        } else {
            synthetic_seq += 1;
            synthetic_seq
        };
        let is_cancelled_unstarted = matches!(agent.state.as_str(), "cancelled" | "superseded")
            && agent.started_at.is_none();
        let trigger_str = agent.trigger.to_string();
        let trigger = classify_trigger(Some(&trigger_str), None, agent.workflow_run_id.is_some());
        let profile_id = if agent.profile.id.is_empty() {
            extract_profile_from_terminal_or_actor(&agent.card_id, &entry.id, "")
        } else {
            agent.profile.id.clone()
        };
        let explicit_prov = {
            let p = agent.profile.provider_name();
            (p != "Unknown").then_some(p)
        };
        let scheduled_at = agent
            .started_at
            .or((agent.updated_at > 0).then_some(agent.updated_at))
            .unwrap_or(entry.created_at);

        if let Some(existing) = runs.get_mut(&key) {
            if existing.explicit_provider.is_none() {
                existing.explicit_provider = explicit_prov;
            }
            if agent.state != "running" && agent.state != "queued" && agent.updated_at > 0 {
                existing.ended_at = existing.ended_at.or(Some(agent.updated_at));
            }
            if is_cancelled_unstarted && existing.started_at.is_none() {
                existing.cancelled_before_start = true;
            } else {
                if existing.started_at.is_none() {
                    existing.started_at = agent.started_at;
                }
                if existing.outcome == OutcomeKind::Active {
                    existing.outcome = match agent.state.as_str() {
                        "completed" | "backlog" => OutcomeKind::Completed,
                        "blocked" => OutcomeKind::Blocked,
                        "failed" => OutcomeKind::Failed,
                        _ => OutcomeKind::Active,
                    };
                }
            }
        } else if !is_cancelled_unstarted && scheduled_at > 0 {
            let outcome = match agent.state.as_str() {
                "completed" | "backlog" => OutcomeKind::Completed,
                "blocked" => OutcomeKind::Blocked,
                "failed" => OutcomeKind::Failed,
                "cancelled" | "superseded" => continue,
                _ => OutcomeKind::Active,
            };
            runs.insert(
                key,
                ReconstructedRun {
                    terminal_id: entry.id.clone(),
                    run_number: agent.number,
                    card_ids: vec![agent.card_id.clone()],
                    project_id: agent.project_id.clone(),
                    ended_at: matches!(
                        agent.state.as_str(),
                        "completed" | "backlog" | "blocked" | "failed" | "cancelled" | "superseded"
                    )
                    .then_some(agent.updated_at),
                    profile_id,
                    explicit_provider: explicit_prov,
                    trigger,
                    queued_at: None,
                    started_at: agent.started_at,
                    scheduled_at,
                    outcome,
                    cancelled_before_start: false,
                },
            );
        }

        if let Some(pending) = &agent.pending
            && pending.queued_at > 0
        {
            let already_recorded = runs.values().any(|r| {
                r.started_at.is_none()
                    && r.outcome == OutcomeKind::Active
                    && r.queued_at
                        .is_some_and(|q| q.abs_diff(pending.queued_at) <= 2_000)
            });
            if !already_recorded {
                synthetic_seq += 1;
                let p_trigger_str = pending.trigger.to_string();
                let p_trigger = classify_trigger(
                    Some(&p_trigger_str),
                    None,
                    pending.workflow_run_id.is_some(),
                );
                let p_profile = if pending.profile.id.is_empty() {
                    extract_profile_from_terminal_or_actor(&agent.card_id, &entry.id, "")
                } else {
                    pending.profile.id.clone()
                };
                let p_prov = {
                    let p = pending.profile.provider_name();
                    (p != "Unknown").then_some(p)
                };
                runs.insert(
                    synthetic_seq,
                    ReconstructedRun {
                        terminal_id: entry.id.clone(),
                        run_number: 0,
                        card_ids: vec![agent.card_id.clone()],
                        project_id: agent.project_id.clone(),
                        ended_at: matches!(
                            agent.state.as_str(),
                            "completed"
                                | "backlog"
                                | "blocked"
                                | "failed"
                                | "cancelled"
                                | "superseded"
                        )
                        .then_some(agent.updated_at),
                        profile_id: p_profile,
                        explicit_provider: p_prov,
                        trigger: p_trigger,
                        queued_at: Some(pending.queued_at),
                        started_at: None,
                        scheduled_at: pending.queued_at,
                        outcome: OutcomeKind::Active,
                        cancelled_before_start: false,
                    },
                );
            }
        }
    }

    let terminal_providers: BTreeMap<&str, String> = snapshot
        .terminals
        .iter()
        .filter_map(|t| {
            let a = t.agent.as_ref()?;
            let p = a.profile.provider_name();
            (p != "Unknown").then_some((t.id.as_str(), p))
        })
        .collect();

    let mut out: Vec<ReconstructedRun> = by_terminal
        .into_values()
        .flat_map(|m| m.into_values())
        .filter(|r| !r.cancelled_before_start && r.scheduled_at > 0)
        .map(|mut r| {
            if r.explicit_provider.is_none()
                && let Some(tp) = terminal_providers.get(r.terminal_id.as_str())
            {
                r.explicit_provider = Some(tp.clone());
            }
            r
        })
        .collect();

    for batch in &snapshot.merge_batches {
        if snapshot
            .terminals
            .iter()
            .any(|t| t.id == batch.id && t.agent.is_some())
        {
            continue;
        }
        if batch.prompt.trim().is_empty()
            || batch.state == "cancelled"
            || batch.created_at == 0
            || !in_scope_project(&batch.project_id)
        {
            continue;
        }
        let outcome = match batch.state.as_str() {
            "completed" => OutcomeKind::Completed,
            "blocked" => OutcomeKind::Blocked,
            "failed" => OutcomeKind::Failed,
            _ => OutcomeKind::Active,
        };
        let profile_id = if batch.profile_id.trim().is_empty() {
            "task_agent".into()
        } else {
            batch.profile_id.clone()
        };
        out.push(ReconstructedRun {
            terminal_id: batch.id.clone(),
            run_number: 1,
            card_ids: batch
                .items
                .iter()
                .filter(|i| valid_cards.contains_key(i.card_id.as_str()))
                .map(|i| i.card_id.clone())
                .collect(),
            project_id: batch.project_id.clone(),
            ended_at: (!batch.active()).then_some(batch.updated_at),
            profile_id,
            explicit_provider: None,
            trigger: TriggerKind::Workflow,
            queued_at: batch.queued_at,
            started_at: batch.started_at,
            scheduled_at: batch.created_at,
            outcome,
            cancelled_before_start: false,
        });
    }

    out
}

pub(super) fn boundary<Tz: TimeZone>(date: NaiveDate, time: chrono::NaiveTime, tz: &Tz) -> u64 {
    let mut naive = date.and_time(time);
    for _ in 0..=180 {
        if let Some(dt) = tz.from_local_datetime(&naive).earliest() {
            return dt.timestamp_millis().max(0) as u64;
        }
        naive += Duration::minutes(1);
    }
    0
}
