//! Top-level Insights dashboard aggregation (`compute`, `compute_dashboard`,
//! `compute_dashboard_scoped`) and model/agent grouping.
//!
//! Combines reconstructed runs, activity dwell streams, token usage, schedules,
//! and pipeline snapshots into a single immutable [`Dashboard`] value.

use super::activity_timeline::{
    ActivityInput, TimelineData, TimelineMergeMarker, collect_managed_agent_terminals, day_rows,
    is_excluded_terminal_dwell, time_totals_filtered, timeline_lanes,
};
use super::runs::{
    boundary, build_chart_points, build_timing_stat, card_is_pr_merge, classify_card_intake,
    compute_peak_parallel, compute_stage_dwell, downsample_bars,
    extract_profile_from_terminal_or_actor, local_date, mean_u64, median_u64, month_short,
    parse_stage_transition, reconstruct_runs, resolve_merged_at, resolve_work_started_at,
    weekday_short,
};
use super::{
    ActivityMetric, AutomationFunnel, Comparison, Dashboard, DayBucket, DurationSample, Efficiency,
    HeatmapCell, HeatmapMetric, HeatmapWeek, HostStat, HourBucket, IntakeBreakdown, IntakeKind,
    ModelAgentStat, OutcomeKind, PipelineSnapshot, ProfileStat, ProjectStat, RangeWindow,
    ScheduleSummary, StageQueueTimings, TriggerKind, TriggerStat, ViewOptions, percentile,
};
use canban_types::{
    ActivityBucket, ActivityDetail, ActivityKind, ActivitySegment, Card, Event, RuntimeConfig,
    Snapshot,
};
use chrono::{Datelike, Duration, NaiveDate, TimeZone, Timelike};
use std::collections::{BTreeMap, BTreeSet};

pub fn group_agents_by_model(
    stats: &[ProfileStat],
    prev_queue_by_model: &BTreeMap<String, Option<u64>>,
) -> Vec<ModelAgentStat> {
    let mut grouped: BTreeMap<String, (ModelAgentStat, BTreeSet<String>, Vec<u64>)> =
        BTreeMap::new();
    for p in stats {
        let entry = grouped.entry(p.model.clone()).or_insert_with(|| {
            (
                ModelAgentStat {
                    model: p.model.clone(),
                    providers: BTreeSet::new(),
                    profiles: BTreeSet::new(),
                    cards_touched: 0,
                    total_runs: 0,
                    completed_runs: 0,
                    blocked_runs: 0,
                    failed_runs: 0,
                    active_runs: 0,
                    human_asks: 0,
                    working_ms: 0,
                    median_queue_wait_ms: None,
                    prev_median_queue_wait_ms: prev_queue_by_model.get(&p.model).copied().flatten(),
                },
                BTreeSet::new(),
                Vec::new(),
            )
        });
        let (agg, cards, waits) = entry;
        agg.providers.insert(p.provider.clone());
        agg.profiles.insert(p.profile_id.clone());
        cards.extend(p.card_ids.iter().cloned());
        agg.total_runs += p.total_runs;
        agg.completed_runs += p.completed_runs;
        agg.blocked_runs += p.blocked_runs;
        agg.failed_runs += p.failed_runs;
        agg.active_runs += p.active_runs;
        agg.human_asks += p.human_asks;
        agg.working_ms += p.working_ms;
        if let Some(q) = p.median_queue_wait_ms {
            waits.push(q);
        }
    }
    let mut out: Vec<ModelAgentStat> = grouped
        .into_values()
        .map(|(mut agg, cards, waits)| {
            agg.cards_touched = cards.len();
            agg.median_queue_wait_ms = median_u64(waits);
            agg
        })
        .collect();
    out.sort_by(|a, b| {
        b.working_ms
            .cmp(&a.working_ms)
            .then_with(|| b.total_runs.cmp(&a.total_runs))
            .then_with(|| a.model.cmp(&b.model))
    });
    out
}

#[cfg(test)]
pub fn compute<Tz: TimeZone>(
    snapshot: &Snapshot,
    events: &[Event],
    scope_project: Option<&str>,
    range: RangeWindow,
    now_ms: u64,
    tz: &Tz,
) -> Dashboard {
    let mut opts = ViewOptions::with_now(now_ms);
    opts.range = range;
    compute_dashboard(
        snapshot,
        events,
        &ActivityInput::default(),
        scope_project,
        tz,
        &[],
        opts,
    )
}

/// Project and host filter scope for [`compute_dashboard_scoped`], owning the canonical
/// project/segment membership predicates across local and remote hosts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DashboardScope<'a> {
    pub project: Option<&'a str>,
    pub host: Option<&'a str>,
}

impl<'a> DashboardScope<'a> {
    pub fn new(project: Option<&'a str>, host: Option<&'a str>) -> Self {
        Self {
            project: project.filter(|s| !s.is_empty()),
            host: host.filter(|s| !s.is_empty()),
        }
    }

    pub fn matches_project(&self, snapshot: &Snapshot, pid: &str) -> bool {
        if let Some(s) = self.project {
            return s == pid;
        }
        if let Some(hs) = self.host {
            return snapshot.project_host(pid) == hs;
        }
        snapshot.projects.is_empty() || snapshot.projects.iter().any(|p| p.id == pid)
    }

    pub fn matches_segment(&self, snapshot: &Snapshot, seg: &ActivitySegment) -> bool {
        let Some(hs) = self.host else {
            return true;
        };
        if let Some(pid) = seg.project_id.as_deref().filter(|p| !p.is_empty()) {
            return snapshot.project_host(pid) == hs;
        }
        if let Some(tid) = seg.terminal_id.as_deref().filter(|t| !t.is_empty()) {
            return snapshot.terminal_host(tid) == hs;
        }
        hs == "local"
    }
}

pub fn compute_dashboard<Tz: TimeZone>(
    snapshot: &Snapshot,
    events: &[Event],
    activity: &ActivityInput,
    scope_project: Option<&str>,
    tz: &Tz,
    profiles: &[RuntimeConfig],
    opts: ViewOptions,
) -> Dashboard {
    compute_dashboard_scoped(
        snapshot,
        events,
        activity,
        DashboardScope::new(scope_project, None),
        tz,
        profiles,
        opts,
    )
}

