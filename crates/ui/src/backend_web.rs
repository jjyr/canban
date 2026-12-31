//! Production browser WASM backend (`#[cfg(target_arch = "wasm32")]`) delegating WebSocket
//! lifecycle, typed HTTP/auth transport, and local preferences to the unified
//! [`crate::web_engine::WebClientEngine<WasmWebHost>`] and offline outbox / read-cache /
//! snapshot projection to [`crate::web_sync::WebSyncEngine`] (`canban-sync`).
//!
//! Keeps only thin browser/DOM/nsh signal bridges, IndexedDB persistence, and Web Push / PWA hooks.

#![cfg(target_arch = "wasm32")]

pub use crate::web_engine::{WebRpcError, WebSessionStatus, WsConnectionState};
pub use crate::web_host_wasm::{install_root_owner, now_ms};
use crate::{
    backend::BackendEvent,
    web_engine::{
        AUTH_HTTP_TIMEOUT_MS, StorageWriteError, WEB_SESSION_PREFS_STORAGE_KEY, WebClientEngine,
        WebHost as _, WebHttpRequest, WsAction, extract_http_error_message, into_anyhow_rpc_error,
    },
    web_host_wasm::{
        CancelOnDrop, WasmWebHost, cached_origin, foreground, online, parse_storage_write_error,
        replace_online, run_in_root_owner, set_foreground, set_timeout_root, spawn_root,
    },
    web_sync::{
        DEGRADED_IN_FLIGHT_MS, MAX_CONCURRENT_OUTBOX_IN_FLIGHT, PendingReplay, QuotaEvictionStep,
        WEB_ACP_RUNTIMES_STORAGE_KEY, WEB_DRAFTS_STORAGE_KEY, WEB_SNAPSHOT_STORAGE_KEY,
        WebSyncEngine, WsReconnectPlan, build_outbox_replay_events,
    },
};
use anyhow::{Context, Result, anyhow};
use canban_sync::QueueDecision;
use canban_types::{
    AppEvent, ChatDeltaPatch, Config, HostConnectionState, HostSummary, ReconnectCoalescer,
    RuntimeState, Snapshot, SyncAction, SyncItemView,
};
use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
};

const LOGOUT_HTTP_TIMEOUT_MS: u64 = 2_000;
const DRAFTS_PERSIST_DEBOUNCE_MS: u64 = 300;
const ACP_RUNTIMES_PERSIST_DEBOUNCE_MS: u64 = 300;
const WEB_OUTBOX_STORAGE_KEY: &str = "canban_web_outbox_v2";
const WEB_READ_CACHE_STORAGE_KEY: &str = "canban_web_read_cache_v2";
const WEB_CACHED_SESSION_STORAGE_KEY: &str = "canban_web_cached_session_v1";
const WEB_LOGGED_OUT_STORAGE_KEY: &str = "canban_web_logged_out_v1";
const LEGACY_CHAT_OUTBOX_STORAGE_KEY: &str = "canban_chat_outbox_v1";
const LEGACY_CHAT_CACHE_STORAGE_KEY: &str = "canban_chat_cache_v1";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedWebSession {
    pub session_id: String,
    #[serde(default)]
    pub host_name: Option<String>,
    #[serde(default)]
    pub verified_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickedWebImage {
    pub name: String,
    pub media_type: String,
    pub data_base64: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPushStatus {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub permission: String,
    #[serde(default)]
    pub subscribed: bool,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub standalone: bool,
    #[serde(default)]
    pub secure_context: bool,
    #[serde(default)]
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct WebPushTestResult {
    #[serde(default)]
    delivered: u64,
    #[serde(default)]
    pruned: u64,
    #[serde(default)]
    failed: u64,
    #[serde(default)]
    last_error: Option<String>,
}

enum FlushSignal {
    Done(PendingReplay, std::result::Result<Value, RpcCallError>),
    Wake,
}

enum RpcCallError {
    Unauthorized,
    Transport(String),
    Server(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncSlot {
    Outbox = 0,
    Cache = 1,
    Snapshot = 2,
    Drafts = 3,
    AcpRuntimes = 4,
}

impl SyncSlot {
    const COUNT: usize = 5;
    const ALL: [Self; Self::COUNT] = [
        Self::Outbox,
        Self::Cache,
        Self::Snapshot,
        Self::Drafts,
        Self::AcpRuntimes,
    ];
    /// Persistence drain priority: Outbox first (never dropped), then Snapshot,
    /// Drafts, AcpRuntimes, and finally ReadCache.
    const PERSIST_PRIORITY: [Self; Self::COUNT] = [
        Self::Outbox,
        Self::Snapshot,
        Self::Drafts,
        Self::AcpRuntimes,
        Self::Cache,
    ];

    const fn index(self) -> usize {
        self as usize
    }

    /// Whether a slot may be persisted before its initial IndexedDB load finishes.
    ///
    /// `Snapshot` is authoritative from the live server, so persisting a fresh server
    /// snapshot before initial hydration finishes avoids losing it on reload. All other
    /// slots MUST finish loading first so an in-memory write never clobbers unhydrated
    /// IndexedDB entries.
    const fn allows_persist_before_load(self) -> bool {
        matches!(self, Self::Snapshot)
    }

    fn storage_key(self) -> &'static str {
        match self {
            Self::Outbox => WEB_OUTBOX_STORAGE_KEY,
            Self::Cache => WEB_READ_CACHE_STORAGE_KEY,
            Self::Snapshot => WEB_SNAPSHOT_STORAGE_KEY,
            Self::Drafts => WEB_DRAFTS_STORAGE_KEY,
            Self::AcpRuntimes => WEB_ACP_RUNTIMES_STORAGE_KEY,
        }
    }
}

/// Mutually exclusive hydration phase for a persisted [`SyncSlot`].
///
/// Encoding hydration as a 3-state enum eliminates impossible `loaded && loading`
/// combinations by construction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SlotLoadPhase {
    #[default]
    Unloaded,
    Loading,
    Loaded,
}

/// Unified hydration + persistence dirty-tracking lifecycle for a single [`SyncSlot`].
///
/// Invariants:
/// - `phase` transitions `Unloaded -> Loading -> Loaded` (reverting `Loading -> Unloaded`
///   if a loader is cancelled/aborted, and resetting to `(Unloaded, false)` on session reset).
/// - A slot is eligible to drain to IndexedDB iff `dirty` AND
///   (`phase == Loaded` or `slot.allows_persist_before_load()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SlotLifecycle {
    phase: SlotLoadPhase,
    dirty: bool,
}

impl SlotLifecycle {
    fn is_loaded(self) -> bool {
        self.phase == SlotLoadPhase::Loaded
    }

    fn is_unloaded(self) -> bool {
        self.phase == SlotLoadPhase::Unloaded
    }

    fn is_persist_ready(self, slot: SyncSlot) -> bool {
        self.dirty && (self.is_loaded() || slot.allows_persist_before_load())
    }
}

struct SyncLoadGuard {
    session_gen: u64,
    slot: SyncSlot,
}

impl Drop for SyncLoadGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.session_gen == self.session_gen
            {
                st.abort_slot_load(self.slot);
                if self.slot == SyncSlot::Outbox {
                    for waiter in st.outbox_load_waiters.drain(..) {
                        let _ = waiter.send(());
                    }
                }
            }
        });
    }
}

struct OutboxFlushGuard {
    flush_gen: u64,
}

/// Mutually exclusive outbox replay loop state, ensuring a wake channel exists
/// if and only if a flush task is active.
#[derive(Default)]
enum OutboxFlushState {
    #[default]
    Idle,
    Running(UnboundedSender<FlushSignal>),
}

/// Mutually exclusive Web Push VAPID public key prefetch lifecycle
/// (`Unloaded -> Prefetching -> Ready`), making `Ready && Prefetching` impossible.
#[derive(Default)]
enum VapidKeyState {
    #[default]
    Unloaded,
    Prefetching,
    Ready(String),
}

impl VapidKeyState {
    fn cached_key(&self) -> Option<String> {
        match self {
            Self::Ready(key) => Some(key.clone()),
            Self::Unloaded | Self::Prefetching => None,
        }
    }
}

/// Reactive signal lazily materialized in the root owner while retaining updates
/// received before mount so cached value and live signal can never drift.
struct DeferredSignal<T: Copy> {
    signal: Option<Signal<T>>,
    value: T,
}

impl<T: Copy + Default> Default for DeferredSignal<T> {
    fn default() -> Self {
        Self {
            signal: None,
            value: T::default(),
        }
    }
}

impl<T: Copy + 'static> DeferredSignal<T> {
    fn set_value(&mut self, next: T) -> Option<Signal<T>> {
        self.value = next;
        self.signal
    }

    fn live_signal_or_initial(&self) -> std::result::Result<Signal<T>, T> {
        self.signal
            .filter(|sig| untracked(|| sig.try_get()).is_some())
            .ok_or(self.value)
    }

    fn attach_if_missing(&mut self, sig: Option<Signal<T>>) {
        self.signal = self.signal.or(sig);
    }

    fn signal(&self) -> Option<Signal<T>> {
        self.signal
    }
}

impl Drop for OutboxFlushGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.flush_gen == self.flush_gen
            {
                st.outbox_flush = OutboxFlushState::Idle;
            }
        });
    }
}

struct PersistWorkerGuard {
    session_gen: u64,
}

impl Drop for PersistWorkerGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.session_gen == self.session_gen
            {
                st.persist_worker_running = false;
            }
        });
    }
}

struct RpcHealthGuard {
    id: u64,
    settled: bool,
}

impl RpcHealthGuard {
    fn new(id: u64) -> Self {
        Self { id, settled: false }
    }

    fn settle(&mut self) {
        self.settled = true;
    }
}

impl Drop for RpcHealthGuard {
    fn drop(&mut self) {
        if !self.settled {
            let _ = STATE.try_with(|s| {
                if let Ok(mut st) = s.try_borrow_mut() {
                    st.sync.health.record_rpc_cancel(self.id);
                }
            });
        }
    }
}

#[derive(Default)]
struct WebState {
    projection_dirty: bool,
    snapshot_painted: bool,
    subscribers: Vec<UnboundedSender<BackendEvent>>,
    ws_installed: bool,
    ws_ping_probe_timer: Option<CancelOnDrop>,
    ws_state: Option<Signal<WsConnectionState>>,
    ws_banner_visible: Option<Signal<bool>>,
    proxy_auth_required: Option<Signal<bool>>,
    reconnect_epoch: Option<Signal<u64>>,
    cache_hydrated_epoch: DeferredSignal<u64>,
    ws_deferred_resync_timer_gen: u64,
    sync: WebSyncEngine,
    session_gen: u64,
    flush_gen: u64,
    next_rpc_id: u64,
    slots: [SlotLifecycle; SyncSlot::COUNT],
    outbox_load_waiters: Vec<oneshot::Sender<()>>,
    drafts_persist_timer_gen: u64,
    drafts_persist_timer: Option<CancelOnDrop>,
    acp_runtimes_persist_timer_gen: u64,
    acp_runtimes_persist_timer: Option<CancelOnDrop>,
    persist_worker_running: bool,
    outbox_flush: OutboxFlushState,
    outbox_retry_timer_gen: u64,
    auth_listener: Option<Rc<dyn Fn()>>,
    push_installed: bool,
    push_status: Option<Signal<WebPushStatus>>,
    push_busy: Option<Signal<bool>>,
    push_error: Option<Signal<String>>,
    push_test_status: Option<Signal<String>>,
    push_test_seq: u64,
    vapid_key: VapidKeyState,
    navigate_listener: Option<Rc<dyn Fn(String)>>,
    pending_navigate_url: Option<String>,
    sw_update_ready: DeferredSignal<bool>,
    pwa_installable: DeferredSignal<bool>,
}

impl WebState {
    fn slot(&self, slot: SyncSlot) -> SlotLifecycle {
        self.slots[slot.index()]
    }

    fn slot_mut(&mut self, slot: SyncSlot) -> &mut SlotLifecycle {
        &mut self.slots[slot.index()]
    }

    fn is_slot_loaded(&self, slot: SyncSlot) -> bool {
        self.slot(slot).is_loaded()
    }

    fn is_slot_dirty(&self, slot: SyncSlot) -> bool {
        self.slot(slot).dirty
    }

    /// Transitions `Unloaded -> Loading`, returning `true` iff a loader should be spawned.
    fn begin_slot_load(&mut self, slot: SyncSlot) -> bool {
        let entry = self.slot_mut(slot);
        if entry.is_unloaded() {
            entry.phase = SlotLoadPhase::Loading;
            true
        } else {
            false
        }
    }

    /// Reverts an in-progress `Loading` slot back to `Unloaded` (leaving `Loaded` untouched).
    fn abort_slot_load(&mut self, slot: SyncSlot) {
        let entry = self.slot_mut(slot);
        if entry.phase == SlotLoadPhase::Loading {
            entry.phase = SlotLoadPhase::Unloaded;
        }
    }

    fn abort_all_slot_loads(&mut self) {
        for slot in SyncSlot::ALL {
            self.abort_slot_load(slot);
        }
    }

    fn complete_slot_load(&mut self, slot: SyncSlot) {
        self.slot_mut(slot).phase = SlotLoadPhase::Loaded;
    }

    fn reset_all_slots(&mut self) {
        self.slots = [SlotLifecycle::default(); SyncSlot::COUNT];
    }

    fn has_persist_ready_slot(&self) -> bool {
        SyncSlot::PERSIST_PRIORITY
            .iter()
            .any(|&slot| self.slot(slot).is_persist_ready(slot))
    }

    fn take_next_persist_slot(&mut self) -> Option<SyncSlot> {
        for slot in SyncSlot::PERSIST_PRIORITY {
            let entry = self.slot_mut(slot);
            if entry.is_persist_ready(slot) {
                entry.dirty = false;
                return Some(slot);
            }
        }
        None
    }

