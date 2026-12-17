//! Browser WASM backend (`#[cfg(target_arch = "wasm32")]`) talking to the Canban Web Gateway:
//! - `GET /api/auth/session`, `POST /api/auth/pair`, `POST /api/auth/logout`
//! - `POST /api/rpc` via `nsh_core::prelude::fetch`
//! - `GET /api/events` WebSocket via `nsh_core` host bridge (`canban:ws:*`) with exponential
//!   backoff reconnect and foreground presence updates.

#![cfg(target_arch = "wasm32")]

use crate::backend::BackendEvent;
use anyhow::{Context, Result, anyhow};
use canban_types::{
    AppEvent, ChatCacheMergeOutcome, ChatDeltaPatch, ChatHistoryCache, ChatMessage,
    ChatOutboxQueue, ChatSyncPlan, Config, HostConnectionState, HostSummary, QueuedChatSend,
    ReconnectCoalescer, RuntimeState, Snapshot,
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
const INITIAL_RECONNECT_MS: u64 = 500;
const MAX_RECONNECT_MS: u64 = 15_000;
const CHAT_OUTBOX_STORAGE_KEY: &str = "canban_chat_outbox_v1";
const CHAT_CACHE_STORAGE_KEY: &str = "canban_chat_cache_v1";

#[derive(Clone, Debug)]
pub struct WebChatDeltaEvent {
    pub seq: Option<u64>,
    pub thread_id: String,
    pub patch: ChatDeltaPatch,
}

#[derive(Serialize, Deserialize)]
struct PersistedChatOutbox {
    #[serde(default)]
    session_id: Option<String>,
    queue: ChatOutboxQueue,
}

pub fn now_ms() -> u64 {
    nsh_core::time::unix_ms().max(0.0) as u64
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WsConnectionState {
    #[default]
    Disconnected,
    Reconnecting,
    Connected,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSessionStatus {
    #[serde(default)]
    pub authenticated: bool,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub device_label: Option<String>,
    #[serde(default)]
    pub host_name: Option<String>,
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

struct WebState {
    origin: Option<String>,
    authenticated: bool,
    session_id: Option<String>,
    host_name: Option<String>,
    cached_config: Config,
    cached_hosts: Vec<HostSummary>,
    last_state_hash: Option<String>,
    cached_snapshot: Option<Snapshot>,
    subscribers: Vec<UnboundedSender<BackendEvent>>,
    next_chat_delta_sub_id: u64,
    chat_delta_subscribers: Vec<(u64, UnboundedSender<WebChatDeltaEvent>)>,
    ws_installed: bool,
    ws_connected: bool,
    ws_had_open: bool,
    ws_had_disconnect: bool,
    ws_wanted: bool,
    ws_attempt_failed: bool,
    ws_state: Option<Signal<WsConnectionState>>,
    ws_state_value: WsConnectionState,
    ws_banner_visible: Option<Signal<bool>>,
    ws_banner_visible_value: bool,
    ws_banner_timer_gen: u64,
    coalescer: ReconnectCoalescer,
    last_ws_seq: Option<u64>,
    last_delta_seq: Option<u64>,
    seq_at_disconnect: Option<u64>,
    reconnect_ms: u64,
    reconnect_scheduled: bool,
    reconnect_timer_gen: u64,
    next_retry_at: Option<u64>,
    outbox: ChatOutboxQueue,
    outbox_loaded: bool,
    outbox_loading: bool,
    outbox_version: Option<Signal<u64>>,
    outbox_retry_timer_gen: u64,
    outbox_key_seq: u64,
    chat_cache: ChatHistoryCache,
    chat_cache_loaded: bool,
    chat_cache_loading: bool,
    auth_checking: bool,
    auth_listener: Option<Box<dyn Fn()>>,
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
            authenticated: false,
            session_id: None,
            host_name: None,
            cached_config: Config::default(),
            cached_hosts: Vec::new(),
            last_state_hash: None,
            cached_snapshot: None,
            subscribers: Vec::new(),
            next_chat_delta_sub_id: 0,
            chat_delta_subscribers: Vec::new(),
            ws_installed: false,
            ws_connected: false,
            ws_had_open: false,
            ws_had_disconnect: false,
            ws_wanted: false,
            ws_attempt_failed: false,
            ws_state: None,
            ws_state_value: WsConnectionState::Disconnected,
            ws_banner_visible: None,
            ws_banner_visible_value: false,
            ws_banner_timer_gen: 0,
            coalescer: ReconnectCoalescer::default(),
            last_ws_seq: None,
            last_delta_seq: None,
            seq_at_disconnect: None,
            reconnect_ms: INITIAL_RECONNECT_MS,
            reconnect_scheduled: false,
            reconnect_timer_gen: 0,
            next_retry_at: None,
            outbox: ChatOutboxQueue::new(),
            outbox_loaded: false,
            outbox_loading: false,
            outbox_version: None,
            outbox_retry_timer_gen: 0,
            outbox_key_seq: 0,
            chat_cache: ChatHistoryCache::new(None),
            chat_cache_loaded: false,
            chat_cache_loading: false,
            auth_checking: false,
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
}

pub fn set_on_unauthorized(cb: impl Fn() + 'static) {
    STATE.with(|s| {
        s.borrow_mut().auth_listener = Some(Box::new(cb));
    });
}

fn clear_cached_state(st: &mut WebState) {
    st.last_state_hash = None;
    st.cached_snapshot = None;
    st.cached_config = Config::default();
    st.cached_hosts.clear();
    st.last_ws_seq = None;
    st.last_delta_seq = None;
    st.seq_at_disconnect = None;
    st.vapid_public_key = None;
    st.vapid_prefetching = false;
}

fn clear_outbox_state(st: &mut WebState) {
    st.outbox = ChatOutboxQueue::new();
    st.outbox_loaded = false;
    st.outbox_loading = false;
    st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
    persist_outbox(None, &st.outbox);
}

fn clear_chat_cache_state(st: &mut WebState) {
    st.chat_cache = ChatHistoryCache::new(st.session_id.clone());
    st.chat_cache_loaded = false;
    st.chat_cache_loading = false;
    host_post(
        "canban:storage:set",
        json!({ "key": CHAT_CACHE_STORAGE_KEY, "value": Value::Null }),
    );
}

fn notify_unauthorized() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.authenticated = false;
        st.session_id = None;
        st.ws_wanted = false;
        clear_cached_state(&mut st);
        clear_outbox_state(&mut st);
        clear_chat_cache_state(&mut st);
    });
    bump_outbox_version();
    disconnect_events();
    STATE.with(|s| {
        if let Some(cb) = s.borrow().auth_listener.as_ref() {
            cb();
        }
    });
}

pub fn set_authenticated(status: &WebSessionStatus) {
    let mut cleared_outbox = false;
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let next_session = if status.authenticated {
            status.session_id.clone()
        } else {
            None
        };
        let session_switched = st.session_id.is_some() && st.session_id != next_session;
        let auth_changed = !status.authenticated
            || st.authenticated != status.authenticated
            || st.session_id != status.session_id;
        st.authenticated = status.authenticated;
        st.session_id = next_session;
        if auth_changed {
            clear_cached_state(&mut st);
        }
        if !status.authenticated || session_switched {
            clear_outbox_state(&mut st);
            clear_chat_cache_state(&mut st);
            cleared_outbox = true;
        } else if st.chat_cache.session_id != st.session_id {
            st.chat_cache.session_id = st.session_id.clone();
        }
        if let Some(name) = status.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.host_name = Some(name);
        }
    });
    if cleared_outbox {
        bump_outbox_version();
    }
    if status.authenticated {
        init_chat_cache();
    }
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
        st.cached_snapshot = None;
    });
}