pub fn compute_dashboard_scoped<Tz: TimeZone>(
    snapshot: &Snapshot,
    events: &[Event],
    activity: &ActivityInput,
    scope: DashboardScope<'_>,
    tz: &Tz,
    profiles: &[RuntimeConfig],
    opts: ViewOptions,
) -> Dashboard {
    let ViewOptions {
        range,
        now_ms,
        selected,
        comparison,
        heatmap_metric,
        hourly_metric,
        agent_group,
        trend_days,
        exclude_initial_sync,
    } = opts;
    let normalized_scope = DashboardScope::new(scope.project, scope.host);
    let scope = normalized_scope.project;
    let in_scope = |pid: &str| normalized_scope.matches_project(snapshot, pid);
    let seg_in_host_scope = |s: &ActivitySegment| normalized_scope.matches_segment(snapshot, s);
    let now = chrono::DateTime::from_timestamp_millis(now_ms as i64)
        .unwrap()
        .with_timezone(tz);
    let actual_today = now.date_naive();
    let today = selected.unwrap_or(actual_today).min(actual_today);
    let partial = today == actual_today;
    let start = today - Duration::days(range.days() - 1);
    let midnight = chrono::NaiveTime::MIN;
    let from = boundary(start, midnight, tz);
    let until = if partial {
        now_ms.saturating_add(1)
    } else {
        boundary(today + Duration::days(1), midnight, tz)
    };
    let shift = if range == RangeWindow::Today && comparison == Comparison::LastWeek {
        7
    } else {
        range.days()
    };
    let previous_start = start - Duration::days(shift);
    let previous_date = today - Duration::days(shift);
    let prev_from = boundary(previous_start, midnight, tz);
    let prev_until = if partial {
        boundary(previous_date, now.time(), tz).saturating_add(1)
    } else {
        boundary(previous_date + Duration::days(1), midnight, tz)
    };
    let current = |ts: u64| ts > 0 && ts >= from && ts < until;
    let previous = |ts: u64| ts > 0 && ts >= prev_from && ts < prev_until;

    let managed_terminals = collect_managed_agent_terminals(
        activity
            .period_segments
            .iter()
            .chain(activity.baseline_segments.iter()),
    );
    let cur_segments: Vec<&ActivitySegment> = activity
        .period_segments
        .iter()
        .filter(|s| {
            s.end_ms > from
                && s.start_ms < until
                && scope.is_none_or(|pid| s.project_id.as_deref() == Some(pid))
                && seg_in_host_scope(s)
                && !is_excluded_terminal_dwell(s, snapshot, &managed_terminals)
        })
        .collect();
    let prev_segments: Vec<&ActivitySegment> = activity
        .baseline_segments
        .iter()
        .filter(|s| {
            s.end_ms > prev_from
                && s.start_ms < prev_until
                && scope.is_none_or(|pid| s.project_id.as_deref() == Some(pid))
                && seg_in_host_scope(s)
                && !is_excluded_terminal_dwell(s, snapshot, &managed_terminals)
        })
        .collect();
    let cur_buckets: Vec<&ActivityBucket> = activity
        .range_buckets
        .iter()
        .filter(|b| b.end_ms > from && b.start_ms < until)
        .collect();
    let prev_buckets: Vec<&ActivityBucket> = activity
        .baseline_buckets
        .iter()
        .filter(|b| b.end_ms > prev_from && b.start_ms < prev_until)
        .collect();

    let valid_cards: BTreeMap<&str, &Card> = snapshot
        .cards
        .iter()
        .filter(|c| c.removed_at.is_none() && in_scope(&c.project_id))
        .map(|c| (c.id.as_str(), c))
        .collect();

    let mut events_by_card: BTreeMap<&str, Vec<&Event>> = BTreeMap::new();
    for ev in events
        .iter()
        .filter(|e| e.created_at <= now_ms && valid_cards.contains_key(e.card_id.as_str()))
    {
        events_by_card.entry(&ev.card_id).or_default().push(ev);
    }
    for card_events in events_by_card.values_mut() {
        card_events.sort_by_key(|e| (e.created_at, e.sequence));
    }

    let activity_start = activity
        .annual_buckets
        .iter()
        .filter(|b| b.dwell.total() > 0 || b.agent_ms > 0)
        .map(|b| local_date(b.start_ms, tz))
        .chain(
            activity
                .range_buckets
                .iter()
                .filter(|b| b.dwell.total() > 0 || b.agent_ms > 0)
                .map(|b| local_date(b.start_ms, tz)),
        )
        .chain(
            activity
                .period_segments
                .iter()
                .filter(|s| s.duration_ms() > 0)
                .map(|s| local_date(s.start_ms, tz)),
        )
        .min();

    let history_start = valid_cards
        .values()
        .map(|c| c.created_at)
        .chain(
            snapshot
                .projects
                .iter()
                .filter(|p| in_scope(&p.id))
                .map(|p| p.created_at),
        )
        .chain(events_by_card.values().flatten().map(|e| e.created_at))
        .filter(|t| *t > 0 && *t <= now_ms)
        .min()
        .map(|t| local_date(t, tz))
        .into_iter()
        .chain(activity_start)
        .min();

    let mut projects: BTreeMap<String, ProjectStat> = snapshot
        .projects
        .iter()
        .filter(|p| in_scope(&p.id))
        .map(|p| {
            (
                p.id.clone(),
                ProjectStat {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    host_id: snapshot.project_host(&p.id).to_owned(),
                    host_badge: snapshot.project_host_badge(&p.id),
                    ..Default::default()
                },
            )
        })
        .collect();

    let mut pipeline = PipelineSnapshot {
        merging_now: snapshot
            .merging_cards
            .iter()
            .filter(|cid| valid_cards.contains_key(cid.as_str()))
            .count(),
        ..Default::default()
    };
    let mut intake = IntakeBreakdown::default();

    let mut daily_created = BTreeMap::<NaiveDate, usize>::new();
    let mut daily_initial_sync = BTreeMap::<NaiveDate, usize>::new();
    let mut daily_local = BTreeMap::<NaiveDate, usize>::new();
    let mut daily_pr = BTreeMap::<NaiveDate, usize>::new();
    let mut daily_manual = BTreeMap::<NaiveDate, usize>::new();
    let mut daily_runs = BTreeMap::<NaiveDate, [usize; 4]>::new();
    let mut daily_cycles = BTreeMap::<NaiveDate, Vec<u64>>::new();
    let mut daily_touches = BTreeMap::<NaiveDate, usize>::new();

    let mut efficiency = Efficiency::default();
    let mut created_ids = Vec::new();
    let mut merged_ids = Vec::new();
    let mut created_total = 0;
    let mut initial_sync_period = 0;
    let mut previous_created = 0;
    let mut merged_total = 0;
    let mut prev_merged_total = 0;
    let mut local_merges = 0;
    let mut pr_merges = 0;
    let mut prev_local_merges = 0;
    let mut prev_pr_merges = 0;
    let mut manual_resolutions = 0;
    let mut unknown_merge_dates = 0;
    let mut created_times = Vec::new();
    let mut merge_times = Vec::new();
    let mut start_times = Vec::new();
    let mut human_asks_by_profile_period = BTreeMap::<String, usize>::new();
    let mut human_asks_period = 0usize;
    let mut prev_human_asks_period = 0usize;
    let mut reviewed_cards: BTreeSet<String> = BTreeSet::new();
    let mut zero_human_resolved = 0usize;
    let mut prev_zero_human_resolved = 0usize;
    let mut merges_on_selected_day: Vec<TimelineMergeMarker> = Vec::new();

    let mut project_merges: BTreeMap<String, BTreeMap<NaiveDate, usize>> = BTreeMap::new();

    let workflow_runs_by_id: BTreeMap<&str, &canban_types::WorkflowRun> = snapshot
        .workflow_runs
        .iter()
        .filter(|w| in_scope(&w.project_id))
        .map(|w| (w.id.as_str(), w))
        .collect();
    let merge_batches_by_id: BTreeMap<&str, &canban_types::MergeBatch> = snapshot
        .merge_batches
        .iter()
        .filter(|b| in_scope(&b.project_id))
        .map(|b| (b.id.as_str(), b))
        .collect();
    let questions_by_id: BTreeMap<&str, &canban_types::Question> = snapshot
        .questions
        .iter()
        .filter(|q| in_scope(&q.project_id))
        .map(|q| (q.id.as_str(), q))
        .collect();
    let mut comment_created_by_id: BTreeMap<&str, u64> = BTreeMap::new();

    let mut develop_stage_cur = Vec::new();
    let mut develop_stage_prev = Vec::new();
    let mut review_stage_cur = Vec::new();
    let mut review_stage_prev = Vec::new();
    let mut merge_queue_cur = Vec::new();
    let mut merge_queue_prev = Vec::new();
    let mut mention_cur = Vec::new();
    let mut mention_prev = Vec::new();
    let mut mention_by_profile_period: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    // batch_id -> (batch_size, had_conflict)
    let mut mq_batches_period: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    let mut mq_conflict_durations: Vec<u64> = Vec::new();

    for (&cid, evs) in &events_by_card {
        for ev in evs {
            if ev.kind == "comment.created" && ev.created_at > 0 {
                comment_created_by_id.insert(ev.id.as_str(), ev.created_at);
            }
            if matches!(
                ev.kind.as_str(),
                "execution.input_required" | "review.merge_conflict"
            ) && ev.created_at > 0
            {
                let d = local_date(ev.created_at, tz);
                *daily_touches.entry(d).or_default() += 1;
                if current(ev.created_at) {
                    human_asks_period += 1;
                    if let Some(card) = valid_cards.get(cid)
                        && let Some(p) = projects.get_mut(&card.project_id)
                    {
                        p.human_asks += 1;
                    }
                    if ev.kind == "execution.input_required" {
                        let tid = ev.data["terminal_id"].as_str().unwrap_or_default();
                        let prof = extract_profile_from_terminal_or_actor(cid, tid, &ev.actor);
                        *human_asks_by_profile_period.entry(prof).or_default() += 1;
                    }
                }
                if previous(ev.created_at) {
                    prev_human_asks_period += 1;
                }
            }
        }
    }

    for evs in events_by_card.values() {
        for ev in evs {
            if ev.kind != "comment.replied" || ev.created_at == 0 || ev.created_at > now_ms {
                continue;
            }
            let question = ev
                .data
                .get("question_id")
                .and_then(|v| v.as_str())
                .and_then(|qid| questions_by_id.get(qid).copied());
            let start_ts = question
                .map(|q| q.created_at)
                .filter(|&t| t > 0)
                .or_else(|| {
                    ev.data
                        .get("reply_to")
                        .and_then(|v| v.as_str())
                        .and_then(|cid| comment_created_by_id.get(cid).copied())
                });
            if let Some(s) = start_ts
                && s > 0
                && s <= ev.created_at
            {
                let dur = ev.created_at - s;
                if current(ev.created_at) {
                    mention_cur.push(dur);
                    let prof = ev
                        .actor
                        .strip_prefix("agent:")
                        .filter(|p| !p.is_empty())
                        .or_else(|| {
                            question
                                .map(|q| q.profile_id.as_str())
                                .filter(|p| !p.is_empty())
                        });
                    if let Some(p) = prof {
                        mention_by_profile_period
                            .entry(p.to_owned())
                            .or_default()
                            .push(dur);
                    }
                }
                if previous(ev.created_at) {
                    mention_prev.push(dur);
                }
            }
        }
    }

    for card in valid_cards.values() {
        let p = projects
            .entry(card.project_id.clone())
            .or_insert_with(|| ProjectStat {
                id: card.project_id.clone(),
                name: card.project_id.clone(),
                host_id: snapshot.project_host(&card.project_id).to_owned(),
                host_badge: snapshot.project_host_badge(&card.project_id),
                ..Default::default()
            });

        if card.active() && !card.resolved() {
            pipeline.active_wip += 1;
            match card.stage.as_str() {
                "backlog" => {
                    pipeline.backlog += 1;
                    p.wip_backlog += 1;
                }
                "develop" => {
                    pipeline.develop += 1;
                    p.wip_develop += 1;
                }
                "review" => {
                    pipeline.review += 1;
                    p.wip_review += 1;
                }
                _ => {
                    pipeline.other_stage += 1;
                    p.wip_backlog += 1;
                }
            }
            if card.human_gate.is_some() {
                pipeline.human_gated += 1;
                p.wip_gated += 1;
            }
            if card
                .attention
                .as_deref()
                .is_some_and(|a| !a.trim().is_empty())
            {
                pipeline.attention_cards += 1;
            }
        }

        let card_evs = events_by_card.get(card.id.as_str());
        let intake_kind = classify_card_intake(card, card_evs);
        let is_init_sync = intake_kind == IntakeKind::InitialSync;

        if card.created_at > 0 && card.created_at <= now_ms {
            let cd = local_date(card.created_at, tz);
            if is_init_sync {
                *daily_initial_sync.entry(cd).or_default() += 1;
            }
            let counts_as_created = !exclude_initial_sync || !is_init_sync;
            if counts_as_created {
                *daily_created.entry(cd).or_default() += 1;
                created_times.push(card.created_at);
            }
            if current(card.created_at) {
                intake.total_raw += 1;
                match intake_kind {
                    IntakeKind::LocalManual => intake.local_manual += 1,
                    IntakeKind::GitHubPr => intake.github_pr += 1,
                    IntakeKind::GitHubIssue => intake.github_issue += 1,
                    IntakeKind::InitialSync => {
                        intake.initial_sync += 1;
                        initial_sync_period += 1;
                        p.initial_sync += 1;
                    }
                }
                if counts_as_created {
                    created_ids.push(card.id.clone());
                    created_total += 1;
                    p.created += 1;
                    p.cards.insert(card.id.clone());
                }
            }
            if counts_as_created && previous(card.created_at) {
                previous_created += 1;
            }
        }
        let resolved_ts = if card.resolved() {
            resolve_merged_at(card, card_evs).filter(|&t| t <= now_ms)
        } else {
            None
        };

        let mut card_mq_queued_at: Option<u64> = None;
        if let Some(evs) = card_evs {
            for ev in evs {
                if ev.kind != "review.merged" || ev.created_at == 0 || ev.created_at > now_ms {
                    continue;
                }
                let batch_id = ev
                    .data
                    .get("batch_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let explicit_q = ev
                    .data
                    .get("queued_at")
                    .and_then(|v| v.as_u64())
                    .filter(|&t| t > 0);
                if batch_id.is_none() && explicit_q.is_none() {
                    continue;
                }
                let wf_run = ev
                    .data
                    .get("workflow_run_id")
                    .and_then(|v| v.as_str())
                    .and_then(|wid| workflow_runs_by_id.get(wid).copied());
                let batch_opt = batch_id.and_then(|bid| merge_batches_by_id.get(bid).copied());
                let queued_at = explicit_q
                    .or_else(|| {
                        wf_run.and_then(|w| {
                            w.outputs
                                .values()
                                .find_map(|v| v.get("queued_at").and_then(|q| q.as_u64()))
                                .filter(|&t| t > 0)
                        })
                    })
                    .or_else(|| batch_opt.map(|b| b.created_at).filter(|&t| t > 0))
                    .or_else(|| {
                        wf_run.and_then(|w| {
                            w.history
                                .iter()
                                .filter_map(|h| h["at"].as_u64())
                                .filter(|&t| t > 0 && t <= ev.created_at)
                                .max()
                        })
                    });
                if let Some(q) = queued_at
                    && q <= ev.created_at
                {
                    card_mq_queued_at = Some(q);
                    let dur = ev.created_at - q;
                    if current(ev.created_at) {
                        merge_queue_cur.push(dur);
                    }
                    if previous(ev.created_at) {
                        merge_queue_prev.push(dur);
                    }
                }
                if let Some(bid) = batch_id
                    && current(ev.created_at)
                {
                    let bsize = ev
                        .data
                        .get("batch_size")
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize)
                        .filter(|&n| n > 0)
                        .or_else(|| batch_opt.map(|b| b.items.len().max(1)))
                        .unwrap_or(1);
                    let had_conflict = batch_opt.is_some_and(|b| {
                        b.failure_kind.is_some()
                            || !b.conflict_files.is_empty()
                            || !b.prompt.trim().is_empty()
                    });
                    let entry = mq_batches_period
                        .entry(bid.to_owned())
                        .or_insert((bsize, had_conflict));
                    entry.0 = entry.0.max(bsize);
                    entry.1 |= had_conflict;
                }
            }

            if !card.resolved() && card.stage == "review" && card.created_at < until {
                reviewed_cards.insert(card.id.clone());
            }
            if evs.iter().any(|ev| {
                ev.kind == "card.stage_changed"
                    && current(ev.created_at)
                    && parse_stage_transition(ev).is_some_and(|(_, to)| to == "review")
            }) {
                reviewed_cards.insert(card.id.clone());
            }
            if let Some((dur, exit_ts)) = compute_stage_dwell(evs, "develop", resolved_ts) {
                if current(exit_ts) {
                    develop_stage_cur.push(dur);
                }
                if previous(exit_ts) {
                    develop_stage_prev.push(dur);
                }
            }
            let review_terminal = card_mq_queued_at.or(resolved_ts);
            if let Some((dur, exit_ts)) = compute_stage_dwell(evs, "review", review_terminal) {
                if current(exit_ts) {
                    review_stage_cur.push(dur);
                }
                if previous(exit_ts) {
                    review_stage_prev.push(dur);
                }
            }
        }

        if !card.resolved() {
            continue;
        }
        let Some(merged_at) = resolve_merged_at(card, card_evs) else {
            unknown_merge_dates += 1;
            continue;
        };
        if merged_at > now_ms {
            continue;
        }
        merge_times.push(merged_at);
        let d = local_date(merged_at, tz);
        let is_pr = card_is_pr_merge(card);
        if card.merged() {
            *if is_pr {
                daily_pr.entry(d).or_default()
            } else {
                daily_local.entry(d).or_default()
            } += 1;
        } else {
            *daily_manual.entry(d).or_default() += 1;
        }
        *project_merges
            .entry(card.project_id.clone())
            .or_default()
            .entry(d)
            .or_default() += 1;
        let had_human_ask = card_evs.is_some_and(|evs| {
            evs.iter().any(|e| {
                matches!(
                    e.kind.as_str(),
                    "execution.input_required" | "review.merge_conflict"
                )
            })
        });
        if current(merged_at) {
            merged_ids.push(card.id.clone());
            merged_total += 1;
            p.merged += 1;
            p.cards.insert(card.id.clone());
            if !had_human_ask {
                zero_human_resolved += 1;
            }
            if d == today {
                merges_on_selected_day.push(TimelineMergeMarker {
                    timestamp_ms: merged_at,
                    project_id: card.project_id.clone(),
                    card_id: card.id.clone(),
                    card_number: card.number,
                    title: card.title.clone(),
                });
            }
            if !card.merged() {
                manual_resolutions += 1;
            } else {
                reviewed_cards.insert(card.id.clone());
                if is_pr {
                    pr_merges += 1;
                } else {
                    local_merges += 1;
                }
            }
        }
        if previous(merged_at) {
            prev_merged_total += 1;
            if !had_human_ask {
                prev_zero_human_resolved += 1;
            }
            if card.merged() {
                if is_pr {
                    prev_pr_merges += 1;
                } else {
                    prev_local_merges += 1;
                }
            }
        }
        if let Some(began) = resolve_work_started_at(card, merged_at, card_evs) {
            let dur = merged_at - began;
            daily_cycles.entry(d).or_default().push(dur);
            let sample = DurationSample {
                card_id: card.id.clone(),
                number: card.number,
                title: card.title.clone(),
                project: p.name.clone(),
                profile: None,
                start: began,
                end: merged_at,
                duration: dur,
            };
            if current(merged_at) {
                efficiency.cycle.push(sample.clone());
            }
            if previous(merged_at) {
                efficiency.previous_cycle.push(sample);
            }
        }
    }

    for batch in &snapshot.merge_batches {
        if !in_scope(&batch.project_id) || batch.created_at == 0 || batch.state == "cancelled" {
            continue;
        }
        let ts = batch.started_at.unwrap_or(batch.created_at);
        if current(ts) {
            pipeline.merge_batches_period += 1;
            let had_conflict = batch.failure_kind.as_deref() == Some("conflict")
                || batch.failure_kind.is_some()
                || !batch.conflict_files.is_empty()
                || !batch.prompt.trim().is_empty();
            if had_conflict {
                pipeline.conflict_batches_period += 1;
                if !batch.active() && batch.updated_at >= batch.created_at {
                    mq_conflict_durations.push(batch.updated_at - batch.created_at);
                }
            }
            let bsize = batch.items.len().max(1);
            let entry = mq_batches_period
                .entry(batch.id.clone())
                .or_insert((bsize, had_conflict));
            entry.0 = entry.0.max(bsize);
            entry.1 |= had_conflict;
        }
    }

    let workflow_runs_completed = snapshot
        .workflow_runs
        .iter()
        .filter(|w| in_scope(&w.project_id) && w.state == "completed" && current(w.updated_at))
        .count();

    let mut schedules = ScheduleSummary {
        configured: snapshot
            .schedule_states
            .iter()
            .filter(|st| st.project_id.is_empty() || in_scope(&st.project_id))
            .count(),
        ..Default::default()
    };
    for sr in &snapshot.scheduled_runs {
        if !sr.project_id.is_empty() && !in_scope(&sr.project_id) {
            continue;
        }
        let ts = sr.started_at.unwrap_or(sr.scheduled_at);
        if current(ts) {
            schedules.runs_in_period += 1;
            match sr.state.as_str() {
                "completed" => schedules.completed += 1,
                "failed" | "blocked" => schedules.failed_or_blocked += 1,
                "running" | "starting" | "queued" => schedules.active += 1,
                _ => {}
            }
        }
    }

    let mut runs = reconstruct_runs(snapshot, in_scope, &valid_cards, &events_by_card);
    runs.retain(|r| r.scheduled_at <= now_ms);
    let mut scheduled_total = 0;
    let mut prev_scheduled_total = 0;
    let mut outcomes = [0usize; 4];
    let mut prev_outcomes = [0usize; 4];
    let mut profile_map: BTreeMap<String, ProfileStat> = BTreeMap::new();
    let mut profile_waits: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut prev_profile_waits: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut model_waits: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut prev_model_waits: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut profile_execs: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut develop_exec_cur: Vec<u64> = Vec::new();
    let mut develop_exec_prev: Vec<u64> = Vec::new();
    let mut trigger_counts: BTreeMap<TriggerKind, usize> = BTreeMap::new();
    let mut agent_touched_cards: BTreeSet<String> = BTreeSet::new();
    let mut used_runs = 0;
    let mut global_run_intervals: Vec<(u64, u64)> = Vec::new();
    let mut host_run_intervals: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    let mut project_daily_tasks: BTreeMap<String, BTreeMap<NaiveDate, u64>> = BTreeMap::new();
    let mut host_daily_tasks: BTreeMap<String, BTreeMap<NaiveDate, u64>> = BTreeMap::new();

    for run in &runs {
        let Some(began) = run.started_at.filter(|t| *t > 0 && *t <= now_ms) else {
            continue;
        };
        let index = match run.outcome {
            OutcomeKind::Completed => 0,
            OutcomeKind::Blocked => 1,
            OutcomeKind::Failed => 2,
            OutcomeKind::Active => 3,
        };
        let began_date = local_date(began, tz);
        daily_runs.entry(began_date).or_default()[index] += 1;
        start_times.push(began);
        if previous(began) {
            prev_scheduled_total += 1;
            prev_outcomes[index] += 1;
        }
        let run_end = run.ended_at.unwrap_or(now_ms).min(now_ms);
        let overlaps = began < until && run_end >= from;
        if overlaps {
            let s = began.max(from);
            let e = run_end.min(until);
            if e > s {
                global_run_intervals.push((s, e));
                let hid = snapshot.project_host(&run.project_id);
                let hkey = if hid.is_empty() { "local" } else { hid };
                host_run_intervals
                    .entry(hkey.to_owned())
                    .or_default()
                    .push((s, e));
            }
        }
        if current(began) {
            scheduled_total += 1;
            outcomes[index] += 1;
            *trigger_counts.entry(run.trigger).or_default() += 1;
            *project_daily_tasks
                .entry(run.project_id.clone())
                .or_default()
                .entry(began_date)
                .or_default() += 1;
            let hid = snapshot.project_host(&run.project_id);
            let hkey = if hid.is_empty() { "local" } else { hid };
            *host_daily_tasks
                .entry(hkey.to_owned())
                .or_default()
                .entry(began_date)
                .or_default() += 1;
            if let Some(p) = projects.get_mut(&run.project_id) {
                p.agent_runs += 1;
                match index {
                    0 => p.completed_runs += 1,
                    1 => p.blocked_runs += 1,
                    2 => p.failed_runs += 1,
                    _ => p.active_runs += 1,
                }
            }
        }
        let provider = run
            .explicit_provider
            .clone()
            .or_else(|| {
                profiles
                    .iter()
                    .find(|p| p.id == run.profile_id)
                    .map(RuntimeConfig::provider_name)
            })
            .or_else(|| {
                snapshot
                    .terminals
                    .iter()
                    .filter_map(|t| t.agent.as_ref())
                    .find(|a| a.project_id == run.project_id && a.profile.id == run.profile_id)
                    .map(|a| a.profile.provider_name())
            })
            .unwrap_or_else(|| "Unknown".into());
        let model = snapshot
            .terminals
            .iter()
            .filter_map(|t| t.agent.as_ref())
            .find(|a| a.project_id == run.project_id && a.profile.id == run.profile_id)
            .map(|a| a.profile.effective_model())
            .or_else(|| {
                profiles
                    .iter()
                    .find(|p| p.id == run.profile_id)
                    .map(RuntimeConfig::effective_model)
            })
            .unwrap_or_else(|| "default".into());
        let group_key = format!("{}:{}", run.profile_id, provider.to_ascii_lowercase());

        if overlaps {
            used_runs += 1;
            let stat = profile_map
                .entry(group_key.clone())
                .or_insert_with(|| ProfileStat {
                    card_ids: BTreeSet::new(),
                    profile_id: run.profile_id.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    cards_touched: 0,
                    median_queue_wait_ms: None,
                    prev_median_queue_wait_ms: None,
                    avg_exec_ms: None,
                    avg_mention_reply_ms: None,
                    working_ms: 0,
                    total_runs: 0,
                    overlapping_runs: 0,
                    completed_runs: 0,
                    blocked_runs: 0,
                    failed_runs: 0,
                    active_runs: 0,
                    human_asks: 0,
                });
            stat.overlapping_runs += 1;
            if current(began) {
                stat.total_runs += 1;
                match index {
                    0 => stat.completed_runs += 1,
                    1 => stat.blocked_runs += 1,
                    2 => stat.failed_runs += 1,
                    _ => stat.active_runs += 1,
                }
            }
            for id in &run.card_ids {
                stat.card_ids.insert(id.clone());
                agent_touched_cards.insert(id.clone());
                if let Some(p) = projects.get_mut(&run.project_id) {
                    p.cards.insert(id.clone());
                    p.profiles.insert(run.profile_id.clone());
                }
            }
        }
        if run.outcome != OutcomeKind::Active
            && let Some(ended) = run.ended_at.filter(|&e| e >= began && e <= now_ms)
        {
            let exec_dur = ended - began;
            if current(ended) {
                profile_execs
                    .entry(group_key.clone())
                    .or_default()
                    .push(exec_dur);
                if !matches!(run.profile_id.as_str(), "reviewer" | "merger" | "manual") {
                    develop_exec_cur.push(exec_dur);
                }
            }
            if previous(ended)
                && !matches!(run.profile_id.as_str(), "reviewer" | "merger" | "manual")
            {
                develop_exec_prev.push(exec_dur);
            }
        }
        if let Some(queued) = run.queued_at.filter(|q| *q > 0 && *q <= began) {
            let card = run
                .card_ids
                .iter()
                .find_map(|id| valid_cards.get(id.as_str()));
            let sample = DurationSample {
                card_id: card.map(|c| c.id.clone()).unwrap_or_default(),
                number: card.map(|c| c.number).unwrap_or(0),
                title: card
                    .map(|c| c.title.clone())
                    .unwrap_or_else(|| "Merge batch".into()),
                project: projects
                    .get(&run.project_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| run.project_id.clone()),
                profile: Some(run.profile_id.clone()),
                start: queued,
                end: began,
                duration: began - queued,
            };
            if current(began) {
                profile_waits
                    .entry(group_key.clone())
                    .or_default()
                    .push(sample.duration);
                model_waits
                    .entry(model.clone())
                    .or_default()
                    .push(sample.duration);
                efficiency.queue.push(sample.clone());
            }
            if previous(began) {
                prev_profile_waits
                    .entry(group_key)
                    .or_default()
                    .push(sample.duration);
                prev_model_waits
                    .entry(model)
                    .or_default()
                    .push(sample.duration);
                efficiency.previous_queue.push(sample);
            }
        }
    }

    let mut add_agent_work = |profile_id: &str, provider: &str, model: &str, ms: u64| {
        if ms == 0 {
            return;
        }
        let gkey = format!("{}:{}", profile_id, provider.to_ascii_lowercase());
        let stat = profile_map.entry(gkey).or_insert_with(|| ProfileStat {
            card_ids: BTreeSet::new(),
            profile_id: profile_id.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            cards_touched: 0,
            median_queue_wait_ms: None,
            prev_median_queue_wait_ms: None,
            avg_exec_ms: None,
            avg_mention_reply_ms: None,
            working_ms: 0,
            total_runs: 0,
            overlapping_runs: 0,
            completed_runs: 0,
            blocked_runs: 0,
            failed_runs: 0,
            active_runs: 0,
            human_asks: 0,
        });
        if stat.model == "default" && model != "default" && model != "unknown" {
            stat.model = model.to_owned();
        }
        stat.working_ms = stat.working_ms.saturating_add(ms);
    };
    if range == RangeWindow::Today {
        for seg in &cur_segments {
            if let (ActivityKind::Agent, ActivityDetail::Agent(agent)) = (&seg.kind, &seg.data) {
                add_agent_work(
                    &agent.profile_id,
                    &agent.provider,
                    &agent.model,
                    seg.duration_ms(),
                );
            }
        }
    } else {
        for bucket in &cur_buckets {
            for a in &bucket.by_agent {
                add_agent_work(&a.profile_id, &a.provider, &a.model, a.ms);
            }
        }
    }

    let mut assigned_ask_profiles = BTreeSet::new();
    let mut profile_stats: Vec<_> = profile_map
        .into_iter()
        .map(|(gkey, mut p)| {
            p.cards_touched = p.card_ids.len();
            p.median_queue_wait_ms = profile_waits.remove(&gkey).and_then(median_u64);
            p.prev_median_queue_wait_ms = prev_profile_waits.remove(&gkey).and_then(median_u64);
            p.avg_exec_ms = profile_execs.remove(&gkey).and_then(|vals| mean_u64(&vals));
            if assigned_ask_profiles.insert(p.profile_id.clone()) {
                p.human_asks = human_asks_by_profile_period
                    .get(&p.profile_id)
                    .copied()
                    .unwrap_or(0);
                p.avg_mention_reply_ms = mention_by_profile_period
                    .get(&p.profile_id)
                    .and_then(|vals| mean_u64(vals));
            }
            p
        })
        .collect();
    profile_stats.sort_by(|a, b| {
        b.working_ms
            .cmp(&a.working_ms)
            .then_with(|| b.total_runs.cmp(&a.total_runs))
            .then_with(|| b.overlapping_runs.cmp(&a.overlapping_runs))
            .then_with(|| a.profile_id.cmp(&b.profile_id))
    });

    let prev_queue_by_model: BTreeMap<String, Option<u64>> = prev_model_waits
        .into_iter()
        .map(|(m, waits)| (m, median_u64(waits)))
        .collect();
    let mut model_stats = group_agents_by_model(&profile_stats, &prev_queue_by_model);
    for m in &mut model_stats {
        m.median_queue_wait_ms = model_waits.remove(&m.model).and_then(median_u64);
    }

    let providers = profile_stats
        .iter()
        .filter(|p| p.provider != "Unknown")
        .map(|p| &p.provider)
        .collect::<BTreeSet<_>>()
        .len();
    let unknown_providers = profile_stats
        .iter()
        .filter(|p| p.provider == "Unknown")
        .count();
    let used_profiles = profile_stats
        .iter()
        .map(|p| &p.profile_id)
        .collect::<BTreeSet<_>>()
        .len();
    let merged_on = |d: NaiveDate| {
        daily_local.get(&d).copied().unwrap_or(0)
            + daily_pr.get(&d).copied().unwrap_or(0)
            + daily_manual.get(&d).copied().unwrap_or(0)
    };

    let chart_days = if range == RangeWindow::Today {
        if trend_days == 30 { 30 } else { 14 }
    } else {
        range.days()
    };
    let chart_start = today - Duration::days(chart_days - 1);
    let mut moving_average = Vec::new();
    let days: Vec<_> = (0..chart_days)
        .map(|i| {
            let d = chart_start + Duration::days(i);
            let known = history_start.is_some_and(|h| d - Duration::days(6) >= h);
            moving_average.push((d < actual_today && known).then(|| {
                (0..7)
                    .map(|j| merged_on(d - Duration::days(j)))
                    .sum::<usize>() as f64
                    / 7.
            }));
            let o = daily_runs.get(&d).copied().unwrap_or_default();
            let day_cyc = daily_cycles.get(&d).cloned().and_then(median_u64);
            DayBucket {
                date_key: d.to_string(),
                short_label: d.format("%m-%d").to_string(),
                weekday_label: weekday_short(d),
                created_cards: daily_created.get(&d).copied().unwrap_or(0),
                initial_sync_cards: daily_initial_sync.get(&d).copied().unwrap_or(0),
                merged_cards: merged_on(d),
                local_merges: daily_local.get(&d).copied().unwrap_or(0),
                pr_merges: daily_pr.get(&d).copied().unwrap_or(0),
                manual_resolutions: daily_manual.get(&d).copied().unwrap_or(0),
                completed_runs: o[0],
                blocked_runs: o[1],
                failed_runs: o[2],
                active_runs: o[3],
                human_touches: daily_touches.get(&d).copied().unwrap_or(0),
                cycle_p50_ms: day_cyc,
            }
        })
        .collect();

    let mut project_load_raw: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut project_daily_time: BTreeMap<String, BTreeMap<NaiveDate, (u64, u64)>> = BTreeMap::new();
    let mut host_daily_time: BTreeMap<String, BTreeMap<NaiveDate, (u64, u64)>> = BTreeMap::new();
    let mut other_dwell_ms = 0u64;
    let mut other_agent_ms = 0u64;
    let mut prev_other_dwell_ms = 0u64;
    let mut prev_other_agent_ms = 0u64;
    if range == RangeWindow::Today {
        let day_span = until.saturating_sub(from).max(1);
        for pid in projects.keys() {
            project_load_raw.insert(pid.clone(), vec![0u64; 8]);
        }
        for seg in &prev_segments {
            let dur = seg.duration_ms();
            if dur == 0 {
                continue;
            }
            let pid = seg.project_id.as_deref().filter(|s| !s.is_empty());
            match seg.kind {
                ActivityKind::Dwell => {
                    if let Some(p) = pid.and_then(|id| projects.get_mut(id)) {
                        p.prev_dwell_ms = p.prev_dwell_ms.saturating_add(dur);
                    } else if scope.is_none() {
                        prev_other_dwell_ms = prev_other_dwell_ms.saturating_add(dur);
                    }
                }
                ActivityKind::Agent => {
                    if let Some(p) = pid.and_then(|id| projects.get_mut(id)) {
                        p.prev_agent_ms = p.prev_agent_ms.saturating_add(dur);
                    } else if scope.is_none() {
                        prev_other_agent_ms = prev_other_agent_ms.saturating_add(dur);
                    }
                }
            }
        }
        for seg in &cur_segments {
            let dur = seg.duration_ms();
            if dur == 0 {
                continue;
            }
            let pid = seg.project_id.as_deref().filter(|s| !s.is_empty());
            let seg_date = local_date(seg.start_ms, tz);
            if let Some(id) = pid
                && let Some(bars) = project_load_raw.get_mut(id)
            {
                let slot = (((seg.start_ms.saturating_sub(from)) as u128 * 8) / day_span as u128)
                    .min(7) as usize;
                bars[slot] = bars[slot].saturating_add(dur);
            }
            let hkey = pid
                .map(|id| snapshot.project_host(id))
                .filter(|h| !h.is_empty())
                .unwrap_or("local");
            match seg.kind {
                ActivityKind::Dwell => {
                    let he = host_daily_time
                        .entry(hkey.to_owned())
                        .or_default()
                        .entry(seg_date)
                        .or_default();
                    he.1 = he.1.saturating_add(dur);
                    if let Some(id) = pid {
                        let pe = project_daily_time
                            .entry(id.to_owned())
                            .or_default()
                            .entry(seg_date)
                            .or_default();
                        pe.1 = pe.1.saturating_add(dur);
                    }
                    if let Some(p) = pid.and_then(|id| projects.get_mut(id)) {
                        p.dwell_ms = p.dwell_ms.saturating_add(dur);
                    } else if scope.is_none() {
                        other_dwell_ms = other_dwell_ms.saturating_add(dur);
                    }
                }
                ActivityKind::Agent => {
                    let he = host_daily_time
                        .entry(hkey.to_owned())
                        .or_default()
                        .entry(seg_date)
                        .or_default();
                    he.0 = he.0.saturating_add(dur);
                    if let Some(id) = pid {
                        let pe = project_daily_time
                            .entry(id.to_owned())
                            .or_default()
                            .entry(seg_date)
                            .or_default();
                        pe.0 = pe.0.saturating_add(dur);
                    }
                    if let Some(p) = pid.and_then(|id| projects.get_mut(id)) {
                        p.agent_ms = p.agent_ms.saturating_add(dur);
                    } else if scope.is_none() {
                        other_agent_ms = other_agent_ms.saturating_add(dur);
                    }
                }
            }
        }
    } else {
        let n_buckets = cur_buckets.len();
        if n_buckets > 0 {
            for pid in projects.keys() {
                project_load_raw.insert(pid.clone(), vec![0u64; n_buckets]);
            }
        }
        for b in &prev_buckets {
            let mut matched_dwell = 0u64;
            let mut matched_agent = 0u64;
            for (pid, pt) in &b.by_project {
                if let Some(p) = projects.get_mut(pid) {
                    p.prev_dwell_ms = p.prev_dwell_ms.saturating_add(pt.dwell_ms);
                    p.prev_agent_ms = p.prev_agent_ms.saturating_add(pt.agent_ms);
                    matched_dwell = matched_dwell.saturating_add(pt.dwell_ms);
                    matched_agent = matched_agent.saturating_add(pt.agent_ms);
                }
            }
            if scope.is_none() {
                prev_other_dwell_ms = prev_other_dwell_ms
                    .saturating_add(b.dwell.total().saturating_sub(matched_dwell));
                prev_other_agent_ms =
                    prev_other_agent_ms.saturating_add(b.agent_ms.saturating_sub(matched_agent));
            }
        }
        for (idx, b) in cur_buckets.iter().enumerate() {
            let mid = b
                .start_ms
                .saturating_add(b.end_ms.saturating_sub(b.start_ms) / 2);
            let b_date = local_date(mid, tz);
            let mut matched_dwell = 0u64;
            let mut matched_agent = 0u64;
            for (pid, pt) in &b.by_project {
                if let Some(p) = projects.get_mut(pid) {
                    p.dwell_ms = p.dwell_ms.saturating_add(pt.dwell_ms);
                    p.agent_ms = p.agent_ms.saturating_add(pt.agent_ms);
                    matched_dwell = matched_dwell.saturating_add(pt.dwell_ms);
                    matched_agent = matched_agent.saturating_add(pt.agent_ms);
                }
                if let Some(bars) = project_load_raw.get_mut(pid) {
                    bars[idx] = bars[idx].saturating_add(pt.dwell_ms.saturating_add(pt.agent_ms));
                }
                let pe = project_daily_time
                    .entry(pid.clone())
                    .or_default()
                    .entry(b_date)
                    .or_default();
                pe.0 = pe.0.saturating_add(pt.agent_ms);
                pe.1 = pe.1.saturating_add(pt.dwell_ms);

                let hkey = snapshot.project_host(pid);
                let hkey = if hkey.is_empty() { "local" } else { hkey };
                let he = host_daily_time
                    .entry(hkey.to_owned())
                    .or_default()
                    .entry(b_date)
                    .or_default();
                he.0 = he.0.saturating_add(pt.agent_ms);
                he.1 = he.1.saturating_add(pt.dwell_ms);
            }
            if scope.is_none() {
                other_dwell_ms =
                    other_dwell_ms.saturating_add(b.dwell.total().saturating_sub(matched_dwell));
                other_agent_ms =
                    other_agent_ms.saturating_add(b.agent_ms.saturating_sub(matched_agent));
            }
        }
    }

    let range_len_days = range.days().max(1);
    for p in projects.values_mut() {
        p.recent_merges = (0..7)
            .map(|i| {
                project_merges
                    .get(&p.id)
                    .and_then(|v| v.get(&(today - Duration::days(6 - i))))
                    .copied()
                    .unwrap_or(0)
            })
            .collect();
        if let Some(raw) = project_load_raw.remove(&p.id) {
            p.load_bars = downsample_bars(&raw, 14);
        }
        let raw_tasks: Vec<u64> = (0..range_len_days)
            .map(|i| {
                project_daily_tasks
                    .get(&p.id)
                    .and_then(|v| v.get(&(start + Duration::days(i))))
                    .copied()
                    .unwrap_or(0)
            })
            .collect();
        p.task_bars = downsample_bars(&raw_tasks, 14);
        p.chart_points = build_chart_points(
            start,
            range_len_days,
            project_daily_time.get(&p.id),
            project_daily_tasks.get(&p.id),
            14,
        );
    }
    let mut project_stats: Vec<_> = projects
        .into_values()
        .filter(|p| {
            !p.cards.is_empty()
                || p.total_wip() > 0
                || p.initial_sync > 0
                || p.dwell_ms > 0
                || p.agent_ms > 0
        })
        .collect();
    project_stats.sort_by(|a, b| {
        b.total_time_ms()
            .cmp(&a.total_time_ms())
            .then_with(|| b.merged.cmp(&a.merged))
            .then_with(|| b.created.cmp(&a.created))
            .then_with(|| b.total_wip().cmp(&a.total_wip()))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut host_map: BTreeMap<String, HostStat> = BTreeMap::new();
    let ensure_host = |map: &mut BTreeMap<String, HostStat>, hid: &str| {
        let key = if hid.is_empty() { "local" } else { hid };
        map.entry(key.to_owned()).or_insert_with(|| HostStat {
            id: key.to_owned(),
            name: snapshot.host_display_name(key).to_owned(),
            is_local: key == "local",
            offline: snapshot.is_host_offline(key),
            ..Default::default()
        });
    };
    ensure_host(&mut host_map, "local");
    for hid in snapshot.client.host_summaries.keys() {
        ensure_host(&mut host_map, hid);
    }
    let mut host_projects: BTreeMap<String, Vec<(String, u64, usize, usize)>> = BTreeMap::new();
    for p in &project_stats {
        let hkey = if p.host_id.is_empty() {
            "local"
        } else {
            p.host_id.as_str()
        };
        ensure_host(&mut host_map, hkey);
        if let Some(hs) = host_map.get_mut(hkey) {
            hs.created = hs.created.saturating_add(p.created);
            hs.merged = hs.merged.saturating_add(p.merged);
            hs.wip = hs.wip.saturating_add(p.total_wip());
            hs.agent_runs = hs.agent_runs.saturating_add(p.agent_runs);
            hs.completed_runs = hs.completed_runs.saturating_add(p.completed_runs);
            hs.blocked_runs = hs.blocked_runs.saturating_add(p.blocked_runs);
            hs.failed_runs = hs.failed_runs.saturating_add(p.failed_runs);
            hs.active_runs = hs.active_runs.saturating_add(p.active_runs);
            hs.dwell_ms = hs.dwell_ms.saturating_add(p.dwell_ms);
            hs.agent_ms = hs.agent_ms.saturating_add(p.agent_ms);
            hs.prev_dwell_ms = hs.prev_dwell_ms.saturating_add(p.prev_dwell_ms);
            hs.prev_agent_ms = hs.prev_agent_ms.saturating_add(p.prev_agent_ms);
        }
        host_projects.entry(hkey.to_owned()).or_default().push((
            p.name.clone(),
            p.total_time_ms(),
            p.merged,
            p.agent_runs,
        ));
    }
    if let Some(local_host) = host_map.get_mut("local") {
        local_host.prev_dwell_ms = local_host.prev_dwell_ms.saturating_add(prev_other_dwell_ms);
        local_host.prev_agent_ms = local_host.prev_agent_ms.saturating_add(prev_other_agent_ms);
    }
    for (hid, (dwell, agent)) in &activity.host_totals {
        ensure_host(&mut host_map, hid);
        if let Some(hs) = host_map.get_mut(hid) {
            hs.dwell_ms = hs.dwell_ms.max(*dwell);
            hs.agent_ms = hs.agent_ms.max(*agent);
        }
    }

    let mut global_seg_intervals: Vec<(u64, u64)> = Vec::new();
    let mut host_seg_intervals: BTreeMap<String, Vec<(u64, u64)>> = BTreeMap::new();
    let mut host_load_raw: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    if range == RangeWindow::Today {
        let day_span = until.saturating_sub(from).max(1);
        for hid in host_map.keys() {
            host_load_raw.insert(hid.clone(), vec![0u64; 8]);
        }
        for seg in &cur_segments {
            let dur = seg.duration_ms();
            if dur == 0 {
                continue;
            }
            let hkey = seg
                .project_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|pid| snapshot.project_host(pid))
                .filter(|h| !h.is_empty())
                .unwrap_or("local");
            if seg.kind == ActivityKind::Agent {
                let s = seg.start_ms.max(from);
                let e = seg.end_ms.min(until);
                if e > s {
                    global_seg_intervals.push((s, e));
                    host_seg_intervals
                        .entry(hkey.to_owned())
                        .or_default()
                        .push((s, e));
                }
            }
            let slot = (((seg.start_ms.saturating_sub(from)) as u128 * 8) / day_span as u128).min(7)
                as usize;
            if let Some(bars) = host_load_raw.get_mut(hkey) {
                bars[slot] = bars[slot].saturating_add(dur);
            }
        }
    } else if !cur_buckets.is_empty() {
        let n_buckets = cur_buckets.len();
        for hid in host_map.keys() {
            host_load_raw.insert(hid.clone(), vec![0u64; n_buckets]);
        }
        for (idx, b) in cur_buckets.iter().enumerate() {
            for (pid, pt) in &b.by_project {
                let hkey = snapshot.project_host(pid);
                let hkey = if hkey.is_empty() { "local" } else { hkey };
                if let Some(bars) = host_load_raw.get_mut(hkey) {
                    bars[idx] = bars[idx].saturating_add(pt.dwell_ms.saturating_add(pt.agent_ms));
                }
            }
        }
    }

    let peak_parallel = compute_peak_parallel(&global_run_intervals)
        .max(compute_peak_parallel(&global_seg_intervals));

    for (hid, hs) in &mut host_map {
        let run_peak = host_run_intervals
            .get(hid)
            .map(|v| compute_peak_parallel(v))
            .unwrap_or(0);
        let seg_peak = host_seg_intervals
            .get(hid)
            .map(|v| compute_peak_parallel(v))
            .unwrap_or(0);
        hs.peak_parallel = run_peak.max(seg_peak);
        if let Some(mut plist) = host_projects.remove(hid) {
            plist.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| b.3.cmp(&a.3))
                    .then_with(|| a.0.cmp(&b.0))
            });
            hs.top_projects = plist
                .into_iter()
                .take(3)
                .map(|(name, ms, _, _)| (name, ms))
                .collect();
        }
        if let Some(raw) = host_load_raw.remove(hid) {
            hs.load_bars = downsample_bars(&raw, 14);
        }
        let raw_host_tasks: Vec<u64> = (0..range_len_days)
            .map(|i| {
                host_daily_tasks
                    .get(hid)
                    .and_then(|v| v.get(&(start + Duration::days(i))))
                    .copied()
                    .unwrap_or(0)
            })
            .collect();
        hs.task_bars = downsample_bars(&raw_host_tasks, 14);
        hs.chart_points = build_chart_points(
            start,
            range_len_days,
            host_daily_time.get(hid),
            host_daily_tasks.get(hid),
            14,
        );
    }

    let mut host_stats: Vec<HostStat> = host_map.into_values().collect();
    host_stats.sort_by(|a, b| {
        b.total_time_ms()
            .cmp(&a.total_time_ms())
            .then_with(|| b.agent_runs.cmp(&a.agent_runs))
            .then_with(|| b.merged.cmp(&a.merged))
            .then_with(|| (!a.is_local).cmp(&!b.is_local))
            .then_with(|| a.name.cmp(&b.name))
    });

    let time_totals = time_totals_filtered(
        range,
        &cur_segments,
        &prev_segments,
        &cur_buckets,
        &prev_buckets,
    );
    merges_on_selected_day.sort_by_key(|m| m.timestamp_ms);
    let timeline = if range == RangeWindow::Today {
        let owned_cur: Vec<ActivitySegment> = cur_segments.iter().map(|s| (*s).clone()).collect();
        timeline_lanes(
            snapshot,
            &owned_cur,
            merges_on_selected_day,
            today,
            partial.then_some(now_ms),
            tz,
            agent_group,
        )
    } else {
        TimelineData::default()
    };
    let day_rows = day_rows(&days, &activity.range_buckets, actual_today, tz);
    let funnel = AutomationFunnel {
        created: created_total,
        agent_touched: agent_touched_cards.len(),
        reviewed: reviewed_cards.len(),
        merged: merged_total,
        human_asks: human_asks_period,
        zero_human_resolved,
        prev_zero_human_resolved,
        prev_merged: prev_merged_total,
    };

    let hourly = |times: &[u64], date: NaiveDate, cutoff: u64, hour: u32| {
        times
            .iter()
            .filter(|ts| {
                let dt = chrono::DateTime::from_timestamp_millis(**ts as i64)
                    .unwrap()
                    .with_timezone(tz);
                **ts < cutoff && dt.date_naive() == date && dt.hour() <= hour
            })
            .count()
    };
    let times = match hourly_metric {
        ActivityMetric::Created => &created_times,
        ActivityMetric::Merged => &merge_times,
        ActivityMetric::Runs => &start_times,
    };
    let hours = (0..24)
        .map(|hour| HourBucket {
            hour,
            current: hourly(times, today, until, hour),
            previous: hourly(times, previous_date, prev_until, hour),
            future: partial && hour > now.hour(),
        })
        .collect();

    let mut reference_created = 0;
    let mut reference_merged = 0;
    let mut reference_days = 0;
    for i in 1..=7 {
        let d = today - Duration::days(i);
        if !history_start.is_some_and(|h| d >= h) {
            continue;
        }
        let a = boundary(d, midnight, tz);
        let b = if partial {
            boundary(d, now.time(), tz).saturating_add(1)
        } else {
            boundary(d + Duration::days(1), midnight, tz)
        };
        reference_created += created_times.iter().filter(|t| **t >= a && **t < b).count();
        reference_merged += merge_times.iter().filter(|t| **t >= a && **t < b).count();
        reference_days += 1;
    }

    let annual_start = actual_today - Duration::days(364);
    let heatmap_start =
        annual_start - Duration::days(i64::from(annual_start.weekday().num_days_from_monday()));
    let heatmap_end =
        actual_today + Duration::days(6 - i64::from(actual_today.weekday().num_days_from_monday()));
    let num_hm_weeks = (heatmap_end - heatmap_start).num_days() / 7 + 1;

    let mut annual_dwell_by_day: BTreeMap<NaiveDate, u64> = BTreeMap::new();
    let mut annual_agent_by_day: BTreeMap<NaiveDate, u64> = BTreeMap::new();
    for b in &activity.annual_buckets {
        let mid = b
            .start_ms
            .saturating_add(b.end_ms.saturating_sub(b.start_ms) / 2);
        let d = local_date(mid, tz);
        *annual_dwell_by_day.entry(d).or_default() += b.dwell.total();
        *annual_agent_by_day.entry(d).or_default() += b.agent_ms;
    }
    let activity_on = |d: NaiveDate| -> usize {
        match heatmap_metric {
            HeatmapMetric::Resolved => merged_on(d),
            HeatmapMetric::Dwell => annual_dwell_by_day
                .get(&d)
                .copied()
                .map(|ms| {
                    if ms == 0 {
                        0
                    } else {
                        ms.div_ceil(60_000) as usize
                    }
                })
                .unwrap_or(0),
            HeatmapMetric::Agent => annual_agent_by_day
                .get(&d)
                .copied()
                .map(|ms| {
                    if ms == 0 {
                        0
                    } else {
                        ms.div_ceil(60_000) as usize
                    }
                })
                .unwrap_or(0),
        }
    };
    let min_peak = match heatmap_metric {
        HeatmapMetric::Resolved => 4,
        HeatmapMetric::Dwell | HeatmapMetric::Agent => 30,
    };
    let peak = (0..365)
        .map(|i| activity_on(annual_start + Duration::days(i)))
        .max()
        .unwrap_or(0)
        .max(min_peak);
    let mut active_days = 0;
    let mut streak = 0;
    let mut longest_streak = 0;
    for i in 0..365 {
        let d = annual_start + Duration::days(i);
        if activity_on(d) > 0 {
            active_days += 1;
            streak += 1;
            longest_streak = longest_streak.max(streak);
        } else if d != actual_today {
            streak = 0;
        }
    }
    let mut previous_month = None;
    let heatmap_weeks = (0..num_hm_weeks)
        .map(|w| {
            let monday = heatmap_start + Duration::weeks(w);
            let header = (previous_month != Some(monday.month()))
                .then(|| month_short(monday.month()).to_owned());
            previous_month = Some(monday.month());
            HeatmapWeek {
                month_header: header,
                cells: std::array::from_fn(|dow| {
                    let d = monday + Duration::days(dow as i64);
                    let valid = d >= annual_start && d <= actual_today;
                    let known = valid && history_start.is_some_and(|h| d >= h);
                    let a = activity_on(d);
                    HeatmapCell {
                        date_key: d.to_string(),
                        short_label: d.format("%m-%d").to_string(),
                        weekday_label: weekday_short(d),
                        merged_cards: merged_on(d),
                        created_cards: daily_created.get(&d).copied().unwrap_or(0),
                        total_runs: daily_runs.get(&d).map(|v| v.iter().sum()).unwrap_or(0),
                        dwell_ms: annual_dwell_by_day.get(&d).copied().unwrap_or(0),
                        agent_ms: annual_agent_by_day.get(&d).copied().unwrap_or(0),
                        known,
                        level: if !known || a == 0 {
                            0
                        } else {
                            ((a * 4).div_ceil(peak)).min(4) as u8
                        },
                        is_future: !valid,
                        is_today: d == actual_today,
                        in_range: d >= start && d <= today,
                    }
                }),
            }
        })
        .collect();

    let resolved = outcomes[0] + outcomes[1] + outcomes[2];
    let prev_resolved = prev_outcomes[0] + prev_outcomes[1] + prev_outcomes[2];
    let trigger_stats = [
        TriggerKind::Workflow,
        TriggerKind::Mention,
        TriggerKind::Interactive,
    ]
    .into_iter()
    .map(|kind| {
        let count = trigger_counts.get(&kind).copied().unwrap_or(0);
        TriggerStat {
            kind,
            count,
            share_pct: (count * 100).checked_div(scheduled_total).unwrap_or(0),
        }
    })
    .collect();

    efficiency
        .cycle
        .sort_by_key(|s| std::cmp::Reverse(s.duration));
    efficiency
        .queue
        .sort_by_key(|s| std::cmp::Reverse(s.duration));

    let median_lead_time_ms = percentile(&efficiency.cycle, 50);
    let prev_median_lead_time_ms = percentile(&efficiency.previous_cycle, 50);
    let median_queue_wait_ms = percentile(&efficiency.queue, 50);
    let prev_median_queue_wait_ms = percentile(&efficiency.previous_queue, 50);

    let merge_queue_batches = mq_batches_period.len();
    let merge_queue_conflict_batches = mq_batches_period.values().filter(|(_, c)| *c).count();
    let merge_queue_clean_batches =
        merge_queue_batches.saturating_sub(merge_queue_conflict_batches);
    let merge_queue_avg_batch_size = (merge_queue_batches > 0).then(|| {
        mq_batches_period.values().map(|(sz, _)| *sz).sum::<usize>() as f64
            / merge_queue_batches as f64
    });
    let timings = StageQueueTimings {
        develop_stage: build_timing_stat(develop_stage_cur, develop_stage_prev),
        develop_exec: build_timing_stat(develop_exec_cur, develop_exec_prev),
        review_stage: build_timing_stat(review_stage_cur, review_stage_prev),
        merge_queue: build_timing_stat(merge_queue_cur, merge_queue_prev),
        mention_reply: build_timing_stat(mention_cur, mention_prev),
        merge_queue_batches,
        merge_queue_clean_batches,
        merge_queue_conflict_batches,
        merge_queue_avg_batch_size,
        merge_queue_conflict_avg_ms: mean_u64(&mq_conflict_durations),
    };

    Dashboard {
        exclude_initial_sync,
        baseline_known: history_start.is_some_and(|h| h <= previous_start),
        unknown_batch_starts: snapshot
            .merge_batches
            .iter()
            .filter(|b| in_scope(&b.project_id) && !b.prompt.is_empty() && b.started_at.is_none())
            .count(),
        created_ids,
        merged_ids,
        selected_date: today,
        period_label: if start == today {
            format!(
                "{} ({}) · {}{}",
                today,
                weekday_short(today),
                if partial {
                    now.fixed_offset().format("%H:%M").to_string()
                } else {
                    "24:00".into()
                },
                if partial { " · In progress" } else { "" }
            )
        } else {
            format!(
                "{} – {} {}{}",
                start,
                today,
                if partial {
                    now.fixed_offset().format("%H:%M").to_string()
                } else {
                    "24:00".into()
                },
                if partial { " · In progress" } else { "" }
            )
        },
        comparison_label: if previous_start == previous_date {
            format!(
                "{} ({}) {}",
                previous_date,
                weekday_short(previous_date),
                if partial {
                    format!("· through {}", now.fixed_offset().format("%H:%M"))
                } else {
                    "· full day".into()
                }
            )
        } else {
            format!(
                "{} – {} {}",
                previous_start,
                previous_date,
                if partial {
                    format!("· through {}", now.fixed_offset().format("%H:%M"))
                } else {
                    "· full days".into()
                }
            )
        },
        timezone: now.fixed_offset().format("%Z (UTC%:z)").to_string(),
        previous_created,
        reference_created: (reference_days > 0)
            .then(|| reference_created as f64 / reference_days as f64),
        reference_merged: (reference_days > 0)
            .then(|| reference_merged as f64 / reference_days as f64),
        reference_days,
        project_stats,
        host_stats,
        peak_parallel,
        providers,
        used_profiles,
        used_runs,
        unknown_providers,
        unknown_merge_dates,
        hours,
        moving_average,
        time_totals,
        timeline,
        day_rows,
        funnel,
        other_dwell_ms,
        other_agent_ms,
        activity_loaded: activity.loaded,
        token_usage: activity.token_usage.clone(),
        task_effort: {
            let project_names: BTreeMap<String, String> = snapshot
                .projects
                .iter()
                .map(|p| (p.id.clone(), p.name.clone()))
                .collect();
            super::task_effort::summarize_task_effort(&activity.task_effort, &project_names)
        },
        pipeline,
        intake,
        schedules,
        human_asks_period,
        prev_human_asks_period,
        workflow_runs_completed,
        annual_start,
        annual_end: actual_today,
        active_days,
        current_streak: streak,
        longest_streak,
        history_start,
        range,
        today_key: today.to_string(),
        window_start_key: start.to_string(),
        merged_total,
        prev_merged_total,
        local_merges,
        pr_merges,
        prev_local_merges,
        prev_pr_merges,
        manual_resolutions,
        created_total,
        initial_sync_period,
        net_wip_delta: created_total as isize - merged_total as isize,
        scheduled_total,
        prev_scheduled_total,
        completed_runs: outcomes[0],
        blocked_runs: outcomes[1],
        failed_runs: outcomes[2],
        active_runs: outcomes[3],
        prev_completed_runs: prev_outcomes[0],
        prev_resolved_runs: prev_resolved,
        success_rate_pct: (resolved > 0).then(|| (outcomes[0] * 100 + resolved / 2) / resolved),
        prev_success_rate_pct: (prev_resolved > 0)
            .then(|| (prev_outcomes[0] * 100 + prev_resolved / 2) / prev_resolved),
        median_lead_time_ms,
        prev_median_lead_time_ms,
        median_queue_wait_ms,
        prev_median_queue_wait_ms,
        efficiency,
        timings,
        max_daily_kanban: days
            .iter()
            .map(|d| d.created_cards.max(d.merged_cards))
            .max()
            .unwrap_or(0),
        max_daily_runs: days.iter().map(DayBucket::total_runs).max().unwrap_or(0),
        days,
        heatmap_weeks,
        profile_stats,
        model_stats,
        trigger_stats,
        has_any_history: !valid_cards.is_empty()
            || !runs.is_empty()
            || !activity.period_segments.is_empty()
            || activity
                .range_buckets
                .iter()
                .any(|b| b.dwell.total() > 0 || b.agent_ms > 0)
            || activity
                .annual_buckets
                .iter()
                .any(|b| b.dwell.total() > 0 || b.agent_ms > 0),
    }
}