    fn mark_slot_persist_dirty(&mut self, slot: SyncSlot) -> bool {
        if !engine().is_authenticated() {
            return false;
        }
        let entry = self.slot_mut(slot);
        if entry.is_loaded() || slot.allows_persist_before_load() {
            entry.dirty = true;
            true
        } else {
            false
        }
    }
}

thread_local! {
    static ENGINE: WebClientEngine<WasmWebHost> = WebClientEngine::new(WasmWebHost);
    static STATE: RefCell<WebState> = RefCell::new(WebState::default());
}

fn engine() -> WebClientEngine<WasmWebHost> {
    ENGINE.with(Clone::clone)
}

fn is_offline_now() -> bool {
    let eng = engine();
    !online() || (!eng.ws_is_connected() && (eng.ws_had_disconnect() || eng.ws_attempt_failed()))
}

pub fn set_on_unauthorized(cb: impl Fn() + 'static) {
    STATE.with(|s| {
        s.borrow_mut().auth_listener = Some(Rc::new(cb));
    });
}

// ============================================================================
// IndexedDB / Storage Helpers (Unified Quota Eviction & Session Fencing)
// ============================================================================

async fn idb_get_string(key: &str) -> Option<String> {
    if let Ok(val) = host_call("canban:idb:get", json!({ "key": key })).await
        && val.get("ok").and_then(Value::as_bool) != Some(false)
        && let Some(raw) = val.get("value").and_then(Value::as_str)
    {
        return Some(raw.to_owned());
    }
    engine().host().storage_get(key).await
}

fn is_session_gen_current(expected_session_gen: u64) -> bool {
    engine().is_authenticated() && STATE.with(|s| s.borrow().session_gen == expected_session_gen)
}

async fn idb_set_string(
    key: &str,
    value: &str,
    expected_session_gen: u64,
) -> std::result::Result<(), StorageWriteError> {
    if !is_session_gen_current(expected_session_gen) {
        return Err(StorageWriteError::Unavailable("stale session".into()));
    }
    if let Ok(val) = host_call("canban:idb:set", json!({ "key": key, "value": value })).await {
        if !is_session_gen_current(expected_session_gen) {
            clear_storage_key(key);
            return Err(StorageWriteError::Unavailable("stale session".into()));
        }
        match parse_storage_write_error(&val) {
            Ok(()) => return Ok(()),
            Err(StorageWriteError::QuotaExceeded) => return Err(StorageWriteError::QuotaExceeded),
            Err(StorageWriteError::Unavailable(_)) => {}
        }
    }
    if !is_session_gen_current(expected_session_gen) {
        return Err(StorageWriteError::Unavailable("stale session".into()));
    }
    let res = engine()
        .host()
        .storage_set(key, Some(value.to_owned()))
        .await;
    if !is_session_gen_current(expected_session_gen) {
        clear_storage_key(key);
        return Err(StorageWriteError::Unavailable("stale session".into()));
    }
    res
}

async fn idb_remove_key_for_session(key: &str, expected_session_gen: u64) {
    if !is_session_gen_current(expected_session_gen) {
        return;
    }
    let _ = host_call("canban:idb:remove", json!({ "key": key })).await;
    if !is_session_gen_current(expected_session_gen) {
        return;
    }
    host_post(
        "canban:storage:set",
        json!({ "key": key, "value": Value::Null }),
    );
}

fn clear_storage_key(key: &str) {
    host_post(
        "canban:storage:set",
        json!({ "key": key, "value": Value::Null }),
    );
    let owned_key = key.to_owned();
    spawn_root(async move {
        let _ = host_call("canban:idb:remove", json!({ "key": owned_key })).await;
    });
}

async fn persist_slot_with_quota_eviction(
    slot: SyncSlot,
    mut raw: String,
    captured_session_gen: u64,
) {
    let key = slot.storage_key();
    loop {
        if !is_session_gen_current(captured_session_gen) {
            return;
        }
        match idb_set_string(key, &raw, captured_session_gen).await {
            Ok(()) | Err(StorageWriteError::Unavailable(_)) => return,
            Err(StorageWriteError::QuotaExceeded) => {
                // Eviction priority: read-cache entries -> clear read-cache -> drop persisted
                // snapshot (only for Outbox/Snapshot) -> stop. Outbox is NEVER dropped.
                let (step, next_cache) = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.session_gen != captured_session_gen || !engine().is_authenticated() {
                        return (QuotaEvictionStep::Exhausted, None);
                    }
                    let only_evict_cache = matches!(
                        slot,
                        SyncSlot::Cache | SyncSlot::Drafts | SyncSlot::AcpRuntimes
                    );
                    if only_evict_cache && st.sync.reads.is_empty() {
                        return (QuotaEvictionStep::Exhausted, None);
                    }
                    let step = st.sync.evict_for_quota();
                    let next_cache = match step {
                        QuotaEvictionStep::EvictedReadCacheEntries { .. } => {
                            st.sync.export_cache_json()
                        }
                        _ => None,
                    };
                    (step, next_cache)
                });
                match step {
                    QuotaEvictionStep::EvictedReadCacheEntries { .. } => match next_cache {
                        Some(smaller) => {
                            if slot == SyncSlot::Cache {
                                raw = smaller;
                            } else {
                                let _ = idb_set_string(
                                    WEB_READ_CACHE_STORAGE_KEY,
                                    &smaller,
                                    captured_session_gen,
                                )
                                .await;
                            }
                        }
                        None => {
                            idb_remove_key_for_session(
                                WEB_READ_CACHE_STORAGE_KEY,
                                captured_session_gen,
                            )
                            .await;
                            if slot == SyncSlot::Cache {
                                return;
                            }
                        }
                    },
                    QuotaEvictionStep::ClearedReadCache => {
                        idb_remove_key_for_session(
                            WEB_READ_CACHE_STORAGE_KEY,
                            captured_session_gen,
                        )
                        .await;
                        if slot == SyncSlot::Cache {
                            return;
                        }
                    }
                    QuotaEvictionStep::DroppedPersistedSnapshot => {
                        idb_remove_key_for_session(WEB_SNAPSHOT_STORAGE_KEY, captured_session_gen)
                            .await;
                        if slot == SyncSlot::Snapshot {
                            return;
                        }
                    }
                    QuotaEvictionStep::Exhausted => return,
                }
            }
        }
    }
}

fn kick_storage_persist() {
    let start_gen = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() || st.persist_worker_running || !st.has_persist_ready_slot()
        {
            return None;
        }
        st.persist_worker_running = true;
        Some(st.session_gen)
    });
    let Some(captured_session_gen) = start_gen else {
        return;
    };

    spawn_root(async move {
        let _guard = PersistWorkerGuard {
            session_gen: captured_session_gen,
        };
        loop {
            let next = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen || !engine().is_authenticated() {
                    st.persist_worker_running = false;
                    return None;
                }
                if let Some(slot) = st.take_next_persist_slot() {
                    let payload = match slot {
                        SyncSlot::Outbox => st.sync.export_outbox_json(),
                        SyncSlot::Snapshot => st.sync.export_snapshot_json(),
                        SyncSlot::Drafts => st.sync.export_drafts_json(),
                        SyncSlot::AcpRuntimes => st.sync.export_acp_runtimes_json(),
                        SyncSlot::Cache => st.sync.export_cache_json(),
                    };
                    return Some((slot, payload));
                }
                st.persist_worker_running = false;
                None
            });
            match next {
                None => break,
                Some((slot, None)) => {
                    idb_remove_key_for_session(slot.storage_key(), captured_session_gen).await;
                }
                Some((slot, Some(raw))) => {
                    persist_slot_with_quota_eviction(slot, raw, captured_session_gen).await;
                }
            }
        }
    });
}

/// Schedules a debounced (300ms) session-scoped IDB persist of chat and card drafts.
pub fn schedule_drafts_persist(
    chat_drafts: BTreeMap<String, String>,
    card_drafts: BTreeMap<String, Value>,
) {
    let (schedule_meta, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() {
            return (None, None);
        }
        let changed = st.sync.set_drafts(chat_drafts, card_drafts);
        if !changed && st.drafts_persist_timer.is_none() {
            return (None, None);
        }
        st.drafts_persist_timer_gen = st.drafts_persist_timer_gen.wrapping_add(1).max(1);
        let old = st.drafts_persist_timer.take();
        (Some((st.drafts_persist_timer_gen, st.session_gen)), old)
    });
    drop(old_timer);
    let Some((timer_gen, captured_session_gen)) = schedule_meta else {
        return;
    };
    let handle = set_timeout_root(
        Duration::from_millis(DRAFTS_PERSIST_DEBOUNCE_MS),
        move || {
            let (should_kick, done_timer) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen
                    || st.drafts_persist_timer_gen != timer_gen
                    || !engine().is_authenticated()
                {
                    return (false, None);
                }
                let done = st.drafts_persist_timer.take();
                let dirty = st.mark_slot_persist_dirty(SyncSlot::Drafts);
                (dirty, done)
            });
            drop(done_timer);
            if should_kick {
                kick_storage_persist();
            }
        },
    );
    let stale_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.session_gen == captured_session_gen
            && st.drafts_persist_timer_gen == timer_gen
            && engine().is_authenticated()
        {
            st.drafts_persist_timer.replace(CancelOnDrop(Some(handle)))
        } else {
            Some(CancelOnDrop(Some(handle)))
        }
    });
    drop(stale_timer);
}

/// Immediately flushes any pending debounced drafts persist through the serialized persist worker.
pub fn flush_drafts_persist_now() {
    let (should_kick, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.drafts_persist_timer_gen = st.drafts_persist_timer_gen.wrapping_add(1);
        let had_pending = st.drafts_persist_timer.take();
        if !engine().is_authenticated() {
            return (false, had_pending);
        }
        let dirty = if had_pending.is_some() || st.is_slot_dirty(SyncSlot::Drafts) {
            st.mark_slot_persist_dirty(SyncSlot::Drafts)
        } else {
            false
        };
        (dirty, had_pending)
    });
    drop(old_timer);
    if should_kick {
        kick_storage_persist();
    }
}

/// Schedules a debounced (300ms) session-scoped IDB persist of loaded ACP runtimes metadata.
pub fn schedule_acp_runtimes_persist(
    primary: Option<Value>,
    owner_host: Option<String>,
    by_host: BTreeMap<String, Value>,
) {
    let (schedule_meta, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() {
            return (None, None);
        }
        let changed = st.sync.set_acp_runtimes(primary, owner_host, by_host);
        if !changed && st.acp_runtimes_persist_timer.is_none() {
            return (None, None);
        }
        st.acp_runtimes_persist_timer_gen =
            st.acp_runtimes_persist_timer_gen.wrapping_add(1).max(1);
        let old = st.acp_runtimes_persist_timer.take();
        (
            Some((st.acp_runtimes_persist_timer_gen, st.session_gen)),
            old,
        )
    });
    drop(old_timer);
    let Some((timer_gen, captured_session_gen)) = schedule_meta else {
        return;
    };
    let handle = set_timeout_root(
        Duration::from_millis(ACP_RUNTIMES_PERSIST_DEBOUNCE_MS),
        move || {
            let (should_kick, done_timer) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen
                    || st.acp_runtimes_persist_timer_gen != timer_gen
                    || !engine().is_authenticated()
                {
                    return (false, None);
                }
                let done = st.acp_runtimes_persist_timer.take();
                let dirty = st.mark_slot_persist_dirty(SyncSlot::AcpRuntimes);
                (dirty, done)
            });
            drop(done_timer);
            if should_kick {
                kick_storage_persist();
            }
        },
    );
    let stale_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.session_gen == captured_session_gen
            && st.acp_runtimes_persist_timer_gen == timer_gen
            && engine().is_authenticated()
        {
            st.acp_runtimes_persist_timer
                .replace(CancelOnDrop(Some(handle)))
        } else {
            Some(CancelOnDrop(Some(handle)))
        }
    });
    drop(stale_timer);
}

pub fn hydrated_drafts() -> (BTreeMap<String, String>, BTreeMap<String, Value>) {
    STATE.with(|s| {
        let st = s.borrow();
        (st.sync.chat_drafts.clone(), st.sync.card_drafts.clone())
    })
}

pub fn hydrated_acp_runtimes() -> (Option<Value>, Option<String>, BTreeMap<String, Value>) {
    STATE.with(|s| {
        let st = s.borrow();
        (
            st.sync.acp_runtimes_primary.clone(),
            st.sync.acp_runtimes_owner_host.clone(),
            st.sync.acp_runtimes_by_host.clone(),
        )
    })
}

// ============================================================================
// Session & Cached Cold-Boot Lifecycle (Delegated to WebClientEngine)
// ============================================================================

pub fn save_cached_session(session_id: &str, host_name: Option<&str>, verified_at_ms: u64) {
    let trimmed = session_id.trim();
    if trimmed.is_empty() || !engine().is_authenticated() {
        return;
    }
    let meta = CachedWebSession {
        session_id: trimmed.to_owned(),
        host_name: host_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        verified_at_ms,
    };
    let Ok(raw) = serde_json::to_string(&meta) else {
        return;
    };
    let captured_session_gen = STATE.with(|s| s.borrow().session_gen);
    host_post(
        "canban:storage:set",
        json!({ "key": WEB_CACHED_SESSION_STORAGE_KEY, "value": raw }),
    );
    spawn_root(async move {
        let _ = idb_set_string(WEB_CACHED_SESSION_STORAGE_KEY, &raw, captured_session_gen).await;
    });
}

pub fn clear_cached_session() {
    clear_storage_key(WEB_CACHED_SESSION_STORAGE_KEY);
}

pub async fn load_cached_session() -> Option<CachedWebSession> {
    let raw = idb_get_string(WEB_CACHED_SESSION_STORAGE_KEY).await?;
    let parsed: CachedWebSession = serde_json::from_str(&raw).ok()?;
    if parsed.session_id.trim().is_empty() {
        return None;
    }
    Some(parsed)
}

pub async fn has_cached_session() -> bool {
    load_cached_session().await.is_some()
}

