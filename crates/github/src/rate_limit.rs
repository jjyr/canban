//! Per-instance GitHub API rate-limit tracking and deterministic backoff state.
use anyhow::Result;
use std::sync::{Arc, Mutex};

const FALLBACK_BACKOFF_MS: u64 = 60_000;
const FALLBACK_BACKOFF_SECS: u64 = FALLBACK_BACKOFF_MS / 1000;
const LOW_BUDGET_THRESHOLD: u64 = 500;

/// Parses a `Retry-After` header value into seconds.
/// Returns `Some(FALLBACK_BACKOFF_SECS)` for `0` or non-numeric HTTP-date values so
/// secondary rate limits always enforce a positive backoff and never wipe ETag caches.
pub fn parse_retry_after_secs(raw: Option<&str>) -> Option<u64> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    match value.parse::<u64>() {
        Ok(0) => Some(FALLBACK_BACKOFF_SECS),
        Ok(secs) => Some(secs),
        Err(_) => Some(FALLBACK_BACKOFF_SECS),
    }
}

/// Snapshot of the latest observed GitHub rate-limit headers and active backoff window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RateLimitSnapshot {
    pub remaining: Option<u64>,
    pub reset_at_ms: Option<u64>,
    pub blocked_until_ms: Option<u64>,
}

/// Error returned when a GitHub request is short-circuited due to an active rate-limit backoff.
#[derive(Debug)]
pub struct RateLimitError {
    pub blocked_until_ms: u64,
}

impl std::fmt::Display for RateLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GitHub API rate limit active; backing off until {}ms",
            self.blocked_until_ms
        )
    }
}

impl std::error::Error for RateLimitError {}

/// Per-instance rate-limit tracker shared across `Client`, `cli::Service`, and `auth::Service`.
/// All time comparisons accept an explicit `now_ms` from the injected `Clock`.
#[derive(Default)]
pub struct RateLimitState {
    inner: Mutex<RateLimitSnapshot>,
}

impl RateLimitState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> RateLimitSnapshot {
        self.inner.lock().unwrap().clone()
    }

    /// Updates rate-limit state from any GitHub HTTP response (2xx, 304, 403, 429).
    pub fn record_response(
        &self,
        status: u16,
        remaining: Option<u64>,
        reset_epoch_secs: Option<u64>,
        retry_after_secs: Option<u64>,
        now_ms: u64,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(rem) = remaining {
            inner.remaining = Some(rem);
        }
        let reset_ms = reset_epoch_secs.map(|s| s.saturating_mul(1000));
        if let Some(reset) = reset_ms {
            inner.reset_at_ms = Some(reset);
        }

        let mut next_block: Option<u64> = None;
        if status == 403 && remaining == Some(0) {
            let fallback = now_ms.saturating_add(FALLBACK_BACKOFF_MS);
            let target = reset_ms.unwrap_or(fallback).max(fallback);
            next_block = Some(next_block.map_or(target, |cur| cur.max(target)));
        }
        if status == 429 || (status == 403 && retry_after_secs.is_some()) {
            let target = retry_after_secs
                .map(|s| {
                    let ms = if s == 0 {
                        FALLBACK_BACKOFF_MS
                    } else {
                        s.saturating_mul(1000)
                    };
                    now_ms.saturating_add(ms)
                })
                .unwrap_or_else(|| now_ms.saturating_add(FALLBACK_BACKOFF_MS));
            next_block = Some(next_block.map_or(target, |cur| cur.max(target)));
        }
        if let Some(target) = next_block {
            inner.blocked_until_ms = Some(
                inner
                    .blocked_until_ms
                    .map_or(target, |existing| existing.max(target)),
            );
        }
    }

    pub fn blocked_until_ms(&self, now_ms: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .blocked_until_ms
            .filter(|&until| now_ms < until)
    }

    pub fn is_blocked(&self, now_ms: u64) -> bool {
        self.blocked_until_ms(now_ms).is_some()
    }

    pub fn is_low_budget(&self, now_ms: u64) -> bool {
        let inner = self.inner.lock().unwrap();
        match (inner.remaining, inner.reset_at_ms) {
            (Some(rem), Some(reset)) => rem < LOW_BUDGET_THRESHOLD && now_ms < reset,
            (Some(rem), None) => rem < LOW_BUDGET_THRESHOLD,
            _ => false,
        }
    }

    pub fn check_blocked(&self, now_ms: u64) -> Result<()> {
        if let Some(blocked_until_ms) = self.blocked_until_ms(now_ms) {
            return Err(RateLimitError { blocked_until_ms }.into());
        }
        Ok(())
    }
}