pub fn is_connected() -> bool {
    STATE.with(|s| s.borrow().authenticated)
}

fn local_ws_connection_state(st: &WebState) -> (HostConnectionState, Option<u64>) {
    if st.ws_connected {
        (
            HostConnectionState::Connected {
                rtt_ms: 0,
                api_version: 0,
                version: String::new(),
                platform: "web".into(),
            },
            None,
        )
    } else if let Some(retry_at) = st.next_retry_at {
        (
            HostConnectionState::Offline {
                error: "Disconnected from gateway".into(),
                cached_at: None,
            },
            Some(retry_at),
        )
    } else if st.ws_wanted && st.authenticated {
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
    STATE.with(|s| {
        let st = s.borrow();
        let (ws_conn, ws_retry_at) = local_ws_connection_state(&st);
        if !st.cached_hosts.is_empty() {
            let mut hosts = st.cached_hosts.clone();
            if !st.ws_connected {
                for host in &mut hosts {
                    if host.is_local {
                        host.connection = ws_conn.clone();
                        host.next_retry_at = ws_retry_at;
                    }
                }
            }
            return hosts;
        }
        if !st.authenticated {
            return Vec::new();
        }
        vec![HostSummary {
            id: "local".into(),
            name: st.host_name.clone().unwrap_or_else(|| "Canban".into()),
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
            last_synced_at: None,
            pending_mutations: 0,
            sync_conflicts: 0,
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

async fn fetch_json(method: &str, path: &str, body: Option<Value>) -> Result<(u16, Value)> {
    let origin = resolve_origin().await;
    let url = format!("{origin}{path}");
    let mut req = HttpRequest::new(method, url);
    req.cache = HttpCache::NoStore;
    req.headers
        .push(("Accept".into(), "application/json".into()));
    if let Some(payload) = body {
        let bytes = serde_json::to_vec(&payload).context("encode request body")?;
        req.headers
            .push(("Content-Type".into(), "application/json".into()));
        req.body = HttpBody::Bytes(bytes);
    }
    let resp = fetch(req)
        .await
        .map_err(|err| anyhow!("Network request failed: {err}"))?;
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

pub async fn auth_session() -> Result<WebSessionStatus> {
    let (status, val) = fetch_json("GET", "/api/auth/session", None).await?;
    if !(200..300).contains(&status) {
        if status == 401 {
            let unauth = WebSessionStatus::default();
            set_authenticated(&unauth);
            return Ok(unauth);
        }
        anyhow::bail!("{}", extract_error_message(&val, status));
    }
    let session: WebSessionStatus =
        serde_json::from_value(val).context("decode /api/auth/session")?;
    set_authenticated(&session);
    Ok(session)
}

pub async fn auth_pair(code: &str, device_label: &str) -> Result<WebSessionStatus> {
    let (status, val) = fetch_json(
        "POST",
        "/api/auth/pair",
        Some(json!({
            "code": code.trim(),
            "device_label": device_label,
        })),
    )
    .await?;
    if !(200..300).contains(&status) {
        let msg = extract_error_message(&val, status);
        if (400..500).contains(&status) && !matches!(status, 401 | 408 | 429) {
            anyhow::bail!("HTTP {status}: {msg}");
        }
        anyhow::bail!("{msg}");
    }
    let session: WebSessionStatus = serde_json::from_value(val).context("decode /api/auth/pair")?;
    set_authenticated(&session);
    Ok(session)
}

pub async fn auth_logout() -> Result<()> {
    let _ = fetch_json("POST", "/api/auth/logout", Some(json!({}))).await;
    notify_unauthorized();
    Ok(())
}

pub async fn call_routed(
    method: &str,
    params: Value,
    _active_project_id: Option<&str>,
) -> Result<Value> {
    let params = crate::with_ui_projection(method, params);
    let (status, val) = fetch_json(
        "POST",
        "/api/rpc",
        Some(json!({
            "method": method,
            "params": params,
        })),
    )
    .await?;
    if status == 401 {
        notify_unauthorized();
        anyhow::bail!("Session expired");
    }
    if !(200..300).contains(&status) {
        let msg = extract_error_message(&val, status);
        if (400..500).contains(&status) && !matches!(status, 401 | 408 | 429) {
            anyhow::bail!("HTTP {status}: {msg}");
        }
        anyhow::bail!("{msg}");
    }
    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        anyhow::bail!(
            "{}",
            err.get("message")
                .and_then(Value::as_str)
                .or_else(|| err.as_str())
                .unwrap_or("RPC failed")
        );
    }
    Ok(val.get("result").cloned().unwrap_or(Value::Null))
}

pub async fn call_local(method: &str, params: Value) -> Result<Value> {
    call_routed(method, params, None).await
}

pub async fn call_all_hosts(method: &str, params: Value) -> Vec<(String, Result<Value>)> {
    vec![("local".to_owned(), call_routed(method, params, None).await)]
}

pub async fn merged_snapshot_if_changed() -> Result<Option<Snapshot>> {
    let last_hash = STATE.with(|s| s.borrow().last_state_hash.clone());
    let mut params = json!({ "view": "mobile" });
    if let Some(hash) = last_hash {
        params["if_none_match"] = json!(hash);
    }
    let val = call_routed("app.state", params, None).await?;
    if val.get("unchanged").and_then(Value::as_bool) == Some(true) {
        if let Some(hash) = val.get("state_hash").and_then(Value::as_str) {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.last_state_hash = Some(hash.to_owned());
                st.coalescer.mark_resynced(now_ms());
            });
        } else {
            STATE.with(|s| {
                s.borrow_mut().coalescer.mark_resynced(now_ms());
            });
        }
        return Ok(None);
    }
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
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if let Some(cfg) = config {
            st.cached_config = cfg;
        }
        // Do NOT commit `last_state_hash` here: `presenter` commits it only after
        // verifying `snapshot_epoch` so stale-epoch discards never poison `if_none_match`.
        st.cached_snapshot = Some(snapshot.clone());
        st.coalescer.mark_resynced(now_ms());
        if !snapshot.host_summaries.is_empty() {
            let mut hosts: Vec<HostSummary> = snapshot.host_summaries.values().cloned().collect();
            hosts.sort_by(|a, b| {
                b.is_local
                    .cmp(&a.is_local)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            st.cached_hosts = hosts;
        }
        if !snapshot.chat_threads.is_empty() {
            let valid_ids: BTreeSet<String> =
                snapshot.chat_threads.iter().map(|t| t.id.clone()).collect();
            let before_len = st.chat_cache.threads.len();
            st.chat_cache.retain_threads(&valid_ids);
            if st.authenticated && st.chat_cache_loaded && st.chat_cache.threads.len() != before_len
            {
                persist_chat_cache(&mut st.chat_cache);
            }
        }
    });
    Ok(Some(snapshot))
}

pub async fn merged_snapshot() -> Result<Snapshot> {
    if let Some(snapshot) = merged_snapshot_if_changed().await? {
        commit_snapshot_hash(snapshot.state_hash.clone());
        return Ok(snapshot);
    }
    if let Some(cached) = STATE.with(|s| s.borrow().cached_snapshot.clone()) {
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
            let initial = if st.ws_connected {
                WsConnectionState::Connected
            } else if st.ws_wanted && st.authenticated {
                WsConnectionState::Reconnecting
            } else {
                st.ws_state_value
            };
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
            let sig = signal(st.ws_banner_visible_value);
            st.ws_banner_visible = Some(sig);
            sig
        }
    })
}

/// Eagerly initializes WebSocket status signals in the root reactive scope so child `dynamic`
/// view switches can never dispose the cached signals.
pub fn init_ws_signals() {
    let _ = ensure_ws_state_signal();
    let _ = ensure_ws_banner_signal();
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

fn parse_chat_delta_event(inner: &Value, seq: Option<u64>) -> Option<WebChatDeltaEvent> {
    let thread_id = inner
        .get("thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let patch = inner
        .get("patch")
        .and_then(|v| serde_json::from_value::<ChatDeltaPatch>(v.clone()).ok())
        .or_else(|| {
            inner
                .get("message")
                .and_then(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
                .map(|message| ChatDeltaPatch::FullMessage { message })
        })?;
    Some(WebChatDeltaEvent {
        seq,
        thread_id,
        patch,
    })
}

pub fn reconnect_now() {
    install_ws_bridge();
    let (should_connect, already_connected) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated {
            return (false, false);
        }
        st.ws_wanted = true;
        st.ws_attempt_failed = false;
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        if st.ws_connected {
            (false, true)
        } else {
            (true, false)
        }
    });
    if should_connect {
        set_ws_state(WsConnectionState::Reconnecting);
        broadcast_event(BackendEvent::local(AppEvent::Changed {
            topic: "host",
            card_id: None,
        }));
        host_post("canban:ws:connect", json!({ "path": "/api/events" }));
    } else if already_connected {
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
        if !st.ws_wanted || !st.authenticated || st.reconnect_scheduled {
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
        broadcast_event(BackendEvent::local(AppEvent::Changed {
            topic: "host",
            card_id: None,
        }));
        set_timeout(Duration::from_millis(ms), move || {
            let should_connect = STATE.with(|s| {
                let mut st = s.borrow_mut();
                if st.reconnect_timer_gen != timer_gen {
                    return false;
                }
                st.reconnect_scheduled = false;
                st.next_retry_at = None;
                if st.ws_wanted && st.authenticated && !st.ws_connected {
                    st.ws_attempt_failed = false;
                    true
                } else {
                    false
                }
            });
            if should_connect {
                set_ws_state(WsConnectionState::Reconnecting);
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                }));
                host_post("canban:ws:connect", json!({ "path": "/api/events" }));
            }
        });
    }
}

pub fn install_ws_bridge() {
    let _ = ensure_ws_state_signal();
    let _ = ensure_ws_banner_signal();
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
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "event" {
            return;
        }
        let seq = payload.get("id").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        });
        if let Some(seq_val) = seq {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.last_ws_seq = Some(st.last_ws_seq.map_or(seq_val, |prev| prev.max(seq_val)));
            });
        }
        let topic_raw = payload
            .get("topic")
            .and_then(Value::as_str)
            .unwrap_or("state");
        let inner = payload.get("payload").cloned().unwrap_or(Value::Null);
        if topic_raw == "chat.delta" {
            if let Some(seq_val) = seq {
                let duplicate = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.last_delta_seq.is_some_and(|prev| seq_val <= prev) {
                        true
                    } else {
                        st.last_delta_seq = Some(seq_val);
                        false
                    }
                });
                if duplicate {
                    return;
                }
            }
            if let Some(delta) = parse_chat_delta_event(&inner, seq) {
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
        let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
        let now = now_ms();
        match state {
            "open" => {
                let needs_resync = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.ws_connected = true;
                    st.ws_attempt_failed = false;
                    st.reconnect_ms = INITIAL_RECONNECT_MS;
                    st.reconnect_scheduled = false;
                    st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
                    st.next_retry_at = None;
                    st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
                    st.coalescer.on_connected(now);
                    let is_reconnect = st.ws_had_open || st.ws_had_disconnect;
                    let seq_advanced = match (st.seq_at_disconnect, st.last_ws_seq) {
                        (Some(before), Some(cur)) => cur > before,
                        _ => false,
                    };
                    st.ws_had_open = true;
                    st.ws_had_disconnect = false;
                    st.seq_at_disconnect = None;
                    is_reconnect && st.coalescer.should_resync_on_reconnect(now, seq_advanced)
                });
                set_ws_state(WsConnectionState::Connected);
                set_ws_banner_visible(false);
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                }));
                send_presence(FOREGROUND.with(Cell::get));
                outbox_on_reconnect(now);
                if needs_resync {
                    broadcast_event(BackendEvent::local(AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    }));
                }
            }
            "closed" | "error" => {
                let (should_check_auth, next_state, show_banner_now, banner_grace_timer) = STATE
                    .with(|s| {
                        let mut st = s.borrow_mut();
                        st.ws_connected = false;
                        st.ws_had_disconnect = true;
                        if !st.ws_attempt_failed {
                            st.ws_attempt_failed = true;
                            if st.seq_at_disconnect.is_none() {
                                st.seq_at_disconnect = st.last_ws_seq;
                            }
                            st.coalescer.on_disconnect(now);
                        }
                        let next = if st.authenticated && st.ws_wanted {
                            WsConnectionState::Reconnecting
                        } else {
                            WsConnectionState::Disconnected
                        };
                        let show_now = st.authenticated
                            && st.ws_wanted
                            && st.coalescer.should_show_banner(now);
                        let grace_timer = if !show_now && st.authenticated && st.ws_wanted {
                            let delay = st
                                .coalescer
                                .disconnected_since_ms()
                                .map(|since| {
                                    since
                                        .saturating_add(st.coalescer.banner_grace_ms)
                                        .saturating_sub(now)
                                })
                                .unwrap_or(st.coalescer.banner_grace_ms)
                                .max(1);
                            st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
                            Some((st.ws_banner_timer_gen, delay))
                        } else {
                            None
                        };
                        let check = if st.authenticated && st.ws_wanted && !st.auth_checking {
                            st.auth_checking = true;
                            true
                        } else {
                            false
                        };
                        (check, next, show_now, grace_timer)
                    });
                set_ws_state(next_state);
                set_ws_banner_visible(show_banner_now);
                broadcast_event(BackendEvent::local(AppEvent::Changed {
                    topic: "host",
                    card_id: None,
                }));
                if let Some((timer_gen, delay_ms)) = banner_grace_timer {
                    set_timeout(Duration::from_millis(delay_ms), move || {
                        let should_show = STATE.with(|s| {
                            let st = s.borrow();
                            st.ws_banner_timer_gen == timer_gen
                                && st.authenticated
                                && st.ws_wanted
                                && !st.ws_connected
                                && st.coalescer.should_show_banner(now_ms())
                        });
                        if should_show {
                            set_ws_banner_visible(true);
                        }
                    });
                }
                if should_check_auth {
                    spawn(async move {
                        let res = auth_session().await;
                        STATE.with(|s| {
                            s.borrow_mut().auth_checking = false;
                        });
                        match res {
                            Ok(session) if !session.authenticated => {
                                notify_unauthorized();
                            }
                            _ => {
                                schedule_reconnect();
                            }
                        }
                    });
                } else {
                    schedule_reconnect();
                }
            }
            _ => {}
        }
    });
}

