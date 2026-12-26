//! Token usage aggregation, multi-host bucket merging, context pressure,
//! turn-index cache decay, and compact formatting.
//!
//! Pure data transformations over `TokenUsageInput` with zero IO; re-exported at
//! `crate::insights::model::*`.

use canban_types::{CacheBustThreadStat, ContextPressureStat, TurnDecayBucket};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TokenUsageGroup {
    #[default]
    Model,
    Runtime,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct TokenUsageBucket {
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub end_ms: u64,
    #[serde(default)]
    pub uncached_input_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cached_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub thought_tokens: u64,
    #[serde(default)]
    pub turns: u64,
}

impl TokenUsageBucket {
    pub fn usage(&self) -> canban_types::TokenUsage {
        canban_types::TokenUsage {
            uncached_input_tokens: self.uncached_input_tokens,
            cached_read_tokens: self.cached_read_tokens,
            cached_write_tokens: self.cached_write_tokens,
            output_tokens: self.output_tokens,
            thought_tokens: self.thought_tokens,
        }
    }

    pub fn add_from(&mut self, other: &Self) {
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
        self.thought_tokens = self.thought_tokens.saturating_add(other.thought_tokens);
        self.turns = self.turns.saturating_add(other.turns);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct TokenUsageSplit {
    #[serde(default)]
    pub main: TokenUsageBucket,
    #[serde(default)]
    pub subagent: TokenUsageBucket,
}

impl TokenUsageSplit {
    pub fn add_from(&mut self, other: &Self) {
        self.main.add_from(&other.main);
        self.subagent.add_from(&other.subagent);
    }

    pub fn subagent_share(&self) -> Option<f64> {
        let sub = self.subagent.usage().total_tokens();
        let total = self.main.usage().total_tokens().saturating_add(sub);
        (total > 0 && self.subagent.turns > 0).then(|| (sub as f64 / total as f64).clamp(0.0, 1.0))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct TokenUsageModelStat {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub uncached_input_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cached_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub thought_tokens: u64,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub context: ContextPressureStat,
    #[serde(default)]
    pub subagent: TokenUsageBucket,
}

impl TokenUsageModelStat {
    pub fn usage(&self) -> canban_types::TokenUsage {
        canban_types::TokenUsage {
            uncached_input_tokens: self.uncached_input_tokens,
            cached_read_tokens: self.cached_read_tokens,
            cached_write_tokens: self.cached_write_tokens,
            output_tokens: self.output_tokens,
            thought_tokens: self.thought_tokens,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct TokenUsageRuntimeStat {
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub uncached_input_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    #[serde(default)]
    pub cached_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub thought_tokens: u64,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub context: ContextPressureStat,
    #[serde(default)]
    pub subagent: TokenUsageBucket,
}

impl TokenUsageRuntimeStat {
    pub fn usage(&self) -> canban_types::TokenUsage {
        canban_types::TokenUsage {
            uncached_input_tokens: self.uncached_input_tokens,
            cached_read_tokens: self.cached_read_tokens,
            cached_write_tokens: self.cached_write_tokens,
            output_tokens: self.output_tokens,
            thought_tokens: self.thought_tokens,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct TokenUsageInput {
    #[serde(default)]
    pub totals: TokenUsageBucket,
    #[serde(default)]
    pub buckets: Vec<TokenUsageBucket>,
    #[serde(default)]
    pub by_model: Vec<TokenUsageModelStat>,
    #[serde(default)]
    pub by_runtime: Vec<TokenUsageRuntimeStat>,
    #[serde(default)]
    pub history_start: Option<u64>,
    #[serde(default)]
    pub split: TokenUsageSplit,
    #[serde(default)]
    pub context_totals: ContextPressureStat,
    #[serde(default)]
    pub turn_decay: Vec<TurnDecayBucket>,
    #[serde(default)]
    pub top_cache_busters: Vec<CacheBustThreadStat>,
}

impl TokenUsageInput {
    pub fn is_empty(&self) -> bool {
        self.totals.turns == 0 && self.totals.usage().is_empty()
    }

    /// Cache hit drop in percentage points from early warm turns (`T2–3`) to the deepest
    /// populated warm bucket (`T9–16` or `T17+`) when both have at least 3 turns.
    /// Positive return value indicates cache degradation (e.g., `32` -> `−32pp decay`).
    pub fn warm_cache_drop_pp(&self) -> Option<i32> {
        let early = self.turn_decay.get(1)?;
        if early.turns < 3 {
            return None;
        }
        let early_pct = early.cache_hit_ratio()? * 100.0;
        let late = self
            .turn_decay
            .get(4)
            .filter(|b| b.turns >= 3 && b.cache_hit_ratio().is_some())
            .or_else(|| {
                self.turn_decay
                    .get(3)
                    .filter(|b| b.turns >= 3 && b.cache_hit_ratio().is_some())
            })?;
        let late_pct = late.cache_hit_ratio()? * 100.0;
        Some((early_pct - late_pct).round() as i32)
    }

    pub fn has_diagnostics(&self) -> bool {
        self.turn_decay.iter().any(|b| b.turns > 0) || !self.top_cache_busters.is_empty()
    }
}

/// Deterministically merges multi-host `insights.token_usage` payloads into one combined view.
pub fn merge_token_usage_inputs(
    per_host: Vec<TokenUsageInput>,
    boundaries: &[u64],
) -> TokenUsageInput {
    const MAX_MERGED_CACHE_BUSTERS: usize = 20;

    let mut totals = TokenUsageBucket::default();
    let mut split = TokenUsageSplit::default();
    let mut context_totals = ContextPressureStat::default();
    let mut buckets: Vec<TokenUsageBucket> = boundaries
        .windows(2)
        .map(|w| TokenUsageBucket {
            start_ms: w[0],
            end_ms: w[1],
            ..Default::default()
        })
        .collect();
    let mut by_model: BTreeMap<(String, String), TokenUsageModelStat> = BTreeMap::new();
    let mut by_runtime: BTreeMap<String, TokenUsageRuntimeStat> = BTreeMap::new();
    let mut turn_decay: Vec<TurnDecayBucket> = (0..5)
        .map(|i| TurnDecayBucket {
            bucket_id: i as u8,
            ..Default::default()
        })
        .collect();
    let mut has_turn_decay = false;
    let mut cache_busters: Vec<CacheBustThreadStat> = Vec::new();
    let mut history_start: Option<u64> = None;

    for part in per_host {
        totals.add_from(&part.totals);
        split.add_from(&part.split);
        context_totals.add_assign(&part.context_totals);
        if let Some(hs) = part.history_start {
            history_start = Some(history_start.map_or(hs, |cur| cur.min(hs)));
        }
        for (dst, src) in buckets.iter_mut().zip(part.buckets.iter()) {
            dst.add_from(src);
        }
        for b in &part.turn_decay {
            let idx = usize::from(b.bucket_id);
            if let Some(dst) = turn_decay.get_mut(idx) {
                dst.add_assign(b);
                if b.turns > 0 {
                    has_turn_decay = true;
                }
            }
        }
        cache_busters.extend(part.top_cache_busters);
        for m in part.by_model {
            let entry = by_model
                .entry((m.model.clone(), m.runtime.clone()))
                .or_insert_with(|| TokenUsageModelStat {
                    model: m.model.clone(),
                    runtime: m.runtime.clone(),
                    ..Default::default()
                });
            entry.uncached_input_tokens = entry
                .uncached_input_tokens
                .saturating_add(m.uncached_input_tokens);
            entry.cached_read_tokens = entry
                .cached_read_tokens
                .saturating_add(m.cached_read_tokens);
            entry.cached_write_tokens = entry
                .cached_write_tokens
                .saturating_add(m.cached_write_tokens);
            entry.output_tokens = entry.output_tokens.saturating_add(m.output_tokens);
            entry.thought_tokens = entry.thought_tokens.saturating_add(m.thought_tokens);
            entry.turns = entry.turns.saturating_add(m.turns);
            entry.context.add_assign(&m.context);
            entry.subagent.add_from(&m.subagent);
        }
        for r in part.by_runtime {
            let entry =
                by_runtime
                    .entry(r.runtime.clone())
                    .or_insert_with(|| TokenUsageRuntimeStat {
                        runtime: r.runtime.clone(),
                        ..Default::default()
                    });
            entry.uncached_input_tokens = entry
                .uncached_input_tokens
                .saturating_add(r.uncached_input_tokens);
            entry.cached_read_tokens = entry
                .cached_read_tokens
                .saturating_add(r.cached_read_tokens);
            entry.cached_write_tokens = entry
                .cached_write_tokens
                .saturating_add(r.cached_write_tokens);
            entry.output_tokens = entry.output_tokens.saturating_add(r.output_tokens);
            entry.thought_tokens = entry.thought_tokens.saturating_add(r.thought_tokens);
            entry.turns = entry.turns.saturating_add(r.turns);
            entry.context.add_assign(&r.context);
            entry.subagent.add_from(&r.subagent);
        }
    }

    let mut model_rows: Vec<TokenUsageModelStat> = by_model.into_values().collect();
    model_rows.sort_by(|a, b| {
        b.usage()
            .total_input_tokens()
            .cmp(&a.usage().total_input_tokens())
            .then_with(|| b.output_tokens.cmp(&a.output_tokens))
            .then_with(|| a.model.cmp(&b.model))
            .then_with(|| a.runtime.cmp(&b.runtime))
    });

    let mut runtime_rows: Vec<TokenUsageRuntimeStat> = by_runtime.into_values().collect();
    runtime_rows.sort_by(|a, b| {
        b.usage()
            .total_input_tokens()
            .cmp(&a.usage().total_input_tokens())
            .then_with(|| b.output_tokens.cmp(&a.output_tokens))
            .then_with(|| a.runtime.cmp(&b.runtime))
    });

    cache_busters.sort_by(|a, b| {
        b.warm_uncached_input
            .cmp(&a.warm_uncached_input)
            .then_with(|| b.warm_turns.cmp(&a.warm_turns))
            .then_with(|| a.thread_id.cmp(&b.thread_id))
    });
    cache_busters.truncate(MAX_MERGED_CACHE_BUSTERS);

    TokenUsageInput {
        totals,
        buckets,
        by_model: model_rows,
        by_runtime: runtime_rows,
        history_start,
        split,
        context_totals,
        turn_decay: if has_turn_decay {
            turn_decay
        } else {
            Vec::new()
        },
        top_cache_busters: cache_busters,
    }
}

pub fn format_tokens_compact(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 100_000 {
        format!("{}k", (n + 500) / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}
