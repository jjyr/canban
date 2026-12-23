//! Browser WASM backend (`#[cfg(target_arch = "wasm32")]`) talking to the Canban Web Gateway:
//! - `GET /api/auth/session`, `POST /api/auth/pair`, `POST /api/auth/logout`
//! - `POST /api/rpc` via `nsh_core::prelude::fetch`
//! - `GET /api/events` WebSocket via `nsh_core` host bridge (`canban:ws:*`) with exponential
//!   backoff reconnect and foreground presence updates.
//! - Unified offline outbox, snapshot projection, conflict handling, read cache, and `ChatDelta`
//!   delivery delegated to [`crate::web_sync::WebSyncEngine`] (`canban-sync`).

#![cfg(target_arch = "wasm32")]

pub use crate::web_engine::{WebRpcError, WebSessionStatus, WsConnectionState};
use crate::{
    backend::BackendEvent,
    web_engine::{
        AUTH_HTTP_TIMEOUT_MS, WEB_DEVICE_PREFS_STORAGE_KEY, WEB_SESSION_PREFS_STORAGE_KEY,
        WebPreferences, into_anyhow_rpc_error,
    },
    web_sync::{
        DEGRADED_IN_FLIGHT_MS, MAX_CONCURRENT_OUTBOX_IN_FLIGHT, PendingReplay, QuotaEvictionStep,
        ReplayOutcome, WEB_ACP_RUNTIMES_STORAGE_KEY, WEB_DRAFTS_STORAGE_KEY,
        WEB_SNAPSHOT_STORAGE_KEY, WebSyncEngine, WsReconnectPlan,
    },
};
use anyhow::{Context, Result, anyhow};
use canban_sync::QueueDecision;
use canban_types::{
    AppEvent, ChatDeltaPatch, Config, HostConnectionState, HostSummary, ReconnectCoalescer,
    RuntimeState, Snapshot, SyncAction, SyncItemView,
};
use nsh_core::{
    platform::{HttpBody, HttpCache, HttpRequest},
    prelude::*,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    time::Duration,
};
use tokio::sync::{
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
};

const DEFAULT_ORIGIN: &str = "http://127.0.0.1:7421";
const INITIAL_RECONNECT_MS: u64 = 500;
const MAX_RECONNECT_MS: u64 = 15_000;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageWriteResult {
    Ok,
    QuotaExceeded,
    Failed,
}

enum FlushSignal {
    Done(PendingReplay, std::result::Result<Value, RpcCallError>),
    Wake,
}

pub fn now_ms() -> u64 {
    nsh_core::time::unix_ms().max(0.0) as u64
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

enum RpcCallError {
    Unauthorized,
    Transport(String),
    Server(String),
}

struct CancelOnDrop(Option<Spawned<()>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.cancel();
        }
    }
}

struct OutboxFlushGuard {
    flush_gen: u64,
}

impl Drop for OutboxFlushGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.flush_gen == self.flush_gen
            {
                st.flush_running = false;
                st.flush_wake_tx = None;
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

struct SnapshotLoadGuard {
    session_gen: u64,
}

impl Drop for SnapshotLoadGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.session_gen == self.session_gen
            {
                st.snapshot_loading = false;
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

struct OutboxLoadGuard {
    session_gen: u64,
}

impl Drop for OutboxLoadGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.session_gen == self.session_gen
            {
                st.outbox_loading = false;
                for waiter in st.outbox_load_waiters.drain(..) {
                    let _ = waiter.send(());
                }
            }
        });
    }
}

struct CacheLoadGuard {
    session_gen: u64,
}

impl Drop for CacheLoadGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.session_gen == self.session_gen
            {
                st.cache_loading = false;
            }
        });
    }
}

struct DraftsLoadGuard {
    session_gen: u64,
}

impl Drop for DraftsLoadGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.session_gen == self.session_gen
            {
                st.drafts_loading = false;
            }
        });
    }
}

struct AcpRuntimesLoadGuard {
    session_gen: u64,
}

impl Drop for AcpRuntimesLoadGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut()
                && st.session_gen == self.session_gen
            {
                st.acp_runtimes_loading = false;
            }
        });
    }
}

struct WebState {
    origin: Option<String>,
    authenticated: bool,
    cached_config: Config,
    cached_hosts: Vec<HostSummary>,
    last_state_hash: Option<String>,
    projection_dirty: bool,
    subscribers: Vec<UnboundedSender<BackendEvent>>,
    ws_installed: bool,
    ws_connected: bool,
    ws_had_open: bool,
    ws_had_disconnect: bool,
    ws_wanted: bool,
    ws_attempt_failed: bool,
    ws_socket_gen: u64,
    ws_ping_probe_gen: u64,
    ws_ping_probe_pending: bool,
    ws_ping_probe_timer: Option<CancelOnDrop>,
    ws_state: Option<Signal<WsConnectionState>>,
    ws_state_value: WsConnectionState,
    ws_banner_visible: Option<Signal<bool>>,
    ws_banner_visible_value: bool,
    proxy_auth_required: Option<Signal<bool>>,
    proxy_auth_required_value: bool,
    reconnect_epoch: Option<Signal<u64>>,
    reconnect_epoch_value: u64,
    cache_hydrated_epoch: Option<Signal<u64>>,
    cache_hydrated_epoch_value: u64,
    ws_banner_timer_gen: u64,
    ws_deferred_resync_timer_gen: u64,
    consecutive_ws_failures: u32,
    reconnect_ms: u64,
    reconnect_scheduled: bool,
    reconnect_timer_gen: u64,
    next_retry_at: Option<u64>,
    sync: WebSyncEngine,
    prefs: WebPreferences,
    prefs_loaded: bool,
    session_gen: u64,
    flush_gen: u64,
    next_rpc_id: u64,
    outbox_loaded: bool,
    outbox_loading: bool,
    outbox_load_waiters: Vec<oneshot::Sender<()>>,
    cache_loaded: bool,
    cache_loading: bool,
    snapshot_loaded: bool,
    snapshot_loading: bool,
    drafts_loaded: bool,
    drafts_loading: bool,
    acp_runtimes_loaded: bool,
    acp_runtimes_loading: bool,
    outbox_persist_dirty: bool,
    cache_persist_dirty: bool,
    snapshot_persist_dirty: bool,
    drafts_persist_dirty: bool,
    acp_runtimes_persist_dirty: bool,
    drafts_persist_timer_gen: u64,
    drafts_persist_timer: Option<CancelOnDrop>,
    acp_runtimes_persist_timer_gen: u64,
    acp_runtimes_persist_timer: Option<CancelOnDrop>,
    persist_worker_running: bool,
    flush_running: bool,
    flush_wake_tx: Option<UnboundedSender<FlushSignal>>,
    outbox_retry_timer_gen: u64,
    auth_checking: bool,
    auth_listener: Option<Rc<dyn Fn()>>,
    push_installed: bool,
    push_status: Option<Signal<WebPushStatus>>,
    push_busy: Option<Signal<bool>>,
    push_error: Option<Signal<String>>,
    push_test_status: Option<Signal<String>>,
    push_test_seq: u64,
    vapid_public_key: Option<String>,
    vapid_prefetching: bool,
    navigate_listener: Option<Rc<dyn Fn(String)>>,
    pending_navigate_url: Option<String>,
    sw_update_ready: Option<Signal<bool>>,
    sw_update_ready_value: bool,
    pwa_installable: Option<Signal<bool>>,
    pwa_installable_value: bool,
}

impl Default for WebState {
    fn default() -> Self {
        Self {
            origin: None,
            authenticated: false,
            cached_config: Config::default(),
            cached_hosts: Vec::new(),
            last_state_hash: None,
            projection_dirty: false,
            subscribers: Vec::new(),
            ws_installed: false,
            ws_connected: false,
            ws_had_open: false,
            ws_had_disconnect: false,
            ws_wanted: false,
            ws_attempt_failed: false,
            ws_socket_gen: 0,
            ws_ping_probe_gen: 0,
            ws_ping_probe_pending: false,
            ws_ping_probe_timer: None,
            ws_state: None,
            ws_state_value: WsConnectionState::Disconnected,
            ws_banner_visible: None,
            ws_banner_visible_value: false,
            proxy_auth_required: None,
            proxy_auth_required_value: false,
            reconnect_epoch: None,
            reconnect_epoch_value: 0,
            cache_hydrated_epoch: None,
            cache_hydrated_epoch_value: 0,
            ws_banner_timer_gen: 0,
            ws_deferred_resync_timer_gen: 0,
            consecutive_ws_failures: 0,
            reconnect_ms: INITIAL_RECONNECT_MS,
            reconnect_scheduled: false,
            reconnect_timer_gen: 0,
            next_retry_at: None,
            sync: WebSyncEngine::new(),
            prefs: WebPreferences::default(),
            prefs_loaded: false,
            session_gen: 0,
            flush_gen: 0,
            next_rpc_id: 0,
            outbox_loaded: false,
            outbox_loading: false,
            outbox_load_waiters: Vec::new(),
            cache_loaded: false,
            cache_loading: false,
            snapshot_loaded: false,
            snapshot_loading: false,
            drafts_loaded: false,
            drafts_loading: false,
            acp_runtimes_loaded: false,
            acp_runtimes_loading: false,
            outbox_persist_dirty: false,
            cache_persist_dirty: false,
            snapshot_persist_dirty: false,
            drafts_persist_dirty: false,
            acp_runtimes_persist_dirty: false,
            drafts_persist_timer_gen: 0,
            drafts_persist_timer: None,
            acp_runtimes_persist_timer_gen: 0,
            acp_runtimes_persist_timer: None,
            persist_worker_running: false,
            flush_running: false,
            flush_wake_tx: None,
            outbox_retry_timer_gen: 0,
            auth_checking: false,
            auth_listener: None,
            push_installed: false,
            push_status: None,
            push_busy: None,
            push_error: None,
            push_test_status: None,
            push_test_seq: 0,
            vapid_public_key: None,
            vapid_prefetching: false,
            navigate_listener: None,
            pending_navigate_url: None,
            sw_update_ready: None,
            sw_update_ready_value: false,
            pwa_installable: None,
            pwa_installable_value: false,
        }
    }
}

thread_local! {
    static STATE: RefCell<WebState> = RefCell::new(WebState::default());
    static ROOT_OWNER: Cell<Option<Owner>> = const { Cell::new(None) };
    static FOREGROUND: Cell<bool> = const { Cell::new(true) };
    static ONLINE: Cell<bool> = const { Cell::new(true) };
}

fn is_offline(st: &WebState) -> bool {
    !ONLINE.with(Cell::get) || (!st.ws_connected && (st.ws_had_disconnect || st.ws_attempt_failed))
}

/// Captures the persistent root reactive `Owner` (called on `CanbanWeb` mount) so
/// background WS timers, outbox flushes, and persistence writes are never cancelled
/// when a child screen or sheet unmounts.
pub fn install_root_owner() {
    let owner = Owner::current();
    ROOT_OWNER.with(|slot| {
        if slot.get().is_none() {
            slot.set(Some(owner));
        }
    });
}

fn run_in_root_owner<R>(f: impl FnOnce() -> R) -> R {
    let owner = ROOT_OWNER.with(Cell::get);
    if let Some(owner) = owner {
        owner.run(f)
    } else {
        f()
    }
}

fn spawn_root(fut: impl std::future::Future<Output = ()> + 'static) -> Spawned<()> {
    run_in_root_owner(move || spawn(fut))
}

fn set_timeout_root(dur: Duration, f: impl FnOnce() + 'static) -> Spawned<()> {
    run_in_root_owner(move || set_timeout(dur, f))
}

pub fn set_on_unauthorized(cb: impl Fn() + 'static) {
    STATE.with(|s| {
        s.borrow_mut().auth_listener = Some(Rc::new(cb));
    });
}

fn parse_storage_write_result(val: &Value) -> StorageWriteResult {
    if val.get("ok").and_then(Value::as_bool) == Some(true) {
        return StorageWriteResult::Ok;
    }
    if val.get("quota_exceeded").and_then(Value::as_bool) == Some(true) {
        return StorageWriteResult::QuotaExceeded;
    }
    if val
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|e| e.to_ascii_lowercase().contains("quota"))
    {
        return StorageWriteResult::QuotaExceeded;
    }
    StorageWriteResult::Failed
}

async fn load_storage_string(key: &str) -> Option<String> {
    host_call("canban:storage:get", json!({ "key": key }))
        .await
        .ok()
        .and_then(|v| v.get("value").and_then(Value::as_str).map(str::to_owned))
}

async fn idb_get_string(key: &str) -> Option<String> {
    if let Ok(val) = host_call("canban:idb:get", json!({ "key": key })).await
        && val.get("ok").and_then(Value::as_bool) != Some(false)
        && let Some(raw) = val.get("value").and_then(Value::as_str)
    {
        return Some(raw.to_owned());
    }
    load_storage_string(key).await
}

fn is_session_gen_current(expected_session_gen: u64) -> bool {
    STATE.with(|s| {
        let st = s.borrow();
        st.session_gen == expected_session_gen && st.authenticated
    })
}