fn clear_sync_runtime_caches(st: &mut WebState) {
    st.projection_dirty = false;
    st.snapshot_painted = false;
    st.sync.last_ws_seq = None;
    st.sync.last_delta_seq = None;
    st.sync.seq_at_disconnect = None;
    st.sync.awaiting_post_reconnect_frame = false;
    st.sync.last_server_snapshot = None;
    st.sync.snapshot_cached_at_ms = None;
    st.sync.health.snapshot_cached_at_ms = None;
    st.vapid_key = VapidKeyState::Unloaded;
}

fn reset_sync_for_session(
    st: &mut WebState,
    next_session: Option<String>,
) -> [Option<CancelOnDrop>; 3] {
    st.session_gen = st.session_gen.wrapping_add(1);
    st.flush_gen = st.flush_gen.wrapping_add(1);
    st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
    let old_ping_timer = st.ws_ping_probe_timer.take();
    st.drafts_persist_timer_gen = st.drafts_persist_timer_gen.wrapping_add(1);
    let old_drafts_timer = st.drafts_persist_timer.take();
    st.acp_runtimes_persist_timer_gen = st.acp_runtimes_persist_timer_gen.wrapping_add(1);
    let old_acp_timer = st.acp_runtimes_persist_timer.take();
    st.sync.reset_for_session(next_session);
    st.reset_all_slots();
    for waiter in st.outbox_load_waiters.drain(..) {
        let _ = waiter.send(());
    }
    st.persist_worker_running = false;
    st.outbox_flush = OutboxFlushState::Idle;
    st.projection_dirty = false;
    st.snapshot_painted = false;
    st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
    for key in [
        WEB_SESSION_PREFS_STORAGE_KEY,
        WEB_OUTBOX_STORAGE_KEY,
        WEB_READ_CACHE_STORAGE_KEY,
        WEB_SNAPSHOT_STORAGE_KEY,
        WEB_DRAFTS_STORAGE_KEY,
        WEB_ACP_RUNTIMES_STORAGE_KEY,
        WEB_CACHED_SESSION_STORAGE_KEY,
        LEGACY_CHAT_OUTBOX_STORAGE_KEY,
        LEGACY_CHAT_CACHE_STORAGE_KEY,
    ] {
        clear_storage_key(key);
    }
    [old_ping_timer, old_drafts_timer, old_acp_timer]
}

pub fn revoke_local_session() {
    notify_unauthorized();
}

fn notify_unauthorized() {
    let eng = engine();
    let _ = eng.handle_unauthorized_sync();
    let old_timers = STATE.with(|s| {
        let mut st = s.borrow_mut();
        clear_sync_runtime_caches(&mut st);
        reset_sync_for_session(&mut st, None)
    });
    drop(old_timers);
    sync_ws_signals();
    let cb = STATE.with(|s| s.borrow().auth_listener.clone());
    if let Some(cb) = cb {
        cb();
    }
}

pub fn set_authenticated(status: &WebSessionStatus) {
    let eng = engine();
    let (_clear_storage, eng_auth_changed, eng_session_switched) =
        eng.set_authenticated_sync(status);
    let next_session = if status.authenticated {
        status.session_id.clone()
    } else {
        None
    };
    let old_timers = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let sync_session_switched =
            st.sync.session_id.is_some() && st.sync.session_id != next_session;
        let session_switched = eng_session_switched || sync_session_switched;
        let auth_changed =
            eng_auth_changed || !status.authenticated || st.sync.session_id != next_session;
        if auth_changed {
            clear_sync_runtime_caches(&mut st);
        }
        let mut old_timers: [Option<CancelOnDrop>; 3] = [None, None, None];
        if !status.authenticated || session_switched {
            old_timers = reset_sync_for_session(&mut st, next_session);
        } else if auth_changed {
            st.session_gen = st.session_gen.wrapping_add(1);
            st.sync.session_id = next_session;
            st.abort_all_slot_loads();
            for waiter in st.outbox_load_waiters.drain(..) {
                let _ = waiter.send(());
            }
        }
        if let Some(name) = status.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.sync.host_name = name;
        }
        old_timers
    });
    drop(old_timers);
    eng.clear_proxy_auth_required();
    sync_ws_signals();
    if status.authenticated {
        if let Some(sid) = status.session_id.as_deref() {
            save_cached_session(sid, status.host_name.as_deref(), now_ms());
        }
        spawn_root(async move {
            eng.ensure_storage_loaded().await;
        });
        init_sync_storage();
    }
}

/// Immediately hydrates a previously paired session, outbox, persisted snapshot, and read cache
/// from IndexedDB / `localStorage` for instant `t=0ms` offline cold boot.
pub async fn bootstrap_cached_session() -> Option<(CachedWebSession, Option<Snapshot>)> {
    if engine()
        .host()
        .storage_get(WEB_LOGGED_OUT_STORAGE_KEY)
        .await
        .is_some()
    {
        return None;
    }
    let cached = load_cached_session().await?;
    let expected_session = Some(cached.session_id.clone());
    let eng = engine();
    let _ = eng.set_authenticated_sync(&WebSessionStatus {
        authenticated: true,
        session_id: expected_session.clone(),
        device_label: None,
        host_name: cached.host_name.clone(),
    });
    sync_ws_signals();
    let captured_session_gen = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.sync.session_id = expected_session.clone();
        if let Some(name) = cached.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.sync.host_name = name;
        }
        for slot in SyncSlot::ALL {
            st.begin_slot_load(slot);
        }
        st.session_gen
    });

    let _g_outbox = SyncLoadGuard {
        session_gen: captured_session_gen,
        slot: SyncSlot::Outbox,
    };
    let _g_cache = SyncLoadGuard {
        session_gen: captured_session_gen,
        slot: SyncSlot::Cache,
    };
    let _g_snap = SyncLoadGuard {
        session_gen: captured_session_gen,
        slot: SyncSlot::Snapshot,
    };
    let _g_drafts = SyncLoadGuard {
        session_gen: captured_session_gen,
        slot: SyncSlot::Drafts,
    };
    let _g_acp = SyncLoadGuard {
        session_gen: captured_session_gen,
        slot: SyncSlot::AcpRuntimes,
    };

    let (outbox_tx, outbox_rx) = oneshot::channel();
    let (snap_tx, snap_rx) = oneshot::channel();
    let (cache_tx, cache_rx) = oneshot::channel();
    let (drafts_tx, drafts_rx) = oneshot::channel();
    let (acp_tx, acp_rx) = oneshot::channel();
    spawn_root(async move {
        let _ = outbox_tx.send(idb_get_string(WEB_OUTBOX_STORAGE_KEY).await);
    });
    spawn_root(async move {
        let _ = snap_tx.send(idb_get_string(WEB_SNAPSHOT_STORAGE_KEY).await);
    });
    spawn_root(async move {
        let _ = cache_tx.send(idb_get_string(WEB_READ_CACHE_STORAGE_KEY).await);
    });
    spawn_root(async move {
        let _ = drafts_tx.send(idb_get_string(WEB_DRAFTS_STORAGE_KEY).await);
    });
    spawn_root(async move {
        let _ = acp_tx.send(idb_get_string(WEB_ACP_RUNTIMES_STORAGE_KEY).await);
    });

    let outbox_raw = outbox_rx.await.ok().flatten();
    let snap_raw = snap_rx.await.ok().flatten();
    let cache_raw = cache_rx.await.ok().flatten();
    let drafts_raw = drafts_rx.await.ok().flatten();
    let acp_raw = acp_rx.await.ok().flatten();
    let now = now_ms();

    let (projected, needs_persist, hydrated_any) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.session_gen != captured_session_gen
            || !eng.is_authenticated()
            || st.sync.session_id != expected_session
        {
            return (None, false, false);
        }
        for slot in SyncSlot::ALL {
            st.complete_slot_load(slot);
        }

        let mut needs_persist = false;
        let mut hydrated_any = false;

        if let Some(raw) = outbox_raw {
            if st.sync.import_outbox_json(&raw) {
                if !st.sync.outbox.is_empty() {
                    st.projection_dirty = true;
                    hydrated_any = true;
                }
            } else {
                needs_persist |= st.mark_slot_persist_dirty(SyncSlot::Outbox);
            }
        }
        if let Some(raw) = snap_raw {
            if st.sync.import_snapshot_json(&raw, now) {
                hydrated_any = true;
            } else {
                needs_persist |= st.mark_slot_persist_dirty(SyncSlot::Snapshot);
            }
        }
        if let Some(raw) = cache_raw {
            if st.sync.import_cache_json(&raw) {
                if !st.sync.reads.is_empty() {
                    hydrated_any = true;
                }
            } else {
                needs_persist |= st.mark_slot_persist_dirty(SyncSlot::Cache);
            }
        }
        if let Some(raw) = drafts_raw {
            if st.sync.import_drafts_json(&raw) {
                if !st.sync.chat_drafts.is_empty() || !st.sync.card_drafts.is_empty() {
                    hydrated_any = true;
                }
            } else {
                needs_persist |= st.mark_slot_persist_dirty(SyncSlot::Drafts);
            }
        }
        if let Some(raw) = acp_raw {
            if st.sync.import_acp_runtimes_json(&raw) {
                if st.sync.acp_runtimes_primary.is_some()
                    || !st.sync.acp_runtimes_by_host.is_empty()
                {
                    hydrated_any = true;
                }
            } else {
                needs_persist |= st.mark_slot_persist_dirty(SyncSlot::AcpRuntimes);
            }
        }

        for waiter in st.outbox_load_waiters.drain(..) {
            let _ = waiter.send(());
        }

        if eng.cached_hosts().is_empty()
            && let Some(ref raw_snap) = st.sync.last_server_snapshot
            && !raw_snap.client.host_summaries.is_empty()
        {
            eng.set_cached_hosts(raw_snap.client.sorted_host_summaries());
        }
        let projected = st
            .sync
            .last_server_snapshot
            .as_ref()
            .map(|snap| project_snapshot_with_health(&st, snap, now));
        if projected.is_some() {
            st.snapshot_painted = true;
        }
        (projected, needs_persist, hydrated_any)
    });

    if needs_persist {
        kick_storage_persist();
    }
    if hydrated_any {
        bump_cache_hydrated_epoch();
        broadcast_event(BackendEvent::HostStatusChanged);
    }
    Some((cached, projected))
}

pub fn projected_snapshot() -> Option<Snapshot> {
    let now = now_ms();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let projected = st
            .sync
            .last_server_snapshot
            .as_ref()
            .map(|snap| project_snapshot_with_health(&st, snap, now));
        if projected.is_some() {
            st.snapshot_painted = true;
        }
        projected
    })
}

pub fn is_online() -> bool {
    !is_offline_now()
}

pub fn commit_snapshot_hash(hash: Option<String>) {
    engine().commit_snapshot_hash(hash);
}

pub fn clear_snapshot_hash() {
    engine().clear_snapshot_hash();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.sync.last_server_snapshot = None;
        st.snapshot_painted = false;
    });
}

pub fn is_connected() -> bool {
    engine().is_authenticated()
}

fn local_ws_connection_state(st: &WebState, now: u64) -> (HostConnectionState, Option<u64>) {
    let eng = engine();
    let cached_at = st
        .sync
        .snapshot_cached_at_ms
        .or(st.sync.health.snapshot_cached_at_ms);
    let outbox_retry_at = st.sync.next_retry_wakeup_ms();
    if !online() {
        (
            HostConnectionState::Offline {
                error: "Offline".into(),
                cached_at,
            },
            outbox_retry_at,
        )
    } else if eng.proxy_auth_required() {
        (
            HostConnectionState::AuthFailed {
                error: "Gateway sign-in required".into(),
            },
            None,
        )
    } else if eng.ws_is_connected() {
        (
            HostConnectionState::Connected {
                rtt_ms: st.sync.health.effective_rtt_ms(now),
                api_version: 0,
                version: String::new(),
                platform: "web".into(),
            },
            outbox_retry_at,
        )
    } else if let Some(retry_at) = eng.ws_next_retry_at_ms() {
        (
            HostConnectionState::Offline {
                error: "Disconnected from gateway".into(),
                cached_at,
            },
            Some(retry_at),
        )
    } else if eng.ws_is_wanted() && eng.is_authenticated() {
        (HostConnectionState::Connecting, outbox_retry_at)
    } else {
        (
            HostConnectionState::Offline {
                error: "Disconnected".into(),
                cached_at,
            },
            outbox_retry_at,
        )
    }
}

fn project_snapshot_with_health(st: &WebState, server_snapshot: &Snapshot, now: u64) -> Snapshot {
    let (ws_conn, ws_retry_at) = local_ws_connection_state(st, now);
    st.sync.project_snapshot_with_health(
        server_snapshot,
        engine().ws_is_connected(),
        &ws_conn,
        ws_retry_at,
        now,
    )
}

