//! Provider-agnostic token and prompt-cache usage models shared across runtimes, storage,
//! live chat sessions, and Insights aggregations.

use serde::{Deserialize, Serialize};

/// Canonical per-turn or aggregated token counts with unambiguous prompt-cache semantics.
///
/// Every input category is mutually exclusive:
/// - `total_input_tokens() = uncached_input_tokens + cached_read_tokens + cached_write_tokens`
/// - `cache_hit_ratio() = cached_read_tokens / total_input_tokens()`
/// - `thought_tokens` is a subset of `output_tokens` (tracked for detail tooltips, never
///   double-counted into `total_tokens()`).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenUsage {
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
}

impl TokenUsage {
    /// Total input tokens processed across uncached, cache-read, and cache-write buckets.
    pub fn total_input_tokens(&self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cached_read_tokens)
            .saturating_add(self.cached_write_tokens)
    }

    /// Total billable/processed tokens (`total_input_tokens() + output_tokens`).
    pub fn total_tokens(&self) -> u64 {
        self.total_input_tokens().saturating_add(self.output_tokens)
    }

    /// Token-weighted prompt cache hit ratio in `[0.0, 1.0]`, or `None` when no input tokens
    /// have been recorded.
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let total_in = self.total_input_tokens();
        if total_in == 0 {
            None
        } else {
            Some((self.cached_read_tokens as f64 / total_in as f64).clamp(0.0, 1.0))
        }
    }

    /// Returns `true` when all token counters are zero.
    pub fn is_empty(&self) -> bool {
        self.uncached_input_tokens == 0
            && self.cached_read_tokens == 0
            && self.cached_write_tokens == 0
            && self.output_tokens == 0
            && self.thought_tokens == 0
    }

    /// Accumulates `other` into `self` using saturating arithmetic.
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
        self.thought_tokens = self.thought_tokens.saturating_add(other.thought_tokens);
    }

    /// Returns the component-wise saturating difference `self - baseline` for cumulative
    /// counters (e.g. thread-total notifications emitted per tool-call step).
    pub fn saturating_sub(&self, baseline: &Self) -> Self {
        Self {
            uncached_input_tokens: self
                .uncached_input_tokens
                .saturating_sub(baseline.uncached_input_tokens),
            cached_read_tokens: self
                .cached_read_tokens
                .saturating_sub(baseline.cached_read_tokens),
            cached_write_tokens: self
                .cached_write_tokens
                .saturating_sub(baseline.cached_write_tokens),
            output_tokens: self.output_tokens.saturating_sub(baseline.output_tokens),
            thought_tokens: self.thought_tokens.saturating_sub(baseline.thought_tokens),
        }
    }
}

/// Latest context-window occupancy reported for an active agent session.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextUsage {
    #[serde(default)]
    pub used_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
}

impl ContextUsage {
    /// Context occupancy ratio in `[0.0, 1.0]`, or `None` when `window_tokens` is unknown or 0.
    pub fn utilization_ratio(&self) -> Option<f64> {
        let window = self.window_tokens.filter(|&w| w > 0)?;
        Some((self.used_tokens as f64 / window as f64).clamp(0.0, 1.0))
    }

    pub fn is_empty(&self) -> bool {
        self.used_tokens == 0 && self.window_tokens.is_none()
    }
}

/// Live session-scoped aggregate displayed in the Chats composer footer.
///
/// Resets cleanly whenever the user starts a fresh context (`New Context`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionTokenUsage {
    pub session_id: String,
    #[serde(default)]
    pub usage: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
    #[serde(default)]
    pub turns: u32,
}

impl SessionTokenUsage {
    pub fn is_empty(&self) -> bool {
        self.usage.is_empty() && self.context.as_ref().is_none_or(ContextUsage::is_empty)
    }
}

/// Persisted per-turn token usage record stored in SQLite `token_usage`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenUsageSample {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub thread_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub turn_index: u32,
    #[serde(default)]
    pub is_subagent: bool,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub usage: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
    pub created_at: u64,
}
