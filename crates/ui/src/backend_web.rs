//! Browser WASM backend (`#[cfg(target_arch = "wasm32")]`) adapting [`crate::web_engine::WebClientEngine`]
//! to the Canban Web Gateway and `nsh_core` host bridge:
//! - `GET /api/auth/session`, `POST /api/auth/pair`, `POST /api/auth/logout`
//! - `POST /api/rpc` via `nsh_core::prelude::fetch` with request timeout & typed errors
//! - Local interception of `utilities.state` and `utilities.configure` backed by `localStorage`
//! - `GET /api/events` WebSocket via `nsh_core` host bridge (`canban:ws:*`, `canban:net:state`)
//!   with monotonic `socket_gen` fencing, sleep-wake ping probing, and outbox resilience.

#![cfg(target_arch = "wasm32")]

pub use crate::web_engine::{WebChatDeltaEvent, WebRpcError, WebSessionStatus, WsConnectionState};
use crate::{
    backend::BackendEvent,
    web_engine::{
        StorageWriteError, WebClientEngine, WebFuture, WebHost, WebHttpRequest, WebHttpResponse,
        WsAction, into_anyhow_rpc_error, parse_chat_delta_payload,
    },
};
use anyhow::{Context, Result, anyhow};
use canban_types::{
    AppEvent, ChatCacheMergeOutcome, ChatDeltaPatch, ChatMessage, ChatSyncPlan, Config,
    HostConnectionState, HostSummary, QueuedChatSend, RuntimeState, Snapshot,
};
use nsh_core::{
    platform::{HttpBody, HttpCache, HttpRequest},
    prelude::*,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
    time::Duration,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const DEFAULT_ORIGIN: &str = "http://127.0.0.1:7421";

pub fn now_ms() -> u64 {
    nsh_core::time::unix_ms().max(0.0) as u64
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

#[derive(Clone, Copy, Default)]
struct BrowserWebHost;

impl WebHost for BrowserWebHost {
    fn http_fetch(
        &self,
        req: WebHttpRequest,
    ) -> WebFuture<std::result::Result<WebHttpResponse, WebRpcError>> {
        Box::pin(async move {
            if !ONLINE.with(Cell::get) {
                return Err(WebRpcError::Offline("Network offline".to_owned()));
            }
            let origin = resolve_origin().await;
            let url = format!("{origin}{}", req.path);
            let mut http_req = HttpRequest::new(&req.method, url);
            http_req.cache = HttpCache::NoStore;
            http_req
                .headers
                .push(("Accept".into(), "application/json".into()));
            if let Some(payload) = req.body {
                let bytes = serde_json::to_vec(&payload)
                    .map_err(|e| WebRpcError::RpcDomain(format!("encode request body: {e}")))?;
                http_req
                    .headers
                    .push(("Content-Type".into(), "application/json".into()));
                http_req.body = HttpBody::Bytes(bytes);
            }

            let timeout_ms = req.timeout_ms.max(1_000);
            let (tx, mut rx) =
                unbounded_channel::<std::result::Result<WebHttpResponse, WebRpcError>>();
            let tx_timeout = tx.clone();
            let timeout_handle = set_timeout_root(Duration::from_millis(timeout_ms), move || {
                let _ = tx_timeout.send(Err(WebRpcError::NetworkTimeout(format!(
                    "Request timed out after {timeout_ms}ms"
                ))));
            });

            let fetch_task = spawn_root(async move {
                let res = match fetch(http_req).await {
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
                        Ok(WebHttpResponse {
                            status,
                            body: parsed,
                        })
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

            // RAII cancel guard ensures both timeout timer and in-flight fetch task are
            // genuinely cancelled via `Spawned::cancel()` whether we finish or get cancelled.
            let _cancel_timeout = CancelOnDrop(Some(timeout_handle));
            let _cancel_fetch = CancelOnDrop(Some(fetch_task));

            rx.recv().await.unwrap_or_else(|| {
                Err(WebRpcError::NetworkTimeout(
                    "Network request cancelled".to_owned(),
                ))
            })
        })
    }

    fn ws_connect(&self, socket_gen: u64, path: &str) {
        host_post(
            "canban:ws:connect",
            json!({ "path": path, "gen": socket_gen }),
        );
    }

    fn ws_send(&self, socket_gen: u64, payload: Value) -> bool {
        host_post(
            "canban:ws:send",
            json!({ "gen": socket_gen, "payload": payload }),
        );
        true
    }

    fn ws_close(&self, socket_gen: u64) {
        host_post("canban:ws:close", json!({ "gen": socket_gen }));
    }

    fn storage_get(&self, key: &str) -> WebFuture<Option<String>> {
        let key = key.to_owned();
        Box::pin(async move {
            host_call("canban:storage:get", json!({ "key": key }))
                .await
                .ok()
                .and_then(|val| val.get("value").and_then(Value::as_str).map(str::to_owned))
        })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Option<String>,
    ) -> WebFuture<std::result::Result<(), StorageWriteError>> {
        let key = key.to_owned();
        Box::pin(async move {
            let payload = match value {
                Some(v) => json!({ "key": key, "value": v }),
                None => json!({ "key": key, "value": Value::Null }),
            };
            match host_call("canban:storage:set", payload).await {
                Ok(val) => {
                    if val.get("ok").and_then(Value::as_bool) == Some(true) {
                        Ok(())
                    } else if val.get("quota_exceeded").and_then(Value::as_bool) == Some(true) {
                        Err(StorageWriteError::QuotaExceeded)
                    } else {
                        Err(StorageWriteError::Unavailable(
                            "storage write failed".to_owned(),
                        ))
                    }
                }
                Err(err) => Err(StorageWriteError::Unavailable(err.to_string())),
            }
        })
    }

    fn now_ms(&self) -> u64 {
        now_ms()
    }

    fn tab_id(&self) -> u64 {
        TAB_ID.with(|id| {
            let cur = id.get();
            if cur != 0 {
                cur
            } else {
                let generated = (uuid::Uuid::new_v4().as_u128() as u64).max(1);
                id.set(generated);
                generated
            }
        })
    }

    fn is_online(&self) -> bool {
        ONLINE.with(Cell::get)
    }

    fn is_foreground(&self) -> bool {
        FOREGROUND.with(Cell::get)
    }

    fn on_theme_sync(&self, payload: Value) {
        host_post("canban:theme:sync", payload);
    }
}

struct CancelOnDrop(Option<Spawned<()>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.cancel();
        }
    }
}

struct OutboxFlushGuard;

impl Drop for OutboxFlushGuard {
    fn drop(&mut self) {
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut() {
                st.outbox_flushing = false;
            }
        });
    }
}

struct WebState {
    origin: Option<String>,
    root_owner: Option<Owner>,
    engine: WebClientEngine<BrowserWebHost>,
    subscribers: Vec<UnboundedSender<BackendEvent>>,
    next_chat_delta_sub_id: u64,
    chat_delta_subscribers: Vec<(u64, UnboundedSender<WebChatDeltaEvent>)>,
    ws_installed: bool,
    ws_state: Option<Signal<WsConnectionState>>,
    ws_state_value: WsConnectionState,
    ws_banner_visible: Option<Signal<bool>>,
    reconnect_epoch: Option<Signal<u64>>,
    outbox_version: Option<Signal<u64>>,
    outbox_retry_timer_gen: u64,
    outbox_flushing: bool,
    auth_listener: Option<Rc<dyn Fn()>>,
    push_installed: bool,
    push_status: Option<Signal<WebPushStatus>>,
    push_busy: Option<Signal<bool>>,
    push_error: Option<Signal<String>>,
    push_test_status: Option<Signal<String>>,
    push_test_seq: u64,
    push_owner: Option<Owner>,
    vapid_public_key: Option<String>,
    vapid_prefetching: bool,
    navigate_listener: Option<Rc<dyn Fn(String)>>,
    pending_navigate_url: Option<String>,
}

impl Default for WebState {
    fn default() -> Self {
        Self {
            origin: None,
            root_owner: None,
            engine: WebClientEngine::new(BrowserWebHost),
            subscribers: Vec::new(),
            next_chat_delta_sub_id: 0,
            chat_delta_subscribers: Vec::new(),
            ws_installed: false,
            ws_state: None,
            ws_state_value: WsConnectionState::Disconnected,
            ws_banner_visible: None,
            reconnect_epoch: None,
            outbox_version: None,
            outbox_retry_timer_gen: 0,
            outbox_flushing: false,
            auth_listener: None,
            push_installed: false,
            push_status: None,
            push_busy: None,
            push_error: None,
            push_test_status: None,
            push_test_seq: 0,
            push_owner: None,
            vapid_public_key: None,
            vapid_prefetching: false,
            navigate_listener: None,
            pending_navigate_url: None,
        }
    }
}

thread_local! {
    static STATE: RefCell<WebState> = RefCell::new(WebState::default());
    static FOREGROUND: Cell<bool> = const { Cell::new(true) };
    static ONLINE: Cell<bool> = const { Cell::new(true) };
    static TAB_ID: Cell<u64> = const { Cell::new(0) };
}

fn engine() -> WebClientEngine<BrowserWebHost> {
    STATE.with(|s| s.borrow().engine.clone())
}

/// Captures the persistent root reactive `Owner` (called on `CanbanWeb` mount) so
/// background WS timers, outbox flushes, and persistence writes are never cancelled
/// when a child screen or sheet unmounts.
pub fn install_root_owner() {
    let owner = Owner::current();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.root_owner.is_none() {
            st.root_owner = Some(owner);
        }
    });
}