pub fn connect_events() {
    install_ws_bridge();
    init_chat_outbox();
    init_chat_cache();
    let already_connected = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_wanted = true;
        st.ws_attempt_failed = false;
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        st.ws_connected
    });
    if !already_connected {
        set_ws_state(WsConnectionState::Reconnecting);
    }
    host_post("canban:ws:connect", json!({ "path": "/api/events" }));
}

pub fn disconnect_events() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_wanted = false;
        st.ws_connected = false;
        st.ws_had_disconnect = false;
        st.ws_attempt_failed = false;
        st.reconnect_scheduled = false;
        st.reconnect_timer_gen = st.reconnect_timer_gen.wrapping_add(1);
        st.next_retry_at = None;
        st.ws_banner_timer_gen = st.ws_banner_timer_gen.wrapping_add(1);
        st.coalescer = ReconnectCoalescer::default();
        st.seq_at_disconnect = None;
    });
    set_ws_state(WsConnectionState::Disconnected);
    set_ws_banner_visible(false);
    host_post("canban:ws:close", json!({}));
}

pub fn send_presence(foreground: bool) {
    FOREGROUND.with(|f| f.set(foreground));
    let connected = STATE.with(|s| s.borrow().ws_connected);
    if connected {
        host_post(
            "canban:ws:send",
            json!({
                "type": "presence",
                "foreground": foreground,
            }),
        );
    }
}