async fn idb_set_string(key: &str, value: &str, expected_session_gen: u64) -> StorageWriteResult {
    if !is_session_gen_current(expected_session_gen) {
        return StorageWriteResult::Failed;
    }
    if let Ok(val) = host_call("canban:idb:set", json!({ "key": key, "value": value })).await {
        if !is_session_gen_current(expected_session_gen) {
            clear_storage_key(key);
            return StorageWriteResult::Failed;
        }
        match parse_storage_write_result(&val) {
            StorageWriteResult::Ok => return StorageWriteResult::Ok,
            StorageWriteResult::QuotaExceeded => return StorageWriteResult::QuotaExceeded,
            StorageWriteResult::Failed => {}
        }
    }
    if !is_session_gen_current(expected_session_gen) {
        return StorageWriteResult::Failed;
    }
    match host_call("canban:storage:set", json!({ "key": key, "value": value })).await {
        Ok(val) => {
            if !is_session_gen_current(expected_session_gen) {
                clear_storage_key(key);
                return StorageWriteResult::Failed;
            }
            parse_storage_write_result(&val)
        }
        Err(_) => StorageWriteResult::Failed,
    }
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

fn mark_outbox_persist_dirty_if_ready(st: &mut WebState) -> bool {
    if !st.authenticated || !st.outbox_loaded {
        return false;
    }
    st.outbox_persist_dirty = true;
    true
}

fn mark_cache_persist_dirty_if_ready(st: &mut WebState) -> bool {
    if !st.authenticated || !st.cache_loaded {
        return false;
    }
    st.cache_persist_dirty = true;
    true
}

fn mark_snapshot_persist_dirty_if_ready(st: &mut WebState) -> bool {
    if !st.authenticated {
        return false;
    }
    st.snapshot_persist_dirty = true;
    true
}

fn mark_drafts_persist_dirty_if_ready(st: &mut WebState) -> bool {
    if !st.authenticated || !st.drafts_loaded {
        return false;
    }
    st.drafts_persist_dirty = true;
    true
}

fn mark_acp_runtimes_persist_dirty_if_ready(st: &mut WebState) -> bool {
    if !st.authenticated || !st.acp_runtimes_loaded {
        return false;
    }
    st.acp_runtimes_persist_dirty = true;
    true
}

fn kick_storage_persist() {
    let start_gen = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated
            || st.persist_worker_running
            || !(st.outbox_persist_dirty
                || st.snapshot_persist_dirty
                || (st.drafts_persist_dirty && st.drafts_loaded)
                || (st.acp_runtimes_persist_dirty && st.acp_runtimes_loaded)
                || (st.cache_persist_dirty && st.cache_loaded))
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
            enum PersistTask {
                Outbox(Option<String>),
                Snapshot(Option<String>),
                Drafts(Option<String>),
                AcpRuntimes(Option<String>),
                Cache(Option<String>),
                Done,
            }
            let next = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen || !st.authenticated {
                    st.persist_worker_running = false;
                    return PersistTask::Done;
                }
                if st.outbox_persist_dirty && st.outbox_loaded {
                    st.outbox_persist_dirty = false;
                    return PersistTask::Outbox(st.sync.export_outbox_json());
                }
                if st.snapshot_persist_dirty {
                    st.snapshot_persist_dirty = false;
                    return PersistTask::Snapshot(st.sync.export_snapshot_json());
                }
                if st.drafts_persist_dirty && st.drafts_loaded {
                    st.drafts_persist_dirty = false;
                    return PersistTask::Drafts(st.sync.export_drafts_json());
                }
                if st.acp_runtimes_persist_dirty && st.acp_runtimes_loaded {
                    st.acp_runtimes_persist_dirty = false;
                    return PersistTask::AcpRuntimes(st.sync.export_acp_runtimes_json());
                }
                if st.cache_persist_dirty && st.cache_loaded {
                    st.cache_persist_dirty = false;
                    return PersistTask::Cache(st.sync.export_cache_json());
                }
                st.persist_worker_running = false;
                PersistTask::Done
            });

            match next {
                PersistTask::Done => break,
                PersistTask::Outbox(None) => {
                    idb_remove_key_for_session(WEB_OUTBOX_STORAGE_KEY, captured_session_gen).await;
                }
                PersistTask::Outbox(Some(raw)) => {
                    // Outbox has highest priority: on QuotaExceeded, evict read-cache entries,
                    // then clear read-cache, then drop persisted snapshot — NEVER drop outbox!
                    loop {
                        if !is_session_gen_current(captured_session_gen) {
                            break;
                        }
                        match idb_set_string(WEB_OUTBOX_STORAGE_KEY, &raw, captured_session_gen)
                            .await
                        {
                            StorageWriteResult::Ok | StorageWriteResult::Failed => break,
                            StorageWriteResult::QuotaExceeded => {
                                let step = STATE.with(|s| {
                                    let mut st = s.borrow_mut();
                                    if st.session_gen != captured_session_gen || !st.authenticated {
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
                                    (
                                        QuotaEvictionStep::EvictedReadCacheEntries { .. },
                                        Some(c),
                                    ) => {
                                        let _ = idb_set_string(
                                            WEB_READ_CACHE_STORAGE_KEY,
                                            &c,
                                            captured_session_gen,
                                        )
                                        .await;
                                    }
                                    (QuotaEvictionStep::EvictedReadCacheEntries { .. }, None)
                                    | (QuotaEvictionStep::ClearedReadCache, _) => {
                                        idb_remove_key_for_session(
                                            WEB_READ_CACHE_STORAGE_KEY,
                                            captured_session_gen,
                                        )
                                        .await;
                                    }
                                    (QuotaEvictionStep::DroppedPersistedSnapshot, _) => {
                                        idb_remove_key_for_session(
                                            WEB_SNAPSHOT_STORAGE_KEY,
                                            captured_session_gen,
                                        )
                                        .await;
                                    }
                                    (QuotaEvictionStep::Exhausted, _) => break,
                                }
                            }
                        }
                    }
                }
                PersistTask::Snapshot(None) => {
                    idb_remove_key_for_session(WEB_SNAPSHOT_STORAGE_KEY, captured_session_gen)
                        .await;
                }
                PersistTask::Snapshot(Some(raw)) => loop {
                    if !is_session_gen_current(captured_session_gen) {
                        break;
                    }
                    match idb_set_string(WEB_SNAPSHOT_STORAGE_KEY, &raw, captured_session_gen).await
                    {
                        StorageWriteResult::Ok | StorageWriteResult::Failed => break,
                        StorageWriteResult::QuotaExceeded => {
                            let step = STATE.with(|s| {
                                let mut st = s.borrow_mut();
                                if st.session_gen != captured_session_gen || !st.authenticated {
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
                                (QuotaEvictionStep::EvictedReadCacheEntries { .. }, Some(c)) => {
                                    let _ = idb_set_string(
                                        WEB_READ_CACHE_STORAGE_KEY,
                                        &c,
                                        captured_session_gen,
                                    )
                                    .await;
                                }
                                (QuotaEvictionStep::EvictedReadCacheEntries { .. }, None)
                                | (QuotaEvictionStep::ClearedReadCache, _) => {
                                    idb_remove_key_for_session(
                                        WEB_READ_CACHE_STORAGE_KEY,
                                        captured_session_gen,
                                    )
                                    .await;
                                }
                                (QuotaEvictionStep::DroppedPersistedSnapshot, _) => {
                                    idb_remove_key_for_session(
                                        WEB_SNAPSHOT_STORAGE_KEY,
                                        captured_session_gen,
                                    )
                                    .await;
                                    break;
                                }
                                (QuotaEvictionStep::Exhausted, _) => break,
                            }
                        }
                    }
                },
                PersistTask::Drafts(None) => {
                    idb_remove_key_for_session(WEB_DRAFTS_STORAGE_KEY, captured_session_gen).await;
                }
                PersistTask::Drafts(Some(raw)) => loop {
                    if !is_session_gen_current(captured_session_gen) {
                        break;
                    }
                    match idb_set_string(WEB_DRAFTS_STORAGE_KEY, &raw, captured_session_gen).await {
                        StorageWriteResult::Ok | StorageWriteResult::Failed => break,
                        StorageWriteResult::QuotaExceeded => {
                            let next_cache = STATE.with(|s| {
                                let mut st = s.borrow_mut();
                                if st.session_gen != captured_session_gen
                                    || !st.authenticated
                                    || st.sync.reads.is_empty()
                                {
                                    return None;
                                }
                                Some(match st.sync.evict_for_quota() {
                                    QuotaEvictionStep::EvictedReadCacheEntries { .. } => {
                                        st.sync.export_cache_json()
                                    }
                                    _ => None,
                                })
                            });
                            match next_cache {
                                Some(Some(smaller)) => {
                                    let _ = idb_set_string(
                                        WEB_READ_CACHE_STORAGE_KEY,
                                        &smaller,
                                        captured_session_gen,
                                    )
                                    .await;
                                }
                                Some(None) => {
                                    idb_remove_key_for_session(
                                        WEB_READ_CACHE_STORAGE_KEY,
                                        captured_session_gen,
                                    )
                                    .await;
                                }
                                None => break,
                            }
                        }
                    }
                },
                PersistTask::AcpRuntimes(None) => {
                    idb_remove_key_for_session(WEB_ACP_RUNTIMES_STORAGE_KEY, captured_session_gen)
                        .await;
                }
                PersistTask::AcpRuntimes(Some(raw)) => loop {
                    if !is_session_gen_current(captured_session_gen) {
                        break;
                    }
                    match idb_set_string(WEB_ACP_RUNTIMES_STORAGE_KEY, &raw, captured_session_gen)
                        .await
                    {
                        StorageWriteResult::Ok | StorageWriteResult::Failed => break,
                        StorageWriteResult::QuotaExceeded => {
                            let next_cache = STATE.with(|s| {
                                let mut st = s.borrow_mut();
                                if st.session_gen != captured_session_gen
                                    || !st.authenticated
                                    || st.sync.reads.is_empty()
                                {
                                    return None;
                                }
                                Some(match st.sync.evict_for_quota() {
                                    QuotaEvictionStep::EvictedReadCacheEntries { .. } => {
                                        st.sync.export_cache_json()
                                    }
                                    _ => None,
                                })
                            });
                            match next_cache {
                                Some(Some(smaller)) => {
                                    let _ = idb_set_string(
                                        WEB_READ_CACHE_STORAGE_KEY,
                                        &smaller,
                                        captured_session_gen,
                                    )
                                    .await;
                                }
                                Some(None) => {
                                    idb_remove_key_for_session(
                                        WEB_READ_CACHE_STORAGE_KEY,
                                        captured_session_gen,
                                    )
                                    .await;
                                }
                                None => break,
                            }
                        }
                    }
                },
                PersistTask::Cache(None) => {
                    idb_remove_key_for_session(WEB_READ_CACHE_STORAGE_KEY, captured_session_gen)
                        .await;
                }
                PersistTask::Cache(Some(mut raw)) => {
                    // Read cache only evicts older read-cache entries on QuotaExceeded —
                    // never drops persisted snapshot or outbox.
                    loop {
                        if !is_session_gen_current(captured_session_gen) {
                            break;
                        }
                        match idb_set_string(WEB_READ_CACHE_STORAGE_KEY, &raw, captured_session_gen)
                            .await
                        {
                            StorageWriteResult::Ok | StorageWriteResult::Failed => break,
                            StorageWriteResult::QuotaExceeded => {
                                let next_cache = STATE.with(|s| {
                                    let mut st = s.borrow_mut();
                                    if st.session_gen != captured_session_gen
                                        || !st.authenticated
                                        || st.sync.reads.is_empty()
                                    {
                                        return None;
                                    }
                                    match st.sync.evict_for_quota() {
                                        QuotaEvictionStep::EvictedReadCacheEntries { .. } => {
                                            st.sync.export_cache_json()
                                        }
                                        _ => None,
                                    }
                                });
                                match next_cache {
                                    Some(smaller) => raw = smaller,
                                    None => {
                                        idb_remove_key_for_session(
                                            WEB_READ_CACHE_STORAGE_KEY,
                                            captured_session_gen,
                                        )
                                        .await;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });
}

fn persist_outbox_storage_if_ready(st: &mut WebState) -> bool {
    mark_outbox_persist_dirty_if_ready(st)
}

fn persist_cache_storage_if_ready(st: &mut WebState) -> bool {
    mark_cache_persist_dirty_if_ready(st)
}

fn persist_snapshot_storage_if_ready(st: &mut WebState) -> bool {
    mark_snapshot_persist_dirty_if_ready(st)
}

fn persist_drafts_storage_if_ready(st: &mut WebState) -> bool {
    mark_drafts_persist_dirty_if_ready(st)
}

fn persist_acp_runtimes_storage_if_ready(st: &mut WebState) -> bool {
    mark_acp_runtimes_persist_dirty_if_ready(st)
}

/// Schedules a debounced (300ms) session-scoped IDB persist of chat and card drafts.
pub fn schedule_drafts_persist(
    chat_drafts: BTreeMap<String, String>,
    card_drafts: BTreeMap<String, Value>,
) {
    let (schedule_meta, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated {
            return (None, None);
        }
        let changed = st.sync.set_drafts(chat_drafts, card_drafts);
        if !changed && st.drafts_persist_timer.is_none() {
            return (None, None);
        }
        st.drafts_persist_timer_gen = st.drafts_persist_timer_gen.wrapping_add(1).max(1);
        let timer_gen = st.drafts_persist_timer_gen;
        let session_gen = st.session_gen;
        let old = st.drafts_persist_timer.take();
        (Some((timer_gen, session_gen)), old)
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
                    || !st.authenticated
                {
                    return (false, None);
                }
                let done = st.drafts_persist_timer.take();
                let dirty = persist_drafts_storage_if_ready(&mut st);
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
            && st.authenticated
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
        if !st.authenticated {
            return (false, had_pending);
        }
        let dirty = if had_pending.is_some() || st.drafts_persist_dirty {
            persist_drafts_storage_if_ready(&mut st)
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
        if !st.authenticated {
            return (None, None);
        }
        let changed = st.sync.set_acp_runtimes(primary, owner_host, by_host);
        if !changed && st.acp_runtimes_persist_timer.is_none() {
            return (None, None);
        }
        st.acp_runtimes_persist_timer_gen =
            st.acp_runtimes_persist_timer_gen.wrapping_add(1).max(1);
        let timer_gen = st.acp_runtimes_persist_timer_gen;
        let session_gen = st.session_gen;
        let old = st.acp_runtimes_persist_timer.take();
        (Some((timer_gen, session_gen)), old)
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
                    || !st.authenticated
                {
                    return (false, None);
                }
                let done = st.acp_runtimes_persist_timer.take();
                let dirty = persist_acp_runtimes_storage_if_ready(&mut st);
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
            && st.authenticated
        {
            st.acp_runtimes_persist_timer
                .replace(CancelOnDrop(Some(handle)))
        } else {
            Some(CancelOnDrop(Some(handle)))
        }
    });
    drop(stale_timer);
}

/// Returns the hydrated session-scoped chat & card drafts cached in `WebSyncEngine`.
pub fn hydrated_drafts() -> (BTreeMap<String, String>, BTreeMap<String, Value>) {
    STATE.with(|s| {
        let st = s.borrow();
        (st.sync.chat_drafts.clone(), st.sync.card_drafts.clone())
    })
}

/// Returns the hydrated session-scoped ACP runtimes metadata cached in `WebSyncEngine`.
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

pub fn save_cached_session(session_id: &str, host_name: Option<&str>, verified_at_ms: u64) {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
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
    let captured_session_gen = STATE.with(|s| {
        let st = s.borrow();
        st.authenticated.then_some(st.session_gen)
    });
    let Some(captured_session_gen) = captured_session_gen else {
        return;
    };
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

fn clear_cached_state(st: &mut WebState) {
    st.last_state_hash = None;
    st.projection_dirty = false;
    st.cached_config = Config::default();
    st.cached_hosts.clear();
    st.sync.last_ws_seq = None;
    st.sync.last_delta_seq = None;
    st.sync.seq_at_disconnect = None;
    st.sync.awaiting_post_reconnect_frame = false;
    st.sync.last_server_snapshot = None;
    st.sync.snapshot_cached_at_ms = None;
    st.sync.health.snapshot_cached_at_ms = None;
    st.vapid_public_key = None;
    st.vapid_prefetching = false;
}

fn reset_sync_for_session(
    st: &mut WebState,
    next_session: Option<String>,
) -> [Option<CancelOnDrop>; 3] {
    st.session_gen = st.session_gen.wrapping_add(1);
    st.flush_gen = st.flush_gen.wrapping_add(1);
    st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
    let (_, old_ping_timer) = cancel_ping_probe(st);
    st.drafts_persist_timer_gen = st.drafts_persist_timer_gen.wrapping_add(1);
    let old_drafts_timer = st.drafts_persist_timer.take();
    st.acp_runtimes_persist_timer_gen = st.acp_runtimes_persist_timer_gen.wrapping_add(1);
    let old_acp_timer = st.acp_runtimes_persist_timer.take();
    st.consecutive_ws_failures = 0;
    st.auth_checking = false;
    st.sync.reset_for_session(next_session);
    st.outbox_loaded = false;
    st.outbox_loading = false;
    for waiter in st.outbox_load_waiters.drain(..) {
        let _ = waiter.send(());
    }
    st.cache_loaded = false;
    st.cache_loading = false;
    st.snapshot_loaded = false;
    st.snapshot_loading = false;
    st.drafts_loaded = false;
    st.drafts_loading = false;
    st.acp_runtimes_loaded = false;
    st.acp_runtimes_loading = false;
    st.outbox_persist_dirty = false;
    st.cache_persist_dirty = false;
    st.snapshot_persist_dirty = false;
    st.drafts_persist_dirty = false;
    st.acp_runtimes_persist_dirty = false;
    st.persist_worker_running = false;
    st.flush_running = false;
    st.flush_wake_tx = None;
    st.projection_dirty = false;
    st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
    st.prefs.session.session_id = st.sync.session_id.clone();
    st.prefs.session.last_project = None;
    clear_storage_key(WEB_SESSION_PREFS_STORAGE_KEY);
    clear_storage_key(WEB_OUTBOX_STORAGE_KEY);
    clear_storage_key(WEB_READ_CACHE_STORAGE_KEY);
    clear_storage_key(WEB_SNAPSHOT_STORAGE_KEY);
    clear_storage_key(WEB_DRAFTS_STORAGE_KEY);
    clear_storage_key(WEB_ACP_RUNTIMES_STORAGE_KEY);
    clear_storage_key(WEB_CACHED_SESSION_STORAGE_KEY);
    clear_storage_key(LEGACY_CHAT_OUTBOX_STORAGE_KEY);
    clear_storage_key(LEGACY_CHAT_CACHE_STORAGE_KEY);
    [old_ping_timer, old_drafts_timer, old_acp_timer]
}

pub fn revoke_local_session() {
    notify_unauthorized();
}

fn notify_unauthorized() {
    let old_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.authenticated = false;
        st.ws_wanted = false;
        clear_cached_state(&mut st);
        reset_sync_for_session(&mut st, None)
    });
    drop(old_timer);
    disconnect_events();
    let cb = STATE.with(|s| s.borrow().auth_listener.clone());
    if let Some(cb) = cb {
        cb();
    }
}

pub fn set_authenticated(status: &WebSessionStatus) {
    let old_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let next_session = if status.authenticated {
            status.session_id.clone()
        } else {
            None
        };
        let session_switched = st.sync.session_id.is_some() && st.sync.session_id != next_session;
        let auth_changed = !status.authenticated
            || st.authenticated != status.authenticated
            || st.sync.session_id != next_session;
        st.authenticated = status.authenticated;
        if auth_changed {
            clear_cached_state(&mut st);
        }
        let mut old_timers: [Option<CancelOnDrop>; 3] = [None, None, None];
        if !status.authenticated || session_switched {
            old_timers = reset_sync_for_session(&mut st, next_session);
        } else if auth_changed {
            st.session_gen = st.session_gen.wrapping_add(1);
            st.auth_checking = false;
            st.sync.session_id = next_session;
            st.prefs_loaded = false;
            st.outbox_loading = false;
            st.cache_loading = false;
            st.snapshot_loading = false;
            st.drafts_loading = false;
            st.acp_runtimes_loading = false;
            for waiter in st.outbox_load_waiters.drain(..) {
                let _ = waiter.send(());
            }
        }
        if let Some(name) = status.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.sync.host_name = name;
        }
        old_timers
    });
    drop(old_timer);
    set_proxy_auth_required(false);
    if status.authenticated {
        if let Some(sid) = status.session_id.as_deref() {
            save_cached_session(sid, status.host_name.as_deref(), now_ms());
        }
        init_sync_storage();
    }
}

/// Immediately hydrates a previously paired session, outbox, persisted snapshot, and read cache
/// from IndexedDB / `localStorage` for instant `t=0ms` offline cold boot.
pub async fn bootstrap_cached_session() -> Option<(CachedWebSession, Option<Snapshot>)> {
    if load_storage_string(WEB_LOGGED_OUT_STORAGE_KEY)
        .await
        .is_some()
    {
        return None;
    }
    let cached = load_cached_session().await?;
    let expected_session = Some(cached.session_id.clone());
    let captured_session_gen = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.authenticated = true;
        st.sync.session_id = expected_session.clone();
        if let Some(name) = cached.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.sync.host_name = name;
        }
        st.outbox_loading = true;
        st.cache_loading = true;
        st.snapshot_loading = true;
        st.drafts_loading = true;
        st.acp_runtimes_loading = true;
        st.session_gen
    });

    let _outbox_guard = OutboxLoadGuard {
        session_gen: captured_session_gen,
    };
    let _cache_guard = CacheLoadGuard {
        session_gen: captured_session_gen,
    };
    let _snap_guard = SnapshotLoadGuard {
        session_gen: captured_session_gen,
    };
    let _drafts_guard = DraftsLoadGuard {
        session_gen: captured_session_gen,
    };
    let _acp_guard = AcpRuntimesLoadGuard {
        session_gen: captured_session_gen,
    };

    // Load outbox, persisted snapshot, read cache, drafts, and ACP runtimes concurrently from IDB/storage.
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
            || !st.authenticated
            || st.sync.session_id != expected_session
        {
            return (None, false, false);
        }
        st.outbox_loading = false;
        st.outbox_loaded = true;
        st.cache_loading = false;
        st.cache_loaded = true;
        st.snapshot_loading = false;
        st.snapshot_loaded = true;
        st.drafts_loading = false;
        st.drafts_loaded = true;
        st.acp_runtimes_loading = false;
        st.acp_runtimes_loaded = true;

        let mut needs_persist = false;
        let mut hydrated_any = false;

        if let Some(raw) = outbox_raw {
            if st.sync.import_outbox_json(&raw) {
                if !st.sync.outbox.is_empty() {
                    st.projection_dirty = true;
                    hydrated_any = true;
                }
            } else {
                needs_persist |= persist_outbox_storage_if_ready(&mut st);
            }
        }
        if let Some(raw) = snap_raw {
            if st.sync.import_snapshot_json(&raw, now) {
                hydrated_any = true;
            } else {
                needs_persist |= persist_snapshot_storage_if_ready(&mut st);
            }
        }
        if let Some(raw) = cache_raw {
            if st.sync.import_cache_json(&raw) {
                if !st.sync.reads.is_empty() {
                    hydrated_any = true;
                }
            } else {
                needs_persist |= persist_cache_storage_if_ready(&mut st);
            }
        }
        if let Some(raw) = drafts_raw {
            if st.sync.import_drafts_json(&raw) {
                if !st.sync.chat_drafts.is_empty() || !st.sync.card_drafts.is_empty() {
                    hydrated_any = true;
                }
            } else {
                needs_persist |= persist_drafts_storage_if_ready(&mut st);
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
                needs_persist |= persist_acp_runtimes_storage_if_ready(&mut st);
            }
        }

        for waiter in st.outbox_load_waiters.drain(..) {
            let _ = waiter.send(());
        }

        if st.cached_hosts.is_empty()
            && let Some(ref raw_snap) = st.sync.last_server_snapshot
            && !raw_snap.host_summaries.is_empty()
        {
            let mut hosts: Vec<HostSummary> = raw_snap.host_summaries.values().cloned().collect();
            hosts.sort_by(|a, b| {
                b.is_local
                    .cmp(&a.is_local)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            st.cached_hosts = hosts;
        }
        let projected = st
            .sync
            .last_server_snapshot
            .as_ref()
            .map(|snap| project_snapshot_with_health(&st, snap, now));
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
        let st = s.borrow();
        st.sync
            .last_server_snapshot
            .as_ref()
            .map(|snap| project_snapshot_with_health(&st, snap, now))
    })
}

pub fn is_online() -> bool {
    STATE.with(|s| !is_offline(&s.borrow()))
}

pub fn commit_snapshot_hash(hash: Option<String>) {
    STATE.with(|s| {
        s.borrow_mut().last_state_hash = hash;
    });
}

pub fn clear_snapshot_hash() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.last_state_hash = None;
        st.sync.last_server_snapshot = None;
    });
}

