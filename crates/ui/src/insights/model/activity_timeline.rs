//! Activity dwell totals, fetch-window planning, timeline lane coalescing, and day rows.
//!
//! Pure local-date projections over `ActivitySegment` and `ActivityBucket` streams;
//! re-exported at `crate::insights::model::*`.

use super::runs::{boundary, local_date};
use super::token_usage::TokenUsageInput;
use super::{AgentGroup, Comparison, DayBucket, RangeWindow};
use canban_types::{
    ActivityBucket, ActivityDetail, ActivityKind, ActivitySegment, DwellLane, Snapshot,
};
use chrono::{Duration, NaiveDate, TimeZone};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityInput {
    pub period_segments: Vec<ActivitySegment>,
    pub baseline_segments: Vec<ActivitySegment>,
    pub range_buckets: Vec<ActivityBucket>,
    pub baseline_buckets: Vec<ActivityBucket>,
    pub annual_buckets: Vec<ActivityBucket>,
    pub host_totals: BTreeMap<String, (u64, u64)>,
    pub token_usage: TokenUsageInput,
    pub task_effort: canban_types::TaskEffortResponse,
    pub loaded: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimeTotals {
    pub dwell_total_ms: u64,
    pub dwell_card_ms: u64,
    pub dwell_terminal_ms: u64,
    pub dwell_other_ms: u64,
    pub prev_dwell_total_ms: u64,
    pub agent_total_ms: u64,
    pub prev_agent_total_ms: u64,
}

impl TimeTotals {
    pub fn total_active_ms(&self) -> u64 {
        self.dwell_total_ms.saturating_add(self.agent_total_ms)
    }

    pub fn leverage(&self) -> Option<f64> {
        (self.dwell_total_ms > 0).then(|| self.agent_total_ms as f64 / self.dwell_total_ms as f64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineLaneKind {
    MeCard,
    MeTerminal,
    MeOther,
    Agent,
}

/// Maximum idle/away gap between consecutive same-target segments that still
/// merge visually into a single Timeline block (5 minutes).
pub const TIMELINE_COALESCE_GAP_MS: u64 = 5 * 60_000;
/// Minimum active dwell duration required for a coalesced Timeline dwell block
/// to be shown on the 1D Timeline (30 seconds).
pub const MIN_TIMELINE_DWELL_BLOCK_MS: u64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineBlock {
    pub start_ms: u64,
    pub end_ms: u64,
    /// Cumulative active duration within this block (excluding coalesced gaps).
    pub active_ms: u64,
    pub project_id: Option<String>,
    pub card_id: Option<String>,
    pub terminal_id: Option<String>,
    pub label: String,
    pub open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineMergeMarker {
    pub timestamp_ms: u64,
    pub project_id: String,
    pub card_id: String,
    pub card_number: u64,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineLane {
    pub kind: TimelineLaneKind,
    pub label: String,
    pub sublabel: Option<String>,
    pub total_ms: u64,
    pub blocks: Vec<TimelineBlock>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimelineData {
    pub day_start_ms: u64,
    pub day_end_ms: u64,
    pub active_until_ms: u64,
    pub lanes: Vec<TimelineLane>,
    pub merges: Vec<TimelineMergeMarker>,
}

impl TimelineData {
    pub fn visible_hour_window(&self) -> (u32, u32) {
        const HOUR_MS: u64 = 3_600_000;
        let has_blocks = self.lanes.iter().any(|l| !l.blocks.is_empty());
        if !has_blocks && self.merges.is_empty() {
            return (8, 20);
        }
        let mut min_ms = u64::MAX;
        let mut max_ms = 0u64;
        for lane in &self.lanes {
            for block in &lane.blocks {
                min_ms = min_ms.min(block.start_ms);
                max_ms = max_ms.max(block.end_ms.max(block.start_ms));
            }
        }
        for merge in &self.merges {
            min_ms = min_ms.min(merge.timestamp_ms);
            max_ms = max_ms.max(merge.timestamp_ms);
        }
        let earliest = (min_ms.saturating_sub(self.day_start_ms) / HOUR_MS).min(24) as u32;
        let latest = (max_ms.saturating_sub(self.day_start_ms).div_ceil(HOUR_MS)).min(24) as u32;
        let mut start = earliest.saturating_sub(1);
        let mut end = (latest + 1).min(24);
        if end <= start {
            start = start.min(23);
            end = (start + 1).min(24);
        }
        while end.saturating_sub(start) < 8 && (start > 0 || end < 24) {
            start = start.saturating_sub(1);
            if end.saturating_sub(start) < 8 && end < 24 {
                end += 1;
            }
        }
        (start, end)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayActivityRow {
    pub date_key: String,
    pub short_label: String,
    pub weekday_label: &'static str,
    pub is_today: bool,
    pub dwell_card_ms: u64,
    pub dwell_terminal_ms: u64,
    pub dwell_other_ms: u64,
    pub agent_ms: u64,
    pub resolved_cards: usize,
}

impl DayActivityRow {
    pub fn dwell_total_ms(&self) -> u64 {
        self.dwell_card_ms
            .saturating_add(self.dwell_terminal_ms)
            .saturating_add(self.dwell_other_ms)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivityFetchPlan {
    pub period_from: u64,
    pub period_until: u64,
    pub prev_from: u64,
    pub prev_until: u64,
    pub range_boundaries: Vec<u64>,
    pub baseline_boundaries: Vec<u64>,
    pub annual_boundaries: Vec<u64>,
}

pub fn activity_fetch_plan<Tz: TimeZone>(
    range: RangeWindow,
    now_ms: u64,
    tz: &Tz,
    selected: Option<NaiveDate>,
    comparison: Comparison,
) -> ActivityFetchPlan {
    let now = chrono::DateTime::from_timestamp_millis(now_ms as i64)
        .unwrap()
        .with_timezone(tz);
    let actual_today = now.date_naive();
    let today = selected.unwrap_or(actual_today).min(actual_today);
    let partial = today == actual_today;
    let start = today - Duration::days(range.days() - 1);
    let midnight = chrono::NaiveTime::MIN;
    let period_from = boundary(start, midnight, tz);
    let period_until = if partial {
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

    let day_bounds = |d0: NaiveDate, days: i64, end_cap: u64| -> Vec<u64> {
        let mut bounds = Vec::with_capacity(days as usize + 1);
        for i in 0..=days {
            let ts = if i == days {
                end_cap
            } else {
                boundary(d0 + Duration::days(i), midnight, tz)
            };
            if bounds.last().is_none_or(|&prev| ts > prev) {
                bounds.push(ts);
            }
        }
        bounds
    };
    let range_boundaries = day_bounds(start, range.days(), period_until);
    let baseline_boundaries = day_bounds(previous_start, range.days(), prev_until);

    let annual_start = actual_today - Duration::days(364);
    let mut annual_boundaries = Vec::with_capacity(366);
    for i in 0..=365 {
        let ts = if i == 365 {
            now_ms.saturating_add(1)
        } else {
            boundary(annual_start + Duration::days(i), midnight, tz)
        };
        if annual_boundaries.last().is_none_or(|&prev| ts > prev) {
            annual_boundaries.push(ts);
        }
    }

    ActivityFetchPlan {
        period_from,
        period_until,
        prev_from,
        prev_until,
        range_boundaries,
        baseline_boundaries,
        annual_boundaries,
    }
}

pub fn time_totals(range: RangeWindow, activity: &ActivityInput) -> TimeTotals {
    let period_segs: Vec<&ActivitySegment> = activity.period_segments.iter().collect();
    let baseline_segs: Vec<&ActivitySegment> = activity.baseline_segments.iter().collect();
    let range_buckets: Vec<&ActivityBucket> = activity.range_buckets.iter().collect();
    let baseline_buckets: Vec<&ActivityBucket> = activity.baseline_buckets.iter().collect();
    time_totals_filtered(
        range,
        &period_segs,
        &baseline_segs,
        &range_buckets,
        &baseline_buckets,
    )
}

pub(super) fn time_totals_filtered(
    range: RangeWindow,
    period_segments: &[&ActivitySegment],
    baseline_segments: &[&ActivitySegment],
    range_buckets: &[&ActivityBucket],
    baseline_buckets: &[&ActivityBucket],
) -> TimeTotals {
    let mut totals = TimeTotals::default();
    if range == RangeWindow::Today {
        for seg in period_segments {
            let dur = seg.duration_ms();
            match (&seg.kind, &seg.data) {
                (ActivityKind::Dwell, ActivityDetail::Dwell(d)) => {
                    totals.dwell_total_ms += dur;
                    match d.lane {
                        DwellLane::Card => totals.dwell_card_ms += dur,
                        DwellLane::Terminal => totals.dwell_terminal_ms += dur,
                        DwellLane::Other => totals.dwell_other_ms += dur,
                    }
                }
                (ActivityKind::Agent, ActivityDetail::Agent(_)) => {
                    totals.agent_total_ms += dur;
                }
                _ => {}
            }
        }
        for seg in baseline_segments {
            let dur = seg.duration_ms();
            match seg.kind {
                ActivityKind::Dwell => totals.prev_dwell_total_ms += dur,
                ActivityKind::Agent => totals.prev_agent_total_ms += dur,
            }
        }
    } else {
        for b in range_buckets {
            totals.dwell_card_ms += b.dwell.card;
            totals.dwell_terminal_ms += b.dwell.terminal;
            totals.dwell_other_ms += b.dwell.other;
            totals.dwell_total_ms += b.dwell.total();
            totals.agent_total_ms += b.agent_ms;
        }
        for b in baseline_buckets {
            totals.prev_dwell_total_ms += b.dwell.total();
            totals.prev_agent_total_ms += b.agent_ms;
        }
    }
    totals
}

pub(super) fn collect_managed_agent_terminals<'a>(
    segments: impl IntoIterator<Item = &'a ActivitySegment>,
) -> BTreeSet<&'a str> {
    segments
        .into_iter()
        .filter_map(|seg| match (&seg.kind, &seg.data) {
            (ActivityKind::Agent, ActivityDetail::Agent(agent)) if !agent.manual => {
                seg.terminal_id.as_deref()
            }
            _ => None,
        })
        .collect()
}

pub(super) fn is_excluded_terminal_dwell(
    seg: &ActivitySegment,
    snapshot: &Snapshot,
    managed_terminals: &BTreeSet<&str>,
) -> bool {
    let (ActivityKind::Dwell, ActivityDetail::Dwell(dwell)) = (&seg.kind, &seg.data) else {
        return false;
    };
    if dwell.lane != DwellLane::Terminal {
        return false;
    }
    seg.terminal_id.as_deref().is_some_and(|tid| {
        crate::activity::is_automated_terminal(snapshot, tid) || managed_terminals.contains(tid)
    })
}

fn push_timeline_block(blocks: &mut Vec<TimelineBlock>, block: TimelineBlock) {
    if block.end_ms <= block.start_ms {
        return;
    }
    if let Some(prev) = blocks.last_mut()
        && prev.project_id == block.project_id
        && prev.card_id == block.card_id
        && prev.terminal_id == block.terminal_id
        && block.start_ms <= prev.end_ms.saturating_add(TIMELINE_COALESCE_GAP_MS)
    {
        prev.end_ms = prev.end_ms.max(block.end_ms);
        prev.active_ms = prev
            .active_ms
            .saturating_add(block.active_ms)
            .min(prev.end_ms.saturating_sub(prev.start_ms));
        prev.open |= block.open;
        return;
    }
    blocks.push(block);
}

fn finalize_dwell_blocks(blocks: Vec<TimelineBlock>) -> Vec<TimelineBlock> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        if block.active_ms < MIN_TIMELINE_DWELL_BLOCK_MS {
            continue;
        }
        push_timeline_block(&mut out, block);
    }
    out
}

fn describe_segment_target(seg: &ActivitySegment, snapshot: &Snapshot, fallback: &str) -> String {
    if let Some(cid) = seg.card_id.as_deref()
        && let Some(card) = snapshot.cards.iter().find(|c| c.id == cid)
    {
        return format!("#{} {}", card.number, card.title);
    }
    if let Some(tid) = seg.terminal_id.as_deref()
        && let Some(term) = snapshot.terminals.iter().find(|t| t.id == tid)
    {
        return term.title();
    }
    if let Some(pid) = seg.project_id.as_deref()
        && let Some(proj) = snapshot.projects.iter().find(|p| p.id == pid)
    {
        return snapshot.project_display_name(&proj.id);
    }
    fallback.to_owned()
}

pub fn timeline_lanes<Tz: TimeZone>(
    snapshot: &Snapshot,
    segments: &[ActivitySegment],
    merges: Vec<TimelineMergeMarker>,
    today: NaiveDate,
    partial_now_ms: Option<u64>,
    tz: &Tz,
    agent_group: AgentGroup,
) -> TimelineData {
    let midnight = chrono::NaiveTime::MIN;
    let day_start_ms = boundary(today, midnight, tz);
    let day_end_ms = boundary(today + Duration::days(1), midnight, tz).max(day_start_ms + 1);
    let active_until_ms =
        partial_now_ms.map_or(day_end_ms, |ms| ms.clamp(day_start_ms, day_end_ms));

    let mut me_card = TimelineLane {
        kind: TimelineLaneKind::MeCard,
        label: "Me · Card".into(),
        sublabel: None,
        total_ms: 0,
        blocks: Vec::new(),
    };
    let mut me_terminal = TimelineLane {
        kind: TimelineLaneKind::MeTerminal,
        label: "Me · Terminal".into(),
        sublabel: None,
        total_ms: 0,
        blocks: Vec::new(),
    };
    let mut me_other = TimelineLane {
        kind: TimelineLaneKind::MeOther,
        label: "Me · Other".into(),
        sublabel: None,
        total_ms: 0,
        blocks: Vec::new(),
    };

    let mut agent_lanes: BTreeMap<String, (Option<String>, Vec<TimelineBlock>, u64)> =
        BTreeMap::new();

    let managed_terminals = collect_managed_agent_terminals(segments.iter());
    let mut sorted: Vec<&ActivitySegment> = segments.iter().collect();
    sorted.sort_by_key(|s| (s.start_ms, s.end_ms));

    for seg in sorted {
        if is_excluded_terminal_dwell(seg, snapshot, &managed_terminals) {
            continue;
        }
        let start = seg.start_ms.max(day_start_ms);
        let end = seg.end_ms.min(active_until_ms);
        if end <= start {
            continue;
        }
        let dur = end - start;
        match (&seg.kind, &seg.data) {
            (ActivityKind::Dwell, ActivityDetail::Dwell(dwell)) => {
                let target_label = describe_segment_target(seg, snapshot, &dwell.page);
                let block = TimelineBlock {
                    start_ms: start,
                    end_ms: end,
                    active_ms: dur,
                    project_id: seg.project_id.clone(),
                    card_id: seg.card_id.clone(),
                    terminal_id: seg.terminal_id.clone(),
                    label: target_label,
                    open: false,
                };
                match dwell.lane {
                    DwellLane::Card => {
                        me_card.total_ms += dur;
                        push_timeline_block(&mut me_card.blocks, block);
                    }
                    DwellLane::Terminal => {
                        me_terminal.total_ms += dur;
                        push_timeline_block(&mut me_terminal.blocks, block);
                    }
                    DwellLane::Other => {
                        me_other.total_ms += dur;
                        push_timeline_block(&mut me_other.blocks, block);
                    }
                }
            }
            (ActivityKind::Agent, ActivityDetail::Agent(agent)) => {
                let (lane_key, sublabel) = match agent_group {
                    AgentGroup::RuntimeConfig => (
                        if agent.profile_id == "manual" {
                            format!("Manual ({})", agent.provider)
                        } else {
                            crate::sessions::bot_or_runtime_label(&snapshot.bots, &agent.profile_id)
                        },
                        Some(agent.provider.clone()),
                    ),
                    AgentGroup::Model => (agent.model.clone(), Some(agent.provider.clone())),
                };
                let target_label = describe_segment_target(seg, snapshot, &lane_key);
                let entry = agent_lanes
                    .entry(lane_key)
                    .or_insert_with(|| (sublabel, Vec::new(), 0));
                entry.2 += dur;
                push_timeline_block(
                    &mut entry.1,
                    TimelineBlock {
                        start_ms: start,
                        end_ms: end,
                        active_ms: dur,
                        project_id: seg.project_id.clone(),
                        card_id: seg.card_id.clone(),
                        terminal_id: seg.terminal_id.clone(),
                        label: target_label,
                        open: seg.open,
                    },
                );
            }
            _ => {}
        }
    }

    me_card.blocks = finalize_dwell_blocks(me_card.blocks);
    me_terminal.blocks = finalize_dwell_blocks(me_terminal.blocks);
    me_other.blocks = finalize_dwell_blocks(me_other.blocks);

    let mut lanes = vec![me_card, me_terminal, me_other];
    let mut agent_vec: Vec<TimelineLane> = agent_lanes
        .into_iter()
        .map(|(label, (sublabel, blocks, total_ms))| TimelineLane {
            kind: TimelineLaneKind::Agent,
            label,
            sublabel,
            total_ms,
            blocks,
        })
        .collect();
    agent_vec.sort_by(|a, b| {
        b.total_ms
            .cmp(&a.total_ms)
            .then_with(|| a.label.cmp(&b.label))
    });
    lanes.extend(agent_vec);

    TimelineData {
        day_start_ms,
        day_end_ms,
        active_until_ms,
        lanes,
        merges,
    }
}

pub fn day_rows<Tz: TimeZone>(
    days: &[DayBucket],
    buckets: &[ActivityBucket],
    actual_today: NaiveDate,
    tz: &Tz,
) -> Vec<DayActivityRow> {
    let mut by_date: BTreeMap<String, &ActivityBucket> = BTreeMap::new();
    for b in buckets {
        let mid = b
            .start_ms
            .saturating_add(b.end_ms.saturating_sub(b.start_ms) / 2);
        by_date.insert(local_date(mid, tz).to_string(), b);
    }
    let today_key = actual_today.to_string();
    days.iter()
        .map(|d| {
            let act = by_date.get(&d.date_key);
            DayActivityRow {
                date_key: d.date_key.clone(),
                short_label: d.short_label.clone(),
                weekday_label: d.weekday_label,
                is_today: d.date_key == today_key,
                dwell_card_ms: act.map_or(0, |b| b.dwell.card),
                dwell_terminal_ms: act.map_or(0, |b| b.dwell.terminal),
                dwell_other_ms: act.map_or(0, |b| b.dwell.other),
                agent_ms: act.map_or(0, |b| b.agent_ms),
                resolved_cards: d.merged_cards,
            }
        })
        .collect()
}
