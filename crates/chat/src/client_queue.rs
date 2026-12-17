//! Pure-time deterministic client state machines for WebUI/mobile chat outbox
//! queueing and flaky-network reconnect coalescing.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Initial backoff delay (milliseconds) after the first transient chat send failure.
pub const CHAT_OUTBOX_INITIAL_BACKOFF_MS: u64 = 1_000;
/// Maximum backoff delay (milliseconds) for transient chat send retries.
pub const CHAT_OUTBOX_MAX_BACKOFF_MS: u64 = 15_000;
/// Maximum consecutive transient failures before pausing automatic retries on an item
/// (keeping it preserved in the outbox as retryable until reconnect or manual retry).
pub const CHAT_OUTBOX_MAX_TRANSIENT_ATTEMPTS: u32 = 8;
/// Default grace window (milliseconds) before surfacing a disconnect banner.
pub const DEFAULT_RECONNECT_BANNER_GRACE_MS: u64 = 1_500;
/// Default cooldown window (milliseconds) between automatic reconnect resyncs.
pub const DEFAULT_RECONNECT_RESYNC_COOLDOWN_MS: u64 = 2_000;

/// Single queued outbound chat message persisted across reloads and retried idempotently
/// using `client_request_key`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuedChatSend {
    pub client_request_key: String,
    pub thread_id: String,
    pub content: String,
    #[serde(default)]
    pub steer: bool,
    pub queued_at_ms: u64,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub next_retry_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl QueuedChatSend {
    /// Returns `true` when this item has reached the transient retry cap and is paused
    /// awaiting reconnection or an explicit manual retry (never silently deleted).
    pub fn is_paused_retryable(&self) -> bool {
        self.next_retry_at_ms == u64::MAX || self.attempts >= CHAT_OUTBOX_MAX_TRANSIENT_ATTEMPTS
    }
}

/// Deterministic FIFO outbound chat queue with per-thread ordering, exponential backoff,
/// offline pause support, and JSON persistence.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatOutboxQueue {
    #[serde(default)]
    items: Vec<QueuedChatSend>,
    #[serde(skip)]
    in_flight: BTreeSet<String>,
    #[serde(skip)]
    offline_paused: bool,
}