pub fn is_connected() -> bool {
    STATE.with(|s| s.borrow().authenticated)
}

fn local_ws_connection_state(st: &WebState, now: u64) -> (HostConnectionState, Option<u64>) {
    let cached_at = st
        .sync
        .snapshot_cached_at_ms
        .or(st.sync.health.snapshot_cached_at_ms);
    let outbox_retry_at = st.sync.next_retry_wakeup_ms();
    if !ONLINE.with(Cell::get) {
        (
            HostConnectionState::Offline {
                error: "Offline".into(),
                cached_at,
            },
            outbox_retry_at,
        )
    } else if st.proxy_auth_required_value {
        (
            HostConnectionState::AuthFailed {
                error: "Gateway sign-in required".into(),
            },
            None,
        )
    } else if st.ws_connected {
        (
            HostConnectionState::Connected {
                rtt_ms: st.sync.health.effective_rtt_ms(now),
                api_version: 0,
                version: String::new(),
                platform: "web".into(),
            },
            outbox_retry_at,
        )
    } else if let Some(retry_at) = st.next_retry_at {
        (
            HostConnectionState::Offline {
                error: "Disconnected from gateway".into(),
                cached_at,
            },
            Some(retry_at),
        )
    } else if st.ws_wanted && st.authenticated {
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
        st.ws_connected,
        &ws_conn,
        ws_retry_at,
        now,
    )
}