fn run_in_root_owner<R>(f: impl FnOnce() -> R) -> R {
    let owner = STATE.with(|s| s.borrow().root_owner);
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

fn sync_ws_signals() {
    let eng = engine();
    let ws_state = eng.ws_state();
    let banner = eng.ws_banner_visible();
    let epoch = eng.reconnect_epoch();
    set_ws_state(ws_state);
    set_ws_banner_visible(banner);
    set_reconnect_epoch(epoch);
}

fn drain_engine_emissions() {
    let eng = engine();
    for ev in eng.take_emitted_events() {
        broadcast_event(ev);
    }
    for delta in eng.take_emitted_chat_deltas() {
        broadcast_chat_delta(delta);
    }
}

fn notify_unauthorized_callbacks() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.vapid_public_key = None;
        st.vapid_prefetching = false;
        st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
    });
    sync_ws_signals();
    bump_outbox_version();
    let cb = STATE.with(|s| s.borrow().auth_listener.clone());
    if let Some(cb) = cb {
        cb();
    }
}

pub fn set_authenticated(status: &WebSessionStatus) {
    let status = status.clone();
    let _ = spawn_root(async move {
        engine().set_authenticated(&status).await;
        sync_ws_signals();
        bump_outbox_version();
    });
}

pub fn commit_snapshot_hash(hash: Option<String>) {
    engine().commit_snapshot_hash(hash);
}

