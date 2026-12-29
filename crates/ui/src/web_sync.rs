//! Portable WebUI sync engine (`WebSyncEngine`) shared between browser WASM (`backend_web`)
//! and native Deterministic Simulation Testing (`crates/sim`).
//!
//! Built directly on `canban-sync` (`Outbox`, `ReadCache`, `project`, `merge`, `replay`) so
//! WebUI offline mutations, optimistic snapshot projection, conflict handling, read caching,
//! and WebSocket `chat.delta` delivery use the exact same invariants as Desktop and Native Mobile.

use crate::backend::BackendEvent;
use anyhow::{Context, Result, anyhow};
use canban_sync::{
    Mutation, MutationKind, MutationState, Outbox, QueueDecision, ReadCache, UpdateBase,
    replay::{
        DrainReport, FinishOutcome, MAX_REVISION_REBUILDS_PER_DRAIN, StepAction, StepDelivery,
        finish_step, is_drop_target_changed_error, is_transient_busy_error,
        needs_snapshot_refresh_on_error, prepare_next_step,
    },
};
use canban_types::{
    AppEvent, ChatDeltaPatch, ChatMessage, ChatThread, HostConnectionState, HostSummary,
    ReconnectCoalescer, Snapshot, SyncAction, SyncItemState, SyncItemView,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Default read-cache byte budget for browser `localStorage` persistence (2 MiB, leaving generous
/// headroom under the ~5 MiB browser origin quota for the persisted outbox).
pub const DEFAULT_WEB_READ_CACHE_BUDGET_BYTES: u64 = 2 * 1024 * 1024;
/// Initial exponential retry delay for transient outbox replay errors.
pub const INITIAL_RETRY_BACKOFF_MS: u64 = 1_000;
/// Maximum exponential retry delay for transient outbox replay errors.
pub const MAX_RETRY_BACKOFF_MS: u64 = 30_000;
/// Maximum number of concurrent in-flight outbox replay RPCs across distinct entity `block_key`s.
pub const MAX_CONCURRENT_OUTBOX_IN_FLIGHT: usize = 4;
/// Storage key for the persisted compact server snapshot used for instant offline cold boot.
pub const WEB_SNAPSHOT_STORAGE_KEY: &str = "canban_web_snapshot_v1";
/// Storage key for persisted session-scoped chat & card drafts.
pub const WEB_DRAFTS_STORAGE_KEY: &str = "canban_web_drafts_v1";
/// Storage key for persisted session-scoped ACP runtimes metadata.
pub const WEB_ACP_RUNTIMES_STORAGE_KEY: &str = "canban_web_acp_runtimes_v1";
/// Maximum number of chat thread drafts persisted per session.
pub const MAX_PERSISTED_CHAT_DRAFTS: usize = 64;
/// Maximum number of card/new-card drafts persisted per session.
pub const MAX_PERSISTED_CARD_DRAFTS: usize = 64;
/// Maximum total serialized byte size for persisted web drafts (512 KiB).
pub const MAX_PERSISTED_DRAFTS_BYTES: usize = 512 * 1024;
/// EWMA RTT threshold (`ms`) above which WAN health is considered degraded.
pub const DEGRADED_EWMA_RTT_MS: u64 = 2_500;
/// Single in-flight RPC elapsed duration (`ms`) above which WAN health immediately reports degraded.
pub const DEGRADED_IN_FLIGHT_MS: u64 = 3_000;
/// Idle silence window (`ms`) on a connected foreground WebSocket before issuing a ping probe.
pub const WS_SILENCE_PROBE_MS: u64 = 35_000;
/// Minimum adaptive WebSocket ping probe timeout (`ms`).
pub const MIN_ADAPTIVE_PING_TIMEOUT_MS: u64 = 4_000;
/// Maximum adaptive WebSocket ping probe timeout (`ms`).
pub const MAX_ADAPTIVE_PING_TIMEOUT_MS: u64 = 15_000;
/// Base HTTP RPC timeout (`ms`) for standard interactive RPCs.
pub const MIN_ADAPTIVE_HTTP_TIMEOUT_MS: u64 = 15_000;
/// Base HTTP RPC timeout (`ms`) for heavy read / history / remote-aggregation RPCs.
pub const HEAVY_READ_BASE_HTTP_TIMEOUT_MS: u64 = 30_000;
/// Upper bound (`ms`) for adaptive HTTP RPC timeouts on slow WAN links.
pub const MAX_ADAPTIVE_HTTP_TIMEOUT_MS: u64 = 60_000;
/// Initial message page limit for WebUI / Mobile chat thread open (fast tail-first paint).
pub const WEB_CHAT_INITIAL_PAGE_LIMIT: u64 = 30;
/// Message page limit when loading earlier history (`before_sequence`).
pub const WEB_CHAT_OLDER_PAGE_LIMIT: u64 = 30;
/// Initial byte budget (`256 KiB`) for WebUI / Mobile `chat.messages.list` pages.
pub const WEB_CHAT_INITIAL_MAX_BYTES: u64 = 256 * 1024;
/// Minimum message limit floor when shrinking a timed-out `chat.messages.list` request.
pub const WEB_CHAT_MIN_ADAPTIVE_LIMIT: u64 = 5;
/// Minimum byte budget floor (`32 KiB`) when shrinking a timed-out `chat.messages.list` request.
pub const WEB_CHAT_MIN_ADAPTIVE_MAX_BYTES: u64 = 32 * 1024;

/// Returns `true` for read-heavy RPCs that may traverse remote hosts or transfer multi-item
/// history/diff payloads and therefore warrant a larger base HTTP timeout budget.
pub fn is_heavy_read_rpc(method: &str) -> bool {
    matches!(
        method,
        "chat.messages.list"
            | "timeline.list"
            | "app.state"
            | "git.compare"
            | "git.log"
            | "git.commit_detail"
            | "git.file_lines"
            | "review.preview"
            | "agent.run.transcript"
            | "swarm.board.list"
            | "project.export"
    )
}

/// Computes the next smaller `(limit, max_bytes)` page budget after a `chat.messages.list`
/// timeout, returning `None` once both dimensions have reached their adaptive floors.
pub fn next_shrunk_chat_page_budget(limit: u64, max_bytes: u64) -> Option<(u64, u64)> {
    let next_limit = (limit / 2).max(WEB_CHAT_MIN_ADAPTIVE_LIMIT);
    let next_bytes = (max_bytes / 2).max(WEB_CHAT_MIN_ADAPTIVE_MAX_BYTES);
    if next_limit == limit && next_bytes == max_bytes {
        None
    } else {
        Some((next_limit, next_bytes))
    }
}

/// Returns `true` when an RPC error message indicates a network/request timeout.
pub fn is_timeout_error_text(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("timed out") || lower.contains("timeout")
}

const PERSISTED_STORAGE_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedWebOutbox {
    version: u32,
    #[serde(default)]
    session_id: Option<String>,
    outbox: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedWebReadCache {
    version: u32,
    #[serde(default)]
    session_id: Option<String>,
    cache: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedWebSnapshot {
    version: u32,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cached_at_ms: Option<u64>,
    snapshot: Snapshot,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedWebDraftsPayload {
    pub version: u32,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub chat_drafts: BTreeMap<String, String>,
    #[serde(default)]
    pub card_drafts: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedWebAcpRuntimesPayload {
    pub version: u32,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub primary: Option<Value>,
    #[serde(default)]
    pub owner_host: Option<String>,
    #[serde(default)]
    pub by_host: BTreeMap<String, Value>,
}

/// Deterministic quota-pressure eviction step returned by [`WebSyncEngine::evict_for_quota`].
/// Eviction priority is strictly: oldest read-cache entries -> clear read-cache -> drop
/// persisted snapshot -> exhausted (the mutation outbox is NEVER dropped).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaEvictionStep {
    EvictedReadCacheEntries { evicted: usize, remaining: usize },
    ClearedReadCache,
    DroppedPersistedSnapshot,
    Exhausted,
}

/// Portable, deterministic WebUI network health tracker shared between browser WASM
/// (`backend_web`) and native DST (`crates/sim`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebNetworkHealth {
    pub ewma_rtt_ms: Option<u64>,
    in_flight: BTreeMap<u64, u64>,
    pub last_ws_frame_ms: Option<u64>,
    pub snapshot_cached_at_ms: Option<u64>,
    pub last_synced_at_ms: Option<u64>,
    pub consecutive_http_timeouts: u32,
}

impl WebNetworkHealth {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.ewma_rtt_ms = None;
        self.in_flight.clear();
        self.last_ws_frame_ms = None;
        self.snapshot_cached_at_ms = None;
        self.last_synced_at_ms = None;
        self.consecutive_http_timeouts = 0;
    }

    /// Records the start timestamp of an in-flight HTTP RPC (`id`).
    pub fn record_rpc_start(&mut self, id: u64, now_ms: u64) {
        self.in_flight.insert(id, now_ms);
    }

    /// Records a completed HTTP RPC (`id`), updating EWMA RTT and resetting consecutive timeouts.
    pub fn record_rpc_ok(&mut self, id: u64, now_ms: u64) {
        if let Some(started_at) = self.in_flight.remove(&id) {
            let sample = now_ms.saturating_sub(started_at);
            self.ewma_rtt_ms = Some(match self.ewma_rtt_ms {
                Some(prev) => prev.saturating_mul(3).saturating_add(sample) / 4,
                None => sample,
            });
        }
        self.consecutive_http_timeouts = 0;
    }

    /// Records a transport/timeout error for HTTP RPC (`id`).
    pub fn record_rpc_transport_error(&mut self, id: u64, now_ms: u64) {
        if let Some(started_at) = self.in_flight.remove(&id) {
            let elapsed = now_ms.saturating_sub(started_at);
            if elapsed >= DEGRADED_IN_FLIGHT_MS {
                self.ewma_rtt_ms = Some(match self.ewma_rtt_ms {
                    Some(prev) => prev.max(elapsed),
                    None => elapsed,
                });
            }
        }
        self.consecutive_http_timeouts = self.consecutive_http_timeouts.saturating_add(1);
    }

    /// Cancels tracking of an aborted/dropped RPC (`id`) without altering RTT or timeout counters.
    pub fn record_rpc_cancel(&mut self, id: u64) {
        self.in_flight.remove(&id);
    }

    /// Records receipt of any valid WebSocket frame (or WS open) at `now_ms`.
    pub fn record_ws_frame(&mut self, now_ms: u64) {
        self.last_ws_frame_ms = Some(now_ms);
    }

    /// Records a successful authoritative snapshot sync at `now_ms`.
    pub fn record_snapshot_synced(&mut self, now_ms: u64) {
        self.snapshot_cached_at_ms = Some(now_ms);
        self.last_synced_at_ms = Some(now_ms);
    }

    /// Number of currently tracked in-flight HTTP RPCs.
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Elapsed duration (`ms`) of the oldest currently in-flight HTTP RPC, or `0` if none.
    pub fn slowest_in_flight_ms(&self, now_ms: u64) -> u64 {
        self.in_flight
            .values()
            .map(|&start| now_ms.saturating_sub(start))
            .max()
            .unwrap_or(0)
    }

    /// Effective RTT (`ms`) exposed to UI connection telemetry.
    /// Immediately reflects `slowest_in_flight_ms` once any in-flight RPC reaches `>= 3_000ms`
    /// so slow/blackholed WANs surface degraded status before the full HTTP timeout elapses.
    pub fn effective_rtt_ms(&self, now_ms: u64) -> u64 {
        let ewma = self.ewma_rtt_ms.unwrap_or(0);
        let slowest = self.slowest_in_flight_ms(now_ms);
        if slowest >= DEGRADED_IN_FLIGHT_MS {
            ewma.max(slowest)
        } else {
            ewma
        }
    }

    /// Adaptive WebSocket ping probe timeout (`clamp(3 * ewma, 4_000, 15_000)`).
    pub fn adaptive_ping_timeout_ms(&self) -> u64 {
        self.ewma_rtt_ms
            .unwrap_or(0)
            .saturating_mul(3)
            .clamp(MIN_ADAPTIVE_PING_TIMEOUT_MS, MAX_ADAPTIVE_PING_TIMEOUT_MS)
    }

    /// Adaptive HTTP RPC timeout (`ms`) scaled by RPC class (`is_heavy_read_rpc`),
    /// observed EWMA RTT (`4 * ewma`), and recent consecutive timeouts, bounded to
    /// `[base, MAX_ADAPTIVE_HTTP_TIMEOUT_MS]`.
    pub fn adaptive_http_timeout_ms(&self, method: &str) -> u64 {
        if method == "app.ping" {
            return 10_000;
        }
        let base = if is_heavy_read_rpc(method) {
            HEAVY_READ_BASE_HTTP_TIMEOUT_MS
        } else {
            MIN_ADAPTIVE_HTTP_TIMEOUT_MS
        };
        let rtt_boost = self.ewma_rtt_ms.unwrap_or(0).saturating_mul(4);
        let timeout_boost = u64::from(self.consecutive_http_timeouts.min(3)).saturating_mul(10_000);
        base.saturating_add(rtt_boost)
            .saturating_add(timeout_boost)
            .clamp(base, MAX_ADAPTIVE_HTTP_TIMEOUT_MS)
    }

    /// Returns `true` when at least `35_000ms` have elapsed since the last WebSocket frame.
    pub fn needs_ws_silence_probe(&self, now_ms: u64) -> bool {
        self.last_ws_frame_ms
            .is_some_and(|last| now_ms.saturating_sub(last) >= WS_SILENCE_PROBE_MS)
    }

    /// Returns `true` when WAN latency or timeouts indicate degraded connectivity.
    pub fn is_degraded(&self, now_ms: u64) -> bool {
        self.ewma_rtt_ms.is_some_and(|e| e >= DEGRADED_EWMA_RTT_MS)
            || self.slowest_in_flight_ms(now_ms) >= DEGRADED_IN_FLIGHT_MS
            || self.consecutive_http_timeouts > 0
    }
}

/// Next prepared outbox mutation ready for async HTTP RPC replay.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingReplay {
    pub mutation_id: String,
    pub host_id: String,
    pub kind: MutationKind,
    pub method: &'static str,
    pub params: Value,
    pub was_retry_same_params: bool,
}

/// Outcome of recording a replay response or error into [`WebSyncEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayOutcome {
    Applied {
        method: &'static str,
        emitted_chat_delta: bool,
    },
    RetryImmediate,
    RetryBackoff {
        retry_at_ms: u64,
    },
    Conflict {
        fields: Vec<String>,
    },
    PermanentFailed {
        message: String,
    },
    StoppedConnection,
    NotFound,
}

/// Builds the ordered [`BackendEvent`]s to broadcast after an outbox replay step finishes
/// (`record_replay_ok` or `record_replay_err_with_snapshot`).
///
/// Shared between browser WASM (`backend_web::flush_outbox`) and native DST (`crates/sim`)
/// so `optimistic_online` replay-success metadata sync (`ChatOutboxApplied`) and terminal
/// server-error rollback (`ChatOutboxFailed`) run through the exact same production mapping.
pub fn build_outbox_replay_events(
    outcome: &ReplayOutcome,
    method: &str,
    step_params: &Value,
    reply_or_err: std::result::Result<&Value, &str>,
    default_host_id: &str,
) -> Vec<BackendEvent> {
    let resolved_host_id = step_params
        .get("host_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .unwrap_or(default_host_id)
        .to_owned();

    let extract_thread_id = |reply: Option<&Value>| -> Option<String> {
        reply
            .and_then(|r| r.get("message"))
            .and_then(|m| m.get("thread_id"))
            .and_then(Value::as_str)
            .or_else(|| step_params.get("thread_id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };

    let extract_request_key = |reply: Option<&Value>| -> Option<String> {
        reply
            .and_then(|r| r.get("message"))
            .and_then(|m| m.get("client_request_key"))
            .and_then(Value::as_str)
            .or_else(|| {
                step_params
                    .get("client_request_key")
                    .or_else(|| step_params.get("request_key"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };

    let mut events = Vec::new();
    match outcome {
        ReplayOutcome::Applied {
            method: applied_method,
            emitted_chat_delta,
        } => {
            if let Ok(reply) = reply_or_err {
                if *emitted_chat_delta
                    && let Some(msg_val) = reply.get("message")
                    && let Some(tid) = extract_thread_id(Some(reply))
                {
                    events.push(BackendEvent::ChatDelta {
                        host_id: resolved_host_id.clone(),
                        thread_id: tid,
                        patch: None,
                        message: Some(msg_val.clone()),
                    });
                }
                if matches!(*applied_method, "chat.send" | "chat.steer")
                    && let Some(tid) = extract_thread_id(Some(reply))
                    && let Some(request_key) = extract_request_key(Some(reply))
                {
                    let assistant_message_id = reply
                        .get("assistant_message_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let native_steer =
                        reply.get("native_steer").and_then(Value::as_bool) == Some(true);
                    let user_message_sequence = reply
                        .get("message")
                        .and_then(|m| m.get("sequence"))
                        .and_then(Value::as_u64)
                        .filter(|&seq| seq != u64::MAX);
                    events.push(BackendEvent::ChatOutboxApplied {
                        host_id: resolved_host_id,
                        thread_id: tid,
                        request_key,
                        assistant_message_id,
                        native_steer,
                        user_message_sequence,
                    });
                }
            }
            if applied_method.starts_with("chat.") {
                events.push(BackendEvent::local(AppEvent::Changed {
                    topic: "chat",
                    card_id: None,
                }));
            }
        }
        ReplayOutcome::PermanentFailed { message } => {
            if matches!(method, "chat.send" | "chat.steer")
                && let Some(tid) = extract_thread_id(None)
                && let Some(request_key) = extract_request_key(None)
            {
                let err_text = if !message.trim().is_empty() {
                    message.trim().to_owned()
                } else {
                    reply_or_err
                        .err()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Failed to send message")
                        .to_owned()
                };
                events.push(BackendEvent::ChatOutboxFailed {
                    host_id: resolved_host_id,
                    thread_id: tid,
                    request_key,
                    error: err_text,
                });
            }
        }
        ReplayOutcome::Conflict { fields } => {
            if matches!(method, "chat.send" | "chat.steer")
                && let Some(tid) = extract_thread_id(None)
                && let Some(request_key) = extract_request_key(None)
            {
                let err_text = reply_or_err
                    .err()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if fields.is_empty() {
                            "Sync conflict".to_owned()
                        } else {
                            format!("Sync conflict ({})", fields.join(", "))
                        }
                    });
                events.push(BackendEvent::ChatOutboxFailed {
                    host_id: resolved_host_id,
                    thread_id: tid,
                    request_key,
                    error: err_text,
                });
            }
        }
        ReplayOutcome::RetryImmediate
        | ReplayOutcome::RetryBackoff { .. }
        | ReplayOutcome::StoppedConnection
        | ReplayOutcome::NotFound => {}
    }
    events
}

/// Planned resync action returned by [`WebSyncEngine::on_ws_open_plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsReconnectPlan {
    /// Initial connect (not a reconnect): no reconnect resync needed.
    NoResync,
    /// Cooldown elapsed: trigger an immediate resync now.
    ImmediateResync,
    /// Reconnect fell inside the cooldown window: schedule a deferred resync after `delay_ms`
    /// unless an earlier resync or post-reconnect sequence gap triggers first.
    DeferredResync(u64),
}

/// Pure, deterministic WebUI sync engine backed by `canban-sync`.
///
/// All time-dependent operations accept an explicit `now_ms: u64` timestamp so both
/// browser WASM and native DST scenarios can drive the exact same state machine.
#[derive(Debug)]
pub struct WebSyncEngine {
    pub outbox: Outbox,
    pub reads: ReadCache,
    pub coalescer: ReconnectCoalescer,
    pub session_id: Option<String>,
    pub host_id: String,
    pub host_name: String,
    pub last_ws_seq: Option<u64>,
    pub last_delta_seq: Option<u64>,
    pub seq_at_disconnect: Option<u64>,
    pub awaiting_post_reconnect_frame: bool,
    pub last_server_snapshot: Option<Snapshot>,
    pub snapshot_cached_at_ms: Option<u64>,
    pub chat_drafts: BTreeMap<String, String>,
    pub card_drafts: BTreeMap<String, Value>,
    pub acp_runtimes_primary: Option<Value>,
    pub acp_runtimes_owner_host: Option<String>,
    pub acp_runtimes_by_host: BTreeMap<String, Value>,
    pub health: WebNetworkHealth,
    snapshot_persist_enabled: bool,
    expect_possible_seq_reset: bool,
    cache_budget_bytes: u64,
    next_mutation_seq: u64,
    retry_after_ms: BTreeMap<String, u64>,
    in_flight_meta: BTreeMap<String, (MutationKind, bool)>,
    rebuild_counts: BTreeMap<String, u32>,
}

impl Default for WebSyncEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSyncEngine {
    pub fn new() -> Self {
        Self::with_cache_budget(DEFAULT_WEB_READ_CACHE_BUDGET_BYTES)
    }

    pub fn with_cache_budget(budget_bytes: u64) -> Self {
        Self {
            outbox: Outbox::new_in_memory(),
            reads: ReadCache::new_in_memory(budget_bytes),
            coalescer: ReconnectCoalescer::default(),
            session_id: None,
            host_id: "local".to_owned(),
            host_name: "Canban".to_owned(),
            last_ws_seq: None,
            last_delta_seq: None,
            seq_at_disconnect: None,
            awaiting_post_reconnect_frame: false,
            last_server_snapshot: None,
            snapshot_cached_at_ms: None,
            chat_drafts: BTreeMap::new(),
            card_drafts: BTreeMap::new(),
            acp_runtimes_primary: None,
            acp_runtimes_owner_host: None,
            acp_runtimes_by_host: BTreeMap::new(),
            health: WebNetworkHealth::new(),
            snapshot_persist_enabled: true,
            expect_possible_seq_reset: false,
            cache_budget_bytes: budget_bytes,
            next_mutation_seq: 0,
            retry_after_ms: BTreeMap::new(),
            in_flight_meta: BTreeMap::new(),
            rebuild_counts: BTreeMap::new(),
        }
    }

    /// Clears outbox, read cache, snapshot, and WS cursors when logging out or switching sessions.
    pub fn reset_for_session(&mut self, session_id: Option<String>) {
        let _ = self.outbox.clear();
        self.reads.clear();
        self.coalescer = ReconnectCoalescer::default();
        self.session_id = session_id;
        self.last_ws_seq = None;
        self.last_delta_seq = None;
        self.seq_at_disconnect = None;
        self.awaiting_post_reconnect_frame = false;
        self.last_server_snapshot = None;
        self.snapshot_cached_at_ms = None;
        self.chat_drafts.clear();
        self.card_drafts.clear();
        self.acp_runtimes_primary = None;
        self.acp_runtimes_owner_host = None;
        self.acp_runtimes_by_host.clear();
        self.health.reset();
        self.snapshot_persist_enabled = true;
        self.expect_possible_seq_reset = false;
        self.retry_after_ms.clear();
        self.in_flight_meta.clear();
        self.rebuild_counts.clear();
    }

    /// Storage key used for persisting the compact server snapshot.
    pub fn snapshot_storage_key(&self) -> &'static str {
        WEB_SNAPSHOT_STORAGE_KEY
    }

    /// Storage key used for persisting session-scoped drafts.
    pub fn drafts_storage_key(&self) -> &'static str {
        WEB_DRAFTS_STORAGE_KEY
    }

    /// Storage key used for persisting session-scoped ACP runtimes metadata.
    pub fn acp_runtimes_storage_key(&self) -> &'static str {
        WEB_ACP_RUNTIMES_STORAGE_KEY
    }

    /// Replaces the cached drafts with bounded, non-empty session drafts, returning `true` when changed.
    pub fn set_drafts(
        &mut self,
        mut chat_drafts: BTreeMap<String, String>,
        mut card_drafts: BTreeMap<String, Value>,
    ) -> bool {
        let _ = cap_persisted_drafts(
            &mut chat_drafts,
            &mut card_drafts,
            self.session_id.as_deref(),
        );
        if self.chat_drafts == chat_drafts && self.card_drafts == card_drafts {
            return false;
        }
        self.chat_drafts = chat_drafts;
        self.card_drafts = card_drafts;
        true
    }

    /// Replaces the cached ACP runtimes payload, returning `true` when changed.
    pub fn set_acp_runtimes(
        &mut self,
        primary: Option<Value>,
        owner_host: Option<String>,
        mut by_host: BTreeMap<String, Value>,
    ) -> bool {
        let primary = primary.filter(|v| !v.is_null());
        let owner_host = owner_host
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        by_host.retain(|k, v| !k.trim().is_empty() && !v.is_null());
        if self.acp_runtimes_primary == primary
            && self.acp_runtimes_owner_host == owner_host
            && self.acp_runtimes_by_host == by_host
        {
            return false;
        }
        self.acp_runtimes_primary = primary;
        self.acp_runtimes_owner_host = owner_host;
        self.acp_runtimes_by_host = by_host;
        true
    }

    /// Stores the latest authoritative server snapshot (before local outbox projection).
    pub fn update_server_snapshot(&mut self, snapshot: Snapshot) {
        self.last_server_snapshot = Some(snapshot);
        self.snapshot_persist_enabled = true;
    }

    /// Stores the latest authoritative server snapshot along with its sync timestamp (`now_ms`).
    pub fn update_server_snapshot_at(&mut self, snapshot: Snapshot, now_ms: u64) {
        self.last_server_snapshot = Some(snapshot);
        self.snapshot_cached_at_ms = Some(now_ms);
        self.snapshot_persist_enabled = true;
        self.health.record_snapshot_synced(now_ms);
    }

    /// Hydrates `last_server_snapshot` while preserving `snapshot_cached_at_ms` and projecting
    /// any pending outbox mutations cleanly on top (e.g. during cold offline boot).
    pub fn hydrate_from_snapshot(
        &mut self,
        snapshot: Snapshot,
        cached_at_ms: Option<u64>,
    ) -> Snapshot {
        if let Some(ts) = cached_at_ms {
            self.snapshot_cached_at_ms = Some(ts);
        }
        self.health.snapshot_cached_at_ms = self.snapshot_cached_at_ms;
        self.last_server_snapshot = Some(snapshot.clone());
        self.snapshot_persist_enabled = true;
        self.project_snapshot(&snapshot)
    }

    /// Returns the current server snapshot with local outbox mutations projected on top.
    pub fn projected_snapshot(&self) -> Option<Snapshot> {
        self.last_server_snapshot
            .as_ref()
            .map(|snap| self.project_snapshot(snap))
    }

    /// Extracts the monotonic WebSocket sequence number (`id` or `seq`) from a gateway frame.
    pub fn extract_ws_frame_seq(payload: &Value) -> Option<u64> {
        payload
            .get("id")
            .or_else(|| payload.get("seq"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
    }

    /// Records a WebSocket disconnect, latching `seq_at_disconnect` once per outage.
    pub fn on_ws_disconnect(&mut self, now_ms: u64) {
        if self.seq_at_disconnect.is_none() {
            self.seq_at_disconnect = self.last_ws_seq;
        }
        self.awaiting_post_reconnect_frame = false;
        self.coalescer.on_disconnect(now_ms);
    }

    /// Handles a WebSocket `"open"` transition and returns a [`WsReconnectPlan`]:
    /// - [`WsReconnectPlan::NoResync`] on initial connect,
    /// - [`WsReconnectPlan::ImmediateResync`] when cooldown has elapsed,
    /// - [`WsReconnectPlan::DeferredResync`] with the remaining cooldown duration so quiet servers
    ///   (or reconnects with `seq_at_disconnect == None`) never stay indefinitely stale.
    pub fn on_ws_open_plan(&mut self, is_reconnect: bool, now_ms: u64) -> WsReconnectPlan {
        self.coalescer.on_connected(now_ms);
        if !is_reconnect {
            self.seq_at_disconnect = None;
            self.awaiting_post_reconnect_frame = false;
            self.expect_possible_seq_reset = false;
            return WsReconnectPlan::NoResync;
        }
        self.expect_possible_seq_reset = true;
        if self.coalescer.should_resync_on_reconnect(now_ms, false) {
            self.seq_at_disconnect = None;
            self.awaiting_post_reconnect_frame = false;
            WsReconnectPlan::ImmediateResync
        } else {
            // Keep armed even when `seq_at_disconnect == None` so the first frame or deferred
            // timer still reconciles any missed updates while disconnected.
            self.awaiting_post_reconnect_frame = true;
            let delay_ms = self
                .coalescer
                .last_resync_ms()
                .map(|last| {
                    last.saturating_add(self.coalescer.resync_cooldown_ms)
                        .saturating_sub(now_ms)
                })
                .unwrap_or(self.coalescer.resync_cooldown_ms)
                .max(1);
            WsReconnectPlan::DeferredResync(delay_ms)
        }
    }

    /// Handles a WebSocket `"open"` transition. Returns `true` when an immediate resync is
    /// required (cooldown elapsed). When suppressed by cooldown, keeps `awaiting_post_reconnect_frame`
    /// armed so the first post-reconnect frame (or deferred timer via [`Self::on_ws_open_plan`])
    /// detects any missed updates.
    pub fn on_ws_open(&mut self, is_reconnect: bool, now_ms: u64) -> bool {
        matches!(
            self.on_ws_open_plan(is_reconnect, now_ms),
            WsReconnectPlan::ImmediateResync
        )
    }

    /// Evaluates the first post-reconnect WebSocket frame sequence against `seq_at_disconnect`.
    /// Returns `true` when events were missed (or the server sequence reset, or no pre-disconnect
    /// sequence was observed) and a resync should be triggered immediately.
    pub fn check_post_reconnect_frame_gap(&mut self, frame_seq: Option<u64>, now_ms: u64) -> bool {
        if !self.awaiting_post_reconnect_frame {
            return false;
        }
        let Some(cur) = frame_seq else {
            return false;
        };
        self.awaiting_post_reconnect_frame = false;
        let before = self.seq_at_disconnect.take();
        if before.is_some_and(|b| cur < b) {
            // Server restarted and reset `push_seq` to 0: clear the old watermark so post-restart
            // `chat.delta` frames are never dropped by `seq_val <= prev`.
            self.last_delta_seq = None;
            self.last_ws_seq = Some(cur);
            self.expect_possible_seq_reset = false;
        }
        let seq_gap =
            before.is_none() || before.is_some_and(|b| cur > b.saturating_add(1) || cur < b);
        if seq_gap {
            self.coalescer.should_resync_on_reconnect(now_ms, true)
        } else {
            false
        }
    }

    /// Marks that an authoritative `app.state` resync completed, disarming any pending gap check
    /// and resetting `last_delta_seq` so post-restart `chat.delta` streams are never suppressed.
    pub fn mark_resynced(&mut self, now_ms: u64) {
        self.coalescer.mark_resynced(now_ms);
        self.seq_at_disconnect = None;
        self.awaiting_post_reconnect_frame = false;
        self.last_delta_seq = None;
    }

    /// Maps raw WebSocket gateway topic strings to static [`AppEvent::Changed`] topics.
    pub fn static_topic(raw: &str) -> &'static str {
        match raw {
            "chat" | "chat.delta" | "chat.message" | "bot_commands" | "bot" | "bots" => "chat",
            "acp_runtimes" => "acp_runtimes",
            "orchestration" | "orchestration.delta" => "orchestration",
            "application" => "application",
            "github" => "github",
            "terminals" => "terminals",
            "reclaim" => "reclaim",
            "resync" => "resync",
            "global_env_sync" => "global_env_sync",
            "configuration" => "configuration",
            "host" => "host",
            "card" | "cards" => "card",
            "project" | "projects" => "project",
            "schedule" | "schedules" => "schedule",
            "reminder" | "reminders" => "reminder",
            "action" | "actions" => "action",
            "workflow" | "workflows" => "workflow",
            "review" | "diff" => "review",
            _ => "state",
        }
    }

    /// Parses a gateway WebSocket event frame (`canban:ws:event`) into a unified [`BackendEvent`].
    ///
    /// Deduplicates `seq` / `last_delta_seq` and updates `self.reads` immediately on `chat.delta`.
    pub fn parse_ws_event_frame(&mut self, payload: &Value, now_ms: u64) -> Option<BackendEvent> {
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "event" {
            return None;
        }
        let seq = payload.get("id").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        });
        if let Some(seq_val) = seq {
            if self.expect_possible_seq_reset {
                self.expect_possible_seq_reset = false;
                if self.last_ws_seq.is_some_and(|prev| seq_val < prev)
                    || self.last_delta_seq.is_some_and(|prev| seq_val < prev)
                {
                    self.last_delta_seq = None;
                    self.last_ws_seq = Some(seq_val);
                } else {
                    self.last_ws_seq =
                        Some(self.last_ws_seq.map_or(seq_val, |prev| prev.max(seq_val)));
                }
            } else {
                self.last_ws_seq = Some(self.last_ws_seq.map_or(seq_val, |prev| prev.max(seq_val)));
            }
        }
        let topic_raw = payload
            .get("topic")
            .and_then(Value::as_str)
            .unwrap_or("state");
        let inner = payload.get("payload").cloned().unwrap_or(Value::Null);
        let host_id = inner
            .get("host_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.host_id)
            .to_owned();

        if topic_raw == "chat.delta" {
            if let Some(seq_val) = seq {
                if self.last_delta_seq.is_some_and(|prev| seq_val <= prev) {
                    return None;
                }
                self.last_delta_seq = Some(seq_val);
            }
            let thread_id = inner
                .get("thread_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let patch = inner.get("patch").filter(|v| !v.is_null()).cloned();
            let message = inner.get("message").filter(|v| !v.is_null()).cloned();
            let patch_valid = patch
                .as_ref()
                .is_some_and(|v| serde_json::from_value::<ChatDeltaPatch>(v.clone()).is_ok());
            let message_valid = message
                .as_ref()
                .is_some_and(|v| serde_json::from_value::<ChatMessage>(v.clone()).is_ok());
            if let Some(tid) = thread_id
                && (patch_valid || message_valid)
            {
                let _ = self.reads.apply_chat_delta_if_cached(
                    tid,
                    patch.as_ref(),
                    message.as_ref(),
                    now_ms,
                );
                return Some(BackendEvent::ChatDelta {
                    host_id,
                    thread_id: tid.to_owned(),
                    patch,
                    message,
                });
            }
            // Fall through on unparseable `chat.delta` so `"chat"` triggers a safe reload.
        }

        let event = match topic_raw {
            "utilities.changed" => BackendEvent::UtilitiesChanged {
                host_id,
                state: inner,
            },
            "usage.changed" => BackendEvent::UsageChanged {
                host_id,
                state: inner,
            },
            "update.changed" => BackendEvent::UpdateChanged {
                host_id,
                state: inner,
            },
            "herdr.install" => BackendEvent::HerdrInstall {
                host_id,
                state: inner,
            },
            "orchestration.delta" => BackendEvent::OrchestrationDelta {
                host_id,
                seq: seq.unwrap_or(0),
                thread_id: inner
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                swarm_id: inner
                    .get("swarm_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                run_id: inner
                    .get("run_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                board_head_seq: inner.get("board_head_seq").and_then(Value::as_u64),
            },
            _ => {
                let card_id = inner
                    .get("card_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                BackendEvent::Host {
                    host_id,
                    event: AppEvent::Changed {
                        topic: Self::static_topic(topic_raw),
                        card_id,
                    },
                }
            }
        };
        Some(event)
    }

    fn next_deterministic_id(&mut self, prefix: &str, now_ms: u64) -> String {
        self.next_mutation_seq = self.next_mutation_seq.wrapping_add(1);
        format!("{prefix}-{now_ms}-{}", self.next_mutation_seq)
    }

    /// Attaches stable idempotency keys (`request_key`, `client_request_key`,
    /// `resolution_request_key`) and client-generated IDs (`id` / `thread_id` for offline-capable
    /// creates) before sending an online queueable mutation so a mid-flight transport failure can
    /// enqueue and replay idempotently.
    pub fn prepare_online_mutation_params(
        &mut self,
        method: &str,
        params: Value,
        now_ms: u64,
    ) -> Value {
        self.next_mutation_seq = self.next_mutation_seq.wrapping_add(1);
        canban_sync::prepare_online_mutation_params(method, params, now_ms, self.next_mutation_seq)
    }

    /// Returns `true` when the outbox already contains a pending or blocked mutation for the
    /// same entity (`block_key`), meaning a new queueable mutation on that entity must enqueue
    /// into the outbox to preserve strict per-entity FIFO ordering.
    pub fn has_pending_ops_for_entity(&self, method: &str, params: &Value) -> bool {
        canban_sync::has_pending_ops_for_entity(&self.outbox, method, params)
    }

    /// Enqueues a queueable mutation when offline and returns a synthetic write receipt.
    ///
    /// Returns:
    /// - `None` when `method` is not a queueable mutation.
    /// - `Some(Err(..))` when the mutation is rejected offline or the outbox is full.
    /// - `Some(Ok(receipt))` when queued cleanly into `self.outbox`.
    pub fn try_enqueue_offline(
        &mut self,
        method: &str,
        params: &Value,
        now_ms: u64,
    ) -> Option<Result<Value>> {
        self.enqueue_internal(method, params, false, now_ms)
    }

    /// Enqueues a queueable mutation after an in-flight transport error, marking
    /// `retry_same_params = true` so replay reuses the exact wire payload idempotently.
    pub fn enqueue_on_transport_error(
        &mut self,
        method: &str,
        params: &Value,
        now_ms: u64,
    ) -> Option<Result<Value>> {
        self.enqueue_internal(method, params, true, now_ms)
    }

    fn enqueue_internal(
        &mut self,
        method: &str,
        params: &Value,
        sent_before_drop: bool,
        now_ms: u64,
    ) -> Option<Result<Value>> {
        let kind = match canban_sync::classify_remote_mutation(method, params) {
            QueueDecision::Queue(kind) => kind,
            QueueDecision::RejectOffline(msg) => return Some(Err(anyhow!("{msg}"))),
            QueueDecision::NotQueueable => return None,
        };
        let wire_params = self.prepare_online_mutation_params(method, params.clone(), now_ms);
        let mutation_id = extract_request_key(&wire_params)
            .unwrap_or_else(|| self.next_deterministic_id("web-mut", now_ms));
        let card_id = match kind {
            MutationKind::SyncGlobalEnv
            | MutationKind::CreateCard
            | MutationKind::ChatSend
            | MutationKind::ChatSteer
            | MutationKind::ChatCancel
            | MutationKind::ChatNewContext
            | MutationKind::ChatMarkRead
            | MutationKind::ChatThreadCreate
            | MutationKind::ChatThreadUpdate
            | MutationKind::ChatThreadDelete
            | MutationKind::ActionResolve => {
                canban_sync::mutation_entity_id(kind, &wire_params).unwrap_or_default()
            }
            _ => canban_sync::mutation_entity_id(kind, &wire_params)
                .unwrap_or_else(|| self.next_deterministic_id("web", now_ms)),
        };

        let base_snap = self.last_server_snapshot.clone().unwrap_or_default();
        let base = if kind == MutationKind::UpdateCard {
            let projected = self.project_snapshot(&base_snap);
            canban_sync::build_update_base(&projected, &card_id, &wire_params)
        } else {
            UpdateBase::default()
        };
        let op_host_id = wire_params
            .get("host_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or(&self.host_id)
            .to_owned();
        let mutation = Mutation {
            id: mutation_id,
            host_id: op_host_id,
            card_id,
            kind,
            params: wire_params.clone(),
            base,
            sent_params: if sent_before_drop {
                wire_params
            } else {
                Value::Null
            },
            retry_same_params: sent_before_drop,
            state: MutationState::Queued,
            created_at: now_ms,
            attempts: u32::from(sent_before_drop),
        };
        let stored = match self.outbox.enqueue(mutation) {
            Ok((stored, _)) => stored,
            Err(err) => return Some(Err(err)),
        };
        let receipt = match canban_sync::synthetic_receipt(
            &stored,
            &base_snap,
            &self.outbox.ops,
            &self.host_id,
        ) {
            Ok(receipt) => receipt,
            Err(err) => return Some(Err(err)),
        };
        // Update ReadCache for structural thread lifecycle mutations only; NEVER persist
        // `optimistic:*` messages directly to `ReadCache` (augment dynamically instead).
        self.record_online_mutation(kind.as_method(), &stored.params, &receipt, now_ms);
        Some(Ok(receipt))
    }

    /// Synthesizes an offline `card.resolve.preview` response from the projected snapshot.
    pub fn offline_resolve_preview(&self, card_id: &str) -> Result<Value> {
        let base = self.last_server_snapshot.clone().unwrap_or_default();
        let projected = self.project_snapshot(&base);
        canban_sync::offline_resolve_preview(&projected, card_id, &self.host_name)
    }

    /// Number of outbox operations currently marked `InFlight`.
    pub fn in_flight_count(&self) -> usize {
        self.outbox
            .ops
            .iter()
            .filter(|op| matches!(op.state, MutationState::InFlight))
            .count()
    }

    /// Prepares and marks up to `max_batch` non-blocked outbox operations as `InFlight` across
    /// distinct entity `block_key()`s (capped at [`MAX_CONCURRENT_OUTBOX_IN_FLIGHT`]).
    ///
    /// Strictly preserves per-entity FIFO ordering: any entity with an `InFlight`, `Conflict`,
    /// `Failed`, or actively backed-off operation blocks only subsequent operations sharing the
    /// same `block_key()`, never unrelated entities.
    pub fn next_ready_replays(&mut self, now_ms: u64, max_batch: usize) -> Vec<PendingReplay> {
        let in_flight = self.in_flight_count();
        let slots = MAX_CONCURRENT_OUTBOX_IN_FLIGHT
            .saturating_sub(in_flight)
            .min(max_batch);
        if slots == 0 {
            return Vec::new();
        }
        let mut blocked = BTreeSet::new();
        for op in &self.outbox.ops {
            let is_blocked = matches!(
                op.state,
                MutationState::InFlight
                    | MutationState::Conflict { .. }
                    | MutationState::Failed { .. }
            ) || self
                .retry_after_ms
                .get(&op.id)
                .is_some_and(|&retry_at| retry_at > now_ms);
            if is_blocked {
                blocked.insert(op.block_key());
            }
        }
        let empty_snap = Snapshot::default();
        let snap = self.last_server_snapshot.as_ref().unwrap_or(&empty_snap);
        let mut report = DrainReport::default();
        let mut ready = Vec::with_capacity(slots);
        for _ in 0..slots {
            match prepare_next_step(&mut self.outbox, snap, &mut blocked, &mut report) {
                StepAction::Idle => break,
                StepAction::Send {
                    mutation_id,
                    method,
                    sent_params,
                    was_retry_same_params,
                } => {
                    let (kind, block_key, host_id) = self
                        .outbox
                        .ops
                        .iter()
                        .find(|m| m.id == mutation_id)
                        .map(|m| {
                            let hid = m
                                .params
                                .get("host_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|h| !h.is_empty())
                                .or_else(|| {
                                    (!m.host_id.trim().is_empty()).then_some(m.host_id.as_str())
                                })
                                .unwrap_or(&self.host_id)
                                .to_owned();
                            (m.kind, Some(m.block_key()), hid)
                        })
                        .unwrap_or_else(|| (MutationKind::CreateCard, None, self.host_id.clone()));
                    if let Some(key) = block_key {
                        blocked.insert(key);
                    }
                    self.in_flight_meta
                        .insert(mutation_id.clone(), (kind, was_retry_same_params));
                    ready.push(PendingReplay {
                        mutation_id,
                        host_id,
                        kind,
                        method,
                        params: sent_params,
                        was_retry_same_params,
                    });
                }
            }
        }
        ready
    }

    /// Prepares and marks the next non-blocked outbox operation as `InFlight`.
    ///
    /// Compatible single-op wrapper around [`Self::next_ready_replays`]: allows concurrent
    /// dispatch across distinct entity `block_key()`s up to [`MAX_CONCURRENT_OUTBOX_IN_FLIGHT`]
    /// while strictly preserving per-entity FIFO ordering.
    pub fn next_ready_replay(&mut self, now_ms: u64) -> Option<PendingReplay> {
        self.next_ready_replays(now_ms, 1).into_iter().next()
    }

    /// Returns the earliest retry-backoff wakeup timestamp (`ms`) among queued outbox ops.
    pub fn next_retry_wakeup_ms(&self) -> Option<u64> {
        self.outbox
            .ops
            .iter()
            .filter(|op| matches!(op.state, MutationState::Queued))
            .filter_map(|op| self.retry_after_ms.get(&op.id).copied())
            .min()
    }

    /// Returns `true` when at least one outbox mutation is in `Queued` state.
    pub fn has_queued_ops(&self) -> bool {
        self.outbox
            .ops
            .iter()
            .any(|op| matches!(op.state, MutationState::Queued))
    }

    /// Returns `true` when a replay error warrants refreshing `app.state` before finishing the step.
    pub fn needs_snapshot_refresh(err: &str) -> bool {
        needs_snapshot_refresh_on_error(err)
    }

    /// Records a successful RPC replay reply for `op_id`, updating the server snapshot and read cache.
    pub fn record_replay_ok(&mut self, op_id: &str, reply: &Value, now_ms: u64) -> ReplayOutcome {
        let Some(pos) = self.outbox.ops.iter().position(|m| m.id == op_id) else {
            self.in_flight_meta.remove(op_id);
            self.retry_after_ms.remove(op_id);
            self.rebuild_counts.remove(op_id);
            return ReplayOutcome::NotFound;
        };
        let kind = self.outbox.ops[pos].kind;
        let method = kind.as_method();
        let params_copy = self.outbox.ops[pos].params.clone();
        self.in_flight_meta.remove(op_id);
        self.retry_after_ms.remove(op_id);
        self.rebuild_counts.remove(op_id);

        let had_snapshot = self.last_server_snapshot.is_some();
        let mut snap = self.last_server_snapshot.clone().unwrap_or_default();
        let mut blocked = BTreeSet::new();
        let mut report = DrainReport::default();
        let _ = finish_step(
            &mut self.outbox,
            &mut snap,
            op_id,
            StepDelivery::Reply(reply.clone()),
            &mut blocked,
            &mut report,
        );
        if had_snapshot {
            self.last_server_snapshot = Some(snap);
        }
        self.record_online_mutation(method, &params_copy, reply, now_ms);
        let emitted_chat_delta = matches!(kind, MutationKind::ChatSend | MutationKind::ChatSteer)
            && reply
                .get("message")
                .and_then(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
                .is_some_and(|m| !m.id.starts_with("optimistic:"));
        ReplayOutcome::Applied {
            method,
            emitted_chat_delta,
        }
    }

    /// Records a failed RPC replay for `op_id` without a refreshed server snapshot.
    pub fn record_replay_err(
        &mut self,
        op_id: &str,
        err: &str,
        is_transport_err: bool,
        now_ms: u64,
    ) -> ReplayOutcome {
        self.record_replay_err_with_snapshot(op_id, err, is_transport_err, None, now_ms)
    }

    /// Records a failed RPC replay for `op_id`, optionally supplying a refreshed `app.state`
    /// snapshot for `revision_conflict`, `request_key_conflict`, or `Drop target changed`.
    pub fn record_replay_err_with_snapshot(
        &mut self,
        op_id: &str,
        err: &str,
        is_transport_err: bool,
        refreshed_snapshot: Option<Snapshot>,
        now_ms: u64,
    ) -> ReplayOutcome {
        let Some(pos) = self.outbox.ops.iter().position(|m| m.id == op_id) else {
            self.in_flight_meta.remove(op_id);
            self.retry_after_ms.remove(op_id);
            self.rebuild_counts.remove(op_id);
            return ReplayOutcome::NotFound;
        };
        let kind = self.outbox.ops[pos].kind;
        let method = kind.as_method();
        let attempts = self.outbox.ops[pos].attempts;
        self.in_flight_meta.remove(op_id);

        if is_transport_err {
            let had_snapshot = self.last_server_snapshot.is_some();
            let mut snap = self.last_server_snapshot.clone().unwrap_or_default();
            let mut blocked = BTreeSet::new();
            let mut report = DrainReport::default();
            let _ = finish_step(
                &mut self.outbox,
                &mut snap,
                op_id,
                StepDelivery::ConnectionError(anyhow!("{err}")),
                &mut blocked,
                &mut report,
            );
            if had_snapshot {
                self.last_server_snapshot = Some(snap);
            }
            let retry_at = now_ms.saturating_add(retry_backoff_ms(attempts));
            self.retry_after_ms.insert(op_id.to_owned(), retry_at);
            return ReplayOutcome::StoppedConnection;
        }

        if is_retryable_replay_error(err) {
            let stale_uncommitted = err.contains("revision_conflict")
                || (kind == MutationKind::MoveCard && is_drop_target_changed_error(err));
            self.outbox.ops[pos].state = MutationState::Queued;
            self.outbox.ops[pos].retry_same_params = !stale_uncommitted;
            let retry_at_ms = now_ms.saturating_add(retry_backoff_ms(attempts));
            self.retry_after_ms.insert(op_id.to_owned(), retry_at_ms);
            return ReplayOutcome::RetryBackoff { retry_at_ms };
        }

        let allow_rebuild =
            self.rebuild_counts.get(op_id).copied().unwrap_or(0) < MAX_REVISION_REBUILDS_PER_DRAIN;
        let had_snapshot = self.last_server_snapshot.is_some() || refreshed_snapshot.is_some();
        let mut snap = self.last_server_snapshot.clone().unwrap_or_default();
        let mut blocked = BTreeSet::new();
        let mut report = DrainReport::default();
        let outcome = finish_step(
            &mut self.outbox,
            &mut snap,
            op_id,
            StepDelivery::rejected(anyhow!("{err}"), refreshed_snapshot, allow_rebuild),
            &mut blocked,
            &mut report,
        );
        if had_snapshot {
            self.last_server_snapshot = Some(snap);
        }

        let Some(updated_op) = self.outbox.ops.iter().find(|m| m.id == op_id) else {
            self.retry_after_ms.remove(op_id);
            self.rebuild_counts.remove(op_id);
            return ReplayOutcome::Applied {
                method,
                emitted_chat_delta: false,
            };
        };

        match outcome {
            FinishOutcome::RetryImmediate => {
                *self.rebuild_counts.entry(op_id.to_owned()).or_insert(0) += 1;
                self.retry_after_ms.remove(op_id);
                ReplayOutcome::RetryImmediate
            }
            FinishOutcome::Deferred | FinishOutcome::StopDeferred => {
                let delay_ms = report.deferred_retry_ms.unwrap_or(100);
                let retry_at_ms = now_ms.saturating_add(delay_ms);
                self.retry_after_ms.insert(op_id.to_owned(), retry_at_ms);
                ReplayOutcome::RetryBackoff { retry_at_ms }
            }
            FinishOutcome::StopConnection => {
                let retry_at_ms = now_ms.saturating_add(retry_backoff_ms(attempts));
                self.retry_after_ms.insert(op_id.to_owned(), retry_at_ms);
                ReplayOutcome::StoppedConnection
            }
            FinishOutcome::Continue => {
                self.retry_after_ms.remove(op_id);
                self.rebuild_counts.remove(op_id);
                match &updated_op.state {
                    MutationState::Conflict { fields } => ReplayOutcome::Conflict {
                        fields: fields.clone(),
                    },
                    MutationState::Failed { message } => ReplayOutcome::PermanentFailed {
                        message: message.clone(),
                    },
                    MutationState::Queued | MutationState::InFlight => {
                        let retry_at_ms = now_ms.saturating_add(retry_backoff_ms(attempts));
                        self.retry_after_ms.insert(op_id.to_owned(), retry_at_ms);
                        ReplayOutcome::RetryBackoff { retry_at_ms }
                    }
                }
            }
        }
    }

    /// Number of pending mutations in the WebUI outbox.
    pub fn pending_count(&self) -> usize {
        self.outbox.pending_count()
    }

    /// Number of conflicted or permanently failed mutations in the WebUI outbox.
    pub fn conflict_count(&self) -> usize {
        self.outbox.conflict_count()
    }

    /// Builds UI-facing [`SyncItemView`] entries matching `MultiHostClient::sync_items`.
    pub fn sync_items(&self) -> Vec<SyncItemView> {
        let mut items = Vec::new();
        for op in &self.outbox.ops {
            if op.kind == MutationKind::SyncGlobalEnv {
                continue;
            }
            let server_card = self
                .last_server_snapshot
                .as_ref()
                .and_then(|snap| snap.cards.iter().find(|c| c.id == op.card_id));
            let (state, message, conflict_fields, mine, server) = match &op.state {
                MutationState::Queued => (
                    SyncItemState::Queued,
                    String::new(),
                    Vec::new(),
                    BTreeMap::new(),
                    BTreeMap::new(),
                ),
                MutationState::InFlight => (
                    SyncItemState::InFlight,
                    String::new(),
                    Vec::new(),
                    BTreeMap::new(),
                    BTreeMap::new(),
                ),
                MutationState::Conflict { .. } => {
                    let (fields, mine, server) = canban_sync::conflict_details(op, server_card);
                    (
                        SyncItemState::Conflict,
                        "Concurrent edit on server".to_owned(),
                        fields,
                        mine,
                        server,
                    )
                }
                MutationState::Failed { message } => (
                    SyncItemState::Failed,
                    message.clone(),
                    Vec::new(),
                    BTreeMap::new(),
                    BTreeMap::new(),
                ),
            };
            let card_title = server_card
                .map(|c| c.title.clone())
                .or_else(|| {
                    op.params
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| op.kind.label().to_owned());
            items.push(SyncItemView {
                host_id: self.host_id.clone(),
                host_name: self.host_name.clone(),
                mutation_id: op.id.clone(),
                card_id: op.card_id.clone(),
                card_title,
                kind: op.kind.label().to_owned(),
                state,
                message,
                conflict_fields,
                mine,
                server,
            });
        }
        items
    }

    /// Applies a user resolution action (`Retry`, `Discard`, `UseMine`, `UseEdited`) matching
    /// `MultiHostClient::sync_action`.
    pub fn sync_action(
        &mut self,
        mutation_id: &str,
        action: SyncAction,
        _now_ms: u64,
    ) -> Result<()> {
        let server_cards = self
            .last_server_snapshot
            .as_ref()
            .map(|s| s.cards.as_slice())
            .unwrap_or(&[]);
        match action {
            SyncAction::Discard => {
                let removed = self.outbox.remove_by_id(mutation_id)?;
                self.retry_after_ms.remove(mutation_id);
                self.in_flight_meta.remove(mutation_id);
                self.rebuild_counts.remove(mutation_id);
                if let Some(op) = removed
                    && op.kind == MutationKind::ChatThreadCreate
                    && !op.card_id.is_empty()
                {
                    let _ = self.reads.remove_chat_thread(&op.card_id);
                }
                Ok(())
            }
            SyncAction::Retry => {
                let op = self
                    .outbox
                    .ops
                    .iter_mut()
                    .find(|m| m.id == mutation_id)
                    .with_context(|| format!("Unknown mutation '{mutation_id}'"))?;
                op.state = MutationState::Queued;
                op.retry_same_params = false;
                self.retry_after_ms.remove(mutation_id);
                self.in_flight_meta.remove(mutation_id);
                self.rebuild_counts.remove(mutation_id);
                Ok(())
            }
            SyncAction::UseMine => {
                let op = self
                    .outbox
                    .ops
                    .iter_mut()
                    .find(|m| m.id == mutation_id)
                    .with_context(|| format!("Unknown mutation '{mutation_id}'"))?;
                let srv = server_cards.iter().find(|c| c.id == op.card_id);
                if let Some(obj) = op.params.as_object_mut() {
                    if let Some(base_t) = op.base.title.as_deref()
                        && obj
                            .get("title")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.trim() == base_t.trim())
                    {
                        obj.remove("title");
                    }
                    if let Some(base_b) = op.base.body.as_deref()
                        && obj.get("body").and_then(Value::as_str) == Some(base_b)
                    {
                        obj.remove("body");
                    }
                    if let Some(c) = srv
                        && obj.contains_key("revision")
                    {
                        obj.insert("revision".into(), json!(c.revision));
                    }
                    obj.insert("force".into(), json!(true));
                }
                if let Some(c) = srv {
                    op.base.title = op.params.get("title").is_some().then(|| c.title.clone());
                    op.base.body = op.params.get("body").is_some().then(|| c.body.clone());
                }
                op.sent_params = Value::Null;
                op.retry_same_params = false;
                op.state = MutationState::Queued;
                self.retry_after_ms.remove(mutation_id);
                self.in_flight_meta.remove(mutation_id);
                self.rebuild_counts.remove(mutation_id);
                Ok(())
            }
            SyncAction::UseEdited { fields } => {
                let op = self
                    .outbox
                    .ops
                    .iter_mut()
                    .find(|m| m.id == mutation_id)
                    .with_context(|| format!("Unknown mutation '{mutation_id}'"))?;
                let srv = server_cards.iter().find(|c| c.id == op.card_id);
                if let Some(obj) = op.params.as_object_mut() {
                    if !fields.contains_key("title")
                        && let Some(base_t) = op.base.title.as_deref()
                        && obj
                            .get("title")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.trim() == base_t.trim())
                    {
                        obj.remove("title");
                    }
                    if !fields.contains_key("body")
                        && let Some(base_b) = op.base.body.as_deref()
                        && obj.get("body").and_then(Value::as_str) == Some(base_b)
                    {
                        obj.remove("body");
                    }
                    for (k, v) in &fields {
                        obj.insert(k.clone(), json!(v));
                    }
                    if let Some(c) = srv
                        && obj.contains_key("revision")
                    {
                        obj.insert("revision".into(), json!(c.revision));
                    }
                    obj.insert("force".into(), json!(true));
                }
                if let Some(c) = srv {
                    op.base.title = op.params.get("title").is_some().then(|| c.title.clone());
                    op.base.body = op.params.get("body").is_some().then(|| c.body.clone());
                }
                op.sent_params = Value::Null;
                op.retry_same_params = false;
                op.state = MutationState::Queued;
                self.retry_after_ms.remove(mutation_id);
                self.in_flight_meta.remove(mutation_id);
                self.rebuild_counts.remove(mutation_id);
                Ok(())
            }
        }
    }

    /// Resets retry backoffs on reconnect so queued operations flush immediately.
    pub fn on_reconnect(&mut self, _now_ms: u64) {
        self.retry_after_ms.clear();
        self.rebuild_counts.clear();
    }

    /// Overlays live web connection/health telemetry (`rtt_ms`, `last_synced_at`, `cached_at`,
    /// `next_retry_at`, and offline/reconnecting connection state) onto a single `HostSummary`.
    /// When `add_outbox_counts` is `true`, adds `self.pending_count()` and `self.conflict_count()`
    /// (for raw server summaries); pass `false` when already applied by `project_snapshot`.
    pub fn overlay_host_health(
        &self,
        host: &mut HostSummary,
        ws_connected: bool,
        ws_conn: &HostConnectionState,
        ws_retry_at: Option<u64>,
        now_ms: u64,
        add_outbox_counts: bool,
    ) {
        let effective_rtt = self.health.effective_rtt_ms(now_ms);
        let cached_at = self
            .snapshot_cached_at_ms
            .or(self.health.snapshot_cached_at_ms);
        let last_synced_at = self.health.last_synced_at_ms.or(cached_at);
        if !ws_connected {
            host.connection = ws_conn.clone();
            host.next_retry_at = ws_retry_at;
        } else {
            if let HostConnectionState::Connected { ref mut rtt_ms, .. } = host.connection {
                *rtt_ms = effective_rtt;
            } else {
                host.connection = ws_conn.clone();
            }
            host.next_retry_at = ws_retry_at;
        }
        if let Some(synced) = last_synced_at {
            host.last_synced_at = Some(synced);
        }
        if add_outbox_counts {
            host.pending_mutations = host.pending_mutations.saturating_add(self.pending_count());
            host.sync_conflicts = host.sync_conflicts.saturating_add(self.conflict_count());
        }
    }

    /// Projects local pending outbox mutations onto `server_snapshot` cleanly, preserving known
    /// `WebNetworkHealth` EWMA RTT and `last_synced_at` metadata.
    pub fn project_snapshot(&self, server_snapshot: &Snapshot) -> Snapshot {
        let mut projected = server_snapshot.clone();
        if !self.outbox.is_empty() {
            canban_sync::apply(&mut projected, &self.host_id, &self.outbox.ops);
        }
        let pending = self.pending_count();
        let conflicts = self.conflict_count();
        let ewma_rtt = self.health.ewma_rtt_ms;
        let last_synced_at = self
            .health
            .last_synced_at_ms
            .or(self.snapshot_cached_at_ms)
            .or(self.health.snapshot_cached_at_ms);
        for host in projected.client.host_summaries.values_mut() {
            if host.is_local || host.id == self.host_id {
                if pending > 0 {
                    host.pending_mutations = host.pending_mutations.saturating_add(pending);
                }
                if conflicts > 0 {
                    host.sync_conflicts = host.sync_conflicts.saturating_add(conflicts);
                }
                if let Some(rtt) = ewma_rtt
                    && let HostConnectionState::Connected { ref mut rtt_ms, .. } = host.connection
                {
                    *rtt_ms = rtt;
                }
                if let Some(synced) = last_synced_at {
                    host.last_synced_at = Some(synced);
                }
            }
        }
        projected
    }

    /// Projects `server_snapshot` with pending outbox mutations AND overlays live web network
    /// health (`effective_rtt_ms`, `last_synced_at`, `cached_at`, `next_retry_at`, and
    /// `Offline`/`Connecting` WebSocket state) onto `projected.client.host_summaries`.
    pub fn project_snapshot_with_health(
        &self,
        server_snapshot: &Snapshot,
        ws_connected: bool,
        ws_conn: &HostConnectionState,
        ws_retry_at: Option<u64>,
        now_ms: u64,
    ) -> Snapshot {
        let mut projected = self.project_snapshot(server_snapshot);
        for host in projected.client.host_summaries.values_mut() {
            if host.is_local || host.id == self.host_id {
                self.overlay_host_health(host, ws_connected, ws_conn, ws_retry_at, now_ms, false);
            }
        }
        projected
    }

    /// Synchronously reads a cached response for a cacheable read RPC and dynamically augments
    /// `chat.messages.list` and `timeline.list` with pending outbox mutations.
    pub fn cached_read(&mut self, method: &str, params: &Value, now_ms: u64) -> Option<Value> {
        if !canban_sync::is_read_cacheable_method(method) {
            return None;
        }
        if let Some(mut val) = self.reads.get_cached(method, params, now_ms) {
            self.augment_online_read_response(method, params, &mut val);
            return Some(val);
        }
        if method == "chat.messages.list"
            && params.get("before_sequence").is_none_or(Value::is_null)
        {
            let thread_id = params
                .get("thread_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !thread_id.is_empty() {
                let is_created_offline = self.outbox.ops.iter().any(|m| {
                    m.kind == MutationKind::ChatThreadCreate
                        && canban_types::unqualified_entity_id(&m.card_id)
                            == canban_types::unqualified_entity_id(thread_id)
                });
                let pending = canban_sync::pending_chat_messages(&self.outbox.ops, thread_id);
                if is_created_offline || !pending.is_empty() {
                    let base = self.last_server_snapshot.clone().unwrap_or_default();
                    let projected = self.project_snapshot(&base);
                    let thread_val = projected
                        .chat_threads
                        .iter()
                        .find(|t| t.id == thread_id)
                        .and_then(|t| serde_json::to_value(t).ok())
                        .unwrap_or(Value::Null);
                    return Some(json!({
                        "thread": thread_val,
                        "messages": pending,
                        "read_cursor": Value::Null,
                    }));
                }
            }
        }
        if method == "timeline.list" {
            let card_id = params.get("card_id").and_then(Value::as_str).unwrap_or("");
            if !card_id.is_empty() {
                let has_pending_card = self.outbox.ops.iter().any(|m| {
                    matches!(m.kind, MutationKind::CreateCard | MutationKind::AddComment)
                        && m.card_id == card_id
                });
                if has_pending_card {
                    let mut val = json!({ "events": [] });
                    self.augment_online_read_response(method, params, &mut val);
                    return Some(val);
                }
            }
        }
        None
    }

    /// Augments a read response (`chat.messages.list` / `timeline.list`) with pending outbox items.
    pub fn augment_online_read_response(&self, method: &str, params: &Value, response: &mut Value) {
        if method == "chat.messages.list"
            && params.get("before_sequence").is_none_or(Value::is_null)
        {
            let thread_id = params
                .get("thread_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            canban_sync::augment_chat_messages_with_pending(&self.outbox, thread_id, response);
        } else if method == "timeline.list" {
            let card_id = params.get("card_id").and_then(Value::as_str).unwrap_or("");
            let empty_snap = Snapshot::default();
            let snap = self.last_server_snapshot.as_ref().unwrap_or(&empty_snap);
            canban_sync::augment_timeline_with_pending(&self.outbox, snap, card_id, response);
        }
    }

    /// Records a successful online read response in `self.reads`, returning `true` when cached.
    pub fn record_online_read(
        &mut self,
        method: &str,
        params: &Value,
        response: &Value,
        now_ms: u64,
    ) -> bool {
        if !canban_sync::is_read_cacheable_method(method) {
            return false;
        }
        if method == "chat.messages.list" {
            let Some(tid) = params
                .get("thread_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return false;
            };
            return self
                .reads
                .put_chat_messages_page(tid, params, response, now_ms)
                .is_ok();
        }
        let card_id = params.get("card_id").and_then(Value::as_str);
        let card_rev = card_id.and_then(|cid| {
            self.last_server_snapshot
                .as_ref()
                .and_then(|snap| snap.cards.iter().find(|c| c.id == cid))
                .map(|c| c.revision)
        });
        self.reads
            .put(method, params, response, card_id, card_rev, now_ms)
            .is_ok()
    }

    /// Updates `self.reads` on confirmed chat mutations, skipping `offline_queued` and
    /// `optimistic:*` messages so `ReadCache` never stores unconfirmed ghost entries.
    pub fn record_online_mutation(
        &mut self,
        method: &str,
        params: &Value,
        response: &Value,
        now_ms: u64,
    ) -> bool {
        match method {
            "chat.send" | "chat.steer" => {
                if response.get("offline_queued").and_then(Value::as_bool) == Some(true) {
                    return false;
                }
                if let Some(msg_val) = response.get("message")
                    && let Ok(msg) = serde_json::from_value::<ChatMessage>(msg_val.clone())
                    && !msg.id.starts_with("optimistic:")
                {
                    return self
                        .reads
                        .upsert_chat_message_if_cached(&msg.thread_id, &msg, now_ms)
                        .unwrap_or(false);
                }
                false
            }
            "chat.thread.create" | "bot.create" => {
                if let Some(th_val) = response.get("thread")
                    && let Ok(thread) = serde_json::from_value::<ChatThread>(th_val.clone())
                {
                    return self
                        .reads
                        .init_chat_thread_if_absent(&thread, now_ms)
                        .is_ok();
                }
                false
            }
            "chat.thread.delete" => {
                let tid = response
                    .get("thread_id")
                    .or_else(|| params.get("thread_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(tid) = tid {
                    return self.reads.remove_chat_thread(tid).is_ok();
                }
                false
            }
            _ => false,
        }
    }

    /// Exports session-scoped outbox JSON for `localStorage`, returning `None` when empty.
    pub fn export_outbox_json(&self) -> Option<String> {
        if self.outbox.is_empty() {
            return None;
        }
        let bytes = self.outbox.to_json_bytes().ok()?;
        let outbox_val: Value = serde_json::from_slice(&bytes).ok()?;
        let wrapped = PersistedWebOutbox {
            version: PERSISTED_STORAGE_VERSION,
            session_id: self.session_id.clone(),
            outbox: outbox_val,
        };
        serde_json::to_string(&wrapped).ok()
    }

    /// Imports session-scoped outbox JSON, verifying `session_id` match and merging any
    /// already-queued in-memory operations without duplicating by `id`.
    pub fn import_outbox_json(&mut self, raw: &str) -> bool {
        let Ok(persisted) = serde_json::from_str::<PersistedWebOutbox>(raw) else {
            return false;
        };
        if persisted.version != PERSISTED_STORAGE_VERSION || persisted.session_id != self.session_id
        {
            return false;
        }
        let Ok(bytes) = serde_json::to_vec(&persisted.outbox) else {
            return false;
        };
        let Ok(mut loaded) = Outbox::from_json_bytes(&bytes) else {
            return false;
        };
        let existing = std::mem::take(&mut self.outbox.ops);
        for op in existing {
            let _ = loaded.enqueue(op);
        }
        self.outbox = loaded;
        true
    }

    /// Exports session-scoped bounded read-cache JSON for `localStorage`, returning `None` when empty.
    pub fn export_cache_json(&self) -> Option<String> {
        if self.reads.is_empty() {
            return None;
        }
        let bytes = self.reads.to_json_snapshot().ok()?;
        let cache_val: Value = serde_json::from_slice(&bytes).ok()?;
        let wrapped = PersistedWebReadCache {
            version: PERSISTED_STORAGE_VERSION,
            session_id: self.session_id.clone(),
            cache: cache_val,
        };
        serde_json::to_string(&wrapped).ok()
    }

    /// Imports session-scoped read-cache JSON, verifying `session_id` match and preserving any
    /// newer in-memory cache entries populated before storage finished loading.
    pub fn import_cache_json(&mut self, raw: &str) -> bool {
        let Ok(persisted) = serde_json::from_str::<PersistedWebReadCache>(raw) else {
            return false;
        };
        if persisted.version != PERSISTED_STORAGE_VERSION || persisted.session_id != self.session_id
        {
            return false;
        }
        let merged_val = if self.reads.is_empty() {
            persisted.cache
        } else if let Ok(mem_bytes) = self.reads.to_json_snapshot()
            && let Ok(mem_val) = serde_json::from_slice::<Value>(&mem_bytes)
        {
            merge_read_cache_snapshots(persisted.cache, mem_val)
        } else {
            return false;
        };
        let Ok(bytes) = serde_json::to_vec(&merged_val) else {
            return false;
        };
        let Ok(restored) = ReadCache::from_json_snapshot(&bytes, self.cache_budget_bytes) else {
            return false;
        };
        self.reads = restored;
        true
    }

    /// Exports session-scoped compact server snapshot JSON for IndexedDB / `localStorage`,
    /// returning `None` if no snapshot is present or snapshot persistence was dropped under quota.
    pub fn export_snapshot_json(&self) -> Option<String> {
        if !self.snapshot_persist_enabled {
            return None;
        }
        let snap = self.last_server_snapshot.as_ref()?;
        let wrapped = PersistedWebSnapshot {
            version: PERSISTED_STORAGE_VERSION,
            session_id: self.session_id.clone(),
            cached_at_ms: self.snapshot_cached_at_ms,
            snapshot: snap.clone(),
        };
        serde_json::to_string(&wrapped).ok()
    }

    /// Imports session-scoped persisted server snapshot JSON, verifying `session_id` match and
    /// avoiding overwriting a live snapshot already loaded in memory.
    pub fn import_snapshot_json(&mut self, raw: &str, now_ms: u64) -> bool {
        let Ok(persisted) = serde_json::from_str::<PersistedWebSnapshot>(raw) else {
            return false;
        };
        if persisted.version != PERSISTED_STORAGE_VERSION || persisted.session_id != self.session_id
        {
            return false;
        }
        if self.last_server_snapshot.is_some() {
            return false;
        }
        let cached_at = persisted.cached_at_ms.or(Some(now_ms));
        let _ = self.hydrate_from_snapshot(persisted.snapshot, cached_at);
        true
    }

    /// Exports session-scoped drafts JSON capped at 64 threads, 64 cards, and 512 KiB total.
    /// Returns `None` when both chat and card drafts are empty.
    pub fn export_drafts_json(&self) -> Option<String> {
        let mut chat = self.chat_drafts.clone();
        let mut card = self.card_drafts.clone();
        cap_persisted_drafts(&mut chat, &mut card, self.session_id.as_deref())
    }

    /// Imports session-scoped drafts JSON, strictly rejecting mismatched `version` or `session_id`,
    /// merge-safely preserving any newer in-memory drafts, and enforcing the 64/64/512 KiB cap.
    pub fn import_drafts_json(&mut self, raw: &str) -> bool {
        let Ok(persisted) = serde_json::from_str::<PersistedWebDraftsPayload>(raw) else {
            return false;
        };
        if persisted.version != PERSISTED_STORAGE_VERSION || persisted.session_id != self.session_id
        {
            return false;
        }
        for (tid, text) in persisted.chat_drafts {
            if !tid.trim().is_empty() && !text.is_empty() {
                self.chat_drafts.entry(tid).or_insert(text);
            }
        }
        for (key, val) in persisted.card_drafts {
            if !key.trim().is_empty() && !val.is_null() {
                self.card_drafts.entry(key).or_insert(val);
            }
        }
        let _ = cap_persisted_drafts(
            &mut self.chat_drafts,
            &mut self.card_drafts,
            self.session_id.as_deref(),
        );
        true
    }

    /// Exports session-scoped ACP runtimes JSON for IndexedDB / `localStorage`,
    /// returning `None` when no runtimes metadata is cached.
    pub fn export_acp_runtimes_json(&self) -> Option<String> {
        if self.acp_runtimes_primary.is_none() && self.acp_runtimes_by_host.is_empty() {
            return None;
        }
        let wrapped = PersistedWebAcpRuntimesPayload {
            version: PERSISTED_STORAGE_VERSION,
            session_id: self.session_id.clone(),
            primary: self.acp_runtimes_primary.clone(),
            owner_host: self.acp_runtimes_owner_host.clone(),
            by_host: self.acp_runtimes_by_host.clone(),
        };
        serde_json::to_string(&wrapped).ok()
    }

    /// Imports session-scoped ACP runtimes JSON, strictly rejecting mismatched `version` or
    /// `session_id` and merge-safely preserving already-loaded live runtimes in memory.
    pub fn import_acp_runtimes_json(&mut self, raw: &str) -> bool {
        let Ok(persisted) = serde_json::from_str::<PersistedWebAcpRuntimesPayload>(raw) else {
            return false;
        };
        if persisted.version != PERSISTED_STORAGE_VERSION || persisted.session_id != self.session_id
        {
            return false;
        }
        if self.acp_runtimes_primary.is_none()
            && let Some(primary) = persisted.primary.filter(|v| !v.is_null())
        {
            self.acp_runtimes_primary = Some(primary);
            if self.acp_runtimes_owner_host.is_none() {
                self.acp_runtimes_owner_host = persisted
                    .owner_host
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
            }
        }
        for (host, val) in persisted.by_host {
            if !host.trim().is_empty() && !val.is_null() {
                self.acp_runtimes_by_host.entry(host).or_insert(val);
            }
        }
        true
    }

    /// Deterministically evicts lower-priority cached data when browser storage reports
    /// `QuotaExceededError`.
    ///
    /// Eviction order:
    /// 1. Oldest half of read-cache entries (`(last_accessed_ms, seq, key)` ascending).
    /// 2. Clear remaining read-cache entries.
    /// 3. Drop persisted server snapshot (keeping in-memory snapshot intact for active UI).
    /// 4. Exhausted — the mutation outbox is NEVER dropped.
    pub fn evict_for_quota(&mut self) -> QuotaEvictionStep {
        if !self.reads.is_empty() {
            if self.reads.len() <= 1 {
                self.reads.clear();
                return QuotaEvictionStep::ClearedReadCache;
            }
            if let Some((evicted, remaining)) = self.evict_oldest_read_cache_half() {
                if remaining == 0 {
                    return QuotaEvictionStep::ClearedReadCache;
                }
                return QuotaEvictionStep::EvictedReadCacheEntries { evicted, remaining };
            }
            self.reads.clear();
            return QuotaEvictionStep::ClearedReadCache;
        }
        if self.last_server_snapshot.is_some() && self.snapshot_persist_enabled {
            self.snapshot_persist_enabled = false;
            return QuotaEvictionStep::DroppedPersistedSnapshot;
        }
        QuotaEvictionStep::Exhausted
    }

    fn evict_oldest_read_cache_half(&mut self) -> Option<(usize, usize)> {
        let snap_bytes = self.reads.to_json_snapshot().ok()?;
        let mut snap_val: Value = serde_json::from_slice(&snap_bytes).ok()?;
        let mut order: Vec<(u64, u64, String)> = {
            let meta = snap_val.get("entries_meta")?.as_object()?;
            meta.iter()
                .map(|(k, v)| {
                    let ts = v
                        .get("last_accessed_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let seq = v.get("seq").and_then(Value::as_u64).unwrap_or(0);
                    (ts, seq, k.clone())
                })
                .collect()
        };
        if order.len() <= 1 {
            return None;
        }
        order.sort();
        let remove_n = (order.len() / 2).max(1);
        let keys_to_remove: Vec<String> = order
            .into_iter()
            .take(remove_n)
            .map(|(_, _, key)| key)
            .collect();
        let mut evicted = 0usize;
        if let Some(meta_obj) = snap_val
            .get_mut("entries_meta")
            .and_then(Value::as_object_mut)
        {
            for key in &keys_to_remove {
                if meta_obj.remove(key).is_some() {
                    evicted += 1;
                }
            }
        }
        if let Some(payload_obj) = snap_val.get_mut("payloads").and_then(Value::as_object_mut) {
            for key in &keys_to_remove {
                payload_obj.remove(key);
            }
        }
        if evicted == 0 {
            return None;
        }
        let updated_bytes = serde_json::to_vec(&snap_val).ok()?;
        let rebuilt =
            ReadCache::from_json_snapshot(&updated_bytes, self.cache_budget_bytes).ok()?;
        let remaining = rebuilt.len();
        self.reads = rebuilt;
        Some((evicted, remaining))
    }
}

fn extract_request_key(params: &Value) -> Option<String> {
    params
        .get("request_key")
        .or_else(|| params.get("client_request_key"))
        .or_else(|| params.get("resolution_request_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn retry_backoff_ms(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(5);
    INITIAL_RETRY_BACKOFF_MS
        .saturating_mul(1u64 << shift)
        .min(MAX_RETRY_BACKOFF_MS)
}

fn is_retryable_replay_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("revision_conflict")
        || lower.contains("request_key_conflict")
        || is_drop_target_changed_error(err)
    {
        return false;
    }
    lower.contains("http 5")
        || lower.contains("http 429")
        || lower.contains("http 408")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("unavailable")
        || lower.contains("database is locked")
        || lower.contains("sqlite_busy")
        || is_transient_busy_error(err)
}

fn merge_read_cache_snapshots(mut stored: Value, in_mem: Value) -> Value {
    let Some(stored_meta) = stored
        .get_mut("entries_meta")
        .and_then(Value::as_object_mut)
        .cloned()
    else {
        return in_mem;
    };
    let mut merged_meta = stored_meta;
    let mut merged_payloads = stored
        .get("payloads")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut next_seq = stored.get("next_seq").and_then(Value::as_u64).unwrap_or(0);
    if let Some(mem_seq) = in_mem.get("next_seq").and_then(Value::as_u64) {
        next_seq = next_seq.max(mem_seq);
    }
    if let (Some(mem_meta), Some(mem_payloads)) = (
        in_mem.get("entries_meta").and_then(Value::as_object),
        in_mem.get("payloads").and_then(Value::as_object),
    ) {
        for (k, meta_val) in mem_meta {
            let Some(payload_val) = mem_payloads.get(k) else {
                continue;
            };
            let mem_ts = meta_val
                .get("last_accessed_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let stored_ts = merged_meta
                .get(k)
                .and_then(|v| v.get("last_accessed_ms"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if !merged_meta.contains_key(k) || mem_ts >= stored_ts {
                merged_meta.insert(k.clone(), meta_val.clone());
                merged_payloads.insert(k.clone(), payload_val.clone());
            }
        }
    }
    json!({
        "version": stored.get("version").and_then(Value::as_u64).unwrap_or(1),
        "next_seq": next_seq,
        "entries_meta": merged_meta,
        "payloads": merged_payloads,
    })
}

fn cap_persisted_drafts(
    chat_drafts: &mut BTreeMap<String, String>,
    card_drafts: &mut BTreeMap<String, Value>,
    session_id: Option<&str>,
) -> Option<String> {
    chat_drafts.retain(|k, v| !k.trim().is_empty() && !v.is_empty());
    card_drafts.retain(|k, v| !k.trim().is_empty() && !v.is_null());

    if chat_drafts.len() > MAX_PERSISTED_CHAT_DRAFTS {
        let drop_keys: Vec<String> = chat_drafts
            .keys()
            .skip(MAX_PERSISTED_CHAT_DRAFTS)
            .cloned()
            .collect();
        for key in drop_keys {
            chat_drafts.remove(&key);
        }
    }

    if card_drafts.len() > MAX_PERSISTED_CARD_DRAFTS {
        let mut ranked: Vec<(u64, String)> = card_drafts
            .iter()
            .map(|(k, v)| {
                let updated_at = v.get("updated_at").and_then(Value::as_u64).unwrap_or(0);
                (updated_at, k.clone())
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for (_, key) in ranked.into_iter().skip(MAX_PERSISTED_CARD_DRAFTS) {
            card_drafts.remove(&key);
        }
    }

    loop {
        if chat_drafts.is_empty() && card_drafts.is_empty() {
            return None;
        }
        let payload = PersistedWebDraftsPayload {
            version: PERSISTED_STORAGE_VERSION,
            session_id: session_id.map(str::to_owned),
            chat_drafts: chat_drafts.clone(),
            card_drafts: card_drafts.clone(),
        };
        let encoded = serde_json::to_string(&payload).ok()?;
        if encoded.len() <= MAX_PERSISTED_DRAFTS_BYTES {
            return Some(encoded);
        }
        if !card_drafts.is_empty() {
            // Deterministically evict oldest card draft first (tie-break by key ascending).
            let victim = card_drafts
                .iter()
                .map(|(k, v)| {
                    let updated_at = v.get("updated_at").and_then(Value::as_u64).unwrap_or(0);
                    (updated_at, k.clone())
                })
                .min()
                .map(|(_, k)| k);
            if let Some(key) = victim {
                card_drafts.remove(&key);
                continue;
            }
        }
        if !chat_drafts.is_empty() {
            // Deterministically evict largest chat draft first (tie-break by key descending).
            let victim = chat_drafts
                .iter()
                .map(|(k, v)| (v.len(), k.clone()))
                .max()
                .map(|(_, k)| k);
            if let Some(key) = victim {
                chat_drafts.remove(&key);
                continue;
            }
        }
        return None;
    }
}