pub fn on_foreground() {
    send_presence(true);
    let should_reconnect = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.authenticated && st.ws_wanted && !st.ws_connected {
            st.ws_attempt_failed = false;
            true
        } else {
            false
        }
    });
    if should_reconnect {
        set_ws_state(WsConnectionState::Reconnecting);
        host_post("canban:ws:connect", json!({ "path": "/api/events" }));
    } else {
        flush_chat_outbox();
    }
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

fn persist_outbox(session_id: Option<&str>, queue: &ChatOutboxQueue) {
    if queue.is_empty() {
        host_post(
            "canban:storage:set",
            json!({ "key": CHAT_OUTBOX_STORAGE_KEY, "value": Value::Null }),
        );
    } else {
        let wrapped = PersistedChatOutbox {
            session_id: session_id.map(str::to_owned),
            queue: queue.clone(),
        };
        if let Ok(raw) = serde_json::to_string(&wrapped) {
            host_post(
                "canban:storage:set",
                json!({ "key": CHAT_OUTBOX_STORAGE_KEY, "value": raw }),
            );
        }
    }
}

fn is_permanent_chat_send_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("network request failed")
        || lower.contains("session expired")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("http 5")
        || lower.contains("http 429")
        || lower.contains("http 408")
        || lower.contains("unavailable")
    {
        return false;
    }
    lower.contains("http 4")
        || lower.contains("not permitted")
        || lower.contains("forbidden")
        || lower.contains("not found")
        || lower.contains("disabled")
        || lower.contains("invalid")
        || lower.contains("required")
        || lower.contains("empty")
        || lower.contains("unsupported")
}

