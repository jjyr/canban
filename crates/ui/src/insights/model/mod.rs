//! Pure local-date aggregation of time allocation, Agent working duration,
//! Kanban throughput, pipeline automation, and same-progress period comparisons.
//!
//! Operates directly on `canban_types::Snapshot`, `Event`, and persisted
//! `ActivitySegment` / `ActivityBucket` data with zero extra IO.
//!
//! Submodule boundaries:
//! - [`token_usage`]: token usage aggregation & multi-host bucket merging.
//! - [`activity_timeline`]: dwell totals, fetch-window planning, timeline lanes, day rows.
//! - [`runs`]: event-log run reconstruction, stage dwell, trigger/intake classification.
//! - [`dashboard`]: top-level scoped dashboard computation & agent/model grouping.

mod activity_timeline;
mod dashboard;
mod runs;
mod task_effort;
mod token_usage;

#[cfg(test)]
mod tests;

pub use activity_timeline::{
    ActivityFetchPlan, ActivityInput, DayActivityRow, MIN_TIMELINE_DWELL_BLOCK_MS,
    TIMELINE_COALESCE_GAP_MS, TimeTotals, TimelineBlock, TimelineData, TimelineLane,
    TimelineLaneKind, TimelineMergeMarker, activity_fetch_plan, day_rows, time_totals,
    timeline_lanes,
};
#[cfg(test)]
pub use dashboard::compute;
pub use dashboard::{
    DashboardScope, compute_dashboard, compute_dashboard_scoped, group_agents_by_model,
};
pub use task_effort::{
    EffortGroup, EffortRowStat, LeverageValue, MIN_LEVERAGE_DELTA_DWELL_MS, TaskEffortSummary,
    compute_leverage, compute_leverage_delta, format_leverage, format_leverage_delta,
    merge_task_effort_responses, summarize_task_effort,
};
pub use token_usage::{
    TokenUsageBucket, TokenUsageGroup, TokenUsageInput, TokenUsageModelStat, TokenUsageRuntimeStat,
    TokenUsageSplit, format_tokens_compact, merge_token_usage_inputs,
};

use chrono::NaiveDate;
use runs::median_u64;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RangeWindow {
    #[default]
    Today,
    Days7,
    Days14,
    Days30,
    Days90,
}

