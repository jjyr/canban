//! Leverage ratio formatting/deltas and exact multi-host Per-Task Effort & Rework aggregation.
//!
//! Pure data transformations over `TaskEffortResponse` and activity durations with zero IO;
//! re-exported at `crate::insights::model::*`.

use super::runs::median_u64;
use canban_types::{CardEffortSample, TaskEffortResponse};
use std::collections::BTreeMap;

/// Minimum active Me dwell duration (1 minute) required in BOTH current and prior periods
/// before displaying a signed Leverage period-over-period delta (`+1.2×` / `-0.4×`).
pub const MIN_LEVERAGE_DELTA_DWELL_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LeverageValue {
    None,
    Unbounded,
    Ratio(f64),
}

pub fn compute_leverage(agent_ms: u64, dwell_ms: u64) -> LeverageValue {
    if dwell_ms == 0 {
        if agent_ms > 0 {
            LeverageValue::Unbounded
        } else {
            LeverageValue::None
        }
    } else {
        LeverageValue::Ratio(agent_ms as f64 / dwell_ms as f64)
    }
}

/// Signed Leverage delta (`current - prior`), emitted only when both periods have at least
/// `MIN_LEVERAGE_DELTA_DWELL_MS` of active Me dwell and `baseline_known` is true.
pub fn compute_leverage_delta(
    cur_agent_ms: u64,
    cur_dwell_ms: u64,
    prev_agent_ms: u64,
    prev_dwell_ms: u64,
    baseline_known: bool,
) -> Option<f64> {
    if !baseline_known
        || cur_dwell_ms < MIN_LEVERAGE_DELTA_DWELL_MS
        || prev_dwell_ms < MIN_LEVERAGE_DELTA_DWELL_MS
    {
        return None;
    }
    let cur = cur_agent_ms as f64 / cur_dwell_ms as f64;
    let prev = prev_agent_ms as f64 / prev_dwell_ms as f64;
    Some(cur - prev)
}

pub fn format_leverage(val: LeverageValue) -> String {
    match val {
        LeverageValue::None => "—".into(),
        LeverageValue::Unbounded => "∞".into(),
        LeverageValue::Ratio(r) if r >= 100.0 => "99+×".into(),
        LeverageValue::Ratio(r) => format!("{r:.1}×"),
    }
}