pub fn init_chat_outbox() {
    let _ = ensure_outbox_version_signal();
    let expected_session = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || st.outbox_loaded || st.outbox_loading {
            return None;
        }
        st.outbox_loading = true;
        Some(st.session_id.clone())
    });
    let Some(expected_session) = expected_session else {
        return;
    };
    spawn(async move {
        let restored = host_call(
            "canban:storage:get",
            json!({ "key": CHAT_OUTBOX_STORAGE_KEY }),
        )
        .await
        .ok()
        .and_then(|val| val.get("value").and_then(Value::as_str).map(str::to_owned))
        .and_then(|raw| {
            serde_json::from_str::<PersistedChatOutbox>(&raw)
                .ok()
                .map(|p| (p.session_id, p.queue))
                .or_else(|| ChatOutboxQueue::from_json(&raw).ok().map(|q| (None, q)))
        });

        let changed = STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.outbox_loading = false;
            if !st.authenticated || st.session_id != expected_session {
                return false;
            }
            st.outbox_loaded = true;
            let mut updated = false;
            if let Some((stored_session, mut loaded)) = restored {
                let session_matches = match (&stored_session, &st.session_id) {
                    (Some(a), Some(b)) => a == b,
                    (None, _) => true,
                    (Some(_), None) => false,
                };
                if session_matches && !loaded.is_empty() {
                    let existing: Vec<QueuedChatSend> = st.outbox.items().to_vec();
                    for item in existing {
                        loaded.enqueue(item);
                    }
                    st.outbox = loaded;
                    updated = true;
                } else if !session_matches {
                    // Drop persisted outbox from a previous/different paired session.
                    persist_outbox(st.session_id.as_deref(), &st.outbox);
                    return false;
                }
            }
            if !st.outbox.is_empty() {
                persist_outbox(st.session_id.as_deref(), &st.outbox);
            }
            updated
        });
        if changed {
            bump_outbox_version();
        }
        flush_chat_outbox();
    });
}