impl ChatOutboxQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pause or resume automatic retry dispatching while the client knows it is offline.
    /// While offline, queued items stay preserved in FIFO order without burning retry attempts.
    pub fn set_offline(&mut self, offline: bool) {
        self.offline_paused = offline;
    }

    /// Returns `true` while outbox retries are paused due to offline state.
    pub fn is_offline(&self) -> bool {
        self.offline_paused
    }

    /// Enqueue a chat send in FIFO order. Duplicate `client_request_key` entries are ignored.
    pub fn enqueue(&mut self, item: QueuedChatSend) -> bool {
        if self
            .items
            .iter()
            .any(|existing| existing.client_request_key == item.client_request_key)
        {
            return false;
        }
        self.items.push(item);
        true
    }

    /// Returns the earliest FIFO item whose thread has no earlier pending item ahead of it,
    /// is not currently in-flight, is not paused awaiting reconnect/manual retry, and whose
    /// `next_retry_at_ms <= now_ms`. Returns `None` while offline-paused.
    pub fn peek_ready(&self, now_ms: u64) -> Option<&QueuedChatSend> {
        if self.offline_paused {
            return None;
        }
        let mut blocked_threads = BTreeSet::new();
        for item in &self.items {
            if !blocked_threads.insert(item.thread_id.as_str()) {
                // Earlier item for this thread is still queued; preserve strict per-thread FIFO.
                continue;
            }
            if !self.in_flight.contains(&item.client_request_key)
                && !item.is_paused_retryable()
                && item.next_retry_at_ms <= now_ms
            {
                return Some(item);
            }
        }
        None
    }

    /// Returns the earliest `next_retry_at_ms` among non-in-flight, non-paused thread head items,
    /// suitable for scheduling the next deterministic retry timer. Returns `None` while offline.
    pub fn next_wakeup_ms(&self) -> Option<u64> {
        if self.offline_paused {
            return None;
        }
        let mut seen_threads = BTreeSet::new();
        let mut earliest: Option<u64> = None;
        for item in &self.items {
            if !seen_threads.insert(item.thread_id.as_str()) {
                continue;
            }
            if self.in_flight.contains(&item.client_request_key) || item.is_paused_retryable() {
                continue;
            }
            earliest = Some(match earliest {
                Some(cur) => cur.min(item.next_retry_at_ms),
                None => item.next_retry_at_ms,
            });
        }
        earliest
    }

    /// Marks `key` as currently in-flight if it exists in the queue.
    pub fn mark_in_flight(&mut self, key: &str) -> bool {
        if self.items.iter().any(|i| i.client_request_key == key) {
            self.in_flight.insert(key.to_owned());
            true
        } else {
            false
        }
    }

    /// Returns `true` if `key` is currently marked in-flight.
    pub fn is_in_flight(&self, key: &str) -> bool {
        self.in_flight.contains(key)
    }

    /// Clears the in-flight mark for `key` without modifying attempts or removing the item
    /// (used by cancellation RAII guards when an async send future is dropped mid-flight).
    pub fn clear_in_flight(&mut self, key: &str) {
        self.in_flight.remove(key);
    }

    /// Acknowledges a successfully sent item and removes it from the queue.
    pub fn ack_sent(&mut self, key: &str) -> Option<QueuedChatSend> {
        self.in_flight.remove(key);
        let pos = self
            .items
            .iter()
            .position(|i| i.client_request_key == key)?;
        Some(self.items.remove(pos))
    }

    /// Records a transient failure for `key`, clearing its in-flight mark, incrementing
    /// `attempts`, and scheduling exponential backoff (`1000ms * 2^(attempts - 1)`,
    /// capped at `15_000ms`).
    ///
    /// Never silently deletes the user's message: once `attempts >= CHAT_OUTBOX_MAX_TRANSIENT_ATTEMPTS`,
    /// the item stays preserved in the queue as paused/retryable (`next_retry_at_ms = u64::MAX`)
    /// until `on_reconnect(now_ms)` or `retry_paused(now_ms)` resumes it, returning `None`.
    /// While `offline_paused` is active, transient failures do not burn retry attempts.
    pub fn mark_transient_failure(
        &mut self,
        key: &str,
        now_ms: u64,
        err: impl Into<String>,
    ) -> Option<u64> {
        self.in_flight.remove(key);
        let err_str = err.into();
        let item = self
            .items
            .iter_mut()
            .find(|i| i.client_request_key == key)?;
        item.last_error = Some(err_str);
        if self.offline_paused {
            item.next_retry_at_ms = now_ms;
            return None;
        }
        item.attempts = item.attempts.saturating_add(1);
        if item.attempts >= CHAT_OUTBOX_MAX_TRANSIENT_ATTEMPTS {
            item.next_retry_at_ms = u64::MAX;
            return None;
        }
        let shift = item.attempts.saturating_sub(1).min(16);
        let backoff_ms = CHAT_OUTBOX_INITIAL_BACKOFF_MS
            .saturating_mul(1u64 << shift)
            .min(CHAT_OUTBOX_MAX_BACKOFF_MS);
        item.next_retry_at_ms = now_ms.saturating_add(backoff_ms);
        Some(item.next_retry_at_ms)
    }

    /// Removes a permanently failed item (e.g. HTTP 400/403/404 or domain validation error)
    /// so it does not poison subsequent FIFO sends.
    pub fn mark_permanent_failure(
        &mut self,
        key: &str,
        err: impl Into<String>,
    ) -> Option<QueuedChatSend> {
        self.in_flight.remove(key);
        let pos = self
            .items
            .iter()
            .position(|i| i.client_request_key == key)?;
        let mut item = self.items.remove(pos);
        item.last_error = Some(err.into());
        Some(item)
    }

    /// Resumes any paused/retryable items (resetting their attempt counter and scheduling
    /// them immediately at `now_ms`). Returns the number of resumed items.
    pub fn retry_paused(&mut self, now_ms: u64) -> usize {
        let mut resumed = 0;
        for item in &mut self.items {
            if !self.in_flight.contains(&item.client_request_key) && item.is_paused_retryable() {
                item.attempts = 0;
                item.next_retry_at_ms = now_ms;
                resumed += 1;
            }
        }
        resumed
    }

    /// Returns `true` if any queued item is currently paused/retryable.
    pub fn has_paused_retryable(&self) -> bool {
        self.items.iter().any(QueuedChatSend::is_paused_retryable)
    }

    /// Clears offline pause, resumes any paused/retryable items, and resets
    /// `next_retry_at_ms = now_ms` for all pending (non-in-flight) items so they
    /// flush immediately in FIFO order upon reconnect.
    pub fn on_reconnect(&mut self, now_ms: u64) {
        self.offline_paused = false;
        for item in &mut self.items {
            if !self.in_flight.contains(&item.client_request_key) {
                if item.is_paused_retryable() {
                    item.attempts = 0;
                }
                item.next_retry_at_ms = now_ms;
            }
        }
    }

    /// Returns all queued items belonging to `thread_id` in FIFO order.
    pub fn pending_for_thread(&self, thread_id: &str) -> Vec<&QueuedChatSend> {
        self.items
            .iter()
            .filter(|i| i.thread_id == thread_id)
            .collect()
    }

    /// Returns all queued items in FIFO order.
    pub fn items(&self) -> &[QueuedChatSend] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Serializes the queue to JSON for `localStorage` persistence.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Restores a queue from persisted JSON. All restored items start not in-flight.
    pub fn from_json(raw: &str) -> Result<Self, serde_json::Error> {
        let mut queue: Self = serde_json::from_str(raw)?;
        queue.in_flight.clear();
        Ok(queue)
    }
}