pub fn host_summaries() -> Vec<HostSummary> {
    let now = now_ms();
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
        if !st.cached_hosts.is_empty() {
            let mut hosts = st.cached_hosts.clone();
            for host in &mut hosts {
                if host.is_local || host.id == st.sync.host_id {
                    st.sync.overlay_host_health(
                        host,
                        st.ws_connected,
                        &ws_conn,
                        ws_retry_at,
                        now,
                        true,
                    );
                }
            }
            return hosts;
        }
        if !st.authenticated {
            return Vec::new();
        }
        vec![HostSummary {
            id: st.sync.host_id.clone(),
            name: st.sync.host_name.clone(),
            is_local: true,
            transport_label: "Web".into(),
            endpoint_label: st.origin.clone().unwrap_or_default(),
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
    STATE.with(|s| s.borrow().cached_config.clone())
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
        let dirty =
            persist_outbox_storage_if_ready(&mut st) | persist_cache_storage_if_ready(&mut st);
        Ok((
            st.authenticated && st.sync.has_queued_ops() && !is_offline(&st),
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

async fn resolve_origin() -> String {
    if let Some(cached) = STATE.with(|s| s.borrow().origin.clone()) {
        return cached;
    }
    let resolved = match app_url().await {
        Some(href) => url::Url::parse(&href)
            .ok()
            .map(|u| u.origin().ascii_serialization())
            .filter(|o| !o.is_empty() && o != "null")
            .unwrap_or_else(|| DEFAULT_ORIGIN.to_owned()),
        None => DEFAULT_ORIGIN.to_owned(),
    };
    STATE.with(|s| s.borrow_mut().origin = Some(resolved.clone()));
    resolved
}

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

/// Removes consumed `?thread`, `?card`, and `?action` query parameters from the
/// current browser URL without creating a duplicate history entry.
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

/// Updates the PWA Badging API count (`navigator.setAppBadge` / `clearAppBadge`).
pub fn set_app_badge(count: usize) {
    host_post("canban:badge:set", json!({ "count": count }));
}

/// Triggers the waiting Service Worker to skip waiting and reload the page.
pub fn apply_sw_update() {
    host_post("canban:sw:apply_update", json!({}));
}

/// Synchronizes the browser URL `#hash` and `document.title` without disrupting history state.
pub fn sync_url_and_title(hash: &str, title: &str) {
    host_post("canban:url:sync", json!({ "hash": hash, "title": title }));
}

/// Opens the browser image file picker and returns normalized base64-encoded image attachments.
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

async fn fetch_json(
    method: &str,
    path: &str,
    body: Option<Value>,
    timeout_ms: u64,
) -> std::result::Result<(u16, Value), WebRpcError> {
    if !ONLINE.with(Cell::get) {
        return Err(WebRpcError::Offline("Network offline".to_owned()));
    }
    let origin = resolve_origin().await;
    let url = format!("{origin}{path}");
    let mut req = HttpRequest::new(method, url);
    req.cache = HttpCache::NoStore;
    req.headers
        .push(("Accept".into(), "application/json".into()));
    if let Some(payload) = body {
        let bytes = serde_json::to_vec(&payload)
            .map_err(|err| WebRpcError::RpcDomain(format!("encode request body: {err}")))?;
        req.headers
            .push(("Content-Type".into(), "application/json".into()));
        req.body = HttpBody::Bytes(bytes);
    }

    let timeout_ms = timeout_ms.max(1_000);
    let (tx, mut rx) = unbounded_channel::<std::result::Result<(u16, Value), WebRpcError>>();
    let tx_timeout = tx.clone();
    let timeout_handle = set_timeout_root(Duration::from_millis(timeout_ms), move || {
        let _ = tx_timeout.send(Err(WebRpcError::NetworkTimeout(format!(
            "Request timed out after {timeout_ms}ms"
        ))));
    });

    let fetch_task = spawn_root(async move {
        let res = match fetch(req).await {
            Ok(resp) => {
                let status = resp.status();
                let parsed: Value = if resp.body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&resp.body).unwrap_or_else(|_| {
                        json!({
                            "error": {
                                "message": String::from_utf8_lossy(&resp.body).trim().to_owned()
                            }
                        })
                    })
                };
                Ok((status, parsed))
            }
            Err(err) => {
                let msg = err.to_string();
                if !ONLINE.with(Cell::get) {
                    Err(WebRpcError::Offline(msg))
                } else {
                    Err(WebRpcError::NetworkTimeout(format!(
                        "Network request failed: {msg}"
                    )))
                }
            }
        };
        let _ = tx.send(res);
    });

    // RAII cancel guards ensure both timeout timer and in-flight fetch task are
    // genuinely cancelled via `Spawned::cancel()` whether we finish or get cancelled.
    let _cancel_timeout = CancelOnDrop(Some(timeout_handle));
    let _cancel_fetch = CancelOnDrop(Some(fetch_task));

    rx.recv().await.unwrap_or_else(|| {
        Err(WebRpcError::NetworkTimeout(
            "Network request cancelled".to_owned(),
        ))
    })
}

fn extract_error_message(val: &Value, status: u16) -> String {
    val.get("error")
        .and_then(|e| {
            e.get("message")
                .and_then(Value::as_str)
                .or_else(|| e.as_str())
        })
        .or_else(|| val.get("message").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP {status}"))
}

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
    // If this RPC stays in-flight past `DEGRADED_IN_FLIGHT_MS` (3s), immediately notify UI
    // host status subscribers so slow/degraded WAN telemetry surfaces without waiting for 15s timeout.
    let _slow_notify = CancelOnDrop(Some(set_timeout_root(
        Duration::from_millis(DEGRADED_IN_FLIGHT_MS),
        move || {
            let degraded_now = STATE.with(|s| {
                let st = s.borrow();
                st.sync.health.slowest_in_flight_ms(now_ms()) >= DEGRADED_IN_FLIGHT_MS
            });
            if degraded_now {
                broadcast_event(BackendEvent::HostStatusChanged);
            }
        },
    )));

    let timeout_ms = STATE.with(|s| s.borrow().sync.health.adaptive_http_timeout_ms(method));
    let fetch_res = fetch_json(
        "POST",
        "/api/rpc",
        Some(json!({
            "method": method,
            "params": params,
        })),
        timeout_ms,
    )
    .await;

    let (status, val) = match fetch_res {
        Ok(pair) => pair,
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
                        st.authenticated
                            && st.ws_wanted
                            && st.ws_connected
                            && !st.ws_ping_probe_pending
                            && ONLINE.with(Cell::get)
                    }
                }
            });
            match err {
                WebRpcError::RpcDomain(msg) => return Err(RpcCallError::Server(msg)),
                other => {
                    broadcast_event(BackendEvent::HostStatusChanged);
                    if trigger_ws_probe {
                        start_ping_probe();
                    }
                    return Err(RpcCallError::Transport(other.to_string()));
                }
            }
        }
    };

    let done_now = now_ms();
    if status == 401 {
        health_guard.settle();
        STATE.with(|s| s.borrow_mut().sync.health.record_rpc_ok(rpc_id, done_now));
        notify_unauthorized();
        return Err(RpcCallError::Unauthorized);
    }
    if !(200..300).contains(&status) {
        let msg = extract_error_message(&val, status);
        if matches!(status, 408 | 429 | 502..=504) {
            health_guard.settle();
            let trigger_ws_probe = STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.sync.health.record_rpc_transport_error(rpc_id, done_now);
                st.authenticated
                    && st.ws_wanted
                    && st.ws_connected
                    && !st.ws_ping_probe_pending
                    && ONLINE.with(Cell::get)
            });
            broadcast_event(BackendEvent::HostStatusChanged);
            if trigger_ws_probe {
                start_ping_probe();
            }
            return Err(RpcCallError::Transport(format!("HTTP {status}: {msg}")));
        }
        health_guard.settle();
        STATE.with(|s| s.borrow_mut().sync.health.record_rpc_ok(rpc_id, done_now));
        return Err(RpcCallError::Server(format!("HTTP {status}: {msg}")));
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

    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err.as_str())
            .unwrap_or("RPC failed")
            .to_owned();
        return Err(RpcCallError::Server(msg));
    }
    Ok(val.get("result").cloned().unwrap_or(Value::Null))
}

async fn ensure_preferences_loaded() {
    let (already_loaded, captured_session_gen) = STATE.with(|s| {
        let st = s.borrow();
        (st.prefs_loaded, st.session_gen)
    });
    if already_loaded {
        return;
    }
    let device_raw = load_storage_string(WEB_DEVICE_PREFS_STORAGE_KEY).await;
    let session_raw = load_storage_string(WEB_SESSION_PREFS_STORAGE_KEY).await;
    let theme_sync = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.session_gen != captured_session_gen {
            return None;
        }
        if !st.prefs_loaded {
            let sid = st.sync.session_id.clone();
            st.prefs = WebPreferences::from_storage_lossy(
                device_raw.as_deref(),
                session_raw.as_deref(),
                sid.as_deref(),
            );
            st.prefs_loaded = true;
        }
        Some(st.prefs.theme_sync_payload())
    });
    if let Some(payload) = theme_sync {
        host_post("canban:theme:sync", payload);
    }
}

/// Pre-loads device-local web preferences (e.g. `theme`) before auth completes so the
/// Pairing screen immediately renders with the user's saved theme.
pub async fn preload_preferences() -> Value {
    ensure_preferences_loaded().await;
    STATE.with(|s| s.borrow().prefs.utilities_state_json())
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
        let msg = extract_error_message(&body, status);
        return Some(Err(WebRpcError::from_http_status(status, msg)));
    }
    Some(serde_json::from_value(body).map_err(|err| {
        WebRpcError::RpcDomain(format!("decode prefetched /api/auth/session: {err}"))
    }))
}

/// Consumes the early prefetched `/api/auth/session` response from `index.html`, if available.
pub async fn consume_prefetched_auth_session()
-> Option<std::result::Result<WebSessionStatus, WebRpcError>> {
    let val = host_call("canban:auth:prefetched", json!({})).await.ok()?;
    parse_auth_probe_payload(val)
}