impl RangeWindow {
    pub fn days(self) -> i64 {
        match self {
            Self::Today => 1,
            Self::Days7 => 7,
            Self::Days14 => 14,
            Self::Days30 => 30,
            Self::Days90 => 90,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "1D",
            Self::Days7 => "7D",
            Self::Days14 => "14D",
            Self::Days30 => "30D",
            Self::Days90 => "90D",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Days7 => "last 7 days",
            Self::Days14 => "last 14 days",
            Self::Days30 => "last 30 days",
            Self::Days90 => "last 90 days",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InsightsMetric {
    #[default]
    Time,
    Tasks,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentGroup {
    #[default]
    RuntimeConfig,
    Model,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeatmapMetric {
    #[default]
    Resolved,
    Dwell,
    Agent,
}

impl HeatmapMetric {
    pub fn label(self) -> &'static str {
        match self {
            Self::Resolved => "Resolved",
            Self::Dwell => "My time",
            Self::Agent => "Agent time",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProjectSort {
    #[default]
    Time,
    Leverage,
    Merged,
    Created,
    Wip,
    Runs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeKind {
    Completed,
    Blocked,
    Failed,
    Active,
}

impl OutcomeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Blocked => "Blocked",
            Self::Failed => "Failed",
            Self::Active => "Running / Queued",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TriggerKind {
    Workflow,
    Mention,
    Interactive,
}

impl TriggerKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Workflow => "Workflow Auto",
            Self::Mention => "@mention Comment",
            Self::Interactive => "Manual / Interactive",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntakeKind {
    LocalManual,
    GitHubPr,
    GitHubIssue,
    InitialSync,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayBucket {
    pub date_key: String,
    pub short_label: String,
    pub weekday_label: &'static str,
    pub created_cards: usize,
    pub initial_sync_cards: usize,
    pub merged_cards: usize,
    pub local_merges: usize,
    pub pr_merges: usize,
    pub manual_resolutions: usize,
    pub completed_runs: usize,
    pub blocked_runs: usize,
    pub failed_runs: usize,
    pub active_runs: usize,
    pub human_touches: usize,
    pub cycle_p50_ms: Option<u64>,
}

impl DayBucket {
    pub fn total_runs(&self) -> usize {
        self.completed_runs + self.blocked_runs + self.failed_runs + self.active_runs
    }

    pub fn pass_rate_pct(&self) -> Option<usize> {
        let resolved = self.completed_runs + self.blocked_runs + self.failed_runs;
        (resolved > 0).then(|| (self.completed_runs * 100 + resolved / 2) / resolved)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutomationFunnel {
    pub created: usize,
    pub agent_touched: usize,
    pub reviewed: usize,
    pub merged: usize,
    pub human_asks: usize,
    pub zero_human_resolved: usize,
    pub prev_zero_human_resolved: usize,
    pub prev_merged: usize,
}

impl AutomationFunnel {
    pub fn zero_human_pct(&self) -> Option<usize> {
        (self.merged > 0).then(|| (self.zero_human_resolved * 100 + self.merged / 2) / self.merged)
    }

    pub fn human_asks_per_resolved(&self) -> Option<f64> {
        (self.merged > 0).then(|| self.human_asks as f64 / self.merged as f64)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelAgentStat {
    pub model: String,
    pub providers: BTreeSet<String>,
    pub profiles: BTreeSet<String>,
    pub cards_touched: usize,
    pub total_runs: usize,
    pub completed_runs: usize,
    pub blocked_runs: usize,
    pub failed_runs: usize,
    pub active_runs: usize,
    pub human_asks: usize,
    pub working_ms: u64,
    pub median_queue_wait_ms: Option<u64>,
    pub prev_median_queue_wait_ms: Option<u64>,
}

impl ModelAgentStat {
    pub fn pass_rate_pct(&self) -> Option<usize> {
        let resolved = self.completed_runs + self.blocked_runs + self.failed_runs;
        (resolved > 0).then(|| (self.completed_runs * 100 + resolved / 2) / resolved)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ViewOptions {
    pub range: RangeWindow,
    pub now_ms: u64,
    pub selected: Option<NaiveDate>,
    pub comparison: Comparison,
    pub heatmap_metric: HeatmapMetric,
    pub hourly_metric: ActivityMetric,
    pub agent_group: AgentGroup,
    pub trend_days: i64,
    pub exclude_initial_sync: bool,
}

impl ViewOptions {
    pub fn with_now(now_ms: u64) -> Self {
        Self {
            range: RangeWindow::Today,
            now_ms,
            selected: None,
            comparison: Comparison::Previous,
            heatmap_metric: HeatmapMetric::Resolved,
            hourly_metric: ActivityMetric::Merged,
            agent_group: AgentGroup::RuntimeConfig,
            trend_days: 14,
            exclude_initial_sync: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PipelineSnapshot {
    pub active_wip: usize,
    pub backlog: usize,
    pub develop: usize,
    pub review: usize,
    pub other_stage: usize,
    pub human_gated: usize,
    pub attention_cards: usize,
    pub merging_now: usize,
    pub merge_batches_period: usize,
    pub conflict_batches_period: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntakeBreakdown {
    pub local_manual: usize,
    pub github_pr: usize,
    pub github_issue: usize,
    pub initial_sync: usize,
    pub total_raw: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScheduleSummary {
    pub configured: usize,
    pub runs_in_period: usize,
    pub completed: usize,
    pub failed_or_blocked: usize,
    pub active: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeatmapCell {
    pub date_key: String,
    pub short_label: String,
    pub weekday_label: &'static str,
    pub merged_cards: usize,
    pub created_cards: usize,
    pub total_runs: usize,
    pub dwell_ms: u64,
    pub agent_ms: u64,
    pub known: bool,
    pub level: u8,
    pub is_future: bool,
    pub is_today: bool,
    pub in_range: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeatmapWeek {
    pub month_header: Option<String>,
    pub cells: [HeatmapCell; 7],
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimingStat {
    pub avg_ms: Option<u64>,
    pub p50_ms: Option<u64>,
    pub samples: usize,
    pub prev_avg_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StageQueueTimings {
    pub develop_stage: TimingStat,
    pub develop_exec: TimingStat,
    pub review_stage: TimingStat,
    pub merge_queue: TimingStat,
    pub mention_reply: TimingStat,
    pub merge_queue_batches: usize,
    pub merge_queue_clean_batches: usize,
    pub merge_queue_conflict_batches: usize,
    pub merge_queue_avg_batch_size: Option<f64>,
    pub merge_queue_conflict_avg_ms: Option<u64>,
}

impl StageQueueTimings {
    pub fn clean_merge_rate_pct(&self) -> Option<usize> {
        (self.merge_queue_batches > 0).then(|| {
            (self.merge_queue_clean_batches * 100 + self.merge_queue_batches / 2)
                / self.merge_queue_batches
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileStat {
    pub card_ids: BTreeSet<String>,
    pub profile_id: String,
    pub provider: String,
    pub model: String,
    pub cards_touched: usize,
    pub median_queue_wait_ms: Option<u64>,
    pub prev_median_queue_wait_ms: Option<u64>,
    pub avg_exec_ms: Option<u64>,
    pub avg_mention_reply_ms: Option<u64>,
    pub working_ms: u64,
    pub total_runs: usize,
    pub overlapping_runs: usize,
    pub completed_runs: usize,
    pub blocked_runs: usize,
    pub failed_runs: usize,
    pub active_runs: usize,
    pub human_asks: usize,
}

impl ProfileStat {
    pub fn pass_rate_pct(&self) -> Option<usize> {
        let resolved = self.completed_runs + self.blocked_runs + self.failed_runs;
        (resolved > 0).then(|| (self.completed_runs * 100 + resolved / 2) / resolved)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerStat {
    pub kind: TriggerKind,
    pub count: usize,
    pub share_pct: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dashboard {
    pub exclude_initial_sync: bool,
    pub created_ids: Vec<String>,
    pub merged_ids: Vec<String>,
    pub selected_date: NaiveDate,
    pub period_label: String,
    pub comparison_label: String,
    pub timezone: String,
    pub baseline_known: bool,
    pub unknown_batch_starts: usize,
    pub previous_created: usize,
    pub reference_created: Option<f64>,
    pub reference_merged: Option<f64>,
    pub reference_days: usize,
    pub project_stats: Vec<ProjectStat>,
    pub host_stats: Vec<HostStat>,
    pub peak_parallel: usize,
    pub providers: usize,
    pub used_profiles: usize,
    pub used_runs: usize,
    pub unknown_providers: usize,
    pub unknown_merge_dates: usize,
    pub hours: Vec<HourBucket>,
    pub efficiency: Efficiency,
    pub timings: StageQueueTimings,
    pub moving_average: Vec<Option<f64>>,
    pub time_totals: TimeTotals,
    pub timeline: TimelineData,
    pub day_rows: Vec<DayActivityRow>,
    pub funnel: AutomationFunnel,
    pub other_dwell_ms: u64,
    pub other_agent_ms: u64,
    pub activity_loaded: bool,
    pub pipeline: PipelineSnapshot,
    pub intake: IntakeBreakdown,
    pub schedules: ScheduleSummary,
    pub human_asks_period: usize,
    pub prev_human_asks_period: usize,
    pub workflow_runs_completed: usize,
    pub annual_start: NaiveDate,
    pub annual_end: NaiveDate,
    pub active_days: usize,
    pub current_streak: usize,
    pub longest_streak: usize,
    pub history_start: Option<NaiveDate>,
    pub range: RangeWindow,
    pub today_key: String,
    pub window_start_key: String,
    pub merged_total: usize,
    pub prev_merged_total: usize,
    pub local_merges: usize,
    pub pr_merges: usize,
    pub prev_local_merges: usize,
    pub prev_pr_merges: usize,
    pub manual_resolutions: usize,
    pub created_total: usize,
    pub initial_sync_period: usize,
    pub net_wip_delta: isize,
    pub scheduled_total: usize,
    pub prev_scheduled_total: usize,
    pub completed_runs: usize,
    pub blocked_runs: usize,
    pub failed_runs: usize,
    pub active_runs: usize,
    pub prev_completed_runs: usize,
    pub prev_resolved_runs: usize,
    pub success_rate_pct: Option<usize>,
    pub prev_success_rate_pct: Option<usize>,
    pub median_lead_time_ms: Option<u64>,
    pub prev_median_lead_time_ms: Option<u64>,
    pub median_queue_wait_ms: Option<u64>,
    pub prev_median_queue_wait_ms: Option<u64>,
    pub days: Vec<DayBucket>,
    pub max_daily_kanban: usize,
    pub max_daily_runs: usize,
    pub heatmap_weeks: Vec<HeatmapWeek>,
    pub profile_stats: Vec<ProfileStat>,
    pub model_stats: Vec<ModelAgentStat>,
    pub trigger_stats: Vec<TriggerStat>,
    pub token_usage: TokenUsageInput,
    pub task_effort: TaskEffortSummary,
    pub has_any_history: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Comparison {
    #[default]
    Previous,
    LastWeek,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActivityMetric {
    #[default]
    Merged,
    Created,
    Runs,
}
impl ActivityMetric {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merged => "Resolved",
            Self::Created => "Created",
            Self::Runs => "Agent starts",
        }
    }
    pub fn value(self, created: usize, merged: usize, runs: usize) -> usize {
        match self {
            Self::Merged => merged,
            Self::Created => created,
            Self::Runs => runs,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChartPoint {
    pub label: String,
    pub agent_ms: u64,
    pub dwell_ms: u64,
    pub tasks: u64,
}

impl ChartPoint {
    pub fn total_ms(&self) -> u64 {
        self.agent_ms.saturating_add(self.dwell_ms)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostStat {
    pub id: String,
    pub name: String,
    pub is_local: bool,
    pub offline: bool,
    pub dwell_ms: u64,
    pub agent_ms: u64,
    pub prev_dwell_ms: u64,
    pub prev_agent_ms: u64,
    pub agent_runs: usize,
    pub completed_runs: usize,
    pub blocked_runs: usize,
    pub failed_runs: usize,
    pub active_runs: usize,
    pub created: usize,
    pub merged: usize,
    pub wip: usize,
    pub peak_parallel: usize,
    pub top_projects: Vec<(String, u64)>,
    pub load_bars: Vec<u64>,
    pub task_bars: Vec<u64>,
    pub chart_points: Vec<ChartPoint>,
}

impl HostStat {
    pub fn total_time_ms(&self) -> u64 {
        self.dwell_ms.saturating_add(self.agent_ms)
    }

    pub fn leverage(&self) -> Option<f64> {
        (self.dwell_ms > 0).then(|| self.agent_ms as f64 / self.dwell_ms as f64)
    }

    pub fn pass_rate_pct(&self) -> Option<usize> {
        let resolved = self.completed_runs + self.blocked_runs + self.failed_runs;
        (resolved > 0).then(|| (self.completed_runs * 100 + resolved / 2) / resolved)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectStat {
    pub id: String,
    pub name: String,
    pub host_id: String,
    pub host_badge: Option<String>,
    pub created: usize,
    pub initial_sync: usize,
    pub merged: usize,
    pub wip_backlog: usize,
    pub wip_develop: usize,
    pub wip_review: usize,
    pub wip_gated: usize,
    pub agent_runs: usize,
    pub completed_runs: usize,
    pub blocked_runs: usize,
    pub failed_runs: usize,
    pub active_runs: usize,
    pub human_asks: usize,
    pub dwell_ms: u64,
    pub agent_ms: u64,
    pub prev_dwell_ms: u64,
    pub prev_agent_ms: u64,
    pub cards: BTreeSet<String>,
    pub profiles: BTreeSet<String>,
    pub recent_merges: Vec<usize>,
    pub load_bars: Vec<u64>,
    pub task_bars: Vec<u64>,
    pub chart_points: Vec<ChartPoint>,
}

impl ProjectStat {
    pub fn total_wip(&self) -> usize {
        self.wip_backlog + self.wip_develop + self.wip_review
    }

    pub fn total_time_ms(&self) -> u64 {
        self.dwell_ms.saturating_add(self.agent_ms)
    }

    pub fn leverage(&self) -> Option<f64> {
        (self.dwell_ms > 0).then(|| self.agent_ms as f64 / self.dwell_ms as f64)
    }

    pub fn pass_rate_pct(&self) -> Option<usize> {
        let resolved = self.completed_runs + self.blocked_runs + self.failed_runs;
        (resolved > 0).then(|| (self.completed_runs * 100 + resolved / 2) / resolved)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DurationSample {
    pub card_id: String,
    pub number: u64,
    pub title: String,
    pub project: String,
    pub profile: Option<String>,
    pub start: u64,
    pub end: u64,
    pub duration: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Efficiency {
    pub cycle: Vec<DurationSample>,
    pub queue: Vec<DurationSample>,
    pub previous_cycle: Vec<DurationSample>,
    pub previous_queue: Vec<DurationSample>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HourBucket {
    pub hour: u32,
    pub current: usize,
    pub previous: usize,
    pub future: bool,
}

pub fn format_duration_compact(ms: u64) -> String {
    let total_secs = ms / 1000;
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let total_mins = total_secs / 60;
    if total_mins < 60 {
        let secs = total_secs % 60;
        if total_mins < 10 && secs > 0 {
            return format!("{total_mins}m {secs}s");
        }
        return format!("{total_mins}m");
    }
    let total_hours = total_mins / 60;
    let mins = total_mins % 60;
    if total_hours < 48 {
        if mins == 0 {
            return format!("{total_hours}h");
        }
        return format!("{total_hours}h {mins}m");
    }
    let days = total_hours / 24;
    let rem_hours = total_hours % 24;
    if rem_hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d {rem_hours}h")
    }
}

pub fn format_delta_pct(current: usize, previous: usize) -> String {
    if previous == 0 {
        if current == 0 {
            "0% vs prev".into()
        } else {
            format!("+{current} vs prev")
        }
    } else if current >= previous {
        let pct = ((current - previous) * 100 + previous / 2) / previous;
        format!("+{pct}% vs prev")
    } else {
        let pct = ((previous - current) * 100 + previous / 2) / previous;
        format!("-{pct}% vs prev")
    }
}

pub fn percentile(samples: &[DurationSample], p: usize) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut values: Vec<_> = samples.iter().map(|s| s.duration).collect();
    values.sort_unstable();
    if p == 50 {
        return median_u64(values);
    }
    Some(
        values[(values.len() * p)
            .div_ceil(100)
            .saturating_sub(1)
            .min(values.len() - 1)],
    )
}