pub fn enqueue_chat_send(thread_id: String, content: String, steer: bool) -> String {
    init_chat_outbox();
    let now = now_ms();
    let key = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.outbox_key_seq = st.outbox_key_seq.wrapping_add(1);
        let key = format!("web-chat:{now}:{}", st.outbox_key_seq);
        st.outbox.enqueue(QueuedChatSend {
            client_request_key: key.clone(),
            thread_id,
            content,
            steer,
            queued_at_ms: now,
            attempts: 0,
            next_retry_at_ms: now,
            last_error: None,
        });
        if st.outbox_loaded {
            persist_outbox(st.session_id.as_deref(), &st.outbox);
        }
        key
    });
    bump_outbox_version();
    flush_chat_outbox();
    key
}

pub fn pending_chat_outbox_for_thread(thread_id: &str) -> Vec<(QueuedChatSend, bool)> {
    let _ = ensure_outbox_version_signal().get();
    STATE.with(|s| {
        let st = s.borrow();
        st.outbox
            .pending_for_thread(thread_id)
            .into_iter()
            .map(|item| {
                (
                    item.clone(),
                    st.outbox.is_in_flight(&item.client_request_key),
                )
            })
            .collect()
    })
}

fn schedule_outbox_retry() {
    let next_timer = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated {
            return None;
        }
        let wakeup_ms = st.outbox.next_wakeup_ms()?;
        let delay_ms = wakeup_ms.saturating_sub(now_ms()).max(50);
        st.outbox_retry_timer_gen = st.outbox_retry_timer_gen.wrapping_add(1);
        Some((st.outbox_retry_timer_gen, delay_ms))
    });
    if let Some((timer_gen, delay_ms)) = next_timer {
        set_timeout(Duration::from_millis(delay_ms), move || {
            let still_current = STATE.with(|s| s.borrow().outbox_retry_timer_gen == timer_gen);
            if still_current {
                flush_chat_outbox();
            }
        });
    }
}