pub fn host_summaries() -> Vec<HostSummary> {
    let now = now_ms();
    let eng = engine();
    let ws_connected = eng.ws_is_connected();
    let cached_hosts = eng.cached_hosts();
    STATE.with(|s| {
        let st = s.borrow();
        let (ws_conn, ws_retry_at) = local_ws_connection_state(&st, now);
        let cached_at = st
            .sync
            .snapshot_cached_at_ms
            .or(st.sync.health.snapshot_cached_at_ms);
        let last_synced_at = st.sync.health.last_synced_at_ms.or(cached_at);
        let pending_mutations = st.sync.pending_count();
        let sync_conflicts = st.sync.conflict_count();
        if !cached_hosts.is_empty() {
            let mut hosts = cached_hosts;
            for host in &mut hosts {
                if host.is_local || host.id == st.sync.host_id {
                    st.sync.overlay_host_health(
                        host,
                        ws_connected,
                        &ws_conn,
                        ws_retry_at,
                        now,
                        true,
                    );
                }
            }
            return hosts;
        }
        if !eng.is_authenticated() {
            return Vec::new();
        }
        vec![HostSummary {
            id: st.sync.host_id.clone(),
            name: st.sync.host_name.clone(),
            is_local: true,
            transport_label: "Web".into(),
            endpoint_label: cached_origin().unwrap_or_default(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: ws_conn,
            active_agents: 0,
            max_agents: 0,
            project_count: 0,
            reconnect_count: 0,
            last_synced_at,
            pending_mutations,
            sync_conflicts,
            next_retry_at: ws_retry_at,
        }]
    })
}

pub fn config_for_host(_host_id: &str) -> Config {
    engine().cached_config()
}

pub fn resolve_target_host(
    _method: &str,
    params: &Value,
    _active_project_id: Option<&str>,
) -> String {
    params
        .get("host_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local")
        .to_owned()
}

pub fn server_notice() -> Option<String> {
    None
}

pub fn home_for(_host_id: &str) -> String {
    "~/.canban".into()
}

pub fn subscribe() -> Option<UnboundedReceiver<BackendEvent>> {
    let (tx, rx) = unbounded_channel();
    STATE.with(|s| s.borrow_mut().subscribers.push(tx));
    Some(rx)
}

pub fn cached_read(
    method: &str,
    params: &Value,
    _active_project_id: Option<&str>,
) -> Option<Value> {
    init_sync_storage();
    let now = now_ms();
    STATE.with(|s| s.borrow_mut().sync.cached_read(method, params, now))
}

pub fn sync_items() -> Vec<SyncItemView> {
    STATE.with(|s| s.borrow().sync.sync_items())
}

pub fn sync_action(_host_id: &str, mutation_id: &str, action: SyncAction) -> Result<()> {
    let now = now_ms();
    let (should_flush, needs_persist) = STATE.with(|s| -> Result<(bool, bool)> {
        let mut st = s.borrow_mut();
        st.sync.sync_action(mutation_id, action, now)?;
        st.projection_dirty = true;
        let dirty = st.mark_slot_persist_dirty(SyncSlot::Outbox)
            | st.mark_slot_persist_dirty(SyncSlot::Cache);
        Ok((
            engine().is_authenticated() && st.sync.has_queued_ops() && !is_offline_now(),
            dirty,
        ))
    })?;
    if needs_persist {
        kick_storage_persist();
    }
    broadcast_event(BackendEvent::local(AppEvent::Changed {
        topic: "application",
        card_id: None,
    }));
    broadcast_event(BackendEvent::HostStatusChanged);
    if should_flush {
        flush_outbox();
    }
    Ok(())
}

fn broadcast_event(ev: BackendEvent) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.subscribers.retain(|tx| tx.send(ev.clone()).is_ok());
    });
}

// ============================================================================
// Browser URL, Badge, SW & File Picker Bridges
// ============================================================================

pub async fn current_app_url() -> Option<String> {
    app_url().await
}

pub async fn current_pair_query_param() -> Option<String> {
    let href = app_url().await?;
    let parsed = url::Url::parse(&href).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == "pair")
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub fn clear_pair_query_param() {
    host_post("canban:location:clear_pair", json!({}));
}

pub fn clear_deep_link_query_params() {
    spawn_root(async move {
        let Some(href) = app_url().await else {
            return;
        };
        let Ok(mut parsed) = url::Url::parse(&href) else {
            return;
        };
        let mut changed = false;
        let kept: Vec<(String, String)> = parsed
            .query_pairs()
            .filter_map(|(k, v)| {
                if matches!(k.as_ref(), "thread" | "card" | "action") {
                    changed = true;
                    None
                } else {
                    Some((k.into_owned(), v.into_owned()))
                }
            })
            .collect();
        if !changed {
            return;
        }
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            let mut pairs = parsed.query_pairs_mut();
            pairs.clear();
            for (k, v) in kept {
                pairs.append_pair(&k, &v);
            }
        }
        let frag = parsed
            .fragment()
            .map(|f| format!("#{f}"))
            .unwrap_or_default();
        let next = if let Some(q) = parsed.query() {
            format!("{}?{}{}", parsed.path(), q, frag)
        } else {
            format!("{}{}", parsed.path(), frag)
        };
        let _ = set_app_url(&next);
    });
}

pub fn set_app_badge(count: usize) {
    host_post("canban:badge:set", json!({ "count": count }));
}

pub fn apply_sw_update() {
    host_post("canban:sw:apply_update", json!({}));
}

pub fn sync_url_and_title(hash: &str, title: &str) {
    host_post("canban:url:sync", json!({ "hash": hash, "title": title }));
}

pub async fn pick_web_images() -> Vec<PickedWebImage> {
    let Ok(val) = host_call("canban:file:pick_image", json!({})).await else {
        return Vec::new();
    };
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }
    val.get("images")
        .cloned()
        .and_then(|v| serde_json::from_value::<Vec<PickedWebImage>>(v).ok())
        .unwrap_or_default()
}

// ============================================================================
// HTTP Transport & Auth (Delegated to WasmWebHost + WebClientEngine)
// ============================================================================

async fn raw_rpc_call(method: &str, params: &Value) -> std::result::Result<Value, RpcCallError> {
    let start_now = now_ms();
    let rpc_id = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.next_rpc_id = st.next_rpc_id.wrapping_add(1).max(1);
        let id = st.next_rpc_id;
        st.sync.health.record_rpc_start(id, start_now);
        id
    });
    let mut health_guard = RpcHealthGuard::new(rpc_id);
    let _slow_notify = CancelOnDrop(Some(set_timeout_root(
        Duration::from_millis(DEGRADED_IN_FLIGHT_MS),
        move || {
            let degraded_now = STATE.with(|s| {
                s.borrow().sync.health.slowest_in_flight_ms(now_ms()) >= DEGRADED_IN_FLIGHT_MS
            });
            if degraded_now {
                broadcast_event(BackendEvent::HostStatusChanged);
            }
        },
    )));

    let timeout_ms = STATE.with(|s| s.borrow().sync.health.adaptive_http_timeout_ms(method));
    let fetch_res = engine()
        .host()
        .http_fetch(WebHttpRequest {
            method: "POST".to_owned(),
            path: "/api/rpc".to_owned(),
            body: Some(json!({
                "method": method,
                "params": params,
            })),
            timeout_ms,
        })
        .await;

    let resp = match fetch_res {
        Ok(resp) => resp,
        Err(err) => {
            let err_now = now_ms();
            health_guard.settle();
            let trigger_ws_probe = STATE.with(|s| {
                let mut st = s.borrow_mut();
                match err {
                    WebRpcError::RpcDomain(_) => {
                        st.sync.health.record_rpc_cancel(rpc_id);
                        false
                    }
                    _ => {
                        st.sync.health.record_rpc_transport_error(rpc_id, err_now);
                        let eng = engine();
                        eng.is_authenticated()
                            && eng.ws_is_wanted()
                            && eng.ws_is_connected()
                            && !eng.ws_ping_probe_pending()
                            && online()
                    }
                }
            });
            match err {
                WebRpcError::RpcDomain(msg) => return Err(RpcCallError::Server(msg)),
                other => {
                    broadcast_event(BackendEvent::HostStatusChanged);
                    if trigger_ws_probe {
                        start_adaptive_ping_probe();
                    }
                    return Err(RpcCallError::Transport(other.to_string()));
                }
            }
        }
    };

    let done_now = now_ms();
    if resp.status == 401 {
        health_guard.settle();
        STATE.with(|s| s.borrow_mut().sync.health.record_rpc_ok(rpc_id, done_now));
        notify_unauthorized();
        return Err(RpcCallError::Unauthorized);
    }
    if !(200..300).contains(&resp.status) {
        let msg = extract_http_error_message(&resp.body, resp.status);
        if matches!(resp.status, 408 | 429 | 502..=504) {
            health_guard.settle();
            let trigger_ws_probe = STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.sync.health.record_rpc_transport_error(rpc_id, done_now);
                let eng = engine();
                eng.is_authenticated()
                    && eng.ws_is_wanted()
                    && eng.ws_is_connected()
                    && !eng.ws_ping_probe_pending()
                    && online()
            });
            broadcast_event(BackendEvent::HostStatusChanged);
            if trigger_ws_probe {
                start_adaptive_ping_probe();
            }
            return Err(RpcCallError::Transport(format!(
                "HTTP {}: {msg}",
                resp.status
            )));
        }
        health_guard.settle();
        STATE.with(|s| s.borrow_mut().sync.health.record_rpc_ok(rpc_id, done_now));
        return Err(RpcCallError::Server(format!("HTTP {}: {msg}", resp.status)));
    }

    health_guard.settle();
    let health_changed = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let was_degraded = st.sync.health.is_degraded(done_now);
        st.sync.health.record_rpc_ok(rpc_id, done_now);
        was_degraded != st.sync.health.is_degraded(done_now)
    });
    if health_changed {
        broadcast_event(BackendEvent::HostStatusChanged);
    }

    if let Some(err) = resp.body.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("RPC failed")
            .to_owned();
        return Err(RpcCallError::Server(msg));
    }
    Ok(resp.body.get("result").cloned().unwrap_or(Value::Null))
}

/// Pre-loads device-local web preferences (e.g. `theme`) before auth completes so the
/// Pairing screen immediately renders with the user's saved theme.
pub async fn preload_preferences() -> Value {
    engine().local_utilities_state().await
}

fn parse_auth_probe_payload(
    val: Value,
) -> Option<std::result::Result<WebSessionStatus, WebRpcError>> {
    if val.get("missing").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if val.get("auth_redirect").and_then(Value::as_bool) == Some(true) {
        return Some(Err(WebRpcError::ProxyAuthRequired(
            "Gateway sign-in required".to_owned(),
        )));
    }
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        if let Some(err_msg) = val
            .get("transport_error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(Err(WebRpcError::NetworkTimeout(err_msg.to_owned())));
        }
        return None;
    }
    let status = val.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
    if status == 0 {
        return None;
    }
    let body = val.get("body").cloned().unwrap_or(Value::Null);
    if status == 401 {
        return Some(Ok(WebSessionStatus::default()));
    }
    if !(200..300).contains(&status) {
        let msg = extract_http_error_message(&body, status);
        return Some(Err(WebRpcError::from_http_status(status, msg)));
    }
    Some(serde_json::from_value(body).map_err(|err| {
        WebRpcError::RpcDomain(format!("decode prefetched /api/auth/session: {err}"))
    }))
}

pub async fn consume_prefetched_auth_session()
-> Option<std::result::Result<WebSessionStatus, WebRpcError>> {
    let val = host_call("canban:auth:prefetched", json!({})).await.ok()?;
    parse_auth_probe_payload(val)
}

async fn probe_auth_session_typed() -> std::result::Result<WebSessionStatus, WebRpcError> {
    if !online() {
        return Err(WebRpcError::Offline("Network offline".to_owned()));
    }
    if let Ok(val) = host_call(
        "canban:auth:probe",
        json!({ "timeout_ms": AUTH_HTTP_TIMEOUT_MS }),
    )
    .await
        && let Some(parsed) = parse_auth_probe_payload(val)
    {
        return parsed;
    }
    let resp = engine()
        .host()
        .http_fetch(WebHttpRequest {
            method: "GET".to_owned(),
            path: "/api/auth/session".to_owned(),
            body: None,
            timeout_ms: AUTH_HTTP_TIMEOUT_MS,
        })
        .await?;
    if !(200..300).contains(&resp.status) {
        if resp.status == 401 {
            return Ok(WebSessionStatus::default());
        }
        let msg = extract_http_error_message(&resp.body, resp.status);
        return Err(WebRpcError::from_http_status(resp.status, msg));
    }
    serde_json::from_value(resp.body)
        .map_err(|err| WebRpcError::RpcDomain(format!("decode /api/auth/session: {err}")))
}

pub async fn auth_session_typed() -> std::result::Result<WebSessionStatus, WebRpcError> {
    if engine()
        .host()
        .storage_get(WEB_LOGGED_OUT_STORAGE_KEY)
        .await
        .is_some()
    {
        let _ = consume_prefetched_auth_session().await;
        host_post("canban:auth:logout", json!({}));
        let empty = WebSessionStatus::default();
        set_authenticated(&empty);
        return Ok(empty);
    }
    let session = match consume_prefetched_auth_session().await {
        Some(res) => res?,
        None => probe_auth_session_typed().await?,
    };
    set_authenticated(&session);
    Ok(session)
}

pub async fn verify_auth_session_background_typed()
-> std::result::Result<WebSessionStatus, WebRpcError> {
    let session = match consume_prefetched_auth_session().await {
        Some(res) => res?,
        None => probe_auth_session_typed().await?,
    };
    if session.authenticated {
        set_authenticated(&session);
    }
    Ok(session)
}

pub async fn auth_session() -> Result<WebSessionStatus> {
    auth_session_typed().await.map_err(into_anyhow_rpc_error)
}

pub async fn auth_pair(code: &str, device_label: &str) -> Result<WebSessionStatus> {
    let session = engine()
        .request_auth_pair(code, device_label)
        .await
        .map_err(into_anyhow_rpc_error)?;
    if session.authenticated {
        let _ = engine()
            .host()
            .storage_set(WEB_LOGGED_OUT_STORAGE_KEY, None)
            .await;
    }
    set_authenticated(&session);
    Ok(session)
}

pub async fn auth_logout() -> Result<()> {
    host_post(
        "canban:storage:set",
        json!({ "key": WEB_LOGGED_OUT_STORAGE_KEY, "value": "1" }),
    );
    host_post("canban:auth:logout", json!({}));
    spawn_root(async move {
        let _ = engine()
            .host()
            .http_fetch(WebHttpRequest {
                method: "POST".to_owned(),
                path: "/api/auth/logout".to_owned(),
                body: Some(json!({})),
                timeout_ms: LOGOUT_HTTP_TIMEOUT_MS,
            })
            .await;
    });
    notify_unauthorized();
    Ok(())
}

// ============================================================================
// Routed RPCs & Snapshot Hydration
// ============================================================================

async fn ensure_outbox_loaded() {
    let rx_opt = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() || st.is_slot_loaded(SyncSlot::Outbox) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        st.outbox_load_waiters.push(tx);
        Some(rx)
    });
    if let Some(rx) = rx_opt {
        init_sync_storage();
        let _ = rx.await;
    }
}

