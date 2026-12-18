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
        DrainReport, FinishOutcome, MAX_REVISION_REBUILDS_PER_DRAIN, StepAction, finish_step,
        is_drop_target_changed_error, needs_snapshot_refresh_on_error, prepare_next_step,
    },
};
use canban_types::{
    AppEvent, ChatDeltaPatch, ChatMessage, ChatThread, ReconnectCoalescer, Snapshot, SyncAction,
    SyncItemState, SyncItemView,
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

/// Next prepared outbox mutation ready for async HTTP RPC replay.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingReplay {
    pub mutation_id: String,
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
        self.expect_possible_seq_reset = false;
        self.retry_after_ms.clear();
        self.in_flight_meta.clear();
        self.rebuild_counts.clear();
    }

    /// Stores the latest authoritative server snapshot (before local outbox projection).
    pub fn update_server_snapshot(&mut self, snapshot: Snapshot) {
        self.last_server_snapshot = Some(snapshot);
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
        let mutation = Mutation {
            id: mutation_id,
            host_id: self.host_id.clone(),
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

    /// Prepares and marks the next non-blocked FIFO outbox operation as `InFlight`.
    ///
    /// Returns `None` if an op is already `InFlight` (strict sequential FIFO replay) or if all
    /// remaining ops are blocked by conflicts, failures, or active retry backoff timers.
    pub fn next_ready_replay(&mut self, now_ms: u64) -> Option<PendingReplay> {
        if self
            .outbox
            .ops
            .iter()
            .any(|op| matches!(op.state, MutationState::InFlight))
        {
            return None;
        }
        let mut blocked = BTreeSet::new();
        for op in &self.outbox.ops {
            let is_blocked = matches!(
                op.state,
                MutationState::Conflict { .. } | MutationState::Failed { .. }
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
        match prepare_next_step(&mut self.outbox, snap, &mut blocked, &mut report) {
            StepAction::Idle => None,
            StepAction::Send {
                mutation_id,
                method,
                sent_params,
                was_retry_same_params,
            } => {
                let kind = self
                    .outbox
                    .ops
                    .iter()
                    .find(|m| m.id == mutation_id)
                    .map(|m| m.kind)
                    .unwrap_or(MutationKind::CreateCard);
                self.in_flight_meta
                    .insert(mutation_id.clone(), (kind, was_retry_same_params));
                Some(PendingReplay {
                    mutation_id,
                    kind,
                    method,
                    params: sent_params,
                    was_retry_same_params,
                })
            }
        }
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
        let was_retry_same_params = self
            .in_flight_meta
            .remove(op_id)
            .map(|(_, r)| r)
            .unwrap_or(false);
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
            Ok(reply.clone()),
            was_retry_same_params,
            false,
            None,
            false,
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
        let was_retry_same_params = self
            .in_flight_meta
            .remove(op_id)
            .map(|(_, r)| r)
            .unwrap_or(false);

        if is_transport_err {
            let had_snapshot = self.last_server_snapshot.is_some();
            let mut snap = self.last_server_snapshot.clone().unwrap_or_default();
            let mut blocked = BTreeSet::new();
            let mut report = DrainReport::default();
            let _ = finish_step(
                &mut self.outbox,
                &mut snap,
                op_id,
                Err(anyhow!("{err}")),
                was_retry_same_params,
                true,
                None,
                false,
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
            Err(anyhow!("{err}")),
            was_retry_same_params,
            false,
            refreshed_snapshot,
            allow_rebuild,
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
            FinishOutcome::Deferred => {
                let retry_at_ms = now_ms.saturating_add(100);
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

    /// Projects local pending outbox mutations onto `server_snapshot` cleanly.
    pub fn project_snapshot(&self, server_snapshot: &Snapshot) -> Snapshot {
        let mut projected = server_snapshot.clone();
        if !self.outbox.is_empty() {
            canban_sync::apply(&mut projected, &self.host_id, &self.outbox.ops);
        }
        let pending = self.pending_count();
        let conflicts = self.conflict_count();
        if pending > 0 || conflicts > 0 {
            for host in projected.host_summaries.values_mut() {
                if host.is_local || host.id == self.host_id {
                    host.pending_mutations = host.pending_mutations.saturating_add(pending);
                    host.sync_conflicts = host.sync_conflicts.saturating_add(conflicts);
                }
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