pub fn clear_snapshot_hash() {
    engine().clear_snapshot_hash();
}

pub fn is_connected() -> bool {
    engine().is_authenticated()
}

fn local_ws_connection_state() -> (HostConnectionState, Option<u64>) {
    let eng = engine();
    if eng.ws_is_connected() {
        (
            HostConnectionState::Connected {
                rtt_ms: 0,
                api_version: 0,
                version: String::new(),
                platform: "web".into(),
            },
            None,
        )
    } else if let Some(retry_at) = eng.ws_next_retry_at_ms() {
        (
            HostConnectionState::Offline {
                error: "Disconnected from gateway".into(),
                cached_at: None,
            },
            Some(retry_at),
        )
    } else if eng.ws_is_wanted() && eng.is_authenticated() {
        (HostConnectionState::Connecting, None)
    } else {
        (
            HostConnectionState::Offline {
                error: "Disconnected".into(),
                cached_at: None,
            },
            None,
        )
    }
}

pub fn host_summaries() -> Vec<HostSummary> {
    // Subscribe reactive readers to WS state transitions without triggering HTTP refresh storms.
    let _ = ensure_ws_state_signal().try_get();
    let eng = engine();
    let (ws_conn, ws_retry_at) = local_ws_connection_state();
    let cached_hosts = eng.cached_hosts();
    if !cached_hosts.is_empty() {
        let mut hosts = cached_hosts;
        if !eng.ws_is_connected() {
            for host in &mut hosts {
                if host.is_local {
                    host.connection = ws_conn.clone();
                    host.next_retry_at = ws_retry_at;
                }
            }
        }
        return hosts;
    }
    if !eng.is_authenticated() {
        return Vec::new();
    }
    let origin = STATE
        .with(|s| s.borrow().origin.clone())
        .unwrap_or_default();
    vec![HostSummary {
        id: "local".into(),
        name: eng.host_name().unwrap_or_else(|| "Canban".into()),
        is_local: true,
        transport_label: "Web".into(),
        endpoint_label: origin,
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection: ws_conn,
        active_agents: 0,
        max_agents: 0,
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: None,
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: ws_retry_at,
    }]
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

/// Drop-scoped subscription guard that removes the subscriber sender from `STATE`
/// on drop, immediately closing its channel and waking any parked receiver task.
pub struct ChatDeltaSubscription {
    id: u64,
}

impl Drop for ChatDeltaSubscription {
    fn drop(&mut self) {
        let id = self.id;
        let _ = STATE.try_with(|s| {
            if let Ok(mut st) = s.try_borrow_mut() {
                st.chat_delta_subscribers
                    .retain(|(sub_id, _)| *sub_id != id);
            }
        });
    }
}

pub fn subscribe_chat_deltas() -> (UnboundedReceiver<WebChatDeltaEvent>, ChatDeltaSubscription) {
    let (tx, rx) = unbounded_channel();
    let id = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.next_chat_delta_sub_id = st.next_chat_delta_sub_id.wrapping_add(1);
        let id = st.next_chat_delta_sub_id;
        st.chat_delta_subscribers.push((id, tx));
        id
    });
    (rx, ChatDeltaSubscription { id })
}