/// Pure-time policy that suppresses brief disconnect banner flashes and coalesces
/// reconnect resync storms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconnectCoalescer {
    pub banner_grace_ms: u64,
    pub resync_cooldown_ms: u64,
    connected: bool,
    disconnected_since_ms: Option<u64>,
    consecutive_failures: u32,
    last_resync_ms: Option<u64>,
}

impl Default for ReconnectCoalescer {
    fn default() -> Self {
        Self::new(
            DEFAULT_RECONNECT_BANNER_GRACE_MS,
            DEFAULT_RECONNECT_RESYNC_COOLDOWN_MS,
        )
    }
}

impl ReconnectCoalescer {
    pub fn new(banner_grace_ms: u64, resync_cooldown_ms: u64) -> Self {
        Self {
            banner_grace_ms,
            resync_cooldown_ms,
            connected: false,
            disconnected_since_ms: None,
            consecutive_failures: 0,
            last_resync_ms: None,
        }
    }

    /// Records a successful connection, clearing disconnect state and failure streaks.
    pub fn on_connected(&mut self, _now_ms: u64) {
        self.connected = true;
        self.disconnected_since_ms = None;
        self.consecutive_failures = 0;
    }

    /// Records a disconnect or connection error, tracking when the outage started
    /// and incrementing `consecutive_failures`.
    pub fn on_disconnect(&mut self, now_ms: u64) {
        self.connected = false;
        if self.disconnected_since_ms.is_none() {
            self.disconnected_since_ms = Some(now_ms);
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    /// Returns `true` only when disconnected AND either the disconnect grace period
    /// has elapsed (`now_ms >= disconnected_since_ms + banner_grace_ms`) or at least
    /// two consecutive disconnect/error events occurred.
    pub fn should_show_banner(&self, now_ms: u64) -> bool {
        if self.connected {
            return false;
        }
        if self.consecutive_failures >= 2 {
            return true;
        }
        self.disconnected_since_ms
            .is_some_and(|since| now_ms >= since.saturating_add(self.banner_grace_ms))
    }

    /// Returns `true` if reconnect should trigger a resync (either `seq_advanced` is
    /// true or `resync_cooldown_ms` has elapsed since `last_resync_ms`). Updates
    /// `last_resync_ms` when returning `true`.
    pub fn should_resync_on_reconnect(&mut self, now_ms: u64, seq_advanced: bool) -> bool {
        let cooldown_elapsed = match self.last_resync_ms {
            None => true,
            Some(last) => now_ms >= last.saturating_add(self.resync_cooldown_ms),
        };
        if seq_advanced || cooldown_elapsed {
            self.last_resync_ms = Some(now_ms);
            true
        } else {
            false
        }
    }

    /// Explicitly records that a resync occurred at `now_ms`.
    pub fn mark_resynced(&mut self, now_ms: u64) {
        self.last_resync_ms = Some(now_ms);
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn disconnected_since_ms(&self) -> Option<u64> {
        self.disconnected_since_ms
    }

    pub fn last_resync_ms(&self) -> Option<u64> {
        self.last_resync_ms
    }
}