async fn probe_auth_session_typed() -> std::result::Result<WebSessionStatus, WebRpcError> {
    if !ONLINE.with(Cell::get) {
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
    let (status, val) = fetch_json("GET", "/api/auth/session", None, AUTH_HTTP_TIMEOUT_MS).await?;
    if !(200..300).contains(&status) {
        if status == 401 {
            return Ok(WebSessionStatus::default());
        }
        let msg = extract_error_message(&val, status);
        return Err(WebRpcError::from_http_status(status, msg));
    }
    serde_json::from_value(val)
        .map_err(|err| WebRpcError::RpcDomain(format!("decode /api/auth/session: {err}")))
}

pub async fn auth_session_typed() -> std::result::Result<WebSessionStatus, WebRpcError> {
    if load_storage_string(WEB_LOGGED_OUT_STORAGE_KEY)
        .await
        .is_some()
    {
        // User explicitly signed out; retry keepalive server logout in the background so a
        // slow-WAN reload cannot resurrect the previous HttpOnly cookie session.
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

/// Verifies the active session in the background after an instant cached cold boot.
/// Only updates `authenticated` state on a confirmed `authenticated: true` response so transient
/// network failures keep the user working seamlessly offline on cached data.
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
    let (status, val) = fetch_json(
        "POST",
        "/api/auth/pair",
        Some(json!({
            "code": code.trim(),
            "device_label": device_label,
        })),
        AUTH_HTTP_TIMEOUT_MS,
    )
    .await
    .map_err(into_anyhow_rpc_error)?;
    if !(200..300).contains(&status) {
        let msg = extract_error_message(&val, status);
        if (400..500).contains(&status) && !matches!(status, 401 | 408 | 429) {
            anyhow::bail!("HTTP {status}: {msg}");
        }
        anyhow::bail!("{msg}");
    }
    let session: WebSessionStatus = serde_json::from_value(val).context("decode /api/auth/pair")?;
    if session.authenticated {
        host_post(
            "canban:storage:set",
            json!({ "key": WEB_LOGGED_OUT_STORAGE_KEY, "value": Value::Null }),
        );
    }
    set_authenticated(&session);
    Ok(session)
}

/// Non-blocking sign-out: persists a local logged-out guard synchronously, fires a `keepalive`
/// `POST /api/auth/logout` in the browser host (plus a short-timeout fallback), and immediately
/// clears local session/storage + transitions to the Pairing screen.
pub async fn auth_logout() -> Result<()> {
    host_post(
        "canban:storage:set",
        json!({ "key": WEB_LOGGED_OUT_STORAGE_KEY, "value": "1" }),
    );
    host_post("canban:auth:logout", json!({}));
    spawn_root(async move {
        let _ = fetch_json(
            "POST",
            "/api/auth/logout",
            Some(json!({})),
            LOGOUT_HTTP_TIMEOUT_MS,
        )
        .await;
    });
    notify_unauthorized();
    Ok(())
}

async fn ensure_outbox_loaded() {
    let rx_opt = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || st.outbox_loaded {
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
        ensure_preferences_loaded().await;
        return Ok(STATE.with(|s| s.borrow().prefs.utilities_state_json()));
    }
    if method == "utilities.configure" {
        ensure_preferences_loaded().await;
        let (result, device_raw, session_raw, theme_sync) = STATE.with(|s| {
            let mut st = s.borrow_mut();
            let res = st.prefs.configure(&params)?;
            let d = if res.device_changed {
                st.prefs.device_json().ok()
            } else {
                None
            };
            let sess = if res.session_changed {
                st.prefs.session_json().ok()
            } else {
                None
            };
            let theme = if res.theme_changed {
                Some(st.prefs.theme_sync_payload())
            } else {
                None
            };
            Ok::<_, anyhow::Error>((res, d, sess, theme))
        })?;
        if let Some(raw) = device_raw {
            host_post(
                "canban:storage:set",
                json!({ "key": WEB_DEVICE_PREFS_STORAGE_KEY, "value": raw }),
            );
        }
        if let Some(raw) = session_raw {
            host_post(
                "canban:storage:set",
                json!({ "key": WEB_SESSION_PREFS_STORAGE_KEY, "value": raw }),
            );
        }
        if let Some(payload) = theme_sync {
            host_post("canban:theme:sync", payload);
        }
        broadcast_event(BackendEvent::UtilitiesChanged {
            host_id: "local".to_owned(),
            state: result.state.clone(),
        });
        return Ok(result.state);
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
        let offline = is_offline(&st);
        if offline && method == "card.resolve.preview" {
            let cid = params["card_id"].as_str().unwrap_or("");
            return PreCallAction::Return(st.sync.offline_resolve_preview(cid));
        }
        // Zero-blocking optimistic-first routing for ALL queueable mutations:
        // enqueue directly into `WebSyncEngine` outbox, apply optimistic projection,
        // return synthetic receipt at t=0ms, and flush asynchronously in the background.
        if is_queueable && let Some(mut res) = st.sync.try_enqueue_offline(method, &params, now) {
            let mut needs_persist = false;
            if let Ok(ref mut receipt) = res {
                if !offline && let Some(obj) = receipt.as_object_mut() {
                    obj.insert("optimistic_online".into(), json!(true));
                }
                st.projection_dirty = true;
                needs_persist = persist_outbox_storage_if_ready(&mut st)
                    | persist_cache_storage_if_ready(&mut st);
            }
            return PreCallAction::Enqueued {
                res,
                offline,
                kick_flush: !offline && st.authenticated,
                needs_persist,
            };
        }
        if offline && let QueueDecision::RejectOffline(msg) = decision {
            return PreCallAction::Return(Err(anyhow!("{msg}")));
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
                if st.session_gen != captured_session_gen || !st.authenticated {
                    return (true, false);
                }
                let mut dirty = false;
                if canban_sync::is_read_cacheable_method(method) {
                    if st
                        .sync
                        .record_online_read(method, &wire_params, &result, done_now)
                    {
                        dirty |= persist_cache_storage_if_ready(&mut st);
                    }
                    st.sync
                        .augment_online_read_response(method, &wire_params, &mut result);
                } else if st
                    .sync
                    .record_online_mutation(method, &wire_params, &result, done_now)
                {
                    dirty |= persist_cache_storage_if_ready(&mut st);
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
                if st.session_gen != captured_session_gen || !st.authenticated {
                    return None;
                }
                if let Some(res) = st
                    .sync
                    .enqueue_on_transport_error(method, &wire_params, err_now)
                {
                    let mut dirty = false;
                    if res.is_ok() {
                        st.projection_dirty = true;
                        dirty = persist_outbox_storage_if_ready(&mut st)
                            | persist_cache_storage_if_ready(&mut st);
                    }
                    return Some((res, true, dirty));
                }
                if canban_sync::is_read_cacheable_method(method)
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

fn decode_snapshot_envelope(val: Value) -> Result<(Option<Config>, Snapshot)> {
    let config = val
        .get("config")
        .and_then(|c| serde_json::from_value::<Config>(c.clone()).ok());
    let envelope_hash = val
        .get("state_hash")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let snap_val = val.get("snapshot").cloned().unwrap_or(val);
    let mut snapshot: Snapshot =
        serde_json::from_value(snap_val).context("decode app.state snapshot")?;
    if snapshot.state_hash.is_none() {
        snapshot.state_hash = envelope_hash;
    }
    Ok((config, snapshot))
}

pub async fn merged_snapshot_if_changed() -> Result<Option<Snapshot>> {
    let now_start = now_ms();
    let (offline_projected, last_hash, captured_session_gen) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let session_gen = st.session_gen;
        if is_offline(&st)
            && let Some(projected) = st
                .sync
                .last_server_snapshot
                .as_ref()
                .map(|snap| project_snapshot_with_health(&st, snap, now_start))
        {
            st.projection_dirty = false;
            return (Some(projected), None, session_gen);
        }
        (None, st.last_state_hash.clone(), session_gen)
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
            if let Some(projected) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen || !st.authenticated {
                    return None;
                }
                st.projection_dirty = false;
                st.sync
                    .last_server_snapshot
                    .as_ref()
                    .map(|snap| project_snapshot_with_health(&st, snap, err_now))
            }) {
                return Ok(Some(projected));
            }
            anyhow::bail!("{msg}")
        }
    };
    if val.get("unchanged").and_then(Value::as_bool) == Some(true) {
        let sync_now = now_ms();
        let projected_if_dirty = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if st.session_gen != captured_session_gen || !st.authenticated {
                return None;
            }
            if let Some(hash) = val.get("state_hash").and_then(Value::as_str) {
                st.last_state_hash = Some(hash.to_owned());
            }
            st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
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
                return Some(projected);
            }
            None
        });
        return Ok(projected_if_dirty);
    }
    let (config, snapshot) = decode_snapshot_envelope(val)?;
    let sync_now = now_ms();
    let (projected, needs_persist) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.session_gen != captured_session_gen || !st.authenticated {
            return (None, false);
        }
        if let Some(cfg) = config {
            st.cached_config = cfg;
        }
        // Do NOT commit `last_state_hash` here: `presenter` commits it only after
        // verifying `snapshot_epoch` so stale-epoch discards never poison `if_none_match`.
        st.sync
            .update_server_snapshot_at(snapshot.clone(), sync_now);
        st.projection_dirty = false;
        st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
        st.sync.mark_resynced(sync_now);
        let dirty = persist_snapshot_storage_if_ready(&mut st);
        if !snapshot.host_summaries.is_empty() {
            let mut hosts: Vec<HostSummary> = snapshot.host_summaries.values().cloned().collect();
            hosts.sort_by(|a, b| {
                b.is_local
                    .cmp(&a.is_local)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            st.cached_hosts = hosts;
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
    // Cache was cleared while unchanged was returned; force an unconditional fetch.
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

fn ensure_ws_state_signal() -> Signal<WsConnectionState> {
    let existing = STATE.with(|s| {
        let st = s.borrow();
        if let Some(sig) = st.ws_state
            && untracked(|| sig.try_get()).is_some()
        {
            Ok(sig)
        } else {
            let initial = if st.ws_connected {
                WsConnectionState::Connected
            } else if st.ws_wanted && st.authenticated && ONLINE.with(Cell::get) {
                WsConnectionState::Reconnecting
            } else {
                st.ws_state_value
            };
            Err(initial)
        }
    });
    match existing {
        Ok(sig) => sig,
        Err(initial) => {
            let sig = run_in_root_owner(|| signal(initial));
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.ws_state = Some(sig);
                st.ws_state_value = initial;
            });
            sig
        }
    }
}

fn ensure_ws_banner_signal() -> Signal<bool> {
    let existing = STATE.with(|s| {
        let st = s.borrow();
        if let Some(sig) = st.ws_banner_visible
            && untracked(|| sig.try_get()).is_some()
        {
            Ok(sig)
        } else {
            Err(st.ws_banner_visible_value)
        }
    });
    match existing {
        Ok(sig) => sig,
        Err(initial) => {
            let sig = run_in_root_owner(|| signal(initial));
            STATE.with(|s| {
                s.borrow_mut().ws_banner_visible = Some(sig);
            });
            sig
        }
    }
}

fn ensure_reconnect_epoch_signal() -> Signal<u64> {
    let existing = STATE.with(|s| {
        let st = s.borrow();
        if let Some(sig) = st.reconnect_epoch
            && untracked(|| sig.try_get()).is_some()
        {
            Ok(sig)
        } else {
            Err(st.reconnect_epoch_value)
        }
    });
    match existing {
        Ok(sig) => sig,
        Err(initial) => {
            let sig = run_in_root_owner(|| signal(initial));
            STATE.with(|s| {
                s.borrow_mut().reconnect_epoch = Some(sig);
            });
            sig
        }
    }
}

fn ensure_cache_hydrated_epoch_signal() -> Signal<u64> {
    let existing = STATE.with(|s| {
        let st = s.borrow();
        if let Some(sig) = st.cache_hydrated_epoch
            && untracked(|| sig.try_get()).is_some()
        {
            Ok(sig)
        } else {
            Err(st.cache_hydrated_epoch_value)
        }
    });
    match existing {
        Ok(sig) => sig,
        Err(initial) => {
            let sig = run_in_root_owner(|| signal(initial));
            STATE.with(|s| {
                s.borrow_mut().cache_hydrated_epoch = Some(sig);
            });
            sig
        }
    }
}

fn ensure_proxy_auth_required_signal() -> Signal<bool> {
    let existing = STATE.with(|s| {
        let st = s.borrow();
        if let Some(sig) = st.proxy_auth_required
            && untracked(|| sig.try_get()).is_some()
        {
            Ok(sig)
        } else {
            Err(st.proxy_auth_required_value)
        }
    });
    match existing {
        Ok(sig) => sig,
        Err(initial) => {
            let sig = run_in_root_owner(|| signal(initial));
            STATE.with(|s| {
                s.borrow_mut().proxy_auth_required = Some(sig);
            });
            sig
        }
    }
}

fn set_proxy_auth_required(required: bool) {
    let sig = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.proxy_auth_required_value = required;
        st.proxy_auth_required
    });
    if let Some(sig) = sig {
        let _ = sig.try_set(required);
    }
}

pub fn proxy_auth_required() -> bool {
    ensure_proxy_auth_required_signal().get()
}

pub fn mark_proxy_auth_required() {
    let (prev_gen, show_banner, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let (_, old_timer) = cancel_ping_probe(&mut st);
        let prev_gen = st.ws_socket_gen;
        st.ws_socket_gen = st.ws_socket_gen.wrapping_add(1);
        st.ws_connected = false;
        st.auth_checking = false;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
        let show_banner = st.authenticated && st.ws_wanted;
        (prev_gen, show_banner, old_timer)
    });
    drop(old_timer);
    set_proxy_auth_required(true);
    set_ws_state(WsConnectionState::Disconnected);
    set_ws_banner_visible(show_banner);
    host_post("canban:ws:close", json!({ "gen": prev_gen }));
    broadcast_event(BackendEvent::HostStatusChanged);
}

pub fn trigger_proxy_reauth() {
    host_post("canban:auth:reauth", json!({}));
}

fn spawn_proxy_auth_recovery_probe(captured_session_gen: u64) {
    spawn_root(async move {
        let res = probe_auth_session_typed().await;
        let still_same = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if st.session_gen != captured_session_gen {
                return false;
            }
            st.auth_checking = false;
            true
        });
        if !still_same {
            return;
        }
        match res {
            Ok(session) if !session.authenticated => {
                set_proxy_auth_required(false);
                notify_unauthorized();
            }
            Ok(session) => {
                set_proxy_auth_required(false);
                set_authenticated(&session);
                reconnect_now();
            }
            Err(WebRpcError::ProxyAuthRequired(_)) => {
                mark_proxy_auth_required();
            }
            Err(_) => {}
        }
    });
}

/// Eagerly initializes WebSocket status signals in the root reactive scope so child `dynamic`
/// view switches can never dispose the cached signals.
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
        st.cache_hydrated_epoch_value = st.cache_hydrated_epoch_value.wrapping_add(1);
        (st.cache_hydrated_epoch, st.cache_hydrated_epoch_value)
    });
    if let Some(sig) = sig {
        let _ = sig.try_set(next);
    }
}

/// Monotonic counter incremented whenever async IndexedDB / storage hydration populates
/// `read_cache` or `last_server_snapshot` so mounted views hydrate immediately.
pub fn cache_hydrated_epoch() -> u64 {
    ensure_cache_hydrated_epoch_signal().get()
}

fn bump_reconnect_epoch() {
    let (sig, next) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.reconnect_epoch_value = st.reconnect_epoch_value.wrapping_add(1);
        (st.reconnect_epoch, st.reconnect_epoch_value)
    });
    if let Some(sig) = sig {
        let _ = sig.try_set(next);
    }
}

/// Monotonic counter incremented on every WebSocket reconnection recovery.
/// Reactive views (e.g. Chats, Diff) can read this inside effects to auto-recover
/// from transient load errors without manual Retry clicks.
pub fn reconnect_epoch() -> u64 {
    ensure_reconnect_epoch_signal().get()
}

fn set_ws_state(next: WsConnectionState) {
    let sig = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_state_value = next;
        st.ws_state
    });
    if let Some(sig) = sig {
        let _ = sig.try_set(next);
    }
}

fn set_ws_banner_visible(visible: bool) {
    let sig = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_banner_visible_value = visible;
        st.ws_banner_visible
    });
    if let Some(sig) = sig {
        let _ = sig.try_set(visible);
    }
}

pub fn ws_connection_state() -> WsConnectionState {
    ensure_ws_state_signal().get()
}

pub fn ws_banner_visible() -> bool {
    ensure_ws_banner_signal().get()
}

fn open_ws_socket(st: &mut WebState) -> (u64, Option<CancelOnDrop>) {
    st.ws_socket_gen = st.ws_socket_gen.wrapping_add(1).max(1);
    st.ws_attempt_failed = false;
    st.ws_connected = false;
    let (_, old_timer) = cancel_ping_probe(st);
    (st.ws_socket_gen, old_timer)
}

fn cancel_ping_probe(st: &mut WebState) -> (bool, Option<CancelOnDrop>) {
    let was_pending = st.ws_ping_probe_pending;
    st.ws_ping_probe_gen = st.ws_ping_probe_gen.wrapping_add(1);
    st.ws_ping_probe_pending = false;
    let old_timer = st.ws_ping_probe_timer.take();
    (was_pending, old_timer)
}

fn start_ping_probe() {
    let (probe, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || !st.ws_wanted || !st.ws_connected || !ONLINE.with(Cell::get) {
            return (None, None);
        }
        st.ws_ping_probe_gen = st.ws_ping_probe_gen.wrapping_add(1).max(1);
        st.ws_ping_probe_pending = true;
        let ping_timeout_ms = st.sync.health.adaptive_ping_timeout_ms();
        let prev = st.ws_ping_probe_timer.take();
        (
            Some((
                st.ws_ping_probe_gen,
                st.ws_socket_gen,
                st.session_gen,
                ping_timeout_ms,
            )),
            prev,
        )
    });
    drop(old_timer);
    let Some((probe_gen, sock_gen, captured_session_gen, ping_timeout_ms)) = probe else {
        return;
    };
    host_post(
        "canban:ws:send",
        json!({ "gen": sock_gen, "payload": { "type": "ping" } }),
    );
    let timer = set_timeout_root(Duration::from_millis(ping_timeout_ms), move || {
        let (zombie, old_timer) = STATE.with(|s| {
            let mut st = s.borrow_mut();
            if st.session_gen != captured_session_gen
                || st.ws_ping_probe_gen != probe_gen
                || !st.ws_ping_probe_pending
                || st.ws_socket_gen != sock_gen
            {
                return (None, None);
            }
            st.ws_ping_probe_pending = false;
            let prev = st.ws_ping_probe_timer.take();
            st.ws_connected = false;
            st.ws_had_disconnect = true;
            st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
            st.sync.on_ws_disconnect(now_ms());
            st.reconnect_ms = INITIAL_RECONNECT_MS;
            st.reconnect_scheduled = false;
            st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
            st.next_retry_at = None;
            let next_gen = if st.authenticated && st.ws_wanted && ONLINE.with(Cell::get) {
                let (sock_gen, _) = open_ws_socket(&mut st);
                Some(sock_gen)
            } else {
                st.ws_socket_gen = st.ws_socket_gen.wrapping_add(1);
                None
            };
            (Some((sock_gen, next_gen)), prev)
        });
        drop(old_timer);
        if let Some((zombie_gen, next_gen)) = zombie {
            host_post("canban:ws:close", json!({ "gen": zombie_gen }));
            if let Some(new_gen) = next_gen {
                set_ws_state(WsConnectionState::Reconnecting);
                broadcast_event(BackendEvent::HostStatusChanged);
                host_post(
                    "canban:ws:connect",
                    json!({ "path": "/api/events", "gen": new_gen }),
                );
            } else {
                set_ws_state(WsConnectionState::Disconnected);
                broadcast_event(BackendEvent::HostStatusChanged);
            }
        }
    });
    let stale_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.session_gen == captured_session_gen
            && st.ws_ping_probe_gen == probe_gen
            && st.ws_ping_probe_pending
        {
            st.ws_ping_probe_timer.replace(CancelOnDrop(Some(timer)))
        } else {
            Some(CancelOnDrop(Some(timer)))
        }
    });
    drop(stale_timer);
}