fn broadcast_event(ev: BackendEvent) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.subscribers.retain(|tx| tx.send(ev.clone()).is_ok());
    });
}

fn broadcast_chat_delta(ev: WebChatDeltaEvent) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.chat_delta_subscribers
            .retain(|(_, tx)| tx.send(ev.clone()).is_ok());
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

/// Pre-loads device-local web preferences (e.g. `theme`) before auth completes so the
/// Pairing screen immediately renders with the user's saved theme.
pub async fn preload_preferences() -> Value {
    engine().local_utilities_state().await
}

pub async fn auth_session_typed() -> std::result::Result<WebSessionStatus, WebRpcError> {
    let res = engine().auth_session().await;
    sync_ws_signals();
    bump_outbox_version();
    res
}

pub async fn auth_session() -> Result<WebSessionStatus> {
    auth_session_typed().await.map_err(into_anyhow_rpc_error)
}

pub async fn auth_pair(code: &str, device_label: &str) -> Result<WebSessionStatus> {
    let res = engine()
        .auth_pair(code, device_label)
        .await
        .map_err(into_anyhow_rpc_error);
    sync_ws_signals();
    bump_outbox_version();
    res
}

pub async fn auth_logout() -> Result<()> {
    engine().auth_logout().await;
    notify_unauthorized_callbacks();
    Ok(())
}

pub async fn call_routed(
    method: &str,
    params: Value,
    _active_project_id: Option<&str>,
) -> Result<Value> {
    match engine().call_routed(method, params).await {
        Ok(val) => Ok(val),
        Err(err) => {
            if err.is_unauthorized() {
                notify_unauthorized_callbacks();
            }
            Err(into_anyhow_rpc_error(err))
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
    match engine().merged_snapshot_if_changed().await {
        Ok(snap) => Ok(snap),
        Err(err) => {
            if err.is_unauthorized() {
                notify_unauthorized_callbacks();
            }
            Err(into_anyhow_rpc_error(err))
        }
    }
}

pub async fn merged_snapshot() -> Result<Snapshot> {
    if let Some(snapshot) = merged_snapshot_if_changed().await? {
        commit_snapshot_hash(snapshot.state_hash.clone());
        return Ok(snapshot);
    }
    if let Some(cached) = engine().cached_snapshot() {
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
        Err(err) => {
            if err
                .downcast_ref::<WebRpcError>()
                .is_some_and(WebRpcError::is_transient)
            {
                Err(err)
            } else {
                Ok(None)
            }
        }
    }
}

fn static_topic(raw: &str) -> &'static str {
    match raw {
        "chat" | "chat.delta" | "chat.message" | "bot_commands" | "bot" | "bots" => "chat",
        "orchestration" | "orchestration.delta" => "orchestration",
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

fn ensure_ws_state_signal() -> Signal<WsConnectionState> {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if let Some(sig) = st.ws_state
            && untracked(|| sig.try_get()).is_some()
        {
            sig
        } else {
            let initial = st.engine.ws_state();
            let sig = signal(initial);
            st.ws_state = Some(sig);
            st.ws_state_value = initial;
            sig
        }
    })
}

fn ensure_ws_banner_signal() -> Signal<bool> {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if let Some(sig) = st.ws_banner_visible
            && untracked(|| sig.try_get()).is_some()
        {
            sig
        } else {
            let sig = signal(st.engine.ws_banner_visible());
            st.ws_banner_visible = Some(sig);
            sig
        }
    })
}