fn outbox_on_reconnect(now: u64) {
    let has_items = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || st.outbox.is_empty() {
            return false;
        }
        st.outbox.on_reconnect(now);
        if st.outbox_loaded {
            persist_outbox(st.session_id.as_deref(), &st.outbox);
        }
        true
    });
    if has_items {
        bump_outbox_version();
        flush_chat_outbox();
    }
}

pub fn flush_chat_outbox() {
    let mut ready_items: Vec<QueuedChatSend> = Vec::new();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated {
            return;
        }
        let now = now_ms();
        while let Some(item) = st.outbox.peek_ready(now).cloned() {
            if st.outbox.mark_in_flight(&item.client_request_key) {
                ready_items.push(item);
            } else {
                break;
            }
        }
    });
    if !ready_items.is_empty() {
        bump_outbox_version();
    }
    for item in ready_items {
        spawn(async move {
            let method = if item.steer {
                "chat.steer"
            } else {
                "chat.send"
            };
            let params = json!({
                "thread_id": item.thread_id,
                "text": item.content,
                "client_request_key": item.client_request_key,
            });
            match call_routed(method, params, None).await {
                Ok(val) => {
                    STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        st.outbox.ack_sent(&item.client_request_key);
                        if st.authenticated && st.outbox_loaded {
                            persist_outbox(st.session_id.as_deref(), &st.outbox);
                        }
                    });
                    bump_outbox_version();
                    if let Some(message) = val
                        .get("message")
                        .and_then(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
                    {
                        let patch = ChatDeltaPatch::FullMessage { message };
                        apply_cached_chat_delta(&item.thread_id, &patch);
                        broadcast_chat_delta(WebChatDeltaEvent {
                            seq: None,
                            thread_id: item.thread_id,
                            patch,
                        });
                    }
                    flush_chat_outbox();
                }
                Err(err) => {
                    let err_msg = err.to_string();
                    let session_expired = err_msg.to_ascii_lowercase().contains("session expired");
                    let permanent = is_permanent_chat_send_error(&err_msg);
                    let removed = STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        if !st.authenticated || session_expired {
                            // Never re-persist queued items after 401/logout revocation.
                            return false;
                        }
                        let removed_item = if permanent {
                            st.outbox
                                .mark_permanent_failure(&item.client_request_key, err_msg);
                            true
                        } else {
                            st.outbox
                                .mark_transient_failure(&item.client_request_key, now_ms(), err_msg)
                                .is_none()
                        };
                        if st.outbox_loaded {
                            persist_outbox(st.session_id.as_deref(), &st.outbox);
                        }
                        removed_item
                    });
                    bump_outbox_version();
                    if removed {
                        flush_chat_outbox();
                    } else if !session_expired {
                        schedule_outbox_retry();
                    }
                }
            }
        });
    }
    schedule_outbox_retry();
}

fn persist_chat_cache(cache: &mut ChatHistoryCache) {
    if cache.threads.is_empty() {
        host_post(
            "canban:storage:set",
            json!({ "key": CHAT_CACHE_STORAGE_KEY, "value": Value::Null }),
        );
    } else {
        let raw = cache.to_json_bounded();
        host_post(
            "canban:storage:set",
            json!({ "key": CHAT_CACHE_STORAGE_KEY, "value": raw }),
        );
    }
}