pub async fn call_routed(
    method: &str,
    params: Value,
    _active_project_id: Option<&str>,
) -> Result<Value> {
    if method == "utilities.state" {
        return Ok(engine().local_utilities_state().await);
    }
    if method == "utilities.configure" {
        let state = engine()
            .local_utilities_configure(&params)
            .await
            .map_err(into_anyhow_rpc_error)?;
        broadcast_event(BackendEvent::UtilitiesChanged {
            host_id: "local".to_owned(),
            state: state.clone(),
        });
        return Ok(state);
    }
    let params = crate::with_ui_projection(method, params);
    let decision = canban_sync::classify_remote_mutation(method, &params);
    let is_queueable = matches!(decision, QueueDecision::Queue(_));
    if is_queueable {
        ensure_outbox_loaded().await;
    }
    let now = now_ms();

    enum PreCallAction {
        Return(Result<Value>),
        Enqueued {
            res: Result<Value>,
            offline: bool,
            kick_flush: bool,
            needs_persist: bool,
        },
        SendOnline {
            wire_params: Value,
            session_gen: u64,
        },
    }

    let pre = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let offline = is_offline_now();
        if offline && method == "card.resolve.preview" {
            let cid = params["card_id"].as_str().unwrap_or("");
            return PreCallAction::Return(st.sync.offline_resolve_preview(cid));
        }
        if is_queueable && let Some(mut res) = st.sync.try_enqueue_offline(method, &params, now) {
            let mut needs_persist = false;
            if let Ok(ref mut receipt) = res {
                if !offline && let Some(obj) = receipt.as_object_mut() {
                    obj.insert("optimistic_online".into(), json!(true));
                }
                st.projection_dirty = true;
                needs_persist = st.mark_slot_persist_dirty(SyncSlot::Outbox)
                    | st.mark_slot_persist_dirty(SyncSlot::Cache);
            }
            return PreCallAction::Enqueued {
                res,
                offline,
                kick_flush: !offline && engine().is_authenticated(),
                needs_persist,
            };
        }
        if offline && let QueueDecision::RejectOffline(msg) = decision {
            return PreCallAction::Return(Err(anyhow!("{msg}")));
        }
        if offline && method == "chat.messages.list" {
            return PreCallAction::Return(Err(anyhow!("Offline")));
        }
        if offline
            && canban_sync::is_read_cacheable_method(method)
            && let Some(cached) = st.sync.cached_read(method, &params, now)
        {
            return PreCallAction::Return(Ok(cached));
        }
        let session_gen = st.session_gen;
        let wire_params = st.sync.prepare_online_mutation_params(method, params, now);
        PreCallAction::SendOnline {
            wire_params,
            session_gen,
        }
    });

    let (wire_params, captured_session_gen) = match pre {
        PreCallAction::Return(res) => return res,
        PreCallAction::Enqueued {
            res,
            offline,
            kick_flush,
            needs_persist,
        } => {
            if needs_persist {
                kick_storage_persist();
            }
            if res.is_ok() {
                if offline {
                    broadcast_event(BackendEvent::local(AppEvent::Changed {
                        topic: "application",
                        card_id: None,
                    }));
                }
                broadcast_event(BackendEvent::HostStatusChanged);
                if kick_flush {
                    flush_outbox();
                } else {
                    schedule_outbox_retry();
                }
            }
            return res;
        }
        PreCallAction::SendOnline {
            wire_params,
            session_gen,
        } => (wire_params, session_gen),
    };

    match raw_rpc_call(method, &wire_params).await {
        Ok(mut result) => {
            let done_now = now_ms();
            let (stale_session, needs_persist) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen || !engine().is_authenticated() {
                    return (true, false);
                }
                let mut dirty = false;
                if canban_sync::is_read_cacheable_method(method) {
                    if st
                        .sync
                        .record_online_read(method, &wire_params, &result, done_now)
                    {
                        dirty |= st.mark_slot_persist_dirty(SyncSlot::Cache);
                    }
                    st.sync
                        .augment_online_read_response(method, &wire_params, &mut result);
                } else if st
                    .sync
                    .record_online_mutation(method, &wire_params, &result, done_now)
                {
                    dirty |= st.mark_slot_persist_dirty(SyncSlot::Cache);
                }
                (false, dirty)
            });
            if needs_persist {
                kick_storage_persist();
            }
            if stale_session {
                anyhow::bail!("Session changed");
            }
            Ok(result)
        }
        Err(RpcCallError::Unauthorized) => anyhow::bail!("Session expired"),
        Err(RpcCallError::Server(msg)) => anyhow::bail!("{msg}"),
        Err(RpcCallError::Transport(err_msg)) => {
            let err_now = now_ms();
            let fallback = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen || !engine().is_authenticated() {
                    return None;
                }
                if let Some(res) = st
                    .sync
                    .enqueue_on_transport_error(method, &wire_params, err_now)
                {
                    let mut dirty = false;
                    if res.is_ok() {
                        st.projection_dirty = true;
                        dirty = st.mark_slot_persist_dirty(SyncSlot::Outbox)
                            | st.mark_slot_persist_dirty(SyncSlot::Cache);
                    }
                    return Some((res, true, dirty));
                }
                if method != "chat.messages.list"
                    && canban_sync::is_read_cacheable_method(method)
                    && let Some(cached) = st.sync.cached_read(method, &wire_params, err_now)
                {
                    return Some((Ok(cached), false, false));
                }
                if method == "card.resolve.preview" {
                    let cid = wire_params["card_id"].as_str().unwrap_or("");
                    return Some((st.sync.offline_resolve_preview(cid), false, false));
                }
                None
            });
            if let Some((res, enqueued, needs_persist)) = fallback {
                if needs_persist {
                    kick_storage_persist();
                }
                if enqueued && res.is_ok() {
                    broadcast_event(BackendEvent::local(AppEvent::Changed {
                        topic: "application",
                        card_id: None,
                    }));
                    broadcast_event(BackendEvent::HostStatusChanged);
                    schedule_outbox_retry();
                }
                return res;
            }
            anyhow::bail!("{err_msg}")
        }
    }
}

pub async fn call_local(method: &str, params: Value) -> Result<Value> {
    call_routed(method, params, None).await
}

pub async fn call_all_hosts(method: &str, params: Value) -> Vec<(String, Result<Value>)> {
    vec![("local".to_owned(), call_routed(method, params, None).await)]
}

pub async fn merged_snapshot_if_changed() -> Result<Option<Snapshot>> {
    let now_start = now_ms();
    let eng = engine();
    let (offline_projected, last_hash, captured_session_gen) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let session_gen = st.session_gen;
        if is_offline_now()
            && let Some(projected) = st
                .sync
                .last_server_snapshot
                .as_ref()
                .map(|snap| project_snapshot_with_health(&st, snap, now_start))
        {
            st.projection_dirty = false;
            st.snapshot_painted = true;
            return (Some(projected), None, session_gen);
        }
        (None, eng.last_state_hash(), session_gen)
    });
    if let Some(projected) = offline_projected {
        return Ok(Some(projected));
    }

    let mut params = json!({ "view": "mobile" });
    if let Some(hash) = last_hash {
        params["if_none_match"] = json!(hash);
    }
    let val = match raw_rpc_call("app.state", &params).await {
        Ok(v) => v,
        Err(RpcCallError::Unauthorized) => anyhow::bail!("Session expired"),
        Err(RpcCallError::Server(msg)) => anyhow::bail!("{msg}"),
        Err(RpcCallError::Transport(msg)) => {
            let err_now = now_ms();
            let cold_boot_fallback = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen
                    || !eng.is_authenticated()
                    || st.snapshot_painted
                {
                    return None;
                }
                let projected = st
                    .sync
                    .last_server_snapshot
                    .as_ref()
                    .map(|snap| project_snapshot_with_health(&st, snap, err_now))?;
                st.projection_dirty = false;
                st.snapshot_painted = true;
                st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
                Some((projected, st.ws_deferred_resync_timer_gen, st.session_gen))
            });
            if let Some((projected, timer_gen, session_gen)) = cold_boot_fallback {
                // Cold-boot paint fell back to the cached snapshot on a transient transport error;
                // schedule a deferred resync so live server state is fetched once connectivity recovers.
                set_timeout_root(Duration::from_millis(2_000), move || {
                    let should_fire = STATE.with(|s| {
                        let st = s.borrow();
                        st.ws_deferred_resync_timer_gen == timer_gen
                            && st.session_gen == session_gen
                            && engine().is_authenticated()
                            && !is_offline_now()
                    });
                    if should_fire {
                        broadcast_event(BackendEvent::local(AppEvent::Changed {
                            topic: "resync",
                            card_id: None,
                        }));
                    }
                });
                return Ok(Some(projected));
            }
            anyhow::bail!("{msg}")
        }
    };
    if val.get("unchanged").and_then(Value::as_bool) == Some(true) {
        let sync_now = now_ms();
        let projected_if_dirty = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if st.session_gen != captured_session_gen || !eng.is_authenticated() {
                return None;
            }
            if let Some(hash) = val.get("state_hash").and_then(Value::as_str) {
                eng.commit_snapshot_hash(Some(hash.to_owned()));
            }
            st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
            eng.mark_ws_resynced();
            st.sync.mark_resynced(sync_now);
            st.sync.health.last_synced_at_ms = Some(sync_now);
            if st.sync.snapshot_cached_at_ms.is_none() && st.sync.last_server_snapshot.is_some() {
                st.sync.snapshot_cached_at_ms = Some(sync_now);
                st.sync.health.snapshot_cached_at_ms = Some(sync_now);
            }
            if st.projection_dirty
                && let Some(projected) = st
                    .sync
                    .last_server_snapshot
                    .as_ref()
                    .map(|snap| project_snapshot_with_health(&st, snap, sync_now))
            {
                st.projection_dirty = false;
                st.snapshot_painted = true;
                return Some(projected);
            }
            None
        });
        return Ok(projected_if_dirty);
    }
    let (config, snapshot) = WebClientEngine::<WasmWebHost>::decode_snapshot_envelope(val)
        .map_err(into_anyhow_rpc_error)?;
    let sync_now = now_ms();
    let (projected, needs_persist) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.session_gen != captured_session_gen || !eng.is_authenticated() {
            return (None, false);
        }
        if let Some(cfg) = config {
            eng.set_cached_config(cfg);
        }
        st.sync
            .update_server_snapshot_at(snapshot.clone(), sync_now);
        st.projection_dirty = false;
        st.snapshot_painted = true;
        st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
        eng.mark_ws_resynced();
        st.sync.mark_resynced(sync_now);
        let dirty = st.mark_slot_persist_dirty(SyncSlot::Snapshot);
        if !snapshot.client.host_summaries.is_empty() {
            eng.set_cached_hosts(snapshot.client.sorted_host_summaries());
        }
        (
            Some(project_snapshot_with_health(&st, &snapshot, sync_now)),
            dirty,
        )
    });
    if needs_persist {
        kick_storage_persist();
    }
    let Some(projected) = projected else {
        anyhow::bail!("Session changed");
    };
    Ok(Some(projected))
}

pub async fn merged_snapshot() -> Result<Snapshot> {
    if let Some(snapshot) = merged_snapshot_if_changed().await? {
        commit_snapshot_hash(snapshot.state_hash.clone());
        return Ok(snapshot);
    }
    let now = now_ms();
    if let Some(cached) = STATE.with(|s| {
        let st = s.borrow();
        st.sync
            .last_server_snapshot
            .as_ref()
            .map(|snap| project_snapshot_with_health(&st, snap, now))
    }) {
        return Ok(cached);
    }
    clear_snapshot_hash();
    let snapshot = merged_snapshot_if_changed()
        .await?
        .ok_or_else(|| anyhow!("app.state returned unchanged without cached snapshot"))?;
    commit_snapshot_hash(snapshot.state_hash.clone());
    Ok(snapshot)
}

pub async fn merged_runtime_state() -> Result<Option<RuntimeState>> {
    match call_routed("runtime.state", json!({}), None).await {
        Ok(val) => {
            let rt_val = val.get("runtime").cloned().unwrap_or(val);
            let state: RuntimeState =
                serde_json::from_value(rt_val).context("decode runtime.state")?;
            Ok(Some(state))
        }
        Err(_) => Ok(None),
    }
}

// ============================================================================
// WebSocket Signals & Unified WsAction Dispatcher (Backed by WebClientEngine)
// ============================================================================

fn ensure_ws_state_signal() -> Signal<WsConnectionState> {
    let existing = STATE.with(|s| {
        s.borrow()
            .ws_state
            .filter(|sig| untracked(|| sig.try_get()).is_some())
    });
    if let Some(sig) = existing {
        return sig;
    }
    let initial = engine().ws_state();
    let sig = run_in_root_owner(|| signal(initial));
    STATE.with(|s| s.borrow_mut().ws_state = Some(sig));
    sig
}

fn ensure_ws_banner_signal() -> Signal<bool> {
    let existing = STATE.with(|s| {
        s.borrow()
            .ws_banner_visible
            .filter(|sig| untracked(|| sig.try_get()).is_some())
    });
    if let Some(sig) = existing {
        return sig;
    }
    let initial = engine().ws_banner_visible();
    let sig = run_in_root_owner(|| signal(initial));
    STATE.with(|s| s.borrow_mut().ws_banner_visible = Some(sig));
    sig
}

fn ensure_reconnect_epoch_signal() -> Signal<u64> {
    let existing = STATE.with(|s| {
        s.borrow()
            .reconnect_epoch
            .filter(|sig| untracked(|| sig.try_get()).is_some())
    });
    if let Some(sig) = existing {
        return sig;
    }
    let initial = engine().reconnect_epoch();
    let sig = run_in_root_owner(|| signal(initial));
    STATE.with(|s| s.borrow_mut().reconnect_epoch = Some(sig));
    sig
}