fn ensure_reconnect_epoch_signal() -> Signal<u64> {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if let Some(sig) = st.reconnect_epoch
            && untracked(|| sig.try_get()).is_some()
        {
            sig
        } else {
            let sig = signal(st.engine.reconnect_epoch());
            st.reconnect_epoch = Some(sig);
            sig
        }
    })
}

/// Eagerly initializes WebSocket status signals in the root reactive scope so child `dynamic`
/// view switches can never dispose the cached signals.
pub fn init_ws_signals() {
    let _ = ensure_ws_state_signal();
    let _ = ensure_ws_banner_signal();
    let _ = ensure_reconnect_epoch_signal();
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
    let sig = STATE.with(|s| s.borrow().ws_banner_visible);
    if let Some(sig) = sig {
        let _ = sig.try_set(visible);
    }
}

fn set_reconnect_epoch(epoch: u64) {
    let sig = STATE.with(|s| s.borrow().reconnect_epoch);
    if let Some(sig) = sig {
        let _ = sig.try_set(epoch);
    }
}

pub fn ws_connection_state() -> WsConnectionState {
    ensure_ws_state_signal().get()
}

pub fn ws_banner_visible() -> bool {
    ensure_ws_banner_signal().get()
}

/// Monotonic counter incremented on every WebSocket reconnection recovery.
/// Reactive views (e.g. Chats, Diff) can read this inside effects to auto-recover
/// from transient load errors without manual Retry clicks.
pub fn reconnect_epoch() -> u64 {
    ensure_reconnect_epoch_signal().get()
}

fn execute_ws_actions(actions: Vec<WsAction>) {
    sync_ws_signals();
    drain_engine_emissions();

    for action in actions {
        match action {
            WsAction::ScheduleBannerGrace {
                timer_gen,
                delay_ms,
            } => {
                let _ = set_timeout_root(Duration::from_millis(delay_ms.max(1)), move || {
                    if engine().on_ws_banner_timer(timer_gen) {
                        sync_ws_signals();
                    }
                });
            }
            WsAction::ScheduleReconnect {
                timer_gen,
                delay_ms,
            } => {
                let _ = set_timeout_root(Duration::from_millis(delay_ms.max(1)), move || {
                    let next = engine().on_ws_reconnect_timer(timer_gen);
                    execute_ws_actions(next);
                });
            }
            WsAction::SchedulePingTimeout {
                probe_gen,
                delay_ms,
            } => {
                let _ = set_timeout_root(Duration::from_millis(delay_ms.max(1)), move || {
                    let next = engine().on_ws_ping_timeout(probe_gen);
                    execute_ws_actions(next);
                });
            }
            WsAction::CheckAuthSession => {
                let _ = spawn_root(async move {
                    let res = auth_session_typed().await;
                    let next = engine().on_auth_check_complete(&res).await;
                    execute_ws_actions(next);
                });
            }
            WsAction::SessionRevoked => {
                notify_unauthorized_callbacks();
            }
            WsAction::OutboxOnReconnect { .. } | WsAction::FlushOutbox => {
                bump_outbox_version();
                flush_chat_outbox();
            }
            WsAction::SetOutboxOffline(offline) => {
                bump_outbox_version();
                if !offline {
                    flush_chat_outbox();
                }
            }
            WsAction::Connect { .. }
            | WsAction::CloseSocket { .. }
            | WsAction::SendPing { .. }
            | WsAction::SendPresence
            | WsAction::Resync => {}
        }
    }
}

pub fn reconnect_now() {
    install_ws_bridge();
    let actions = engine().reconnect_now();
    execute_ws_actions(actions);
}