pub fn format_leverage_delta(delta: f64) -> String {
    if delta.abs() < 0.05 {
        "0.0×".into()
    } else if delta > 0.0 {
        format!("+{:.1}×", delta.min(99.9))
    } else {
        format!("−{:.1}×", delta.abs().min(99.9))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EffortGroup {
    #[default]
    Project,
    Model,
    Runtime,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffortRowStat {
    pub key: String,
    pub label: String,
    pub resolved: usize,
    pub first_pass: usize,
    pub reworked: usize,
    pub median_tokens: Option<u64>,
    pub n_tokens: usize,
    pub median_turns: Option<u64>,
    pub n_turns: usize,
    pub median_agent_ms: Option<u64>,
    pub n_duration: usize,
}

impl EffortRowStat {
    pub fn first_pass_rate_pct(&self) -> Option<usize> {
        (self.resolved > 0).then(|| (self.first_pass * 100 + self.resolved / 2) / self.resolved)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskEffortSummary {
    pub resolved: usize,
    pub first_pass: usize,
    pub reworked: usize,
    pub prev_resolved: usize,
    pub prev_first_pass: usize,
    pub truncated: bool,
    pub median_tokens: Option<u64>,
    pub n_tokens: usize,
    pub median_turns: Option<u64>,
    pub n_turns: usize,
    pub median_agent_ms: Option<u64>,
    pub n_duration: usize,
    pub by_project: Vec<EffortRowStat>,
    pub by_model: Vec<EffortRowStat>,
    pub by_runtime: Vec<EffortRowStat>,
}

impl TaskEffortSummary {
    pub fn is_empty(&self) -> bool {
        self.resolved == 0
    }

    pub fn first_pass_rate_pct(&self) -> Option<usize> {
        (self.resolved > 0).then(|| (self.first_pass * 100 + self.resolved / 2) / self.resolved)
    }

    pub fn prev_first_pass_rate_pct(&self) -> Option<usize> {
        (self.prev_resolved > 0)
            .then(|| (self.prev_first_pass * 100 + self.prev_resolved / 2) / self.prev_resolved)
    }

    /// Signed percentage-point delta vs prior period, shown when both periods have >= 3 resolved cards.
    pub fn first_pass_delta_pp(&self) -> Option<i32> {
        if self.resolved < 3 || self.prev_resolved < 3 {
            return None;
        }
        let cur = self.first_pass_rate_pct()? as i32;
        let prev = self.prev_first_pass_rate_pct()? as i32;
        Some(cur - prev)
    }
}

/// Deterministically merges multi-host `insights.task_effort` payloads by concatenating
/// per-card samples (so subsequent median calculation is exact across hosts, never
/// median-of-medians).
pub fn merge_task_effort_responses(per_host: Vec<TaskEffortResponse>) -> TaskEffortResponse {
    let mut samples: Vec<CardEffortSample> = Vec::new();
    let mut truncated = false;
    let mut prev_resolved = 0u32;
    let mut prev_first_pass = 0u32;

    for part in per_host {
        truncated |= part.truncated;
        prev_resolved = prev_resolved.saturating_add(part.prev_resolved);
        prev_first_pass = prev_first_pass.saturating_add(part.prev_first_pass);
        samples.extend(part.samples);
    }

    samples.sort_by(|a, b| {
        b.resolved_at
            .cmp(&a.resolved_at)
            .then_with(|| a.card_id.cmp(&b.card_id))
    });

    TaskEffortResponse {
        samples,
        truncated,
        prev_resolved,
        prev_first_pass,
    }
}

#[derive(Default)]
struct RowAccum {
    label: String,
    resolved: usize,
    first_pass: usize,
    reworked: usize,
    tokens: Vec<u64>,
    turns: Vec<u64>,
    agent_ms: Vec<u64>,
}

impl RowAccum {
    fn push(&mut self, s: &CardEffortSample) {
        self.resolved += 1;
        if s.rework_count == 0 {
            self.first_pass += 1;
        } else {
            self.reworked += 1;
        }
        if let Some(t) = s.total_tokens {
            self.tokens.push(t);
        }
        if let Some(turns) = s.main_turns {
            self.turns.push(u64::from(turns));
        }
        if let Some(ms) = s.agent_ms {
            self.agent_ms.push(ms);
        }
    }

    fn finish(self, key: String) -> EffortRowStat {
        let n_tokens = self.tokens.len();
        let n_turns = self.turns.len();
        let n_duration = self.agent_ms.len();
        EffortRowStat {
            key,
            label: self.label,
            resolved: self.resolved,
            first_pass: self.first_pass,
            reworked: self.reworked,
            median_tokens: median_u64(self.tokens),
            n_tokens,
            median_turns: median_u64(self.turns),
            n_turns,
            median_agent_ms: median_u64(self.agent_ms),
            n_duration,
        }
    }
}

fn finalize_rows(map: BTreeMap<String, RowAccum>) -> Vec<EffortRowStat> {
    let mut rows: Vec<EffortRowStat> = map.into_iter().map(|(k, acc)| acc.finish(k)).collect();
    rows.sort_by(|a, b| {
        b.resolved
            .cmp(&a.resolved)
            .then_with(|| b.median_tokens.cmp(&a.median_tokens))
            .then_with(|| a.label.cmp(&b.label))
    });
    rows
}

/// Computes exact global, per-Project, per-Model, and per-Runtime medians & First-Pass Yield.
pub fn summarize_task_effort(
    resp: &TaskEffortResponse,
    project_names: &BTreeMap<String, String>,
) -> TaskEffortSummary {
    let mut global = RowAccum::default();
    let mut by_project: BTreeMap<String, RowAccum> = BTreeMap::new();
    let mut by_model: BTreeMap<String, RowAccum> = BTreeMap::new();
    let mut by_runtime: BTreeMap<String, RowAccum> = BTreeMap::new();

    for s in &resp.samples {
        global.push(s);

        let proj_label = project_names
            .get(&s.project_id)
            .cloned()
            .unwrap_or_else(|| s.project_id.clone());
        by_project
            .entry(s.project_id.clone())
            .or_insert_with(|| RowAccum {
                label: proj_label,
                ..Default::default()
            })
            .push(s);

        if let Some(model) = s
            .primary_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            by_model
                .entry(model.to_owned())
                .or_insert_with(|| RowAccum {
                    label: model.to_owned(),
                    ..Default::default()
                })
                .push(s);
        }

        if let Some(rt) = s
            .primary_runtime
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            by_runtime
                .entry(rt.to_owned())
                .or_insert_with(|| RowAccum {
                    label: rt.to_owned(),
                    ..Default::default()
                })
                .push(s);
        }
    }

    let g = global.finish("global".into());
    TaskEffortSummary {
        resolved: g.resolved,
        first_pass: g.first_pass,
        reworked: g.reworked,
        prev_resolved: resp.prev_resolved as usize,
        prev_first_pass: resp.prev_first_pass as usize,
        truncated: resp.truncated,
        median_tokens: g.median_tokens,
        n_tokens: g.n_tokens,
        median_turns: g.median_turns,
        n_turns: g.n_turns,
        median_agent_ms: g.median_agent_ms,
        n_duration: g.n_duration,
        by_project: finalize_rows(by_project),
        by_model: finalize_rows(by_model),
        by_runtime: finalize_rows(by_runtime),
    }
}