fn handle_network_state_change(online: bool, was_online: bool) {
    let now = now_ms();
    if !online {
        let (was_connected, prev_gen, show_banner, old_timer) = STATE.with(|s| {
            let mut st = s.borrow_mut();
            let (_, old_timer) = cancel_ping_probe(&mut st);
            let was_connected = st.ws_connected;
            let prev_gen = st.ws_socket_gen;
            if was_connected {
                st.ws_connected = false;
                st.ws_had_disconnect = true;
                st.sync.on_ws_disconnect(now);
                st.ws_socket_gen = st.ws_socket_gen.wrapping_add(1);
            }
            st.reconnect_scheduled = false;
            st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
            st.next_retry_at = None;
            st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
            st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
            st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
            let show_banner = st.authenticated && st.ws_wanted;
            (was_connected, prev_gen, show_banner, old_timer)
        });
        drop(old_timer);
        if was_connected {
            host_post("canban:ws:close", json!({ "gen": prev_gen }));
        }
        set_ws_state(WsConnectionState::Disconnected);
        set_ws_banner_visible(show_banner);
        broadcast_event(BackendEvent::HostStatusChanged);
        return;
    }

    enum OnlineAction {
        Connect(u64),
        Probe,
        ProxyAuthProbe(u64),
        FlushOnly,
        None,
    }
    let (action, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated {
            return (OnlineAction::None, None);
        }
        if !st.ws_wanted {
            return (OnlineAction::FlushOnly, None);
        }
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        if st.proxy_auth_required_value {
            if !st.auth_checking {
                st.auth_checking = true;
                return (OnlineAction::ProxyAuthProbe(st.session_gen), None);
            }
            return (OnlineAction::None, None);
        }
        if !st.ws_connected {
            let (sock_gen, old_timer) = open_ws_socket(&mut st);
            (OnlineAction::Connect(sock_gen), old_timer)
        } else if !was_online {
            (OnlineAction::Probe, None)
        } else {
            (OnlineAction::FlushOnly, None)
        }
    });
    drop(old_timer);
    match action {
        OnlineAction::Connect(sock_gen) => {
            set_ws_state(WsConnectionState::Reconnecting);
            broadcast_event(BackendEvent::HostStatusChanged);
            host_post(
                "canban:ws:connect",
                json!({ "path": "/api/events", "gen": sock_gen }),
            );
            outbox_on_reconnect(now);
        }
        OnlineAction::Probe => {
            start_ping_probe();
            outbox_on_reconnect(now);
        }
        OnlineAction::ProxyAuthProbe(session_gen) => {
            spawn_proxy_auth_recovery_probe(session_gen);
        }
        OnlineAction::FlushOnly => {
            outbox_on_reconnect(now);
        }
        OnlineAction::None => {}
    }
}

pub fn reconnect_now() {
    install_ws_bridge();
    if STATE.with(|s| s.borrow().proxy_auth_required_value) {
        trigger_proxy_reauth();
        return;
    }
    let (connect_gen, already_connected, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated {
            return (None, false, None);
        }
        st.ws_wanted = true;
        st.ws_attempt_failed = false;
        st.consecutive_ws_failures = 0;
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        if st.ws_connected {
            (None, true, None)
        } else if ONLINE.with(Cell::get) {
            let (sock_gen, old_timer) = open_ws_socket(&mut st);
            (Some(sock_gen), false, old_timer)
        } else {
            (None, false, None)
        }
    });
    drop(old_timer);
    if let Some(sock_gen) = connect_gen {
        set_ws_state(WsConnectionState::Reconnecting);
        broadcast_event(BackendEvent::HostStatusChanged);
        host_post(
            "canban:ws:connect",
            json!({ "path": "/api/events", "gen": sock_gen }),
        );
    } else if already_connected {
        outbox_on_reconnect(now_ms());
        broadcast_event(BackendEvent::local(AppEvent::Changed {
            topic: "resync",
            card_id: None,
        }));
    }
}

pub fn retry_ws_connect() {
    reconnect_now();
}

fn schedule_reconnect() {
    let scheduled = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.ws_wanted
            || !st.authenticated
            || !ONLINE.with(Cell::get)
            || st.ws_connected
            || st.reconnect_scheduled
            || st.proxy_auth_required_value
        {
            return None;
        }
        st.reconnect_scheduled = true;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        let timer_gen = st.reconnect_timer_gen;
        let current = st.reconnect_ms;
        st.reconnect_ms = (current.saturating_mul(2)).min(MAX_RECONNECT_MS);
        st.next_retry_at = Some(now_ms().saturating_add(current));
        Some((timer_gen, current))
    });
    if let Some((timer_gen, ms)) = scheduled {
        set_ws_state(WsConnectionState::Reconnecting);
        broadcast_event(BackendEvent::HostStatusChanged);
        set_timeout_root(Duration::from_millis(ms), move || {
            let (connect_gen, old_timer) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.reconnect_timer_gen != timer_gen {
                    return (None, None);
                }
                st.reconnect_scheduled = false;
                st.next_retry_at = None;
                if st.ws_wanted
                    && st.authenticated
                    && ONLINE.with(Cell::get)
                    && !st.ws_connected
                    && !st.proxy_auth_required_value
                {
                    let (sock_gen, old_timer) = open_ws_socket(&mut st);
                    (Some(sock_gen), old_timer)
                } else {
                    (None, None)
                }
            });
            drop(old_timer);
            if let Some(sock_gen) = connect_gen {
                set_ws_state(WsConnectionState::Reconnecting);
                broadcast_event(BackendEvent::HostStatusChanged);
                host_post(
                    "canban:ws:connect",
                    json!({ "path": "/api/events", "gen": sock_gen }),
                );
            }
        });
    }
}

