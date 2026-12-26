use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DwellLane {
    Card,
    Terminal,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Dwell,
    Agent,
}

impl ActivityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dwell => "dwell",
            Self::Agent => "agent",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DwellData {
    pub lane: DwellLane,
    pub page: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWorkData {
    pub profile_id: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(default)]
    pub manual: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ActivityDetail {
    Dwell(DwellData),
    Agent(AgentWorkData),
}

impl ActivityDetail {
    pub fn dwell(&self) -> Option<&DwellData> {
        match self {
            Self::Dwell(d) => Some(d),
            Self::Agent(_) => None,
        }
    }

    pub fn agent(&self) -> Option<&AgentWorkData> {
        match self {
            Self::Agent(a) => Some(a),
            Self::Dwell(_) => None,
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivitySegment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub kind: ActivityKind,
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub open: bool,
    pub data: ActivityDetail,
}

impl ActivitySegment {
    pub fn duration_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }

    pub fn dwell_data(&self) -> Option<&DwellData> {
        (self.kind == ActivityKind::Dwell)
            .then(|| self.data.dwell())
            .flatten()
    }

    pub fn agent_data(&self) -> Option<&AgentWorkData> {
        (self.kind == ActivityKind::Agent)
            .then(|| self.data.agent())
            .flatten()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DwellBucketTotals {
    pub card: u64,
    pub terminal: u64,
    pub other: u64,
}

impl DwellBucketTotals {
    pub fn total(&self) -> u64 {
        self.card
            .saturating_add(self.terminal)
            .saturating_add(self.other)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectActivityTotals {
    pub dwell_ms: u64,
    pub agent_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentBucketStat {
    pub profile_id: String,
    pub provider: String,
    pub model: String,
    pub ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityBucket {
    pub start_ms: u64,
    pub end_ms: u64,
    pub dwell: DwellBucketTotals,
    pub agent_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_project: BTreeMap<String, ProjectActivityTotals>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_agent: Vec<AgentBucketStat>,
}

/// Canonical resolution timestamp for a Card, shared between `AppServer::insights_task_effort`
/// and `canban-ui`'s Insights `Dashboard` so resolved cohorts never diverge.
pub fn resolve_card_merged_at(
    card: &crate::Card,
    card_events: Option<&[&crate::Event]>,
) -> Option<u64> {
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

/// Classifies a `card.stage_changed` transition as Human Rework when moving backward
/// according to the Project's ordered Board columns (`from_index > to_index`), excluding
/// `column_removed` and archive/restore reasons. Falls back to default column semantics
/// (`review -> develop|backlog`) only when a historical column ID is no longer in `columns`.
pub fn is_backward_stage_transition(
    columns: &[String],
    from: &str,
    to: &str,
    reason: Option<&str>,
) -> bool {
    if from.is_empty() || to.is_empty() || from == to {
        return false;
    }
    if matches!(
        reason,
        Some("column_removed" | "restoration" | "archived" | "archive")
    ) {
        return false;
    }
    if let (Some(from_idx), Some(to_idx)) = (
        columns.iter().position(|c| c == from),
        columns.iter().position(|c| c == to),
    ) {
        return from_idx > to_idx;
    }
    from == "review" && matches!(to, "develop" | "backlog")
}

/// Fixed 5-bucket labels for `turn_index` prompt-cache decay diagnostics (1-indexed for UI).
pub const TURN_DECAY_LABELS: [&str; 5] = ["T1", "T2–3", "T4–8", "T9–16", "T17+"];

/// Maps a 0-based `turn_index` to its deterministic 5-bucket decay index (`0..=4`).
pub fn turn_decay_bucket_index(turn_index: u32) -> usize {
    match turn_index {
        0 => 0,
        1..=2 => 1,
        3..=7 => 2,
        8..=15 => 3,
        _ => 4,
    }
}

/// Additive context-window pressure statistics across main agent turns (`is_subagent = 0`).
///
/// Storing `fill_bps_sum` (sum of integer basis points `0..=10_000`) alongside `samples`
/// enables exact weighted multi-host merging with zero floating-point drift.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextPressureStat {
    #[serde(default)]
    pub samples: u64,
    #[serde(default)]
    pub fill_bps_sum: u64,
    #[serde(default)]
    pub near_limit_turns: u64,
    #[serde(default)]
    pub max_fill_bps: u32,
}

impl ContextPressureStat {
    pub fn record(&mut self, used_tokens: u64, window_tokens: u64) {
        if window_tokens == 0 {
            return;
        }
        let bps = ((u128::from(used_tokens) * 10_000 + u128::from(window_tokens) / 2)
            / u128::from(window_tokens))
        .min(10_000) as u32;
        self.samples = self.samples.saturating_add(1);
        self.fill_bps_sum = self.fill_bps_sum.saturating_add(u64::from(bps));
        if u128::from(used_tokens) * 5 >= u128::from(window_tokens) * 4 {
            self.near_limit_turns = self.near_limit_turns.saturating_add(1);
        }
        self.max_fill_bps = self.max_fill_bps.max(bps);
    }

    pub fn add_assign(&mut self, other: &Self) {
        self.samples = self.samples.saturating_add(other.samples);
        self.fill_bps_sum = self.fill_bps_sum.saturating_add(other.fill_bps_sum);
        self.near_limit_turns = self.near_limit_turns.saturating_add(other.near_limit_turns);
        self.max_fill_bps = self.max_fill_bps.max(other.max_fill_bps);
    }

    pub fn avg_fill_bps(&self) -> Option<u32> {
        (self.samples > 0).then(|| {
            ((u128::from(self.fill_bps_sum) + u128::from(self.samples) / 2)
                / u128::from(self.samples))
            .min(10_000) as u32
        })
    }

    pub fn avg_fill_ratio(&self) -> Option<f64> {
        self.avg_fill_bps().map(|bps| f64::from(bps) / 10_000.0)
    }

    pub fn near_limit_ratio(&self) -> Option<f64> {
        (self.samples > 0)
            .then(|| (self.near_limit_turns as f64 / self.samples as f64).clamp(0.0, 1.0))
    }
}

/// Prompt-cache and context-fill metrics aggregated into one of the 5 fixed `turn_index` buckets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnDecayBucket {
    #[serde(default)]
    pub bucket_id: u8,
    #[serde(default)]
    pub uncached_input_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cached_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub context: ContextPressureStat,
}

impl TurnDecayBucket {
    pub fn total_input_tokens(&self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cached_read_tokens)
            .saturating_add(self.cached_write_tokens)
    }

    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let total = self.total_input_tokens();
        (total > 0).then(|| (self.cached_read_tokens as f64 / total as f64).clamp(0.0, 1.0))
    }

    pub fn add_assign(&mut self, other: &Self) {
        self.uncached_input_tokens = self
            .uncached_input_tokens
            .saturating_add(other.uncached_input_tokens);
        self.cached_read_tokens = self
            .cached_read_tokens
            .saturating_add(other.cached_read_tokens);
        self.cached_write_tokens = self
            .cached_write_tokens
            .saturating_add(other.cached_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.turns = self.turns.saturating_add(other.turns);
        self.context.add_assign(&other.context);
    }
}

/// Top cache-busting thread or card ranked by warm-turn uncached input (`turn_index >= 1`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheBustThreadStat {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub primary_model: String,
    #[serde(default)]
    pub primary_runtime: String,
    #[serde(default)]
    pub warm_turns: u64,
    #[serde(default)]
    pub total_turns: u64,
    #[serde(default)]
    pub warm_uncached_input: u64,
    #[serde(default)]
    pub warm_cached_read: u64,
    #[serde(default)]
    pub session_resets: u32,
    #[serde(default)]
    pub peak_context_fill_bps: u32,
    #[serde(default)]
    pub navigable: bool,
    #[serde(default)]
    pub archived: bool,
}

impl CacheBustThreadStat {
    pub fn warm_cache_hit_ratio(&self) -> Option<f64> {
        let total = self
            .warm_cached_read
            .saturating_add(self.warm_uncached_input);
        (total > 0).then(|| (self.warm_cached_read as f64 / total as f64).clamp(0.0, 1.0))
    }
}

/// Full-lifecycle effort and rework sample for a single resolved Card.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardEffortSample {
    pub card_id: String,
    pub project_id: String,
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub resolved_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_runtime: Option<String>,
    #[serde(default)]
    pub rework_count: u32,
}

/// Bounded response payload for `insights.task_effort`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEffortResponse {
    #[serde(default)]
    pub samples: Vec<CardEffortSample>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub prev_resolved: u32,
    #[serde(default)]
    pub prev_first_pass: u32,
}