fn ensure_cache_hydrated_epoch_signal() -> Signal<u64> {
    let existing = STATE.with(|s| s.borrow().cache_hydrated_epoch.live_signal_or_initial());
    match existing {
        Ok(sig) => sig,
        Err(initial) => {
            let sig = run_in_root_owner(|| signal(initial));
            STATE.with(|s| s.borrow_mut().cache_hydrated_epoch.signal = Some(sig));
            sig
        }
    }
}

fn ensure_proxy_auth_required_signal() -> Signal<bool> {
    let existing = STATE.with(|s| {
        s.borrow()
            .proxy_auth_required
            .filter(|sig| untracked(|| sig.try_get()).is_some())
    });
    if let Some(sig) = existing {
        return sig;
    }
    let initial = engine().proxy_auth_required();
    let sig = run_in_root_owner(|| signal(initial));
    STATE.with(|s| s.borrow_mut().proxy_auth_required = Some(sig));
    sig
}

fn sync_ws_signals() {
    let eng = engine();
    let (ws_state, banner, epoch, _, _) = eng.ws_machine_snapshot();
    let proxy_req = eng.proxy_auth_required();
    let (s_state, s_banner, s_proxy, s_epoch) = STATE.with(|s| {
        let st = s.borrow();
        (
            st.ws_state,
            st.ws_banner_visible,
            st.proxy_auth_required,
            st.reconnect_epoch,
        )
    });
    if let Some(sig) = s_state {
        let _ = sig.try_set(ws_state);
    }
    if let Some(sig) = s_banner {
        let _ = sig.try_set(banner);
    }
    if let Some(sig) = s_proxy {
        let _ = sig.try_set(proxy_req);
    }
    if let Some(sig) = s_epoch {
        let _ = sig.try_set(epoch);
    }
}

pub fn init_ws_signals() {
    let _ = ensure_ws_state_signal();
    let _ = ensure_ws_banner_signal();
    let _ = ensure_proxy_auth_required_signal();
    let _ = ensure_reconnect_epoch_signal();
    let _ = ensure_cache_hydrated_epoch_signal();
}

fn bump_cache_hydrated_epoch() {
    let (sig, next) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let next = st.cache_hydrated_epoch.value.wrapping_add(1);
        (st.cache_hydrated_epoch.set_value(next), next)
    });
    if let Some(sig) = sig {
        let _ = sig.try_set(next);
    }
}

pub fn cache_hydrated_epoch() -> u64 {
    ensure_cache_hydrated_epoch_signal().get()
}

pub fn reconnect_epoch() -> u64 {
    ensure_reconnect_epoch_signal().get()
}

pub fn ws_connection_state() -> WsConnectionState {
    ensure_ws_state_signal().get()
}

pub fn ws_banner_visible() -> bool {
    ensure_ws_banner_signal().get()
}

pub fn proxy_auth_required() -> bool {
    ensure_proxy_auth_required_signal().get()
}

pub fn trigger_proxy_reauth() {
    host_post("canban:auth:reauth", json!({}));
}

pub fn mark_proxy_auth_required() {
    let now = now_ms();
    let old_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
        st.sync.on_ws_disconnect(now);
        st.ws_ping_probe_timer.take()
    });
    drop(old_timer);
    let _ = engine().mark_proxy_auth_required();
    sync_ws_signals();
    broadcast_event(BackendEvent::HostStatusChanged);
}

fn start_adaptive_ping_probe() {
    let ping_timeout_ms = STATE.with(|s| s.borrow().sync.health.adaptive_ping_timeout_ms());
    let actions = engine().start_ping_probe_with_timeout(ping_timeout_ms, false);
    apply_ws_actions(actions);
}

fn apply_ws_actions(actions: Vec<WsAction>) {
    sync_ws_signals();
    let eng = engine();
    let captured_session_gen = STATE.with(|s| s.borrow().session_gen);
    let mut notify_host_status = false;

    for action in actions {
        match action {
            WsAction::Connect { .. } | WsAction::CloseSocket { .. } => {
                notify_host_status = true;
            }
            WsAction::SchedulePingTimeout {
                probe_gen,
                delay_ms,
            } => {
                let handle = set_timeout_root(Duration::from_millis(delay_ms.max(1)), move || {
                    if !is_session_gen_current(captured_session_gen) {
                        return;
                    }
                    let actions = engine().on_ws_ping_timeout(probe_gen);
                    if !actions.is_empty() {
                        STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            st.ws_deferred_resync_timer_gen =
                                st.ws_deferred_resync_timer_gen.wrapping_add(1);
                            st.sync.on_ws_disconnect(now_ms());
                        });
                        apply_ws_actions(actions);
                    }
                });
                let old = STATE.with(|s| {
                    s.borrow_mut()
                        .ws_ping_probe_timer
                        .replace(CancelOnDrop(Some(handle)))
                });
                drop(old);
            }
            WsAction::ScheduleReconnect {
                timer_gen,
                delay_ms,
            } => {
                notify_host_status = true;
                set_timeout_root(Duration::from_millis(delay_ms.max(1)), move || {
                    if !is_session_gen_current(captured_session_gen) {
                        return;
                    }
                    let actions = engine().on_ws_reconnect_timer(timer_gen);
                    apply_ws_actions(actions);
                });
            }
            WsAction::ScheduleBannerGrace {
                timer_gen,
                delay_ms,
            } => {
                set_timeout_root(Duration::from_millis(delay_ms.max(1)), move || {
                    if !is_session_gen_current(captured_session_gen) {
                        return;
                    }
                    if engine().on_ws_banner_timer(timer_gen) {
                        sync_ws_signals();
                    }
                });
            }
            WsAction::CheckAuthSession => {
                spawn_root(async move {
                    let res = probe_auth_session_typed().await;
                    if STATE.with(|s| s.borrow().session_gen != captured_session_gen) {
                        return;
                    }
                    let actions = engine().on_auth_check_complete(&res).await;
                    if let Ok(ref session) = res
                        && session.authenticated
                    {
                        set_authenticated(session);
                    }
                    apply_ws_actions(actions);
                    if matches!(res, Err(WebRpcError::ProxyAuthRequired(_))) {
                        broadcast_event(BackendEvent::HostStatusChanged);
                    }
                });
            }
            WsAction::TriggerProxyReauth => {
                trigger_proxy_reauth();
            }
            WsAction::SessionRevoked => {
                notify_unauthorized();
                return;
            }
            WsAction::OutboxOnReconnect { now_ms } => {
                outbox_on_reconnect(now_ms);
            }
            WsAction::FlushOutbox => {
                flush_outbox();
            }
            WsAction::Resync => {
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "resync",
                    card_id: None,
                }));
            }
            WsAction::SendPing { .. } | WsAction::SendPresence | WsAction::SetOutboxOffline(_) => {}
        }
    }

    // Drain any events queued directly on `WebClientEngine` (e.g. `WsAction::Resync` already handled above).
    let _ = eng.take_emitted_events();
    if notify_host_status {
        broadcast_event(BackendEvent::HostStatusChanged);
    }
}

pub fn reconnect_now() {
    install_ws_bridge();
    let actions = engine().reconnect_now();
    apply_ws_actions(actions);
}

pub fn retry_ws_connect() {
    reconnect_now();
}

pub fn install_ws_bridge() {
    install_root_owner();
    init_ws_signals();
    let already = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.ws_installed {
            true
        } else {
            st.ws_installed = true;
            false
        }
    });
    if already {
        return;
    }

    on_host_event("canban:ws:event", |payload| {
        let now = now_ms();
        let eng = engine();
        let active_gen = eng.active_socket_gen();
        let ev_gen = payload.get("gen").and_then(Value::as_u64);
        if let Some(g) = ev_gen
            && active_gen != 0
            && g != active_gen
        {
            return;
        }
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let sock_gen = ev_gen.unwrap_or(active_gen);
        let probe_actions = eng.on_ws_frame_activity(sock_gen);
        let old_timer = if !probe_actions.is_empty() {
            STATE.with(|s| s.borrow_mut().ws_ping_probe_timer.take())
        } else {
            None
        };
        drop(old_timer);

        if kind == "pong" {
            STATE.with(|s| s.borrow_mut().sync.health.record_ws_frame(now));
            if !probe_actions.is_empty() {
                apply_ws_actions(probe_actions);
            }
            return;
        }

        let (event, gap_resync, needs_persist) = STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.sync.health.record_ws_frame(now);
            let frame_seq = WebSyncEngine::extract_ws_frame_seq(payload);
            if let Some(seq) = frame_seq {
                eng.on_ws_event_seq(seq);
            }
            let gap = st.sync.check_post_reconnect_frame_gap(frame_seq, now);
            if gap {
                st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
            }
            let ev = st.sync.parse_ws_event_frame(payload, now);
            let mut dirty = false;
            if let Some(BackendEvent::ChatDelta { ref patch, .. }) = ev {
                let should_persist = patch.as_ref().is_none_or(|p| {
                    serde_json::from_value::<ChatDeltaPatch>(p.clone())
                        .is_ok_and(|dp| matches!(dp, ChatDeltaPatch::FullMessage { .. }))
                });
                if should_persist {
                    dirty |= st.mark_slot_persist_dirty(SyncSlot::Cache);
                }
            }
            (ev, gap, dirty)
        });
        if needs_persist {
            kick_storage_persist();
        }
        if !probe_actions.is_empty() {
            apply_ws_actions(probe_actions);
        }
        let already_resync = event.as_ref().is_some_and(|ev| {
            matches!(
                ev.app_event(),
                Some(AppEvent::Changed {
                    topic: "resync",
                    ..
                })
            )
        });
        if let Some(ev) = event {
            broadcast_event(ev);
        }
        if gap_resync && !already_resync {
            broadcast_event(BackendEvent::local(AppEvent::Changed {
                topic: "resync",
                card_id: None,
            }));
        }
    });

    on_host_event("canban:ws:state", |payload| {
        let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
        let eng = engine();
        let active_gen = eng.active_socket_gen();
        let ev_gen = payload
            .get("gen")
            .and_then(Value::as_u64)
            .unwrap_or(active_gen);
        let now = now_ms();

        match state {
            "open" => {
                let prev_epoch = eng.reconnect_epoch();
                let actions = eng.on_ws_open(ev_gen);
                if actions.is_empty() && !eng.ws_is_connected() {
                    return;
                }
                let is_reconnect = eng.reconnect_epoch() > prev_epoch;
                let has_engine_resync = actions.contains(&WsAction::Resync);
                let (plan, deferred_timer, old_timer) = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    let old_timer = st.ws_ping_probe_timer.take();
                    st.sync.health.record_ws_frame(now);
                    st.ws_deferred_resync_timer_gen =
                        st.ws_deferred_resync_timer_gen.wrapping_add(1);
                    let plan = st.sync.on_ws_open_plan(is_reconnect, now);
                    if has_engine_resync {
                        st.sync.awaiting_post_reconnect_frame = false;
                        st.sync.seq_at_disconnect = None;
                    }
                    let timer = match plan {
                        WsReconnectPlan::DeferredResync(delay_ms) if !has_engine_resync => Some((
                            st.ws_deferred_resync_timer_gen,
                            st.session_gen,
                            delay_ms.max(1),
                        )),
                        _ => None,
                    };
                    (plan, timer, old_timer)
                });
                drop(old_timer);
                apply_ws_actions(actions);
                broadcast_event(BackendEvent::HostStatusChanged);
                match plan {
                    WsReconnectPlan::ImmediateResync if !has_engine_resync => {
                        broadcast_event(BackendEvent::local(AppEvent::Changed {
                            topic: "resync",
                            card_id: None,
                        }));
                    }
                    WsReconnectPlan::DeferredResync(_) if !has_engine_resync => {
                        if let Some((timer_gen, captured_session_gen, delay_ms)) = deferred_timer {
                            set_timeout_root(Duration::from_millis(delay_ms), move || {
                                let should_fire = STATE.with(|s| {
                                    let mut st = s.borrow_mut();
                                    if st.ws_deferred_resync_timer_gen != timer_gen
                                        || st.session_gen != captured_session_gen
                                        || !engine().is_authenticated()
                                        || !engine().ws_is_connected()
                                        || !st.sync.awaiting_post_reconnect_frame
                                    {
                                        return false;
                                    }
                                    st.sync.awaiting_post_reconnect_frame = false;
                                    st.sync.seq_at_disconnect = None;
                                    st.sync.coalescer.should_resync_on_reconnect(now_ms(), true)
                                });
                                if should_fire {
                                    broadcast_event(BackendEvent::local(AppEvent::Changed {
                                        topic: "resync",
                                        card_id: None,
                                    }));
                                }
                            });
                        }
                    }
                    _ => {}
                }
            }
            "closed" | "error" => {
                let close_code = payload
                    .get("code")
                    .and_then(Value::as_u64)
                    .map(|c| c as u16);
                let already_failed = ev_gen == active_gen && eng.ws_attempt_failed();
                let actions = if state == "closed" {
                    eng.on_ws_closed_sync(ev_gen, close_code)
                } else {
                    eng.on_ws_error(ev_gen)
                };
                if actions.is_empty() && (ev_gen != active_gen || already_failed) {
                    return;
                }
                let old_timer = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.ws_deferred_resync_timer_gen =
                        st.ws_deferred_resync_timer_gen.wrapping_add(1);
                    st.sync.on_ws_disconnect(now);
                    st.ws_ping_probe_timer.take()
                });
                drop(old_timer);
                apply_ws_actions(actions);
                broadcast_event(BackendEvent::HostStatusChanged);
            }
            _ => {}
        }
    });

    on_host_event("canban:auth:proxy_redirect", |_| {
        mark_proxy_auth_required();
    });

    on_host_event("canban:net:state", |payload| {
        let is_online = payload
            .get("online")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let pageshow = payload
            .get("pageshow")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let was_online = replace_online(is_online);
        if pageshow && is_online && was_online {
            on_foreground();
            return;
        }
        let now = now_ms();
        if !is_online {
            let old_timer = STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
                st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
                if engine().ws_is_connected() {
                    st.sync.on_ws_disconnect(now);
                }
                st.ws_ping_probe_timer.take()
            });
            drop(old_timer);
        }
        let actions = engine().on_network_change(is_online);
        apply_ws_actions(actions);
        broadcast_event(BackendEvent::HostStatusChanged);
        if is_online && engine().is_authenticated() && !engine().proxy_auth_required() {
            outbox_on_reconnect(now);
        }
    });

    // Foreground WebSocket silence watchdog (35s idle -> adaptive ping probe) + live slow-RPC
    // telemetry refresh so blackholed sockets and degraded WANs are detected proactively.
    run_in_root_owner(|| {
        let watchdog = set_interval(Duration::from_secs(10), move || {
            let now = now_ms();
            let eng = engine();
            if !eng.is_authenticated() {
                return;
            }
            let (should_probe, notify_degraded) = STATE.with(|s| {
                let st = s.borrow();
                let probe = eng.ws_is_wanted()
                    && eng.ws_is_connected()
                    && !eng.ws_ping_probe_pending()
                    && foreground()
                    && online()
                    && st.sync.health.needs_ws_silence_probe(now);
                let degraded_in_flight =
                    st.sync.health.slowest_in_flight_ms(now) >= DEGRADED_IN_FLIGHT_MS;
                (probe, degraded_in_flight)
            });
            if should_probe {
                start_adaptive_ping_probe();
            }
            if notify_degraded {
                broadcast_event(BackendEvent::HostStatusChanged);
            }
        });
        cleanup(move || drop(watchdog));
    });
}