pub fn install_ws_bridge() {
    install_root_owner();
    let _ = ensure_ws_state_signal();
    let _ = ensure_ws_banner_signal();
    let _ = ensure_proxy_auth_required_signal();
    let _ = ensure_reconnect_epoch_signal();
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
        let ev_gen = payload.get("gen").and_then(Value::as_u64);
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let (event, gap_resync, ping_probe_confirmed, ping_resync, needs_persist, old_timer) =
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                if let Some(g) = ev_gen
                    && st.ws_socket_gen != 0
                    && g != st.ws_socket_gen
                {
                    return (None, false, false, false, false, None);
                }
                st.sync.health.record_ws_frame(now);
                let (was_ping_probe, old_timer) = cancel_ping_probe(&mut st);
                let ping_resync =
                    was_ping_probe && st.sync.coalescer.should_resync_on_reconnect(now, false);
                if kind == "pong" {
                    return (None, false, was_ping_probe, ping_resync, false, old_timer);
                }
                let frame_seq = WebSyncEngine::extract_ws_frame_seq(payload);
                let gap = st.sync.check_post_reconnect_frame_gap(frame_seq, now);
                if gap {
                    st.ws_deferred_resync_timer_gen =
                        st.ws_deferred_resync_timer_gen.wrapping_add(1);
                }
                let ev = st.sync.parse_ws_event_frame(payload, now);
                let mut dirty = false;
                if let Some(BackendEvent::ChatDelta { ref patch, .. }) = ev {
                    let should_persist = patch.as_ref().is_none_or(|p| {
                        serde_json::from_value::<ChatDeltaPatch>(p.clone())
                            .is_ok_and(|dp| matches!(dp, ChatDeltaPatch::FullMessage { .. }))
                    });
                    if should_persist {
                        dirty |= persist_cache_storage_if_ready(&mut st);
                    }
                }
                (ev, gap, was_ping_probe, ping_resync, dirty, old_timer)
            });
        drop(old_timer);
        if needs_persist {
            kick_storage_persist();
        }
        if ping_probe_confirmed {
            outbox_on_reconnect(now);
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
        if (gap_resync || ping_resync) && !already_resync {
            broadcast_event(BackendEvent::local(AppEvent::Changed {
                topic: "resync",
                card_id: None,
            }));
        }
    });

    on_host_event("canban:ws:state", |payload| {
        let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
        let ev_gen = payload.get("gen").and_then(Value::as_u64);
        let now = now_ms();
        match state {
            "open" => {
                let (matched, plan, deferred_timer, is_reconnect, old_timer) = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if let Some(g) = ev_gen
                        && st.ws_socket_gen != 0
                        && g != st.ws_socket_gen
                    {
                        return (false, WsReconnectPlan::NoResync, None, false, None);
                    }
                    let (_, old_timer) = cancel_ping_probe(&mut st);
                    st.ws_connected = true;
                    st.ws_attempt_failed = false;
                    st.consecutive_ws_failures = 0;
                    st.sync.health.record_ws_frame(now);
                    st.reconnect_ms = INITIAL_RECONNECT_MS;
                    st.reconnect_scheduled = false;
                    st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
                    st.next_retry_at = None;
                    st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
                    st.ws_deferred_resync_timer_gen =
                        st.ws_deferred_resync_timer_gen.wrapping_add(1);
                    let is_reconnect = st.ws_had_open || st.ws_had_disconnect;
                    st.ws_had_open = true;
                    st.ws_had_disconnect = false;
                    let plan = st.sync.on_ws_open_plan(is_reconnect, now);
                    let timer = match plan {
                        WsReconnectPlan::DeferredResync(delay_ms) => Some((
                            st.ws_deferred_resync_timer_gen,
                            st.session_gen,
                            delay_ms.max(1),
                        )),
                        WsReconnectPlan::ImmediateResync | WsReconnectPlan::NoResync => None,
                    };
                    (true, plan, timer, is_reconnect, old_timer)
                });
                drop(old_timer);
                if !matched {
                    return;
                }
                set_proxy_auth_required(false);
                set_ws_state(WsConnectionState::Connected);
                set_ws_banner_visible(false);
                if is_reconnect {
                    bump_reconnect_epoch();
                }
                broadcast_event(BackendEvent::HostStatusChanged);
                send_presence(FOREGROUND.with(Cell::get));
                outbox_on_reconnect(now);
                match plan {
                    WsReconnectPlan::ImmediateResync => {
                        broadcast_event(BackendEvent::local(AppEvent::Changed {
                            topic: "resync",
                            card_id: None,
                        }));
                    }
                    WsReconnectPlan::DeferredResync(_) => {
                        if let Some((timer_gen, captured_session_gen, delay_ms)) = deferred_timer {
                            set_timeout_root(Duration::from_millis(delay_ms), move || {
                                let should_fire = STATE.with(|s| {
                                    let mut st = s.borrow_mut();
                                    if st.ws_deferred_resync_timer_gen != timer_gen
                                        || st.session_gen != captured_session_gen
                                        || !st.authenticated
                                        || !st.ws_connected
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
                    WsReconnectPlan::NoResync => {}
                }
            }
            "closed" | "error" => {
                let close_code = payload.get("code").and_then(Value::as_u64);
                let is_auth_close = matches!(close_code, Some(4401 | 4001 | 1008));
                let (
                    matched,
                    auth_check_mode,
                    captured_session_gen,
                    next_state,
                    show_banner_now,
                    banner_grace_timer,
                    old_timer,
                ) = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if let Some(g) = ev_gen
                        && st.ws_socket_gen != 0
                        && g != st.ws_socket_gen
                    {
                        return (
                            false,
                            0,
                            0,
                            WsConnectionState::Disconnected,
                            false,
                            None,
                            None,
                        );
                    }
                    let (_, old_timer) = cancel_ping_probe(&mut st);
                    st.ws_connected = false;
                    st.ws_had_disconnect = true;
                    st.ws_deferred_resync_timer_gen =
                        st.ws_deferred_resync_timer_gen.wrapping_add(1);
                    let online = ONLINE.with(Cell::get);
                    if st.authenticated && st.ws_wanted && online {
                        st.consecutive_ws_failures = st.consecutive_ws_failures.saturating_add(1);
                    }
                    if !st.ws_attempt_failed {
                        st.ws_attempt_failed = true;
                        st.sync.on_ws_disconnect(now);
                    }
                    let next = if st.authenticated && st.ws_wanted && online {
                        WsConnectionState::Reconnecting
                    } else {
                        WsConnectionState::Disconnected
                    };
                    let show_now = st.authenticated
                        && st.ws_wanted
                        && (!online || st.sync.coalescer.should_show_banner(now));
                    let grace_timer = if !show_now && st.authenticated && st.ws_wanted {
                        let delay = st
                            .sync
                            .coalescer
                            .disconnected_since_ms()
                            .map(|since| {
                                since
                                    .saturating_add(st.sync.coalescer.banner_grace_ms)
                                    .saturating_sub(now)
                            })
                            .unwrap_or(st.sync.coalescer.banner_grace_ms)
                            .max(1);
                        st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
                        Some((st.ws_banner_timer_gen, delay))
                    } else {
                        None
                    };
                    // 0 = none, 1 = blocking auth check (explicit auth close code),
                    // 2 = non-blocking background auth check (repeated WS failures >= 2, e.g. HTTP 401 -> 1006).
                    let mode: u8 =
                        if st.authenticated && st.ws_wanted && online && !st.auth_checking {
                            if is_auth_close {
                                st.auth_checking = true;
                                1
                            } else if st.consecutive_ws_failures >= 2 {
                                st.auth_checking = true;
                                2
                            } else {
                                0
                            }
                        } else {
                            0
                        };
                    (
                        true,
                        mode,
                        st.session_gen,
                        next,
                        show_now,
                        grace_timer,
                        old_timer,
                    )
                });
                drop(old_timer);
                if !matched {
                    return;
                }
                set_ws_state(next_state);
                set_ws_banner_visible(show_banner_now);
                broadcast_event(BackendEvent::HostStatusChanged);
                if let Some((timer_gen, delay_ms)) = banner_grace_timer {
                    set_timeout_root(Duration::from_millis(delay_ms), move || {
                        let should_show = STATE.with(|s| {
                            let st = s.borrow();
                            st.ws_banner_timer_gen == timer_gen
                                && st.authenticated
                                && st.ws_wanted
                                && !st.ws_connected
                                && st.sync.coalescer.should_show_banner(now_ms())
                        });
                        if should_show {
                            set_ws_banner_visible(true);
                        }
                    });
                }
                match auth_check_mode {
                    1 => {
                        // Explicit auth close code (4401/4001/1008): verify session before reconnecting.
                        spawn_root(async move {
                            let res = probe_auth_session_typed().await;
                            let still_same_session = STATE.with(|s| {
                                let mut st = s.borrow_mut();
                                if st.session_gen != captured_session_gen {
                                    return false;
                                }
                                st.auth_checking = false;
                                true
                            });
                            if !still_same_session {
                                return;
                            }
                            match res {
                                Ok(session) if !session.authenticated => {
                                    notify_unauthorized();
                                }
                                Ok(session) => {
                                    set_authenticated(&session);
                                    schedule_reconnect();
                                }
                                Err(WebRpcError::ProxyAuthRequired(_)) => {
                                    mark_proxy_auth_required();
                                }
                                Err(_) => {
                                    schedule_reconnect();
                                }
                            }
                        });
                    }
                    2 => {
                        // Repeated failures (>= 2, e.g. HTTP 401 or reverse-proxy 302 -> 1006):
                        // schedule reconnect non-blockingly AND probe auth session in background so
                        // revoked sessions cleanly log out and expired reverse-proxy auth halts
                        // futile WS retries and surfaces the gateway sign-in prompt.
                        schedule_reconnect();
                        spawn_root(async move {
                            let res = probe_auth_session_typed().await;
                            let still_same_session = STATE.with(|s| {
                                let mut st = s.borrow_mut();
                                if st.session_gen != captured_session_gen {
                                    return false;
                                }
                                st.auth_checking = false;
                                true
                            });
                            if !still_same_session {
                                return;
                            }
                            match res {
                                Ok(session) if !session.authenticated => {
                                    notify_unauthorized();
                                }
                                Ok(session) => {
                                    set_authenticated(&session);
                                }
                                Err(WebRpcError::ProxyAuthRequired(_)) => {
                                    mark_proxy_auth_required();
                                }
                                Err(_) => {}
                            }
                        });
                    }
                    _ => {
                        schedule_reconnect();
                    }
                }
            }
            _ => {}
        }
    });

    on_host_event("canban:auth:proxy_redirect", |_| {
        mark_proxy_auth_required();
    });

    on_host_event("canban:net:state", |payload| {
        let online = payload
            .get("online")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let pageshow = payload
            .get("pageshow")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let was_online = ONLINE.with(|o| o.replace(online));
        if pageshow && online && was_online {
            // Already online on bfcache/pageshow return: run single foreground liveness check.
            on_foreground();
        } else {
            handle_network_state_change(online, was_online);
        }
    });

    // Foreground WebSocket silence watchdog (35s idle -> adaptive ping probe) + live slow-RPC
    // telemetry refresh so blackholed sockets and degraded WANs are detected proactively.
    run_in_root_owner(|| {
        let watchdog = set_interval(Duration::from_secs(10), move || {
            let now = now_ms();
            let (should_probe, notify_degraded) = STATE.with(|s| {
                let st = s.borrow();
                if !st.authenticated {
                    return (false, false);
                }
                let probe = st.ws_wanted
                    && st.ws_connected
                    && !st.ws_ping_probe_pending
                    && FOREGROUND.with(Cell::get)
                    && ONLINE.with(Cell::get)
                    && st.sync.health.needs_ws_silence_probe(now);
                let degraded_in_flight =
                    st.sync.health.slowest_in_flight_ms(now) >= DEGRADED_IN_FLIGHT_MS;
                (probe, degraded_in_flight)
            });
            if should_probe {
                start_ping_probe();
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
    let (connect_gen, already_connected, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_wanted = true;
        st.ws_attempt_failed = false;
        st.consecutive_ws_failures = 0;
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        let was_connected = st.ws_connected;
        if ONLINE.with(Cell::get) {
            let (sock_gen, old_timer) = open_ws_socket(&mut st);
            (Some(sock_gen), was_connected, old_timer)
        } else {
            (None, was_connected, None)
        }
    });
    drop(old_timer);
    if let Some(sock_gen) = connect_gen {
        if !already_connected {
            set_ws_state(WsConnectionState::Reconnecting);
        }
        host_post(
            "canban:ws:connect",
            json!({ "path": "/api/events", "gen": sock_gen }),
        );
    } else {
        set_ws_state(WsConnectionState::Disconnected);
    }
}

pub fn disconnect_events() {
    let (prev_gen, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let (_, old_timer) = cancel_ping_probe(&mut st);
        let prev_gen = st.ws_socket_gen;
        st.ws_socket_gen = st.ws_socket_gen.wrapping_add(1);
        st.ws_wanted = false;
        st.ws_connected = false;
        st.ws_had_disconnect = false;
        st.ws_attempt_failed = false;
        st.consecutive_ws_failures = 0;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
        st.ws_deferred_resync_timer_gen = st.ws_deferred_resync_timer_gen.wrapping_add(1);
        st.sync.coalescer = ReconnectCoalescer::default();
        st.sync.seq_at_disconnect = None;
        st.sync.awaiting_post_reconnect_frame = false;
        (prev_gen, old_timer)
    });
    drop(old_timer);
    set_proxy_auth_required(false);
    set_ws_state(WsConnectionState::Disconnected);
    set_ws_banner_visible(false);
    host_post("canban:ws:close", json!({ "gen": prev_gen }));
}

pub fn send_presence(foreground: bool) {
    FOREGROUND.with(|f| f.set(foreground));
    let connected_gen = STATE.with(|s| {
        let st = s.borrow();
        st.ws_connected.then_some(st.ws_socket_gen)
    });
    if let Some(sock_gen) = connected_gen {
        host_post(
            "canban:ws:send",
            json!({
                "gen": sock_gen,
                "payload": {
                    "type": "presence",
                    "foreground": foreground,
                },
            }),
        );
    }
}

pub fn on_foreground() {
    FOREGROUND.with(|f| f.set(true));
    enum ForegroundAction {
        Reconnect(u64),
        PingProbe,
        ProxyAuthProbe(u64),
        None,
    }
    let (action, old_timer) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || !st.ws_wanted {
            return (ForegroundAction::None, None);
        }
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        if !ONLINE.with(Cell::get) {
            return (ForegroundAction::None, None);
        }
        if st.proxy_auth_required_value {
            if !st.auth_checking {
                st.auth_checking = true;
                return (ForegroundAction::ProxyAuthProbe(st.session_gen), None);
            }
            return (ForegroundAction::None, None);
        }
        if !st.ws_connected {
            let (sock_gen, old_timer) = open_ws_socket(&mut st);
            (ForegroundAction::Reconnect(sock_gen), old_timer)
        } else {
            (ForegroundAction::PingProbe, None)
        }
    });
    drop(old_timer);
    match action {
        ForegroundAction::Reconnect(sock_gen) => {
            set_ws_state(WsConnectionState::Reconnecting);
            broadcast_event(BackendEvent::HostStatusChanged);
            host_post(
                "canban:ws:connect",
                json!({ "path": "/api/events", "gen": sock_gen }),
            );
        }
        ForegroundAction::PingProbe => {
            send_presence(true);
            start_ping_probe();
            outbox_on_reconnect(now_ms());
        }
        ForegroundAction::ProxyAuthProbe(session_gen) => {
            spawn_proxy_auth_recovery_probe(session_gen);
        }
        ForegroundAction::None => {}
    }
    if STATE.with(|s| s.borrow().push_installed) {
        request_push_status();
    }
}

fn init_sync_storage() {
    let (load_outbox, load_cache, load_snapshot, load_drafts, load_acp_runtimes) =
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            if !st.authenticated {
                return (None, None, None, None, None);
            }
            let session_gen = st.session_gen;
            let outbox_session = if !st.outbox_loaded && !st.outbox_loading {
                st.outbox_loading = true;
                Some((st.sync.session_id.clone(), session_gen))
            } else {
                None
            };
            let cache_session = if !st.cache_loaded && !st.cache_loading {
                st.cache_loading = true;
                Some((st.sync.session_id.clone(), session_gen))
            } else {
                None
            };
            let snapshot_session = if !st.snapshot_loaded && !st.snapshot_loading {
                st.snapshot_loading = true;
                Some((st.sync.session_id.clone(), session_gen))
            } else {
                None
            };
            let drafts_session = if !st.drafts_loaded && !st.drafts_loading {
                st.drafts_loading = true;
                Some((st.sync.session_id.clone(), session_gen))
            } else {
                None
            };
            let acp_session = if !st.acp_runtimes_loaded && !st.acp_runtimes_loading {
                st.acp_runtimes_loading = true;
                Some((st.sync.session_id.clone(), session_gen))
            } else {
                None
            };
            (
                outbox_session,
                cache_session,
                snapshot_session,
                drafts_session,
                acp_session,
            )
        });

    if let Some((expected_session, captured_session_gen)) = load_outbox {
        spawn_root(async move {
            let load_guard = OutboxLoadGuard {
                session_gen: captured_session_gen,
            };
            let raw_opt = idb_get_string(WEB_OUTBOX_STORAGE_KEY).await;

            let (imported, should_flush, needs_persist) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen {
                    return (false, false, false);
                }
                st.outbox_loading = false;
                if !st.authenticated || st.sync.session_id != expected_session {
                    for waiter in st.outbox_load_waiters.drain(..) {
                        let _ = waiter.send(());
                    }
                    return (false, false, false);
                }
                st.outbox_loaded = true;
                let mut changed = false;
                let mut dirty = false;
                if let Some(raw) = raw_opt {
                    if st.sync.import_outbox_json(&raw) {
                        changed = !st.sync.outbox.is_empty();
                    } else {
                        // Drop corrupt or mismatched-session persisted outbox cleanly.
                        dirty |= persist_outbox_storage_if_ready(&mut st);
                    }
                }
                if !st.sync.outbox.is_empty() {
                    st.projection_dirty = true;
                    dirty |= persist_outbox_storage_if_ready(&mut st);
                }
                for waiter in st.outbox_load_waiters.drain(..) {
                    let _ = waiter.send(());
                }
                (changed, true, dirty)
            });
            drop(load_guard);
            if needs_persist {
                kick_storage_persist();
            }
            if imported {
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "application",
                    card_id: None,
                }));
                broadcast_event(BackendEvent::HostStatusChanged);
            }
            if should_flush {
                flush_outbox();
            }
        });
    }

    if let Some((expected_session, captured_session_gen)) = load_cache {
        spawn_root(async move {
            let _cache_guard = CacheLoadGuard {
                session_gen: captured_session_gen,
            };
            let raw_opt = idb_get_string(WEB_READ_CACHE_STORAGE_KEY).await;

            let (hydrated, needs_persist) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen {
                    return (false, false);
                }
                st.cache_loading = false;
                if !st.authenticated || st.sync.session_id != expected_session {
                    return (false, false);
                }
                st.cache_loaded = true;
                let mut hydrated = false;
                let mut dirty = false;
                if let Some(raw) = raw_opt {
                    if st.sync.import_cache_json(&raw) {
                        hydrated = !st.sync.reads.is_empty();
                    } else {
                        dirty |= persist_cache_storage_if_ready(&mut st);
                    }
                }
                if !st.sync.reads.is_empty() {
                    dirty |= persist_cache_storage_if_ready(&mut st);
                }
                (hydrated, dirty)
            });
            if needs_persist {
                kick_storage_persist();
            }
            if hydrated {
                bump_cache_hydrated_epoch();
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "chat",
                    card_id: None,
                }));
                broadcast_event(BackendEvent::HostStatusChanged);
            }
        });
    }

    if let Some((expected_session, captured_session_gen)) = load_snapshot {
        spawn_root(async move {
            let _snap_guard = SnapshotLoadGuard {
                session_gen: captured_session_gen,
            };
            let raw_opt = idb_get_string(WEB_SNAPSHOT_STORAGE_KEY).await;
            let now = now_ms();

            let (hydrated, needs_persist) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen {
                    return (false, false);
                }
                st.snapshot_loading = false;
                if !st.authenticated || st.sync.session_id != expected_session {
                    return (false, false);
                }
                st.snapshot_loaded = true;
                let mut hydrated = false;
                let mut dirty = false;
                if let Some(raw) = raw_opt {
                    if st.sync.import_snapshot_json(&raw, now) {
                        hydrated = true;
                        st.projection_dirty = true;
                        if st.cached_hosts.is_empty()
                            && let Some(ref snap) = st.sync.last_server_snapshot
                            && !snap.host_summaries.is_empty()
                        {
                            let mut hosts: Vec<HostSummary> =
                                snap.host_summaries.values().cloned().collect();
                            hosts.sort_by(|a, b| {
                                b.is_local
                                    .cmp(&a.is_local)
                                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                            });
                            st.cached_hosts = hosts;
                        }
                    } else if st.sync.last_server_snapshot.is_none() {
                        dirty |= persist_snapshot_storage_if_ready(&mut st);
                    }
                }
                (hydrated, dirty)
            });
            if needs_persist {
                kick_storage_persist();
            }
            if hydrated {
                bump_cache_hydrated_epoch();
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "application",
                    card_id: None,
                }));
                broadcast_event(BackendEvent::HostStatusChanged);
            }
        });
    }

    if let Some((expected_session, captured_session_gen)) = load_drafts {
        spawn_root(async move {
            let _drafts_guard = DraftsLoadGuard {
                session_gen: captured_session_gen,
            };
            let raw_opt = idb_get_string(WEB_DRAFTS_STORAGE_KEY).await;

            let (hydrated, needs_persist) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen {
                    return (false, false);
                }
                st.drafts_loading = false;
                if !st.authenticated || st.sync.session_id != expected_session {
                    return (false, false);
                }
                st.drafts_loaded = true;
                let had_in_memory =
                    !st.sync.chat_drafts.is_empty() || !st.sync.card_drafts.is_empty();
                let mut hydrated = false;
                let mut dirty = false;
                if let Some(raw) = raw_opt {
                    if st.sync.import_drafts_json(&raw) {
                        hydrated =
                            !st.sync.chat_drafts.is_empty() || !st.sync.card_drafts.is_empty();
                    } else {
                        dirty |= persist_drafts_storage_if_ready(&mut st);
                    }
                }
                if had_in_memory || st.drafts_persist_dirty {
                    dirty |= persist_drafts_storage_if_ready(&mut st);
                }
                (hydrated, dirty)
            });
            if needs_persist {
                kick_storage_persist();
            }
            if hydrated {
                bump_cache_hydrated_epoch();
            }
        });
    }

    if let Some((expected_session, captured_session_gen)) = load_acp_runtimes {
        spawn_root(async move {
            let _acp_guard = AcpRuntimesLoadGuard {
                session_gen: captured_session_gen,
            };
            let raw_opt = idb_get_string(WEB_ACP_RUNTIMES_STORAGE_KEY).await;

            let (hydrated, needs_persist) = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.session_gen != captured_session_gen {
                    return (false, false);
                }
                st.acp_runtimes_loading = false;
                if !st.authenticated || st.sync.session_id != expected_session {
                    return (false, false);
                }
                st.acp_runtimes_loaded = true;
                let had_in_memory = st.sync.acp_runtimes_primary.is_some()
                    || !st.sync.acp_runtimes_by_host.is_empty();
                let mut hydrated = false;
                let mut dirty = false;
                if let Some(raw) = raw_opt {
                    if st.sync.import_acp_runtimes_json(&raw) {
                        hydrated = st.sync.acp_runtimes_primary.is_some()
                            || !st.sync.acp_runtimes_by_host.is_empty();
                    } else {
                        dirty |= persist_acp_runtimes_storage_if_ready(&mut st);
                    }
                }
                if had_in_memory || st.acp_runtimes_persist_dirty {
                    dirty |= persist_acp_runtimes_storage_if_ready(&mut st);
                }
                (hydrated, dirty)
            });
            if needs_persist {
                kick_storage_persist();
            }
            if hydrated {
                bump_cache_hydrated_epoch();
            }
        });
    }
}

