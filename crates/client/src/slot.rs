//! Cohesive private sub-owners for per-remote-host state inside [`crate::MultiHostClient`].
//!
//! [`RemoteHostSlot`] delegates its four orthogonal state machines to dedicated invariant owners
//! held under the client's `hosts` `RwLock`:
//!
//! - [`HostWakeControl`]: typed [`WakeFlags`] bitmask + retry backoff deadline + supervisor notify
//!   channel. Combining wake reasons atomically prevents an outbox-only drain wakeup from
//!   swallowing a concurrent explicit refresh request.
//! - [`HostCacheCausality`]: cached snapshot/config, cursor monotonicity, generation counters
//!   (`cache_gen`, `local_cache_gen`, `remote_write_gen`, `full_snapshot_covered_write_gen`), and
//!   [`RefreshToken`] watermarks so raw generation counters are never mutated outside this owner.
//! - [`HostConnection`]: active `ClientTransport`, `ConnectionLease`, remote PTY transport,
//!   `HostConnectionState`, generation/epoch guards, push-stream liveness, and RPC timeout state.
//! - [`HostOutboxCoordinator`]: durable `Outbox`, offline `ReadCache`, and typed drain-lock guard
//!   ensuring `draining_active` cannot drift from the held async mutex.

use crate::{
    connector::ConnectionLease,
    push::{change_topic, state_marker},
    store::{
        CachedHostData, load_cache, load_global_env_sync_fingerprint, outbox_path, reads_dir,
        save_cache_with_durability,
    },
};
use canban_context::FsDurability;
use canban_sync::{
    Outbox, ReadCache,
    outbox::{Mutation, MutationKind, MutationState},
};
use canban_terminal::{RemotePtyTransport, session::PtyTransport};
use canban_transport::{ClientTransport, pubkey_b64_fingerprint};
use canban_types::{
    Config, EnvEntryMeta, Failpoints, HostConnectionState, HostSummary, HostTransport,
    RuntimeState, SavedHost, SchedulerSettings, Snapshot,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    ops::{BitOr, BitOrAssign},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, OwnedMutexGuard};

pub(crate) fn count_active_agents(s: &Snapshot, now_ms: u64) -> usize {
    canban_scheduler::active_count_at(s, now_ms)
}

pub(crate) fn is_runtime_topic(topic: &str) -> bool {
    matches!(topic, "terminals" | "reclaim")
}

pub(crate) fn is_halted_connection_state(conn: &HostConnectionState) -> bool {
    matches!(
        conn,
        HostConnectionState::AuthFailed { .. } | HostConnectionState::KeyMismatch { .. }
    )
}