pub fn retry_ws_connect() {
    reconnect_now();
}

pub fn install_ws_bridge() {
    install_root_owner();
    let _ = ensure_ws_state_signal();
    let _ = ensure_ws_banner_signal();
    let _ = ensure_reconnect_epoch_signal();
    let _ = ensure_outbox_version_signal();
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
        let eng = engine();
        let ev_gen = payload.get("gen").and_then(Value::as_u64);
        if let Some(g) = ev_gen
            && g != eng.active_socket_gen()
        {
            return;
        }
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "pong" {
            let g = ev_gen.unwrap_or_else(|| eng.active_socket_gen());
            let actions = eng.on_ws_pong(g);
            execute_ws_actions(actions);
            return;
        }
        if kind != "event" {
            return;
        }
        let seq = payload.get("id").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        });
        if let Some(seq_val) = seq {
            eng.on_ws_event_seq(seq_val);
        }
        let topic_raw = payload
            .get("topic")
            .and_then(Value::as_str)
            .unwrap_or("state");
        let inner = payload.get("payload").cloned().unwrap_or(Value::Null);
        if topic_raw == "chat.delta" {
            if let Some(seq_val) = seq
                && eng.is_duplicate_chat_delta_seq(seq_val)
            {
                return;
            }
            if let Some(delta) = parse_chat_delta_payload(&inner, seq) {
                broadcast_chat_delta(delta);
                return;
            }
            // Fall through on unparseable `chat.delta` so `"chat"` triggers a safe reload.
        }
        let host_id = inner
            .get("host_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("local")
            .to_owned();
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
                        topic: static_topic(topic_raw),
                        card_id,
                    },
                }
            }
        };
        broadcast_event(event);
    });

    on_host_event("canban:ws:state", |payload| {
        let eng = engine();
        let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
        let sock_gen = payload
            .get("gen")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| eng.active_socket_gen());
        let close_code = payload
            .get("code")
            .and_then(Value::as_u64)
            .and_then(|c| u16::try_from(c).ok());
        match state {
            "open" => {
                let actions = eng.on_ws_open(sock_gen);
                execute_ws_actions(actions);
            }
            "closed" => {
                let _ = spawn_root(async move {
                    let actions = eng.on_ws_closed(sock_gen, close_code).await;
                    execute_ws_actions(actions);
                });
            }
            "error" => {
                let actions = eng.on_ws_error(sock_gen);
                execute_ws_actions(actions);
            }
            _ => {}
        }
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
            // Already online: run single foreground liveness check without double connect/ping.
            on_foreground();
        } else {
            let actions = engine().on_network_change(online);
            execute_ws_actions(actions);
        }
    });
}

pub fn connect_events() {
    install_ws_bridge();
    init_chat_outbox();
    init_chat_cache();
    let actions = engine().connect_ws();
    execute_ws_actions(actions);
}

pub fn disconnect_events() {
    let actions = engine().disconnect_ws();
    execute_ws_actions(actions);
}

pub fn send_presence(foreground: bool) {
    FOREGROUND.with(|f| f.set(foreground));
    let eng = engine();
    if eng.ws_is_connected() {
        let sock_gen = eng.active_socket_gen();
        let _ = BrowserWebHost.ws_send(
            sock_gen,
            json!({
                "type": "presence",
                "foreground": foreground,
            }),
        );
    }
}

pub fn on_foreground() {
    FOREGROUND.with(|f| f.set(true));
    let actions = engine().on_foreground();
    execute_ws_actions(actions);
    if STATE.with(|s| s.borrow().push_installed) {
        request_push_status();
    }
}

fn ensure_outbox_version_signal() -> Signal<u64> {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if let Some(sig) = st.outbox_version {
            sig
        } else {
            let sig = signal(0u64);
            st.outbox_version = Some(sig);
            sig
        }
    })
}

fn bump_outbox_version() {
    let sig = ensure_outbox_version_signal();
    let next = sig.get_untracked().wrapping_add(1);
    let _ = sig.try_set(next);
}

pub fn init_chat_outbox() {
    let _ = ensure_outbox_version_signal();
    if engine().is_storage_loaded() {
        return;
    }
    let _ = spawn_root(async move {
        engine().ensure_storage_loaded().await;
        bump_outbox_version();
        flush_chat_outbox();
    });
}