fn schedule_outbox_retry() {
    let next_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || is_offline(&st) {
            return None;
        }
        let wakeup_ms = st.sync.next_retry_wakeup_ms()?;
        let delay_ms = wakeup_ms.saturating_sub(now_ms());
        st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
        Some((st.outbox_retry_timer_gen, delay_ms))
    });
    if let Some((timer_gen, delay_ms)) = next_timer {
        set_timeout_root(Duration::from_millis(delay_ms), move || {
            let still_current = STATE.with(|s| s.borrow().outbox_retry_timer_gen == timer_gen);
            if still_current {
                flush_outbox();
            }
        });
    }
}

fn outbox_on_reconnect(now: u64) {
    let has_items = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || st.sync.outbox.is_empty() {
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
        if !st.authenticated || is_offline(&st) {
            return FlushStart::Skip;
        }
        if !st.outbox_loaded {
            return FlushStart::NeedLoad;
        }
        if st.sync.outbox.is_empty() {
            return FlushStart::Skip;
        }
        if st.flush_running {
            if let Some(tx) = st.flush_wake_tx.clone() {
                return FlushStart::WakeRunning(tx);
            }
            return FlushStart::Skip;
        }
        let (sig_tx, sig_rx) = unbounded_channel::<FlushSignal>();
        st.flush_running = true;
        st.flush_gen = st.flush_gen.wrapping_add(1);
        st.flush_wake_tx = Some(sig_tx.clone());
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
                        || !st.authenticated
                        || !st.outbox_loaded
                        || is_offline(&st)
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
                // Atomically release `flush_running` only if no new ready ops arrived.
                let finished = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.session_gen != captured_session_gen || st.flush_gen != captured_flush_gen
                    {
                        return true;
                    }
                    if !auth_revoked
                        && st.authenticated
                        && st.outbox_loaded
                        && !is_offline(&st)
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
                    st.flush_running = false;
                    st.flush_wake_tx = None;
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
                            || !st.authenticated
                        {
                            return None;
                        }
                        let outcome = st.sync.record_replay_ok(&step.mutation_id, &reply, now);
                        st.projection_dirty = true;
                        let dirty = persist_outbox_storage_if_ready(&mut st)
                            | persist_cache_storage_if_ready(&mut st);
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
                    if let ReplayOutcome::Applied {
                        method,
                        emitted_chat_delta,
                    } = outcome
                    {
                        if emitted_chat_delta
                            && let Some(msg_val) = reply.get("message")
                            && let Some(tid) = msg_val
                                .get("thread_id")
                                .and_then(Value::as_str)
                                .or_else(|| step.params.get("thread_id").and_then(Value::as_str))
                        {
                            broadcast_event(BackendEvent::ChatDelta {
                                host_id: host_id.clone(),
                                thread_id: tid.to_owned(),
                                patch: None,
                                message: Some(msg_val.clone()),
                            });
                        }
                        if method.starts_with("chat.") {
                            broadcast_event(BackendEvent::local(AppEvent::Changed {
                                topic: "chat",
                                card_id: None,
                            }));
                        }
                    }
                    broadcast_event(BackendEvent::HostStatusChanged);
                }
                Err(RpcCallError::Unauthorized) => {
                    auth_revoked = true;
                }
                Err(RpcCallError::Transport(err_msg)) => {
                    let now = now_ms();
                    let (still_current, needs_persist) = STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        if st.session_gen != captured_session_gen
                            || st.flush_gen != captured_flush_gen
                            || !st.authenticated
                        {
                            return (false, false);
                        }
                        let _ = st
                            .sync
                            .record_replay_err(&step.mutation_id, &err_msg, true, now);
                        st.projection_dirty = true;
                        let dirty = persist_outbox_storage_if_ready(&mut st);
                        (true, dirty)
                    });
                    if needs_persist {
                        kick_storage_persist();
                    }
                    if still_current {
                        any_changed = true;
                        broadcast_event(BackendEvent::HostStatusChanged);
                    }
                    // Do NOT break on a single op's Transport error: other concurrent in-flight
                    // ops and unrelated entities continue making progress without HoL blocking.
                }
                Err(RpcCallError::Server(err_msg)) => {
                    let mut refreshed_snap: Option<Snapshot> = None;
                    let mut refresh_transport_err = false;
                    if WebSyncEngine::needs_snapshot_refresh(&err_msg) {
                        match raw_rpc_call("app.state", &json!({ "view": "mobile" })).await {
                            Ok(val) => {
                                if let Ok((cfg, snap)) = decode_snapshot_envelope(val) {
                                    let still_current = STATE.with(|s| {
                                        let mut st = s.borrow_mut();
                                        if st.session_gen != captured_session_gen
                                            || st.flush_gen != captured_flush_gen
                                            || !st.authenticated
                                        {
                                            return false;
                                        }
                                        if let Some(cfg) = cfg {
                                            st.cached_config = cfg;
                                        }
                                        true
                                    });
                                    if !still_current {
                                        auth_revoked = true;
                                        continue;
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
                            || !st.authenticated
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
                        let mut dirty = persist_outbox_storage_if_ready(&mut st);
                        if has_refreshed {
                            st.sync.snapshot_cached_at_ms = Some(now);
                            st.sync.health.record_snapshot_synced(now);
                            dirty |= persist_snapshot_storage_if_ready(&mut st);
                        }
                        Some((outcome, dirty))
                    });
                    let Some((_outcome, needs_persist)) = recorded else {
                        auth_revoked = true;
                        continue;
                    };
                    if needs_persist {
                        kick_storage_persist();
                    }
                    any_changed = true;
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

fn set_push_status_val(status: WebPushStatus) {
    let sig = STATE.with(|s| s.borrow().push_status);
    if let Some(sig) = sig {
        let _ = sig.try_set(status);
    }
}

fn set_push_busy_val(busy: bool) {
    let sig = STATE.with(|s| s.borrow().push_busy);
    if let Some(sig) = sig {
        let _ = sig.try_set(busy);
    }
}

fn set_push_error_val(err: impl Into<String>) {
    let msg = err.into();
    let sig = STATE.with(|s| s.borrow().push_error);
    if let Some(sig) = sig {
        let _ = sig.try_set(msg);
    }
}

fn set_push_test_status_val(msg: impl Into<String>) {
    let text = msg.into();
    let sig = STATE.with(|s| s.borrow().push_test_status);
    if let Some(sig) = sig {
        let _ = sig.try_set(text);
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
        let need_status = st.push_status.is_none();
        let need_busy = st.push_busy.is_none();
        let need_error = st.push_error.is_none();
        let need_test = st.push_test_status.is_none();
        let need_sw = st.sw_update_ready.is_none();
        let sw_initial = st.sw_update_ready_value;
        let need_pwa = st.pwa_installable.is_none();
        let pwa_initial = st.pwa_installable_value;
        let already = if st.push_installed {
            true
        } else {
            st.push_installed = true;
            false
        };
        (
            need_status,
            need_busy,
            need_error,
            need_test,
            need_sw,
            sw_initial,
            need_pwa,
            pwa_initial,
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
            if st.push_status.is_none() {
                st.push_status = created.0;
            }
            if st.push_busy.is_none() {
                st.push_busy = created.1;
            }
            if st.push_error.is_none() {
                st.push_error = created.2;
            }
            if st.push_test_status.is_none() {
                st.push_test_status = created.3;
            }
            if st.sw_update_ready.is_none() {
                st.sw_update_ready = created.4;
            }
            if st.pwa_installable.is_none() {
                st.pwa_installable = created.5;
            }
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
        let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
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
        let endpoint = payload
            .get("endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let p256dh = payload
            .get("p256dh")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let auth = payload
            .get("auth")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let (Some(endpoint), Some(p256dh), Some(auth)) = (endpoint, p256dh, auth) else {
            set_push_busy_val(false);
            set_push_error_val("Invalid push subscription");
            request_push_status();
            return;
        };
        spawn_root(async move {
            let res = call_local(
                "web.push.subscribe",
                json!({
                    "endpoint": endpoint,
                    "p256dh": p256dh,
                    "auth": auth,
                }),
            )
            .await;
            set_push_busy_val(false);
            match res {
                Ok(_) => {
                    set_push_error_val("");
                    set_push_test_status_val("");
                }
                Err(err) => {
                    set_push_error_val(err.to_string());
                }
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
                let res = call_local(
                    "web.push.unsubscribe",
                    json!({
                        "endpoint": endpoint,
                    }),
                )
                .await;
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
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.sw_update_ready_value = ready;
            if let Some(sig) = st.sw_update_ready {
                let _ = sig.try_set(ready);
            }
        });
    });

    on_host_event("canban:pwa:installable", |payload| {
        let available = payload
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.pwa_installable_value = available;
            if let Some(sig) = st.pwa_installable {
                let _ = sig.try_set(available);
            }
        });
    });
}

/// Reactive signal indicating a newer Service Worker bundle is waiting to activate.
pub fn sw_update_ready() -> bool {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().sw_update_ready)
        .map(|sig| sig.get())
        .unwrap_or(false)
}

/// Reactive signal indicating the browser has a deferred A2HS install prompt ready.
pub fn pwa_installable() -> bool {
    install_push_bridge();
    STATE
        .with(|s| s.borrow().pwa_installable)
        .map(|sig| sig.get())
        .unwrap_or(false)
}

/// Triggers the deferred browser A2HS install prompt and clears `pwa_installable()`.
pub fn prompt_pwa_install() {
    install_push_bridge();
    spawn_root(async move {
        let _ = host_call("canban:pwa:prompt_install", json!({})).await;
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.pwa_installable_value = false;
            if let Some(sig) = st.pwa_installable {
                let _ = sig.try_set(false);
            }
        });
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
        if st.authenticated && st.vapid_public_key.is_none() && !st.vapid_prefetching {
            st.vapid_prefetching = true;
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
                st.vapid_prefetching = false;
                if let Some(key) = fetched {
                    st.vapid_public_key = Some(key);
                }
            });
        });
    }
}

pub fn enable_web_push() {
    install_push_bridge();
    let already_busy = STATE
        .with(|s| s.borrow().push_busy)
        .is_some_and(|sig| sig.get_untracked());
    if already_busy {
        return;
    }
    set_push_busy_val(true);
    set_push_error_val("");
    set_push_test_status_val("");
    let cached_vapid = STATE.with(|s| s.borrow().vapid_public_key.clone());
    host_post(
        "canban:push:subscribe",
        json!({ "vapid_public_key": cached_vapid }),
    );
}

pub fn disable_web_push() {
    install_push_bridge();
    let already_busy = STATE
        .with(|s| s.borrow().push_busy)
        .is_some_and(|sig| sig.get_untracked());
    if already_busy {
        return;
    }
    set_push_busy_val(true);
    set_push_error_val("");
    set_push_test_status_val("");
    host_post("canban:push:unsubscribe", json!({}));
}

pub fn send_test_web_push() {
    install_push_bridge();
    let already_busy = STATE
        .with(|s| s.borrow().push_busy)
        .is_some_and(|sig| sig.get_untracked());
    if already_busy {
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
        let still_current = STATE.with(|s| s.borrow().push_test_seq == seq);
        if !still_current {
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