pub fn init_chat_cache() {
    let expected_session = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || st.chat_cache_loaded || st.chat_cache_loading {
            return None;
        }
        st.chat_cache_loading = true;
        Some(st.session_id.clone())
    });
    let Some(expected_session) = expected_session else {
        return;
    };
    spawn(async move {
        let raw_opt = host_call(
            "canban:storage:get",
            json!({ "key": CHAT_CACHE_STORAGE_KEY }),
        )
        .await
        .ok()
        .and_then(|val| val.get("value").and_then(Value::as_str).map(str::to_owned));

        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.chat_cache_loading = false;
            if !st.authenticated || st.session_id != expected_session {
                return;
            }
            st.chat_cache_loaded = true;
            if let Some(raw) = raw_opt {
                let mut loaded = ChatHistoryCache::from_json_lossy(&raw, st.session_id.as_deref());
                // Preserve any newer in-memory entries populated while storage was loading.
                let sid = st.session_id.clone();
                let in_mem = std::mem::replace(&mut st.chat_cache, ChatHistoryCache::new(sid));
                for (tid, entry) in in_mem.threads {
                    let replace = loaded.threads.get(&tid).is_none_or(|existing| {
                        entry.max_sequence >= existing.max_sequence
                            && entry.last_accessed_ms >= existing.last_accessed_ms
                    });
                    if replace {
                        loaded.threads.insert(tid, entry);
                    }
                }
                st.chat_cache = loaded;
            } else {
                st.chat_cache.session_id = st.session_id.clone();
            }
            if !st.chat_cache.threads.is_empty() {
                persist_chat_cache(&mut st.chat_cache);
            }
        });
    });
}

pub fn cached_chat_messages(thread_id: &str) -> Vec<ChatMessage> {
    init_chat_cache();
    STATE.with(|s| s.borrow().chat_cache.messages(thread_id))
}

pub fn plan_chat_thread_sync(
    thread_id: &str,
    server_last_seq: u64,
    open_actions_changed: bool,
    force_full: bool,
) -> ChatSyncPlan {
    init_chat_cache();
    STATE.with(|s| {
        s.borrow().chat_cache.plan_sync(
            thread_id,
            server_last_seq,
            open_actions_changed,
            force_full,
        )
    })
}

pub fn store_chat_full_page(thread_id: &str, messages: Vec<ChatMessage>) {
    let now = now_ms();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.chat_cache.store_full_page(thread_id, messages, now);
        if st.authenticated && st.chat_cache_loaded {
            persist_chat_cache(&mut st.chat_cache);
        }
    });
}

pub fn merge_chat_incremental_page(
    thread_id: &str,
    after_sequence: u64,
    fetched: Vec<ChatMessage>,
) -> (ChatCacheMergeOutcome, Vec<ChatMessage>) {
    let now = now_ms();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let outcome = st
            .chat_cache
            .merge_incremental_page(thread_id, after_sequence, fetched, now);
        let merged = st.chat_cache.messages(thread_id);
        if matches!(outcome, ChatCacheMergeOutcome::Merged { .. })
            && st.authenticated
            && st.chat_cache_loaded
        {
            persist_chat_cache(&mut st.chat_cache);
        }
        (outcome, merged)
    })
}

pub fn prepend_chat_earlier_page(thread_id: &str, fetched: Vec<ChatMessage>) -> Vec<ChatMessage> {
    let now = now_ms();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.chat_cache.prepend_earlier_page(thread_id, fetched, now);
        let merged = st.chat_cache.messages(thread_id);
        if st.authenticated && st.chat_cache_loaded {
            persist_chat_cache(&mut st.chat_cache);
        }
        merged
    })
}

pub fn apply_cached_chat_delta(thread_id: &str, patch: &ChatDeltaPatch) {
    let now = now_ms();
    let should_persist = matches!(patch, ChatDeltaPatch::FullMessage { .. });
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let applied = st.chat_cache.apply_delta_patch(thread_id, patch, now);
        if applied && should_persist && st.authenticated && st.chat_cache_loaded {
            persist_chat_cache(&mut st.chat_cache);
        }
    });
}

pub fn prune_chat_cache_threads(valid_ids: &BTreeSet<String>) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let before = st.chat_cache.threads.len();
        st.chat_cache.retain_threads(valid_ids);
        if st.authenticated && st.chat_cache_loaded && st.chat_cache.threads.len() != before {
            persist_chat_cache(&mut st.chat_cache);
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
        if st.authenticated && st.vapid_public_key.is_none() && !st.vapid_prefetching {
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
