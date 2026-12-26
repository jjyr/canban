//! Token usage aggregation, multi-host bucket merging, and compact formatting.
//!
//! Pure data transformations over `TokenUsageInput` with zero IO; re-exported at
//! `crate::insights::model::*`.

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
}

impl TokenUsageInput {
    pub fn is_empty(&self) -> bool {
        self.totals.turns == 0 && self.totals.usage().is_empty()
    }
}

/// Deterministically merges multi-host `insights.token_usage` payloads into one combined view.
pub fn merge_token_usage_inputs(
    per_host: Vec<TokenUsageInput>,
    boundaries: &[u64],
) -> TokenUsageInput {
    let mut totals = TokenUsageBucket::default();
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
    let mut history_start: Option<u64> = None;

    for part in per_host {
        totals.add_from(&part.totals);
        if let Some(hs) = part.history_start {
            history_start = Some(history_start.map_or(hs, |cur| cur.min(hs)));
        }
        for (dst, src) in buckets.iter_mut().zip(part.buckets.iter()) {
            dst.add_from(src);
        }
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

    TokenUsageInput {
        totals,
        buckets,
        by_model: model_rows,
        by_runtime: runtime_rows,
        history_start,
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