pub fn enqueue_chat_send(thread_id: String, content: String, steer: bool) -> String {
    init_chat_outbox();
    let (key, loaded) = engine().enqueue_chat_send_sync(thread_id, content, steer);
    bump_outbox_version();
    if loaded {
        let _ = spawn_root(async move {
            engine().persist_outbox_now().await;
        });
    }
    flush_chat_outbox();
    key
}

pub fn pending_chat_outbox_for_thread(thread_id: &str) -> Vec<(QueuedChatSend, bool)> {
    let _ = ensure_outbox_version_signal().get();
    engine().pending_outbox_for_thread(thread_id)
}

fn schedule_outbox_retry() {
    let next_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let wakeup_ms = st.engine.next_outbox_wakeup_ms()?;
        let delay_ms = wakeup_ms.saturating_sub(now_ms()).max(50);
        st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
        Some((st.outbox_retry_timer_gen, delay_ms))
    });
    if let Some((timer_gen, delay_ms)) = next_timer {
        let _ = set_timeout_root(Duration::from_millis(delay_ms), move || {
            let still_current = STATE.with(|s| s.borrow().outbox_retry_timer_gen == timer_gen);
            if still_current {
                flush_chat_outbox();
            }
        });
    }
}

pub fn flush_chat_outbox() {
    let already = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.outbox_flushing || !st.engine.is_authenticated() {
            true
        } else {
            st.outbox_flushing = true;
            false
        }
    });
    if already {
        return;
    }
    let _ = spawn_root(async move {
        let _guard = OutboxFlushGuard;
        let (acked, transient, permanent) = engine().flush_outbox_once().await;
        drop(_guard);
        drain_engine_emissions();
        if acked > 0 || transient > 0 || permanent > 0 {
            bump_outbox_version();
        }
        if !engine().is_authenticated() {
            notify_unauthorized_callbacks();
        } else {
            schedule_outbox_retry();
        }
    });
}

pub fn init_chat_cache() {
    if engine().is_storage_loaded() {
        return;
    }
    let _ = spawn_root(async move {
        engine().ensure_storage_loaded().await;
    });
}

pub fn cached_chat_messages(thread_id: &str) -> Vec<ChatMessage> {
    init_chat_cache();
    engine().cached_chat_messages(thread_id)
}

pub fn plan_chat_thread_sync(
    thread_id: &str,
    server_last_seq: u64,
    open_actions_changed: bool,
    force_full: bool,
) -> ChatSyncPlan {
    init_chat_cache();
    engine().plan_chat_thread_sync(thread_id, server_last_seq, open_actions_changed, force_full)
}

pub fn store_chat_full_page(thread_id: &str, messages: Vec<ChatMessage>) {
    if engine().store_chat_full_page_sync(thread_id, messages) {
        let _ = spawn_root(async move {
            engine().persist_chat_cache_now().await;
        });
    }
}

pub fn merge_chat_incremental_page(
    thread_id: &str,
    after_sequence: u64,
    fetched: Vec<ChatMessage>,
) -> (ChatCacheMergeOutcome, Vec<ChatMessage>) {
    let (outcome, merged, should_persist) =
        engine().merge_chat_incremental_page_sync(thread_id, after_sequence, fetched);
    if should_persist {
        let _ = spawn_root(async move {
            engine().persist_chat_cache_now().await;
        });
    }
    (outcome, merged)
}

pub fn prepend_chat_earlier_page(thread_id: &str, fetched: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let (merged, should_persist) = engine().prepend_chat_earlier_page_sync(thread_id, fetched);
    if should_persist {
        let _ = spawn_root(async move {
            engine().persist_chat_cache_now().await;
        });
    }
    merged
}

pub fn apply_cached_chat_delta(thread_id: &str, patch: &ChatDeltaPatch) {
    let (_, should_persist) = engine().apply_cached_chat_delta_sync(thread_id, patch);
    if should_persist {
        let _ = spawn_root(async move {
            engine().persist_chat_cache_now().await;
        });
    }
}

pub fn prune_chat_cache_threads(valid_ids: &BTreeSet<String>) {
    if engine().prune_chat_cache_threads_sync(valid_ids) {
        let _ = spawn_root(async move {
            engine().persist_chat_cache_now().await;
        });
    }
}