pub(crate) fn extract_state_hash(state_val: &Value) -> Option<String> {
    state_val
        .get("state_hash")
        .and_then(Value::as_str)
        .or_else(|| {
            state_val
                .get("snapshot")
                .and_then(|s| s.get("state_hash"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn parse_refreshed_snapshot(state_val: &Value, host_id: &str) -> Option<Snapshot> {
    let snap_val = state_val.get("snapshot")?;
    let mut snap = serde_json::from_value::<Snapshot>(snap_val.clone()).ok()?;
    snap.register_host_entities(host_id);
    Some(snap)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StateCursor<'a> {
    pub(crate) identity: &'a str,
    pub(crate) state_instance: &'a str,
    pub(crate) changes: u64,
    pub(crate) state_revision: u64,
}

pub(crate) fn parse_state_cursor(revision: &Value) -> Option<StateCursor<'_>> {
    let arr = revision.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let identity = arr[0].as_str().filter(|s| !s.is_empty())?;
    let state_instance = arr[1].as_str().filter(|s| !s.is_empty())?;
    let changes = arr[2].as_u64()?;
    let state_revision = arr[3].as_u64()?;
    Some(StateCursor {
        identity,
        state_instance,
        changes,
        state_revision,
    })
}

pub(crate) fn cursor_changed_instance(current_revision: &Value, incoming_revision: &Value) -> bool {
    let (Some(cur), Some(inc)) = (
        parse_state_cursor(current_revision),
        parse_state_cursor(incoming_revision),
    ) else {
        return false;
    };
    cur.identity != inc.identity || cur.state_instance != inc.state_instance
}

/// Returns `true` when `incoming_revision` is strictly older than `current_revision` on the
/// same `(identity, state_instance)` (dominated in both `changes` and `state_revision`).
pub(crate) fn cursor_is_strictly_older(
    current_revision: &Value,
    incoming_revision: &Value,
) -> bool {
    let (Some(cur), Some(inc)) = (
        parse_state_cursor(current_revision),
        parse_state_cursor(incoming_revision),
    ) else {
        return false;
    };
    cur.identity == inc.identity
        && cur.state_instance == inc.state_instance
        && inc.changes <= cur.changes
        && inc.state_revision <= cur.state_revision
        && (inc.changes < cur.changes || inc.state_revision < cur.state_revision)
}

/// Returns `true` when `current_revision` already matches or strictly supersedes
/// `target_revision` on the same server instance.
pub(crate) fn cursor_already_covered_by(target_revision: &Value, current_revision: &Value) -> bool {
    !target_revision.is_null()
        && (*current_revision == *target_revision
            || cursor_is_strictly_older(current_revision, target_revision))
}

fn snapshot_regresses_card_revision(current: &Snapshot, incoming: &Snapshot) -> bool {
    if current.cards.is_empty() || incoming.cards.is_empty() {
        return false;
    }
    let current_revs: HashMap<&str, u64> = current
        .cards
        .iter()
        .map(|c| (c.id.as_str(), c.revision))
        .collect();
    incoming.cards.iter().any(|inc| {
        current_revs
            .get(inc.id.as_str())
            .is_some_and(|&cur_rev| inc.revision < cur_rev)
    })
}

pub(crate) fn preserve_monotonic_card_revisions(current: &Snapshot, incoming: &mut Snapshot) {
    if current.cards.is_empty() || incoming.cards.is_empty() {
        return;
    }
    let current_cards: HashMap<&str, &canban_types::Card> =
        current.cards.iter().map(|c| (c.id.as_str(), c)).collect();
    for card in &mut incoming.cards {
        if let Some(cur) = current_cards.get(card.id.as_str())
            && card.revision < cur.revision
        {
            *card = (*cur).clone();
        }
    }
}

/// Returns `true` when an incoming `app.state` response is stale relative to the slot's
/// current cursor and cached snapshot on the same `(identity, state_instance)`.
///
/// Always returns `false` when `identity` or `state_instance` differs (server restarted or
/// re-paired) or when either cursor is uninitialized/legacy so fresh post-restart snapshots
/// are never rejected.
pub(crate) fn is_stale_snapshot_cursor(
    current_revision: &Value,
    current_snapshot: &Snapshot,
    incoming_revision: &Value,
    incoming_snapshot: Option<&Snapshot>,
) -> bool {
    let (Some(cur), Some(inc)) = (
        parse_state_cursor(current_revision),
        parse_state_cursor(incoming_revision),
    ) else {
        return false;
    };
    if cur.identity != inc.identity || cur.state_instance != inc.state_instance {
        return false;
    }
    if inc.changes < cur.changes || inc.state_revision < cur.state_revision {
        return true;
    }
    if let Some(inc_snap) = incoming_snapshot
        && snapshot_regresses_card_revision(current_snapshot, inc_snap)
    {
        return true;
    }
    false
}

/// Typed supervisor wakeup reasons combined atomically via bitmask.
///
/// Using an explicit bitmask instead of a bare `Notify` + `AtomicBool` defines the
/// "swallowed explicit refresh during outbox-only drain" failure mode out of existence:
/// concurrent `OUTBOX_DRAIN` and `EXPLICIT_REFRESH` signals OR together cleanly and can be
/// consumed individually without erasing unrelated wake intent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WakeFlags(u8);

impl WakeFlags {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const EXPLICIT_REFRESH: Self = Self(1 << 0);
    pub(crate) const OUTBOX_DRAIN: Self = Self(1 << 1);
    pub(crate) const RECONNECT: Self = Self(1 << 2);

    pub(crate) const fn bits(self) -> u8 {
        self.0
    }

    pub(crate) const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    pub(crate) const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for WakeFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for WakeFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Deferred notification handle returned by [`HostWakeControl::signal`] so callers can record
/// wake flags under the `hosts` lock and fire the `tokio::sync::Notify` after releasing it.
#[must_use = "call .wake() or .wake_all_waiters() after releasing the hosts lock"]
pub(crate) struct WakeTicket(Arc<Notify>);

impl WakeTicket {
    pub(crate) fn wake(self) {
        self.0.notify_one();
    }

    pub(crate) fn wake_all_waiters(self) {
        self.0.notify_waiters();
    }
}

/// Owns supervisor notification, typed [`WakeFlags`], and reconnect retry backoff deadlines.
pub(crate) struct HostWakeControl {
    notify: Arc<Notify>,
    pending_flags: AtomicU8,
    next_retry_at: u64,
}

impl HostWakeControl {
    pub(crate) fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
            pending_flags: AtomicU8::new(0),
            next_retry_at: 0,
        }
    }

    /// Atomically ORs `flags` into pending wake state and returns a [`WakeTicket`] to fire
    /// outside the `hosts` lock.
    pub(crate) fn signal(&self, flags: WakeFlags) -> WakeTicket {
        if flags.bits() != 0 {
            self.pending_flags.fetch_or(flags.bits(), Ordering::SeqCst);
        }
        WakeTicket(Arc::clone(&self.notify))
    }

    /// Atomically ORs `flags` and immediately wakes one supervisor waiter.
    pub(crate) fn signal_now(&self, flags: WakeFlags) {
        self.signal(flags).wake();
    }

    /// Atomically reads and clears all pending [`WakeFlags`].
    pub(crate) fn take_flags(&self) -> WakeFlags {
        WakeFlags::from_bits(self.pending_flags.swap(0, Ordering::SeqCst))
    }

    /// Atomically tests and clears only `flag`, preserving any other concurrently set bits.
    pub(crate) fn take_flag(&self, flag: WakeFlags) -> bool {
        let bits = flag.bits();
        (self.pending_flags.fetch_and(!bits, Ordering::SeqCst) & bits) == bits
    }

    /// Clears all pending wake flags (called when tearing down a connection).
    pub(crate) fn clear_flags(&self) {
        self.pending_flags.store(0, Ordering::SeqCst);
    }

    /// Installs a fresh supervisor `Notify` channel and returns `(previous_ticket, new_notify)`.
    /// The caller wakes all waiters on `previous_ticket` so any superseded supervisor exits.
    pub(crate) fn replace_channel(&mut self) -> (WakeTicket, Arc<Notify>) {
        let next = Arc::new(Notify::new());
        let prev = std::mem::replace(&mut self.notify, Arc::clone(&next));
        (WakeTicket(prev), next)
    }

    /// Schedules the next reconnect attempt at `now_ms + delay`. Returns `true` if the deadline
    /// changed.
    pub(crate) fn schedule_retry(&mut self, now_ms: u64, delay: Duration) -> bool {
        let deadline = now_ms.saturating_add(delay.as_millis() as u64);
        let changed = self.next_retry_at != deadline;
        self.next_retry_at = deadline;
        changed
    }

    /// Clears any pending retry backoff deadline. Returns `true` if a non-zero deadline existed.
    pub(crate) fn clear_retry(&mut self) -> bool {
        let had = self.next_retry_at != 0;
        self.next_retry_at = 0;
        had
    }

    pub(crate) fn is_backed_off(&self, now_ms: u64) -> bool {
        self.next_retry_at > now_ms
    }

    pub(crate) fn retry_remaining(&self, now_ms: u64) -> Option<Duration> {
        (self.next_retry_at > now_ms)
            .then(|| Duration::from_millis(self.next_retry_at.saturating_sub(now_ms)))
    }

    pub(crate) fn pending_retry_at(&self) -> Option<u64> {
        (self.next_retry_at > 0).then_some(self.next_retry_at)
    }
}

/// Causality token captured before issuing a remote `app.state` RPC.
///
/// Captures both the ETag/cursor request inputs (`after_revision`, `if_none_match`) and the
/// pre-RPC cache/write generations so committing the reply can:
/// 1. Detect concurrent local non-cursor mutations (`local_cache_gen` / legacy `cache_gen`).
/// 2. Advance `full_snapshot_covered_write_gen` only up to `started_write_gen`, never past
///    remote writes that completed after this `app.state` request began.
#[derive(Clone, Debug)]
pub(crate) struct RefreshToken {
    after_revision: Value,
    if_none_match: String,
    before_cache_gen: u64,
    before_local_cache_gen: u64,
    started_write_gen: u64,
}

impl RefreshToken {
    pub(crate) fn after_revision(&self) -> &Value {
        &self.after_revision
    }

    pub(crate) fn if_none_match(&self) -> &str {
        &self.if_none_match
    }

    pub(crate) fn started_write_gen(&self) -> u64 {
        self.started_write_gen
    }
}

/// Typed bundle of inputs for applying a remote `app.state` response to a [`RemoteHostSlot`].
pub(crate) struct StateUpdate<'a> {
    pub(crate) data_dir: &'a Path,
    pub(crate) state_val: &'a Value,
    pub(crate) rtt_ms: Option<u64>,
    pub(crate) probe_val: Option<&'a Value>,
    pub(crate) preferred_topic: Option<&'static str>,
    pub(crate) fallback_marker: Option<&'a Value>,
    pub(crate) now_ms: u64,
    pub(crate) fs_durability: FsDurability,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApplyStateOutcome {
    pub(crate) emitted_topic: Option<&'static str>,
    pub(crate) stale_rejected: bool,
    pub(crate) needs_resync: bool,
    pub(crate) applied_full_snapshot: bool,
}

pub(crate) struct RefreshApplyOutcome {
    pub(crate) emitted_topic: Option<&'static str>,
    pub(crate) updated_entities: Option<BTreeMap<String, String>>,
    pub(crate) needs_resync: bool,
}

pub(crate) enum RefreshedErrorState {
    Unchanged {
        marker: Value,
        state_hash: Option<String>,
        server_id: Option<String>,
        home: Option<String>,
        notice: Option<Option<String>>,
    },
    Full {
        marker: Value,
        snapshot: Box<Snapshot>,
        state_hash: Option<String>,
    },
}

pub(crate) struct OutboxErrorRefreshPlan {
    pub(crate) refreshed_snapshot: Option<Snapshot>,
    marker_to_apply: Option<Value>,
    hash_to_apply: Option<Option<String>>,
    new_instance: bool,
}

pub(crate) struct OutboxStepCommit<'a> {
    pub(crate) data_dir: &'a Path,
    pub(crate) now_ms: u64,
    pub(crate) fs_durability: FsDurability,
    pub(crate) sync_succeeded: bool,
    pub(crate) global_env_fingerprint: Option<Option<String>>,
}

/// Owns a remote host's cached snapshot/config, cursor markers, and causality watermarks.
///
/// Invariant: all generation counters (`cache_gen`, `local_cache_gen`, `remote_write_gen`,
/// `full_snapshot_covered_write_gen`) are strictly private and advance only through validated
/// transitions on this type.
pub(crate) struct HostCacheCausality {
    cached: CachedHostData,
    cache_gen: u64,
    local_cache_gen: u64,
    remote_write_gen: u64,
    full_snapshot_covered_write_gen: u64,
    last_synced_at: Option<u64>,
    last_marker: Value,
    last_runtime_marker: Value,
    global_env_synced_fingerprint: Option<String>,
}

impl HostCacheCausality {
    pub(crate) fn load(data_dir: &Path, host_id: &str) -> Self {
        let mut cached = load_cache(data_dir, host_id).unwrap_or(CachedHostData {
            saved_at: 0,
            snapshot: Snapshot::default(),
            config: Config::default(),
            state_hash: None,
        });
        if cached.saved_at > 0 {
            cached.snapshot.register_host_entities(host_id);
        }
        let cached_at = (cached.saved_at > 0).then_some(cached.saved_at);
        let global_env_synced_fingerprint = load_global_env_sync_fingerprint(data_dir, host_id);
        Self {
            cached,
            cache_gen: 0,
            local_cache_gen: 0,
            remote_write_gen: 0,
            full_snapshot_covered_write_gen: 0,
            last_synced_at: cached_at,
            last_marker: Value::Null,
            last_runtime_marker: Value::Null,
            global_env_synced_fingerprint,
        }
    }

    pub(crate) fn snapshot(&self) -> &Snapshot {
        &self.cached.snapshot
    }

    #[cfg(test)]
    pub(crate) fn snapshot_mut(&mut self) -> &mut Snapshot {
        &mut self.cached.snapshot
    }

    #[cfg(test)]
    pub(crate) fn cache_gen(&self) -> u64 {
        self.cache_gen
    }

    pub(crate) fn config(&self) -> &Config {
        &self.cached.config
    }

    pub(crate) fn has_cached_data(&self) -> bool {
        self.cached.saved_at > 0
    }

    pub(crate) fn cached_at(&self) -> Option<u64> {
        (self.cached.saved_at > 0).then_some(self.cached.saved_at)
    }

    pub(crate) fn last_synced_at(&self) -> Option<u64> {
        self.last_synced_at.or_else(|| self.cached_at())
    }

    pub(crate) fn remote_write_gen(&self) -> u64 {
        self.remote_write_gen
    }

    pub(crate) fn full_snapshot_covered_write_gen(&self) -> u64 {
        self.full_snapshot_covered_write_gen
    }

    pub(crate) fn last_marker(&self) -> &Value {
        &self.last_marker
    }

    pub(crate) fn global_env_synced_fingerprint(&self) -> Option<&str> {
        self.global_env_synced_fingerprint.as_deref()
    }

    pub(crate) fn etag_if_none_match(&self) -> String {
        if self.cached.saved_at > 0 {
            self.cached
                .state_hash
                .clone()
                .unwrap_or_else(|| "*".to_owned())
        } else {
            "*".to_owned()
        }
    }

    /// Captures a [`RefreshToken`] snapshot of cursors and causality counters before starting a
    /// remote `app.state` request or initial session handshake.
    pub(crate) fn begin_refresh(&self) -> RefreshToken {
        let after_revision = if self.cached.saved_at == 0 {
            Value::Null
        } else {
            self.last_marker["revision"].clone()
        };
        RefreshToken {
            after_revision,
            if_none_match: self.etag_if_none_match(),
            before_cache_gen: self.cache_gen,
            before_local_cache_gen: self.local_cache_gen,
            started_write_gen: self.remote_write_gen,
        }
    }

    /// Advances `remote_write_gen` before any inline or subsequent `app.state` refresh starts,
    /// ensuring already-in-flight full snapshots cannot advance `full_snapshot_covered_write_gen`
    /// past this newly acknowledged write.
    pub(crate) fn record_remote_write(&mut self) {
        self.remote_write_gen = self.remote_write_gen.saturating_add(1);
    }

    pub(crate) fn advance_covered_write_gen(&mut self, started_write_gen: u64) {
        self.full_snapshot_covered_write_gen =
            self.full_snapshot_covered_write_gen.max(started_write_gen);
    }

    /// Returns `true` when an incoming `changed` `app.state` reply raced a local non-cursor
    /// cache mutation (config/env write or outbox receipt hydration) or a legacy server write.
    pub(crate) fn is_raced_by_local_mutation(
        &self,
        token: &RefreshToken,
        state_val: &Value,
    ) -> bool {
        let incoming_unchanged = state_val["unchanged"] == true;
        let incoming_changed = !incoming_unchanged
            && (state_val["changed"] == true || state_val.get("snapshot").is_some());
        incoming_changed
            && (self.local_cache_gen != token.before_local_cache_gen
                || (self.cache_gen != token.before_cache_gen
                    && parse_state_cursor(&state_val["revision"]).is_none()))
    }

    /// Returns `true` when `revision` is already covered by this host's cached full or runtime
    /// cursor (never short-circuiting explicit `"resync"` topics).
    pub(crate) fn is_cursor_covered(&self, topic: &str, revision: &Value) -> bool {
        topic != "resync"
            && (cursor_already_covered_by(revision, &self.last_marker["revision"])
                || (is_runtime_topic(topic)
                    && cursor_already_covered_by(revision, &self.last_runtime_marker["revision"])))
    }

    pub(crate) fn can_apply_runtime_delta(&self, topic: &str) -> bool {
        is_runtime_topic(topic) && self.has_cached_data()
    }

    /// Applies an immediate local cache patch for non-cursor configuration/env RPCs while
    /// advancing both `cache_gen` and `local_cache_gen` and clearing the ETag hash atomically.
    pub(crate) fn apply_local_config_write(&mut self, method: &str, res: &Value) {
        self.cache_gen = self.cache_gen.wrapping_add(1);
        self.local_cache_gen = self.local_cache_gen.wrapping_add(1);
        self.cached.state_hash = None;
        match method {
            "config.agents.save" | "agent.setup" => {
                if let Ok(cfg) = serde_json::from_value::<Config>(res.clone()) {
                    self.cached.config = cfg;
                }
            }
            "scheduler.configure" => {
                if let Ok(settings) = serde_json::from_value::<SchedulerSettings>(res.clone()) {
                    self.cached.config.scheduler = settings;
                }
            }
            "env.save" => {
                if let (Some(snap_key), Ok(env_meta)) = (
                    res["snapshot_key"].as_str(),
                    serde_json::from_value::<BTreeMap<String, EnvEntryMeta>>(res["env"].clone()),
                ) {
                    if env_meta.is_empty() {
                        self.cached.snapshot.scoped_env.remove(snap_key);
                    } else {
                        self.cached
                            .snapshot
                            .scoped_env
                            .insert(snap_key.to_owned(), env_meta);
                    }
                }
            }
            _ => {}
        }
    }

    /// Applies a lightweight `runtime.state` delta onto the cached snapshot and advances
    /// `last_runtime_marker` monotonically without altering full-snapshot causality watermarks.
    pub(crate) fn apply_runtime_state(
        &mut self,
        host_id: &str,
        rt: RuntimeState,
        latest_marker: &Value,
        now_ms: u64,
    ) {
        self.cached.snapshot.apply_runtime_state(rt);
        self.cached.state_hash = None;
        let active_agents = count_active_agents(&self.cached.snapshot, now_ms);
        if let Some(summary) = self.cached.snapshot.client.host_summaries.get_mut(host_id) {
            summary.active_agents = active_agents;
        }
        canban_notifications::reconcile_runtime_reminders_at(&mut self.cached.snapshot, now_ms);
        self.cached.snapshot.register_host_entities(host_id);
        self.last_synced_at = Some(now_ms);
        if !latest_marker["revision"].is_null()
            && !cursor_is_strictly_older(
                &self.last_runtime_marker["revision"],
                &latest_marker["revision"],
            )
        {
            self.last_runtime_marker = latest_marker.clone();
        }
    }

    /// Seeds initial markers from an unchanged `app.subscribe` handshake when no cursor was
    /// previously recorded.
    pub(crate) fn seed_initial_marker(&mut self, marker: &Value) {
        if self.last_marker["revision"].is_null() && !marker["revision"].is_null() {
            self.last_marker = marker.clone();
            self.last_runtime_marker = marker.clone();
        }
    }

    pub(crate) fn record_heartbeat_sync(&mut self, now_ms: u64) {
        self.last_synced_at = Some(now_ms);
    }

    /// Marks all cached pending actions as host-offline and returns whether any were open.
    pub(crate) fn mark_pending_actions_offline(&mut self) -> bool {
        let had_open_actions = self
            .cached
            .snapshot
            .pending_actions
            .iter()
            .any(|pa| pa.status.is_open());
        for pa in &mut self.cached.snapshot.pending_actions {
            pa.host_offline = true;
        }
        had_open_actions
    }

    /// Commits a mutated snapshot produced by an outbox replay step, preserving card revision
    /// monotonicity and updating cache generations, markers, and disk persistence atomically.
    pub(crate) fn commit_outbox_step(
        &mut self,
        host_id: &str,
        mut snap: Snapshot,
        plan: OutboxErrorRefreshPlan,
        commit: OutboxStepCommit<'_>,
    ) {
        if let Some(fp) = commit.global_env_fingerprint {
            self.global_env_synced_fingerprint = fp;
        }
        if !plan.new_instance {
            preserve_monotonic_card_revisions(&self.cached.snapshot, &mut snap);
        }
        snap.register_host_entities(host_id);
        self.cached.snapshot = snap;
        self.cache_gen = self.cache_gen.wrapping_add(1);
        if let Some(marker) = plan.marker_to_apply {
            if !marker["revision"].is_null() {
                self.last_marker = marker.clone();
                self.last_runtime_marker = marker;
            }
            if let Some(hash) = plan.hash_to_apply {
                self.cached.state_hash = hash;
            }
        } else if commit.sync_succeeded {
            self.local_cache_gen = self.local_cache_gen.wrapping_add(1);
            self.cached.state_hash = None;
        }
        self.cached.saved_at = commit.now_ms;
        save_cache_with_durability(commit.data_dir, host_id, &self.cached, commit.fs_durability);
    }

    /// Reconciles an error-triggered `app.state` refresh during outbox replay against cursor
    /// monotonicity rules, invoking `on_fresh_notice` when an unchanged non-stale refresh carries
    /// a notice update.
    fn prepare_outbox_error_refresh(
        &mut self,
        refreshed: Option<RefreshedErrorState>,
        on_fresh_notice: impl FnOnce(Option<String>),
    ) -> (Snapshot, OutboxErrorRefreshPlan) {
        let base_snap = self.cached.snapshot.clone();
        let plan = match refreshed {
            Some(RefreshedErrorState::Unchanged {
                marker,
                state_hash,
                notice,
                ..
            }) => {
                let stale = is_stale_snapshot_cursor(
                    &self.last_marker["revision"],
                    &self.cached.snapshot,
                    &marker["revision"],
                    None,
                );
                if !stale {
                    if let Some(h) = state_hash {
                        self.cached.state_hash = Some(h);
                    }
                    if let Some(n) = notice {
                        on_fresh_notice(n);
                    }
                    if !marker["revision"].is_null() {
                        self.last_marker = marker.clone();
                        self.last_runtime_marker = marker;
                    }
                }
                OutboxErrorRefreshPlan {
                    refreshed_snapshot: Some(self.cached.snapshot.clone()),
                    marker_to_apply: None,
                    hash_to_apply: None,
                    new_instance: false,
                }
            }
            Some(RefreshedErrorState::Full {
                marker: refreshed_marker,
                snapshot: refreshed_snap,
                state_hash: refreshed_hash,
            }) => {
                let stale = is_stale_snapshot_cursor(
                    &self.last_marker["revision"],
                    &self.cached.snapshot,
                    &refreshed_marker["revision"],
                    Some(&refreshed_snap),
                );
                if stale {
                    OutboxErrorRefreshPlan {
                        refreshed_snapshot: Some(self.cached.snapshot.clone()),
                        marker_to_apply: None,
                        hash_to_apply: None,
                        new_instance: false,
                    }
                } else {
                    let new_instance = cursor_changed_instance(
                        &self.last_marker["revision"],
                        &refreshed_marker["revision"],
                    );
                    OutboxErrorRefreshPlan {
                        refreshed_snapshot: Some(*refreshed_snap),
                        marker_to_apply: Some(refreshed_marker),
                        hash_to_apply: Some(refreshed_hash),
                        new_instance,
                    }
                }
            }
            None => OutboxErrorRefreshPlan {
                refreshed_snapshot: None,
                marker_to_apply: None,
                hash_to_apply: None,
                new_instance: false,
            },
        };
        (base_snap, plan)
    }

    fn apply_state_payload(
        &mut self,
        host_id: &str,
        update: &StateUpdate<'_>,
        was_connected: bool,
        notice_changed_check: impl FnOnce(bool) -> bool,
    ) -> ApplyStateOutcome {
        let state_val = update.state_val;
        let unchanged = state_val["unchanged"] == true;
        let changed =
            !unchanged && (state_val["changed"] == true || state_val.get("snapshot").is_some());
        let prev_marker = self.last_marker.clone();
        let mut next_marker = state_marker(state_val);
        if unchanged
            && next_marker["revision"].is_null()
            && let Some(fb) = update.fallback_marker
            && !fb["revision"].is_null()
        {
            next_marker = fb.clone();
        }
        let incoming_snap = if changed {
            parse_refreshed_snapshot(state_val, host_id)
        } else {
            None
        };
        let stale = is_stale_snapshot_cursor(
            &self.last_marker["revision"],
            &self.cached.snapshot,
            &next_marker["revision"],
            incoming_snap.as_ref(),
        );

        let notice_changed = notice_changed_check(stale);

        let mut applied_snapshot = false;
        if !stale {
            if unchanged {
                applied_snapshot = true;
                if let Some(hash) = extract_state_hash(state_val)
                    && self.cached.state_hash.as_deref() != Some(hash.as_str())
                {
                    self.cached.state_hash = Some(hash);
                    save_cache_with_durability(
                        update.data_dir,
                        host_id,
                        &self.cached,
                        update.fs_durability,
                    );
                }
            } else if changed {
                if let Some(snap) = incoming_snap {
                    self.cached.snapshot = snap;
                    applied_snapshot = true;
                }
                if let Ok(cfg) = serde_json::from_value::<Config>(state_val["config"].clone()) {
                    self.cached.config = cfg;
                }
                self.cached.state_hash = extract_state_hash(state_val)
                    .or_else(|| self.cached.snapshot.state_hash.clone());
                self.cache_gen = self.cache_gen.wrapping_add(1);
                self.cached.saved_at = update.now_ms;
                save_cache_with_durability(
                    update.data_dir,
                    host_id,
                    &self.cached,
                    update.fs_durability,
                );
            }
        }

        self.last_synced_at = Some(update.now_ms);
        if !stale && !next_marker["revision"].is_null() {
            self.last_marker = next_marker.clone();
            self.last_runtime_marker = next_marker.clone();
        }

        let emitted_topic =
            if !was_connected || update.preferred_topic == Some("resync") || notice_changed {
                Some("resync")
            } else if changed && !stale {
                Some(
                    if prev_marker["github_revision"] != self.last_marker["github_revision"] {
                        "github"
                    } else if let Some(topic) = update.preferred_topic {
                        topic
                    } else {
                        change_topic(true, &prev_marker, &self.last_marker)
                    },
                )
            } else {
                None
            };
        let needs_resync = stale
            && !cursor_is_strictly_older(&self.last_marker["revision"], &next_marker["revision"]);
        ApplyStateOutcome {
            emitted_topic,
            stale_rejected: stale,
            needs_resync,
            applied_full_snapshot: !stale && applied_snapshot,
        }
    }
}

/// Owns a remote host's live transport session, connection state, generation/epoch guards,
/// push-stream liveness, and RPC timeout streak tracking.
pub(crate) struct HostConnection {
    client: Option<Arc<ClientTransport>>,
    lease: ConnectionLease,
    terminal: Option<Arc<RemotePtyTransport>>,
    state: HostConnectionState,
    conn_gen: u64,
    supervisor_epoch: u64,
    reconnect_count: u32,
    heartbeat_timeouts: u64,
    push_stream_active: bool,
    last_heartbeat_at: Option<u64>,
    subscribe_heartbeat_timeout_ms: u64,
    consecutive_rpc_timeouts: AtomicU32,
}

impl HostConnection {
    pub(crate) fn new(enabled: bool, cached_at: Option<u64>) -> Self {
        let initial_state = if enabled {
            HostConnectionState::Connecting
        } else {
            HostConnectionState::Offline {
                error: "Disabled".to_owned(),
                cached_at,
            }
        };
        Self {
            client: None,
            lease: ConnectionLease::none(),
            terminal: None,
            state: initial_state,
            conn_gen: 0,
            supervisor_epoch: 0,
            reconnect_count: 0,
            heartbeat_timeouts: 0,
            push_stream_active: false,
            last_heartbeat_at: None,
            subscribe_heartbeat_timeout_ms: 45_000,
            consecutive_rpc_timeouts: AtomicU32::new(0),
        }
    }

    pub(crate) fn client(&self) -> Option<&Arc<ClientTransport>> {
        self.client.as_ref()
    }

    pub(crate) fn client_cloned(&self) -> Option<Arc<ClientTransport>> {
        self.client.clone()
    }

    pub(crate) fn client_with_gen(&self) -> Option<(Arc<ClientTransport>, u64)> {
        self.client.clone().map(|c| (c, self.conn_gen))
    }

    pub(crate) fn has_client(&self) -> bool {
        self.client.is_some()
    }

    pub(crate) fn state(&self) -> &HostConnectionState {
        &self.state
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.state.is_connected()
    }

    pub(crate) fn is_halted(&self) -> bool {
        is_halted_connection_state(&self.state)
    }

    pub(crate) fn is_updating(&self) -> bool {
        self.state.is_updating()
    }

    pub(crate) fn conn_gen(&self) -> u64 {
        self.conn_gen
    }

    pub(crate) fn supervisor_epoch(&self) -> u64 {
        self.supervisor_epoch
    }

    pub(crate) fn reconnect_count(&self) -> u32 {
        self.reconnect_count
    }

    pub(crate) fn heartbeat_timeouts(&self) -> u64 {
        self.heartbeat_timeouts
    }

    pub(crate) fn push_stream_active(&self) -> bool {
        self.push_stream_active
    }

    pub(crate) fn has_transport(&self) -> bool {
        self.client.is_some()
    }

    pub(crate) fn terminal_transport(&self) -> Option<Arc<dyn PtyTransport>> {
        self.terminal
            .as_ref()
            .map(|t| Arc::clone(t) as Arc<dyn PtyTransport>)
    }

    pub(crate) fn is_live_push_session(&self, conn_gen: u64) -> bool {
        self.conn_gen == conn_gen && self.push_stream_active
    }

    pub(crate) fn is_active_session(&self, epoch: u64, conn_gen: u64) -> bool {
        self.supervisor_epoch == epoch && self.conn_gen == conn_gen && self.client.is_some()
    }

    pub(crate) fn bump_supervisor_epoch(&mut self) -> u64 {
        self.supervisor_epoch = self.supervisor_epoch.wrapping_add(1);
        self.supervisor_epoch
    }

    pub(crate) fn increment_reconnect_count(&mut self) {
        self.reconnect_count = self.reconnect_count.saturating_add(1);
    }

    /// Sets `state` directly without tearing down or advancing `conn_gen`. Returns `true` if
    /// `state` changed.
    pub(crate) fn set_state(&mut self, next_state: HostConnectionState) -> bool {
        let changed = self.state != next_state;
        self.state = next_state;
        changed
    }

    /// Installs an established transport, lease, and remote PTY transport on this slot.
    pub(crate) fn mark_connected(
        &mut self,
        transport: Arc<ClientTransport>,
        lease: ConnectionLease,
        runtime_handle: tokio::runtime::Handle,
    ) {
        canban_sync::dst_assert!(
            self.client.is_none() && self.terminal.is_none(),
            "installed a new transport over a live one (previous connection leaked, conn_gen={})",
            self.conn_gen
        );
        self.terminal = Some(Arc::new(RemotePtyTransport::new(
            Arc::clone(&transport),
            runtime_handle,
        )));
        self.lease = lease;
        self.client = Some(transport);
    }

    /// Updates `HostConnectionState::Connected` metadata from a handshake probe or refreshes RTT.
    pub(crate) fn apply_probe_or_rtt(&mut self, probe_val: Option<&Value>, rtt_ms: Option<u64>) {
        if let Some(probe) = probe_val {
            let api_version = probe["api_version"].as_u64().unwrap_or(0) as u32;
            let version = probe["build"]["version"]
                .as_str()
                .or_else(|| probe["version"].as_str())
                .unwrap_or("unknown")
                .to_owned();
            let platform = probe["build"]["platform"]
                .as_str()
                .or_else(|| probe["platform"].as_str())
                .unwrap_or("unknown")
                .to_owned();
            self.state = HostConnectionState::Connected {
                rtt_ms: rtt_ms.unwrap_or(0),
                api_version,
                version,
                platform,
            };
        } else if let HostConnectionState::Connected {
            rtt_ms: ref mut prev_rtt,
            ..
        } = self.state
            && let Some(rtt) = rtt_ms
        {
            *prev_rtt = rtt;
        }
    }

    /// Closes any active transport, drops lease/PTY/push liveness, resets RPC timeout streak,
    /// advances `conn_gen`, and transitions to `next_state`. Returns `true` if a live transport
    /// was closed.
    pub(crate) fn clear_connection(&mut self, next_state: HostConnectionState) -> bool {
        let was_connected = if let Some(client) = self.client.take() {
            client.close();
            self.reconnect_count = self.reconnect_count.saturating_add(1);
            true
        } else {
            false
        };
        self.lease = ConnectionLease::none();
        self.terminal = None;
        self.push_stream_active = false;
        self.last_heartbeat_at = None;
        self.consecutive_rpc_timeouts.store(0, Ordering::SeqCst);
        self.state = next_state;
        self.conn_gen = self.conn_gen.wrapping_add(1);
        canban_sync::dst_assert!(
            self.client.is_none()
                && self.terminal.is_none()
                && !self.push_stream_active
                && !self.is_live_push_session(self.conn_gen),
            "connection drop left live transport/terminal/push session behind (conn_gen={})",
            self.conn_gen
        );
        was_connected
    }

    /// Detaches transport and lease handles during `MultiHostClient::drop` so callers can close
    /// transports and release leases after releasing the `hosts` lock.
    pub(crate) fn detach_for_drop(&mut self) -> (Option<Arc<ClientTransport>>, ConnectionLease) {
        self.terminal = None;
        let lease = std::mem::replace(&mut self.lease, ConnectionLease::none());
        let client = self.client.take();
        (client, lease)
    }

    pub(crate) fn activate_push_stream(
        &mut self,
        conn_gen: u64,
        now_ms: u64,
        hb_timeout_ms: u64,
    ) -> bool {
        if self.conn_gen != conn_gen {
            return false;
        }
        self.push_stream_active = true;
        self.last_heartbeat_at = Some(now_ms);
        self.subscribe_heartbeat_timeout_ms = hb_timeout_ms;
        true
    }

    pub(crate) fn deactivate_push_stream(&mut self, conn_gen: u64) {
        if self.conn_gen == conn_gen {
            self.push_stream_active = false;
        }
    }

    pub(crate) fn record_heartbeat(&mut self, conn_gen: u64, now_ms: u64) -> bool {
        if self.conn_gen != conn_gen {
            return false;
        }
        self.last_heartbeat_at = Some(now_ms);
        true
    }

    pub(crate) fn record_heartbeat_timeout(&mut self, conn_gen: u64) {
        if self.conn_gen == conn_gen {
            self.heartbeat_timeouts += 1;
        }
    }

    pub(crate) fn record_rpc_success(&self, client_gen: u64) {
        if self.conn_gen == client_gen {
            self.consecutive_rpc_timeouts.store(0, Ordering::SeqCst);
        }
    }

    pub(crate) fn reset_rpc_timeouts(&self) {
        self.consecutive_rpc_timeouts.store(0, Ordering::SeqCst);
    }

    /// Allows a single isolated RPC timeout to preserve a healthy connection when an active push
    /// stream has received a heartbeat within `subscribe_heartbeat_timeout_ms`. A second
    /// consecutive RPC timeout forces disconnect and reconnect.
    pub(crate) fn should_keep_on_rpc_timeout(&self, client_gen: u64, now_ms: u64) -> bool {
        self.conn_gen == client_gen
            && self.push_stream_active
            && self
                .last_heartbeat_at
                .is_some_and(|hb| now_ms.saturating_sub(hb) <= self.subscribe_heartbeat_timeout_ms)
            && self.consecutive_rpc_timeouts.fetch_add(1, Ordering::SeqCst) == 0
    }
}

/// Async handle acquired outside the `hosts` lock to serialize per-host outbox drain passes.
pub(crate) struct OutboxDrainHandle {
    draining: Arc<tokio::sync::Mutex<()>>,
    draining_active: Arc<AtomicBool>,
}

/// RAII guard holding the per-host outbox drain lock and automatically clearing
/// `draining_active` before the mutex is released.
pub(crate) struct OutboxDrainGuard {
    _lock: OwnedMutexGuard<()>,
    draining_active: Arc<AtomicBool>,
}

impl OutboxDrainHandle {
    pub(crate) async fn acquire(self) -> OutboxDrainGuard {
        let lock = self.draining.lock_owned().await;
        self.draining_active.store(true, Ordering::SeqCst);
        OutboxDrainGuard {
            _lock: lock,
            draining_active: self.draining_active,
        }
    }
}

impl Drop for OutboxDrainGuard {
    fn drop(&mut self) {
        self.draining_active.store(false, Ordering::SeqCst);
    }
}

/// Owns a remote host's durable offline mutation `Outbox`, `ReadCache`, and drain serializer.
pub(crate) struct HostOutboxCoordinator {
    outbox: Arc<Mutex<Outbox>>,
    reads: Arc<Mutex<ReadCache>>,
    draining: Arc<tokio::sync::Mutex<()>>,
    draining_active: Arc<AtomicBool>,
}

impl HostOutboxCoordinator {
    pub(crate) fn open(
        data_dir: &Path,
        host_id: &str,
        read_cache_budget: u64,
        fs_durability: FsDurability,
        failpoints: Option<Arc<Failpoints>>,
    ) -> Self {
        let outbox = Outbox::load_with_durability_and_failpoints(
            outbox_path(data_dir, host_id),
            fs_durability,
            failpoints,
        );
        let reads = ReadCache::open_with_durability(
            reads_dir(data_dir, host_id),
            read_cache_budget,
            fs_durability,
        );
        Self {
            outbox: Arc::new(Mutex::new(outbox)),
            reads: Arc::new(Mutex::new(reads)),
            draining: Arc::new(tokio::sync::Mutex::new(())),
            draining_active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn lock_outbox(&self) -> MutexGuard<'_, Outbox> {
        self.outbox.lock().unwrap()
    }

    pub(crate) fn outbox_arc(&self) -> Arc<Mutex<Outbox>> {
        Arc::clone(&self.outbox)
    }

    pub(crate) fn lock_reads(&self) -> MutexGuard<'_, ReadCache> {
        self.reads.lock().unwrap()
    }

    pub(crate) fn reads_arc(&self) -> Arc<Mutex<ReadCache>> {
        Arc::clone(&self.reads)
    }

    pub(crate) fn set_failpoints(&self, failpoints: Option<Arc<Failpoints>>) {
        self.outbox.lock().unwrap().set_failpoints(failpoints);
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining_active.load(Ordering::SeqCst)
    }

    pub(crate) fn prepare_drain(&self) -> OutboxDrainHandle {
        OutboxDrainHandle {
            draining: Arc::clone(&self.draining),
            draining_active: Arc::clone(&self.draining_active),
        }
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        let outbox = self.outbox.lock().unwrap();
        (outbox.pending_count(), outbox.conflict_count())
    }

    /// Read-only leak probe over the outbox, read cache, and drain flag.
    pub(crate) fn leak_probe(&self, host_id: &str) -> crate::multi_host::HostLeakProbe {
        let outbox = self.outbox.lock().unwrap();
        let mut p = crate::multi_host::HostLeakProbe {
            host_id: host_id.to_owned(),
            outbox_len: outbox.ops.len(),
            draining: self.is_draining(),
            ..Default::default()
        };
        for op in &outbox.ops {
            match op.state {
                MutationState::Queued => p.outbox_queued += 1,
                MutationState::InFlight => p.outbox_in_flight += 1,
                MutationState::Conflict { .. } => p.outbox_conflict += 1,
                MutationState::Failed { .. } => p.outbox_failed += 1,
            }
        }
        drop(outbox);
        let (entries, resident, bytes, budget) = self.reads.lock().unwrap().leak_probe();
        p.read_cache_entries = entries;
        p.read_cache_resident = resident;
        p.read_cache_bytes = bytes;
        p.read_cache_budget = budget;
        p
    }

    pub(crate) fn clone_ops(&self) -> Vec<Mutation> {
        self.outbox.lock().unwrap().ops.clone()
    }

    pub(crate) fn has_pending_chat_thread_create(&self, thread_id: &str) -> bool {
        self.outbox
            .lock()
            .unwrap()
            .ops
            .iter()
            .any(|m| m.card_id == thread_id && m.kind == MutationKind::ChatThreadCreate)
    }

    pub(crate) fn has_pending_create(&self, card_id: &str) -> bool {
        self.outbox
            .lock()
            .unwrap()
            .ops
            .iter()
            .any(|m| m.card_id == card_id && m.kind == MutationKind::CreateCard)
    }

    pub(crate) fn has_pending_card_ops(&self, card_id: &str) -> bool {
        self.outbox.lock().unwrap().ops.iter().any(|m| {
            m.card_id == card_id
                && matches!(
                    m.kind,
                    MutationKind::CreateCard
                        | MutationKind::UpdateCard
                        | MutationKind::MoveCard
                        | MutationKind::ResolveCard
                )
        })
    }

    pub(crate) fn has_pending_ops_for_entity(&self, method: &str, params: &Value) -> bool {
        let ob = self.outbox.lock().unwrap();
        canban_sync::has_pending_ops_for_entity(&ob, method, params)
    }

    pub(crate) fn has_entity_in_outbox(&self, candidate: &str) -> bool {
        self.outbox
            .lock()
            .unwrap()
            .ops
            .iter()
            .any(|m| m.card_id == candidate)
    }

    pub(crate) fn has_thread_or_card_in_outbox(
        &self,
        tid: &str,
        raw_tid: &str,
        raw_card_id: Option<&str>,
    ) -> bool {
        self.outbox.lock().unwrap().ops.iter().any(|m| {
            m.card_id == tid
                || canban_types::unqualified_entity_id(&m.card_id) == raw_tid
                || raw_card_id.is_some_and(|cid| {
                    m.card_id == cid || canban_types::unqualified_entity_id(&m.card_id) == cid
                })
        })
    }
}

/// Per-remote-host state slot owned under `MultiHostClient::hosts`.
pub(crate) struct RemoteHostSlot {
    pub(crate) saved: SavedHost,
    pub(crate) conn: HostConnection,
    pub(crate) cache: HostCacheCausality,
    pub(crate) wake: HostWakeControl,
    pub(crate) sync: HostOutboxCoordinator,
    pub(crate) home: String,
    pub(crate) notice: Option<String>,
    pub(crate) updating: bool,
}

impl RemoteHostSlot {
    pub(crate) fn from_saved(
        saved: SavedHost,
        data_dir: &Path,
        read_cache_budget: u64,
        fs_durability: FsDurability,
        failpoints: Option<Arc<Failpoints>>,
    ) -> Self {
        let cache = HostCacheCausality::load(data_dir, &saved.id);
        let conn = HostConnection::new(saved.enabled, cache.cached_at());
        let sync = HostOutboxCoordinator::open(
            data_dir,
            &saved.id,
            read_cache_budget,
            fs_durability,
            failpoints,
        );
        Self {
            saved,
            conn,
            cache,
            wake: HostWakeControl::new(),
            sync,
            home: String::new(),
            notice: None,
            updating: false,
        }
    }

    pub(crate) fn is_active_session(&self, epoch: u64, conn_gen: u64) -> bool {
        self.saved.enabled && !self.updating && self.conn.is_active_session(epoch, conn_gen)
    }

    pub(crate) fn can_schedule_retry(&self, epoch: u64) -> bool {
        self.saved.enabled
            && self.conn.supervisor_epoch() == epoch
            && !self.conn.has_client()
            && !self.updating
            && !self.conn.is_halted()
    }

    pub(crate) fn summary(&self, now_ms: u64) -> HostSummary {
        let (pending_mutations, sync_conflicts) = self.sync.counts();
        let active_agents = count_active_agents(self.cache.snapshot(), now_ms);
        let server_pubkey_fingerprint = match &self.saved.transport {
            HostTransport::Tcp { server_pubkey, .. } => {
                server_pubkey.as_deref().and_then(pubkey_b64_fingerprint)
            }
            _ => None,
        };
        HostSummary {
            id: self.saved.id.clone(),
            name: self.saved.name.clone(),
            is_local: matches!(self.saved.transport, HostTransport::Local)
                || self.saved.id == "local",
            transport_label: self.saved.transport.label().to_owned(),
            endpoint_label: self.saved.transport.endpoint_display(),
            ssh_target: self
                .saved
                .ssh_target
                .clone()
                .or_else(|| match &self.saved.transport {
                    HostTransport::Ssh { target, .. } => Some(target.clone()),
                    _ => None,
                }),
            server_id: self.saved.server_id.clone(),
            server_pubkey_fingerprint,
            connection: self.conn.state().clone(),
            active_agents,
            max_agents: self.cache.config().scheduler.max_agents,
            project_count: self.cache.snapshot().projects.len(),
            reconnect_count: self.conn.reconnect_count(),
            last_synced_at: self.cache.last_synced_at(),
            pending_mutations,
            sync_conflicts,
            next_retry_at: self.wake.pending_retry_at().filter(|_| {
                !self.conn.has_client() && self.saved.enabled && !self.conn.is_halted()
            }),
        }
    }

    /// Closes any active connection and enforces cross-owner teardown invariants:
    /// clears stale wake flags and clears retry backoff if the host is halted or disabled.
    pub(crate) fn clear_connection(&mut self, next_state: HostConnectionState) -> bool {
        let was_connected = self.conn.clear_connection(next_state);
        self.wake.clear_flags();
        if self.conn.is_halted() || !self.saved.enabled {
            self.wake.clear_retry();
        }
        was_connected
    }

    /// Applies an `app.state` payload (handshake or direct refresh) to this slot, updating
    /// metadata, cached state, connection probe/RTT, and optional full-snapshot write watermark.
    pub(crate) fn apply_state(
        &mut self,
        update: StateUpdate<'_>,
        started_write_gen: Option<u64>,
    ) -> ApplyStateOutcome {
        let state_val = update.state_val;
        let was_connected = self.conn.is_connected();

        if let Some(sid) = state_val["server_id"]
            .as_str()
            .or_else(|| update.probe_val.and_then(|p| p["server_id"].as_str()))
            && !sid.is_empty()
        {
            self.saved.server_id = Some(sid.to_owned());
        }
        if let Some(home) = state_val["home"].as_str() {
            self.home = home.to_owned();
        }

        let prev_notice = self.notice.clone();
        let notice_slot = &mut self.notice;
        let outcome =
            self.cache
                .apply_state_payload(&self.saved.id, &update, was_connected, |stale| {
                    if !stale {
                        if let Some(notice) = state_val["notice"].as_str() {
                            *notice_slot = (!notice.trim().is_empty()).then(|| notice.to_owned());
                        } else if state_val.get("notice").is_some_and(Value::is_null) {
                            *notice_slot = None;
                        }
                    }
                    !stale && *notice_slot != prev_notice
                });

        self.conn
            .apply_probe_or_rtt(update.probe_val, update.rtt_ms);

        if outcome.applied_full_snapshot
            && let Some(write_gen) = started_write_gen
        {
            self.cache.advance_covered_write_gen(write_gen);
        }
        outcome
    }

    /// Applies an in-flight `app.state` response guarded by `token` against concurrent local
    /// cache mutations and advances `full_snapshot_covered_write_gen` up to `token`'s watermark.
    pub(crate) fn apply_refreshed_state(
        &mut self,
        token: &RefreshToken,
        update: StateUpdate<'_>,
    ) -> RefreshApplyOutcome {
        self.conn.reset_rpc_timeouts();
        if self.updating || !self.saved.enabled {
            return RefreshApplyOutcome {
                emitted_topic: None,
                updated_entities: None,
                needs_resync: false,
            };
        }
        if self
            .cache
            .is_raced_by_local_mutation(token, update.state_val)
        {
            return RefreshApplyOutcome {
                emitted_topic: None,
                updated_entities: None,
                needs_resync: true,
            };
        }
        let outcome = self.apply_state(update, Some(token.started_write_gen()));
        let updated_entities = (!outcome.stale_rejected && outcome.emitted_topic.is_some())
            .then(|| self.cache.snapshot().client.entity_hosts.clone());
        RefreshApplyOutcome {
            emitted_topic: outcome.emitted_topic,
            updated_entities,
            needs_resync: outcome.needs_resync,
        }
    }

    /// Reconciles an error-triggered `app.state` refresh during outbox replay against the slot's
    /// cursor monotonicity rules before `canban_sync::replay::finish_step` runs.
    pub(crate) fn prepare_outbox_error_refresh(
        &mut self,
        refreshed: Option<RefreshedErrorState>,
    ) -> (Snapshot, OutboxErrorRefreshPlan) {
        if let Some(RefreshedErrorState::Unchanged {
            server_id, home, ..
        }) = &refreshed
        {
            if let Some(sid) = server_id {
                self.saved.server_id = Some(sid.clone());
            }
            if let Some(h) = home {
                self.home = h.clone();
            }
        }
        let notice_slot = &mut self.notice;
        self.cache.prepare_outbox_error_refresh(refreshed, |n| {
            *notice_slot = n;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canban_types::{HostTransport, Workflow};
    use serde_json::json;

    const TEST_READ_CACHE_BUDGET: u64 = 20 * 1024 * 1024;

    fn make_test_snapshot_with_card(card_id: &str, title: &str, revision: u64) -> Snapshot {
        let mut snap = Snapshot::default();
        snap.projects.push(
            serde_json::from_value(json!({
                "id": "p-mono",
                "name": "Mono Project",
                "directory": "/srv/mono",
                "workflow": Workflow::default(),
                "created_at": 1000,
            }))
            .unwrap(),
        );
        snap.cards.push(
            serde_json::from_value(json!({
                "id": card_id,
                "project_id": "p-mono",
                "number": 1,
                "title": title,
                "body": "Body",
                "stage": "backlog",
                "revision": revision,
                "created_at": 1000,
            }))
            .unwrap(),
        );
        snap
    }

    #[test]
    fn snapshot_cursor_monotonicity_and_restart_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedHost {
            id: "remote-mono".into(),
            name: "Mono Host".into(),
            transport: HostTransport::Tcp {
                addr: "127.0.0.1:7680".into(),
                server_pubkey: None,
                tailscale_auth: false,
            },
            ssh_target: None,
            server_id: Some("srv-mono".into()),
            enabled: true,
            added_at: 1000,
        };
        let mut slot = RemoteHostSlot::from_saved(
            saved,
            dir.path(),
            TEST_READ_CACHE_BUDGET,
            FsDurability::Full,
            None,
        );
        assert_eq!(slot.cache.cache_gen(), 0);

        // Uninitialized / malformed cursors must never block initial snapshot application.
        let snap_rev1 = make_test_snapshot_with_card("c-1", "Rev 1", 1);
        assert!(!is_stale_snapshot_cursor(
            &Value::Null,
            slot.cache.snapshot(),
            &json!(["srv-mono", "inst-1", 1, 1, 0]),
            Some(&snap_rev1),
        ));
        assert!(!is_stale_snapshot_cursor(
            &json!(["", "inst-1", 99, 99, 0]),
            &snap_rev1,
            &json!(["srv-mono", "inst-1", 1, 1, 0]),
            Some(&snap_rev1),
        ));
        assert!(!is_stale_snapshot_cursor(
            &json!([0, "inst-1", 99, 99, 0]),
            &snap_rev1,
            &json!(["srv-mono", "inst-1", 1, 1, 0]),
            Some(&snap_rev1),
        ));

        // 1. Apply rev 3 (cursor changes=12, state_revision=3).
        let state_rev3 = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 12, 3, 100],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Rev 3", 3),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let probe = json!({
            "server_id": "srv-mono",
            "api_version": 90,
            "version": "test",
            "platform": "macos",
        });
        let out1 = slot.apply_state(
            StateUpdate {
                data_dir: dir.path(),
                state_val: &state_rev3,
                rtt_ms: Some(5),
                probe_val: Some(&probe),
                preferred_topic: None,
                fallback_marker: None,
                now_ms: 1001,
                fs_durability: FsDurability::Full,
            },
            None,
        );
        assert!(!out1.stale_rejected);
        assert!(!out1.needs_resync);
        assert_eq!(slot.cache.cache_gen(), 1);
        assert_eq!(slot.cache.snapshot().cards[0].revision, 3);
        assert_eq!(slot.cache.snapshot().cards[0].title, "Rev 3");
        assert_eq!(
            slot.cache.last_marker()["revision"],
            json!(["srv-mono", "inst-1", 12, 3, 100])
        );

        // 2. Out-of-order older cursor on same `(identity, state_instance)` (rev 2, cursor 10/2)
        // must be rejected without mutating snapshot, marker, or cache_gen.
        let state_rev2_stale = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 10, 2, 90],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Stale Rev 2", 2),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out2 = slot.apply_state(
            StateUpdate {
                data_dir: dir.path(),
                state_val: &state_rev2_stale,
                rtt_ms: Some(4),
                probe_val: None,
                preferred_topic: None,
                fallback_marker: None,
                now_ms: 1002,
                fs_durability: FsDurability::Full,
            },
            None,
        );
        assert!(out2.stale_rejected);
        assert!(!out2.needs_resync);
        assert_eq!(out2.emitted_topic, None);
        assert_eq!(slot.cache.cache_gen(), 1);
        assert_eq!(slot.cache.snapshot().cards[0].revision, 3);
        assert_eq!(slot.cache.snapshot().cards[0].title, "Rev 3");
        assert_eq!(
            slot.cache.last_marker()["revision"],
            json!(["srv-mono", "inst-1", 12, 3, 100])
        );

        // 3. Tied cursor (or cursor ahead of stale last_marker) that regresses card revision
        // (e.g., after local write-receipt hydration bumped card to rev 4) must be rejected and
        // request a resync.
        slot.cache.snapshot_mut().cards[0].revision = 4;
        slot.cache.snapshot_mut().cards[0].title = "Hydrated Rev 4".into();
        let state_tied_regressing = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 12, 3, 100],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Regressing Rev 3", 3),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out3 = slot.apply_state(
            StateUpdate {
                data_dir: dir.path(),
                state_val: &state_tied_regressing,
                rtt_ms: Some(4),
                probe_val: None,
                preferred_topic: None,
                fallback_marker: None,
                now_ms: 1003,
                fs_durability: FsDurability::Full,
            },
            None,
        );
        assert!(out3.stale_rejected);
        assert!(out3.needs_resync);
        assert_eq!(slot.cache.snapshot().cards[0].revision, 4);
        assert_eq!(slot.cache.snapshot().cards[0].title, "Hydrated Rev 4");

        // 4. Tied cursor with non-regressing card revision (e.g., mock server with static cursor)
        // must still be accepted.
        let state_tied_advancing = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-1", 12, 3, 100],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Rev 5", 5),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out4 = slot.apply_state(
            StateUpdate {
                data_dir: dir.path(),
                state_val: &state_tied_advancing,
                rtt_ms: Some(4),
                probe_val: None,
                preferred_topic: None,
                fallback_marker: None,
                now_ms: 1004,
                fs_durability: FsDurability::Full,
            },
            None,
        );
        assert!(!out4.stale_rejected);
        assert_eq!(slot.cache.cache_gen(), 2);
        assert_eq!(slot.cache.snapshot().cards[0].revision, 5);

        // 5. Server reboot (`state_instance` changed to `inst-2`, counters reset to 1/1) MUST
        // replace `slot.cache.snapshot()` and `slot.cache.last_marker()`.
        let state_post_reboot = json!({
            "changed": true,
            "revision": ["srv-mono", "inst-2", 1, 1, 0],
            "github_revision": 0,
            "server_id": "srv-mono",
            "snapshot": make_test_snapshot_with_card("c-1", "Post Reboot", 1),
            "config": Config::default(),
            "home": "/srv/mono",
        });
        let out5 = slot.apply_state(
            StateUpdate {
                data_dir: dir.path(),
                state_val: &state_post_reboot,
                rtt_ms: Some(3),
                probe_val: None,
                preferred_topic: None,
                fallback_marker: None,
                now_ms: 1005,
                fs_durability: FsDurability::Full,
            },
            None,
        );
        assert!(!out5.stale_rejected);
        assert_eq!(slot.cache.cache_gen(), 3);
        assert_eq!(slot.cache.snapshot().cards[0].revision, 1);
        assert_eq!(slot.cache.snapshot().cards[0].title, "Post Reboot");
        assert_eq!(
            slot.cache.last_marker()["revision"],
            json!(["srv-mono", "inst-2", 1, 1, 0])
        );

        // 6. `preserve_monotonic_card_revisions` blocks idempotent replay rev regression.
        let current_rev3 = make_test_snapshot_with_card("c-1", "Current Rev 3", 3);
        let mut replay_rev2 = make_test_snapshot_with_card("c-1", "Old Replay Rev 2", 2);
        preserve_monotonic_card_revisions(&current_rev3, &mut replay_rev2);
        assert_eq!(replay_rev2.cards[0].revision, 3);
        assert_eq!(replay_rev2.cards[0].title, "Current Rev 3");
    }
}