pub fn connect_events() {
    install_ws_bridge();
    init_sync_storage();
    let old_timer = STATE.with(|s| s.borrow_mut().ws_ping_probe_timer.take());
    drop(old_timer);
    let actions = engine().connect_ws();
    apply_ws_actions(actions);
}

pub fn disconnect_events() {
    let old_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
        st.sync.coalescer = ReconnectCoalescer::default();
        st.sync.seq_at_disconnect = None;
        st.sync.awaiting_post_reconnect_frame = false;
        st.ws_ping_probe_timer.take()
    });
    drop(old_timer);
    let actions = engine().disconnect_ws();
    apply_ws_actions(actions);
}

pub fn send_presence(is_foreground: bool) {
    set_foreground(is_foreground);
    engine().send_presence(is_foreground);
}

pub fn on_foreground() {
    set_foreground(true);
    let eng = engine();
    let was_connected = eng.ws_is_connected();
    let actions = eng.on_foreground();
    apply_ws_actions(actions);
    if was_connected && eng.is_authenticated() && !eng.proxy_auth_required() && online() {
        outbox_on_reconnect(now_ms());
    }
    if STATE.with(|s| s.borrow().push_installed) {
        request_push_status();
    }
}

// ============================================================================
// Sync Storage Hydration & Concurrent Outbox Replay
// ============================================================================

fn spawn_sync_slot_loader(
    slot: SyncSlot,
    expected_session: Option<String>,
    captured_session_gen: u64,
) {
    spawn_root(async move {
        let _guard = SyncLoadGuard {
            session_gen: captured_session_gen,
            slot,
        };
        let raw_opt = idb_get_string(slot.storage_key()).await;
        let now = now_ms();

        let (hydrated, should_flush, needs_persist, topic) = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if st.session_gen != captured_session_gen {
                return (false, false, false, None);
            }
            if !engine().is_authenticated() || st.sync.session_id != expected_session {
                st.abort_slot_load(slot);
                if slot == SyncSlot::Outbox {
                    for waiter in st.outbox_load_waiters.drain(..) {
                        let _ = waiter.send(());
                    }
                }
                return (false, false, false, None);
            }
            st.complete_slot_load(slot);
            let mut hydrated = false;
            let mut dirty = false;
            let mut should_flush = false;
            let mut topic: Option<&'static str> = None;

            match slot {
                SyncSlot::Outbox => {
                    if let Some(raw) = raw_opt {
                        if st.sync.import_outbox_json(&raw) {
                            hydrated = !st.sync.outbox.is_empty();
                        } else {
                            dirty |= st.mark_slot_persist_dirty(SyncSlot::Outbox);
                        }
                    }
                    if !st.sync.outbox.is_empty() {
                        st.projection_dirty = true;
                        dirty |= st.mark_slot_persist_dirty(SyncSlot::Outbox);
                    }
                    for waiter in st.outbox_load_waiters.drain(..) {
                        let _ = waiter.send(());
                    }
                    should_flush = true;
                    topic = Some("application");
                }
                SyncSlot::Cache => {
                    if let Some(raw) = raw_opt {
                        if st.sync.import_cache_json(&raw) {
                            hydrated = !st.sync.reads.is_empty();
                        } else {
                            dirty |= st.mark_slot_persist_dirty(SyncSlot::Cache);
                        }
                    }
                    if !st.sync.reads.is_empty() {
                        dirty |= st.mark_slot_persist_dirty(SyncSlot::Cache);
                    }
                    topic = Some("chat");
                }
                SyncSlot::Snapshot => {
                    if let Some(raw) = raw_opt {
                        if st.sync.import_snapshot_json(&raw, now) {
                            hydrated = true;
                            st.projection_dirty = true;
                            let eng = engine();
                            if eng.cached_hosts().is_empty()
                                && let Some(ref snap) = st.sync.last_server_snapshot
                                && !snap.client.host_summaries.is_empty()
                            {
                                eng.set_cached_hosts(snap.client.sorted_host_summaries());
                            }
                        } else if st.sync.last_server_snapshot.is_none() {
                            dirty |= st.mark_slot_persist_dirty(SyncSlot::Snapshot);
                        }
                    }
                    topic = Some("application");
                }
                SyncSlot::Drafts => {
                    let had_in_memory =
                        !st.sync.chat_drafts.is_empty() || !st.sync.card_drafts.is_empty();
                    if let Some(raw) = raw_opt {
                        if st.sync.import_drafts_json(&raw) {
                            hydrated =
                                !st.sync.chat_drafts.is_empty() || !st.sync.card_drafts.is_empty();
                        } else {
                            dirty |= st.mark_slot_persist_dirty(SyncSlot::Drafts);
                        }
                    }
                    if had_in_memory || st.is_slot_dirty(SyncSlot::Drafts) {
                        dirty |= st.mark_slot_persist_dirty(SyncSlot::Drafts);
                    }
                }
                SyncSlot::AcpRuntimes => {
                    let had_in_memory = st.sync.acp_runtimes_primary.is_some()
                        || !st.sync.acp_runtimes_by_host.is_empty();
                    if let Some(raw) = raw_opt {
                        if st.sync.import_acp_runtimes_json(&raw) {
                            hydrated = st.sync.acp_runtimes_primary.is_some()
                                || !st.sync.acp_runtimes_by_host.is_empty();
                        } else {
                            dirty |= st.mark_slot_persist_dirty(SyncSlot::AcpRuntimes);
                        }
                    }
                    if had_in_memory || st.is_slot_dirty(SyncSlot::AcpRuntimes) {
                        dirty |= st.mark_slot_persist_dirty(SyncSlot::AcpRuntimes);
                    }
                }
            }
            (hydrated, should_flush, dirty, topic)
        });

        if needs_persist {
            kick_storage_persist();
        }
        if hydrated {
            if slot != SyncSlot::Outbox {
                bump_cache_hydrated_epoch();
            }
            if let Some(topic) = topic {
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic,
                    card_id: None,
                }));
                broadcast_event(BackendEvent::HostStatusChanged);
            }
        }
        if should_flush {
            flush_outbox();
        }
    });
}

fn init_sync_storage() {
    let to_load: Vec<(SyncSlot, Option<String>, u64)> = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() {
            return Vec::new();
        }
        let session_gen = st.session_gen;
        let sid = st.sync.session_id.clone();
        let mut list = Vec::new();
        for slot in SyncSlot::ALL {
            if st.begin_slot_load(slot) {
                list.push((slot, sid.clone(), session_gen));
            }
        }
        list
    });

    for (slot, sid, session_gen) in to_load {
        spawn_sync_slot_loader(slot, sid, session_gen);
    }
}

fn schedule_outbox_retry() {
    let next_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() || is_offline_now() {
            return None;
        }
        let wakeup_ms = st.sync.next_retry_wakeup_ms()?;
        let delay_ms = wakeup_ms.saturating_sub(now_ms());
        st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
        Some((st.outbox_retry_timer_gen, delay_ms))
    });
    if let Some((timer_gen, delay_ms)) = next_timer {
        set_timeout_root(Duration::from_millis(delay_ms), move || {
            if STATE.with(|s| s.borrow().outbox_retry_timer_gen == timer_gen) {
                flush_outbox();
            }
        });
    }
}

fn outbox_on_reconnect(now: u64) {
    let has_items = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() || st.sync.outbox.is_empty() {
            return false;
        }
        st.sync.on_reconnect(now);
        true
    });
    if has_items {
        flush_outbox();
    }
}

pub fn flush_outbox() {
    enum FlushStart {
        Run {
            session_gen: u64,
            flush_gen: u64,
            sig_tx: UnboundedSender<FlushSignal>,
            sig_rx: UnboundedReceiver<FlushSignal>,
        },
        WakeRunning(UnboundedSender<FlushSignal>),
        NeedLoad,
        Skip,
    }
    let start = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !engine().is_authenticated() || is_offline_now() {
            return FlushStart::Skip;
        }
        if !st.is_slot_loaded(SyncSlot::Outbox) {
            return FlushStart::NeedLoad;
        }
        if st.sync.outbox.is_empty() {
            return FlushStart::Skip;
        }
        if let OutboxFlushState::Running(tx) = &st.outbox_flush {
            return FlushStart::WakeRunning(tx.clone());
        }
        let (sig_tx, sig_rx) = unbounded_channel::<FlushSignal>();
        st.flush_gen = st.flush_gen.wrapping_add(1);
        st.outbox_flush = OutboxFlushState::Running(sig_tx.clone());
        FlushStart::Run {
            session_gen: st.session_gen,
            flush_gen: st.flush_gen,
            sig_tx,
            sig_rx,
        }
    });
    let (captured_session_gen, captured_flush_gen, sig_tx, mut sig_rx) = match start {
        FlushStart::Run {
            session_gen,
            flush_gen,
            sig_tx,
            sig_rx,
        } => (session_gen, flush_gen, sig_tx, sig_rx),
        FlushStart::WakeRunning(tx) => {
            let _ = tx.send(FlushSignal::Wake);
            return;
        }
        FlushStart::NeedLoad => {
            init_sync_storage();
            return;
        }
        FlushStart::Skip => {
            schedule_outbox_retry();
            return;
        }
    };

    spawn_root(async move {
        let flush_guard = OutboxFlushGuard {
            flush_gen: captured_flush_gen,
        };
        let mut any_changed = false;
        let mut auth_revoked = false;
        let mut active_tasks: usize = 0;

        loop {
            if !auth_revoked {
                let batch = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.session_gen != captured_session_gen
                        || st.flush_gen != captured_flush_gen
                        || !engine().is_authenticated()
                        || !st.is_slot_loaded(SyncSlot::Outbox)
                        || is_offline_now()
                    {
                        return Vec::new();
                    }
                    st.sync
                        .next_ready_replays(now_ms(), MAX_CONCURRENT_OUTBOX_IN_FLIGHT)
                });
                for step in batch {
                    active_tasks += 1;
                    let tx = sig_tx.clone();
                    spawn_root(async move {
                        let res = raw_rpc_call(step.method, &step.params).await;
                        let _ = tx.send(FlushSignal::Done(step, res));
                    });
                }
            }

            if active_tasks == 0 {
                let finished = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.session_gen != captured_session_gen || st.flush_gen != captured_flush_gen
                    {
                        return true;
                    }
                    if !auth_revoked
                        && engine().is_authenticated()
                        && st.is_slot_loaded(SyncSlot::Outbox)
                        && !is_offline_now()
                        && !st.sync.outbox.is_empty()
                        && st.sync.has_queued_ops()
                    {
                        let next_ready = st.sync.next_ready_replays(now_ms(), 1);
                        if !next_ready.is_empty() {
                            for step in next_ready {
                                active_tasks += 1;
                                let tx = sig_tx.clone();
                                spawn_root(async move {
                                    let res = raw_rpc_call(step.method, &step.params).await;
                                    let _ = tx.send(FlushSignal::Done(step, res));
                                });
                            }
                            return false;
                        }
                    }
                    st.outbox_flush = OutboxFlushState::Idle;
                    true
                });
                if finished {
                    break;
                }
            }

            let Some(signal_msg) = sig_rx.recv().await else {
                break;
            };
            let (step, rpc_res) = match signal_msg {
                FlushSignal::Wake => continue,
                FlushSignal::Done(step, res) => {
                    active_tasks = active_tasks.saturating_sub(1);
                    (step, res)
                }
            };

            match rpc_res {
                Ok(reply) => {
                    let now = now_ms();
                    let applied = STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        if st.session_gen != captured_session_gen
                            || st.flush_gen != captured_flush_gen
                            || !engine().is_authenticated()
                        {
                            return None;
                        }
                        let outcome = st.sync.record_replay_ok(&step.mutation_id, &reply, now);
                        st.projection_dirty = true;
                        let dirty = st.mark_slot_persist_dirty(SyncSlot::Outbox)
                            | st.mark_slot_persist_dirty(SyncSlot::Cache);
                        Some((outcome, st.sync.host_id.clone(), dirty))
                    });
                    let Some((outcome, host_id, needs_persist)) = applied else {
                        auth_revoked = true;
                        continue;
                    };
                    if needs_persist {
                        kick_storage_persist();
                    }
                    any_changed = true;
                    let replay_host = if !step.host_id.is_empty() {
                        step.host_id.as_str()
                    } else {
                        host_id.as_str()
                    };
                    for ev in build_outbox_replay_events(
                        &outcome,
                        step.method,
                        &step.params,
                        Ok(&reply),
                        replay_host,
                    ) {
                        broadcast_event(ev);
                    }
                    broadcast_event(BackendEvent::HostStatusChanged);
                }
                Err(RpcCallError::Unauthorized) => {
                    auth_revoked = true;
                }
                Err(RpcCallError::Transport(err_msg)) => {
                    let now = now_ms();
                    let recorded = STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        if st.session_gen != captured_session_gen
                            || st.flush_gen != captured_flush_gen
                            || !engine().is_authenticated()
                        {
                            return None;
                        }
                        let outcome =
                            st.sync
                                .record_replay_err(&step.mutation_id, &err_msg, true, now);
                        st.projection_dirty = true;
                        let dirty = st.mark_slot_persist_dirty(SyncSlot::Outbox);
                        Some((outcome, st.sync.host_id.clone(), dirty))
                    });
                    if let Some((outcome, host_id, needs_persist)) = recorded {
                        if needs_persist {
                            kick_storage_persist();
                        }
                        any_changed = true;
                        let replay_host = if !step.host_id.is_empty() {
                            step.host_id.as_str()
                        } else {
                            host_id.as_str()
                        };
                        for ev in build_outbox_replay_events(
                            &outcome,
                            step.method,
                            &step.params,
                            Err(&err_msg),
                            replay_host,
                        ) {
                            broadcast_event(ev);
                        }
                        broadcast_event(BackendEvent::HostStatusChanged);
                    }
                }
                Err(RpcCallError::Server(err_msg)) => {
                    let mut refreshed_snap: Option<Snapshot> = None;
                    let mut refresh_transport_err = false;
                    if WebSyncEngine::needs_snapshot_refresh(&err_msg) {
                        match raw_rpc_call("app.state", &json!({ "view": "mobile" })).await {
                            Ok(val) => {
                                if let Ok((cfg, snap)) =
                                    WebClientEngine::<WasmWebHost>::decode_snapshot_envelope(val)
                                {
                                    let still_current = STATE.with(|s| {
                                        let st = s.borrow();
                                        st.session_gen == captured_session_gen
                                            && st.flush_gen == captured_flush_gen
                                            && engine().is_authenticated()
                                    });
                                    if !still_current {
                                        auth_revoked = true;
                                        continue;
                                    }
                                    if let Some(cfg) = cfg {
                                        engine().set_cached_config(cfg);
                                    }
                                    refreshed_snap = Some(snap);
                                }
                            }
                            Err(RpcCallError::Unauthorized) => {
                                auth_revoked = true;
                                continue;
                            }
                            Err(RpcCallError::Transport(_)) => {
                                refresh_transport_err = true;
                            }
                            Err(RpcCallError::Server(_)) => {}
                        }
                    }
                    let now = now_ms();
                    let recorded = STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        if st.session_gen != captured_session_gen
                            || st.flush_gen != captured_flush_gen
                            || !engine().is_authenticated()
                        {
                            return None;
                        }
                        let has_refreshed = refreshed_snap.is_some();
                        let outcome = st.sync.record_replay_err_with_snapshot(
                            &step.mutation_id,
                            &err_msg,
                            refresh_transport_err,
                            refreshed_snap,
                            now,
                        );
                        st.projection_dirty = true;
                        let mut dirty = st.mark_slot_persist_dirty(SyncSlot::Outbox);
                        if has_refreshed {
                            st.sync.snapshot_cached_at_ms = Some(now);
                            st.sync.health.record_snapshot_synced(now);
                            dirty |= st.mark_slot_persist_dirty(SyncSlot::Snapshot);
                        }
                        Some((outcome, st.sync.host_id.clone(), dirty))
                    });
                    let Some((outcome, host_id, needs_persist)) = recorded else {
                        auth_revoked = true;
                        continue;
                    };
                    if needs_persist {
                        kick_storage_persist();
                    }
                    any_changed = true;
                    let replay_host = if !step.host_id.is_empty() {
                        step.host_id.as_str()
                    } else {
                        host_id.as_str()
                    };
                    for ev in build_outbox_replay_events(
                        &outcome,
                        step.method,
                        &step.params,
                        Err(&err_msg),
                        replay_host,
                    ) {
                        broadcast_event(ev);
                    }
                    broadcast_event(BackendEvent::HostStatusChanged);
                }
            }
        }
        drop(flush_guard);
        let still_current = STATE.with(|s| {
            let st = s.borrow();
            st.session_gen == captured_session_gen && st.flush_gen == captured_flush_gen
        });
        if still_current {
            if any_changed {
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "application",
                    card_id: None,
                }));
                broadcast_event(BackendEvent::HostStatusChanged);
            }
            schedule_outbox_retry();
        }
    });
}