// ============================================================================
// Web Push Bridge & ServiceWorker Deep-Link Navigation
// ============================================================================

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

fn run_in_push_owner(f: impl FnOnce()) {
    let owner = STATE.with(|s| s.borrow().push_owner);
    if let Some(owner) = owner {
        owner.run(f);
    } else {
        f();
    }
}

pub fn install_push_bridge() {
    let already = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.push_owner.is_none() {
            st.push_owner = Some(Owner::current());
        }
        if st.push_status.is_none() {
            st.push_status = Some(signal(WebPushStatus::default()));
        }
        if st.push_busy.is_none() {
            st.push_busy = Some(signal(false));
        }
        if st.push_error.is_none() {
            st.push_error = Some(signal(String::new()));
        }
        if st.push_test_status.is_none() {
            st.push_test_status = Some(signal(String::new()));
        }
        if st.push_installed {
            true
        } else {
            st.push_installed = true;
            false
        }
    });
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
        run_in_push_owner(|| {
            spawn(async move {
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
            run_in_push_owner(|| {
                spawn(async move {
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
        if st.engine.is_authenticated() && st.vapid_public_key.is_none() && !st.vapid_prefetching {
            st.vapid_prefetching = true;
            true
        } else {
            false
        }
    });
    if should_prefetch {
        run_in_push_owner(|| {
            spawn(async move {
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
    run_in_push_owner(|| {
        set_timeout(Duration::from_secs(15), move || {
            let still_active = STATE.with(|s| {
                let st = s.borrow();
                st.push_test_seq == seq && st.push_busy.is_some_and(|sig| sig.get_untracked())
            });
            if still_active {
                set_push_busy_val(false);
                set_push_error_val("Test notification timed out");
            }
        });
        spawn(async move {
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
                            None => {
                                set_push_error_val(format!("Delivery failed ({})", result.failed))
                            }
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
    });
}

pub async fn agent_runs_list(
    thread_id: &str,
    message_id: Option<&str>,
    swarm_id: Option<&str>,
    include_nested: bool,
) -> Result<crate::backend::AgentRunsListResponse> {
    let val = call_routed(
        "agent.runs.list",
        crate::backend::agent_runs_list_params(thread_id, message_id, swarm_id, include_nested),
        None,
    )
    .await?;
    Ok(serde_json::from_value(val)?)
}

pub async fn agent_run_transcript(
    thread_id: &str,
    run_id: &str,
    before_sequence: Option<u64>,
    after_sequence: Option<u64>,
    limit: Option<usize>,
) -> Result<crate::backend::AgentRunTranscriptResponse> {
    let val = call_routed(
        "agent.run.transcript",
        crate::backend::agent_run_transcript_params(
            thread_id,
            run_id,
            before_sequence,
            after_sequence,
            limit,
        ),
        None,
    )
    .await?;
    Ok(serde_json::from_value(val)?)
}

pub async fn swarm_get(
    thread_id: &str,
    swarm_id: &str,
) -> Result<crate::backend::SwarmGetResponse> {
    let val = call_routed(
        "swarm.get",
        crate::backend::swarm_get_params(thread_id, swarm_id),
        None,
    )
    .await?;
    Ok(serde_json::from_value(val)?)
}

pub async fn swarm_board_list(
    thread_id: &str,
    swarm_id: &str,
    before_seq: Option<u64>,
    after_seq: Option<u64>,
    limit: Option<usize>,
) -> Result<crate::backend::SwarmBoardListResponse> {
    let val = call_routed(
        "swarm.board.list",
        crate::backend::swarm_board_list_params(thread_id, swarm_id, before_seq, after_seq, limit),
        None,
    )
    .await?;
    Ok(serde_json::from_value(val)?)
}

pub async fn agent_run_control(
    thread_id: &str,
    run_id: &str,
    action: &canban_types::AgentRunControlAction,
    client_request_key: Option<&str>,
) -> Result<crate::backend::AgentRunControlResponse> {
    let val = call_routed(
        "agent.run.control",
        crate::backend::agent_run_control_params(thread_id, run_id, action, client_request_key),
        None,
    )
    .await?;
    Ok(serde_json::from_value(val)?)
}