// ============================================================================
// Web Push, Service Worker & PWA Install Bridges
// ============================================================================

fn set_push_status_val(status: WebPushStatus) {
    if let Some(sig) = STATE.with(|s| s.borrow().push_status) {
        let _ = sig.try_set(status);
    }
}

fn set_push_busy_val(busy: bool) {
    if let Some(sig) = STATE.with(|s| s.borrow().push_busy) {
        let _ = sig.try_set(busy);
    }
}

fn set_push_error_val(err: impl Into<String>) {
    if let Some(sig) = STATE.with(|s| s.borrow().push_error) {
        let _ = sig.try_set(err.into());
    }
}

fn set_push_test_status_val(msg: impl Into<String>) {
    if let Some(sig) = STATE.with(|s| s.borrow().push_test_status) {
        let _ = sig.try_set(msg.into());
    }
}

pub fn install_push_bridge() {
    install_root_owner();
    let (
        need_status,
        need_busy,
        need_error,
        need_test,
        need_sw,
        sw_initial,
        need_pwa,
        pwa_initial,
        already,
    ) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let already = std::mem::replace(&mut st.push_installed, true);
        (
            st.push_status.is_none(),
            st.push_busy.is_none(),
            st.push_error.is_none(),
            st.push_test_status.is_none(),
            st.sw_update_ready.signal().is_none(),
            st.sw_update_ready.value,
            st.pwa_installable.signal().is_none(),
            st.pwa_installable.value,
            already,
        )
    });
    if need_status || need_busy || need_error || need_test || need_sw || need_pwa {
        let created = run_in_root_owner(|| {
            (
                need_status.then(|| signal(WebPushStatus::default())),
                need_busy.then(|| signal(false)),
                need_error.then(|| signal(String::new())),
                need_test.then(|| signal(String::new())),
                need_sw.then(|| signal(sw_initial)),
                need_pwa.then(|| signal(pwa_initial)),
            )
        });
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.push_status = st.push_status.or(created.0);
            st.push_busy = st.push_busy.or(created.1);
            st.push_error = st.push_error.or(created.2);
            st.push_test_status = st.push_test_status.or(created.3);
            st.sw_update_ready.attach_if_missing(created.4);
            st.pwa_installable.attach_if_missing(created.5);
        });
    }
    if already {
        return;
    }

    on_host_event("canban:push:status", |payload| {
        let parsed: WebPushStatus = serde_json::from_value(payload.clone()).unwrap_or_default();
        set_push_status_val(parsed);
    });

    on_host_event("canban:push:subscribed", |payload| {
        if payload.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = payload
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Failed to enable notifications")
                .to_owned();
            set_push_busy_val(false);
            set_push_error_val(err);
            request_push_status();
            return;
        }
        let field = |k: &str| {
            payload
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let (Some(endpoint), Some(p256dh), Some(auth)) =
            (field("endpoint"), field("p256dh"), field("auth"))
        else {
            set_push_busy_val(false);
            set_push_error_val("Invalid push subscription");
            request_push_status();
            return;
        };
        spawn_root(async move {
            let res = call_local(
                "web.push.subscribe",
                json!({ "endpoint": endpoint, "p256dh": p256dh, "auth": auth }),
            )
            .await;
            set_push_busy_val(false);
            match res {
                Ok(_) => {
                    set_push_error_val("");
                    set_push_test_status_val("");
                }
                Err(err) => set_push_error_val(err.to_string()),
            }
            request_push_status();
        });
    });

    on_host_event("canban:push:unsubscribed", |payload| {
        let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let endpoint = payload
            .get("endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(endpoint) = endpoint {
            spawn_root(async move {
                let res = call_local("web.push.unsubscribe", json!({ "endpoint": endpoint })).await;
                set_push_busy_val(false);
                set_push_test_status_val("");
                match res {
                    Ok(_) => set_push_error_val(""),
                    Err(err) => set_push_error_val(err.to_string()),
                }
                request_push_status();
            });
        } else {
            set_push_busy_val(false);
            set_push_test_status_val("");
            if !ok {
                let err = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Failed to disable notifications")
                    .to_owned();
                set_push_error_val(err);
            } else {
                set_push_error_val("");
            }
            request_push_status();
        }
    });

    on_host_event("canban:navigate", |payload| {
        let Some(url) = payload
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        let listener = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if let Some(cb) = st.navigate_listener.clone() {
                Some(cb)
            } else {
                st.pending_navigate_url = Some(url.clone());
                None
            }
        });
        if let Some(cb) = listener {
            cb(url);
        }
    });

    on_host_event("canban:sw:update_ready", |payload| {
        let ready = payload
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let sig = STATE.with(|s| s.borrow_mut().sw_update_ready.set_value(ready));
        if let Some(sig) = sig {
            let _ = sig.try_set(ready);
        }
    });

    on_host_event("canban:pwa:installable", |payload| {
        let available = payload
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sig = STATE.with(|s| s.borrow_mut().pwa_installable.set_value(available));
        if let Some(sig) = sig {
            let _ = sig.try_set(available);
        }
    });
}

pub fn sw_update_ready() -> bool {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().sw_update_ready.signal())
        .map(|sig| sig.get())
        .unwrap_or(false)
}

pub fn pwa_installable() -> bool {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().pwa_installable.signal())
        .map(|sig| sig.get())
        .unwrap_or(false)
}

pub fn prompt_pwa_install() {
    install_push_bridge();
    spawn_root(async move {
        let _ = host_call("canban:pwa:prompt_install", json!({})).await;
        let sig = STATE.with(|s| s.borrow_mut().pwa_installable.set_value(false));
        if let Some(sig) = sig {
            let _ = sig.try_set(false);
        }
    });
}

pub fn set_on_navigate(cb: impl Fn(String) + 'static) {
    install_push_bridge();
    let cb: Rc<dyn Fn(String)> = Rc::new(cb);
    let pending = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.navigate_listener = Some(cb.clone());
        st.pending_navigate_url.take()
    });
    if let Some(url) = pending {
        cb(url);
    }
}

pub fn push_status() -> WebPushStatus {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().push_status)
        .map(|sig| sig.get())
        .unwrap_or_default()
}

pub fn push_busy() -> bool {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().push_busy)
        .map(|sig| sig.get())
        .unwrap_or(false)
}

pub fn push_error() -> String {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().push_error)
        .map(|sig| sig.get())
        .unwrap_or_default()
}

pub fn push_test_status() -> String {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().push_test_status)
        .map(|sig| sig.get())
        .unwrap_or_default()
}

pub fn request_push_status() {
    install_push_bridge();
    host_post("canban:push:status", json!({}));
    let should_prefetch = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if engine().is_authenticated() && matches!(st.vapid_key, VapidKeyState::Unloaded) {
            st.vapid_key = VapidKeyState::Prefetching;
            true
        } else {
            false
        }
    });
    if should_prefetch {
        spawn_root(async move {
            let fetched = call_local("web.push.vapid_public_key", json!({}))
                .await
                .ok()
                .and_then(|val| {
                    val.get("public_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                if matches!(st.vapid_key, VapidKeyState::Prefetching) {
                    st.vapid_key = match fetched {
                        Some(key) => VapidKeyState::Ready(key),
                        None => VapidKeyState::Unloaded,
                    };
                }
            });
        });
    }
}

pub fn enable_web_push() {
    install_push_bridge();
    if STATE
        .with(|s| s.borrow().push_busy)
        .is_some_and(|sig| sig.get_untracked())
    {
        return;
    }
    set_push_busy_val(true);
    set_push_error_val("");
    set_push_test_status_val("");
    let cached_vapid = STATE.with(|s| s.borrow().vapid_key.cached_key());
    host_post(
        "canban:push:subscribe",
        json!({ "vapid_public_key": cached_vapid }),
    );
}

pub fn disable_web_push() {
    install_push_bridge();
    if STATE
        .with(|s| s.borrow().push_busy)
        .is_some_and(|sig| sig.get_untracked())
    {
        return;
    }
    set_push_busy_val(true);
    set_push_error_val("");
    set_push_test_status_val("");
    host_post("canban:push:unsubscribe", json!({}));
}

pub fn send_test_web_push() {
    install_push_bridge();
    if STATE
        .with(|s| s.borrow().push_busy)
        .is_some_and(|sig| sig.get_untracked())
    {
        return;
    }
    let seq = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.push_test_seq = st.push_test_seq.wrapping_add(1);
        st.push_test_seq
    });
    set_push_busy_val(true);
    set_push_error_val("");
    set_push_test_status_val("");
    set_timeout_root(Duration::from_secs(15), move || {
        let still_active = STATE.with(|s| {
            let st = s.borrow();
            st.push_test_seq == seq && st.push_busy.is_some_and(|sig| sig.get_untracked())
        });
        if still_active {
            set_push_busy_val(false);
            set_push_error_val("Test notification timed out");
        }
    });
    spawn_root(async move {
        let res = call_local("web.push.test", json!({})).await;
        if STATE.with(|s| s.borrow().push_test_seq != seq) {
            return;
        }
        match res {
            Ok(val) => {
                let result: WebPushTestResult = serde_json::from_value(val).unwrap_or_default();
                set_push_busy_val(false);
                if result.delivered > 0 {
                    set_push_test_status_val("Sent");
                } else if result.failed > 0 {
                    let detail = result
                        .last_error
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    match detail {
                        Some(msg) => set_push_error_val(format!("Delivery failed: {msg}")),
                        None => set_push_error_val(format!("Delivery failed ({})", result.failed)),
                    }
                } else {
                    set_push_error_val("No active subscription");
                }
                if result.pruned > 0 {
                    request_push_status();
                }
            }
            Err(err) => {
                set_push_busy_val(false);
                set_push_error_val(err.to_string());
            }
        }
    });
}
