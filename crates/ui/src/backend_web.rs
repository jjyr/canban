//! Browser WASM backend (`#[cfg(target_arch = "wasm32")]`) talking to the Canban Web Gateway:
//! - `GET /api/auth/session`, `POST /api/auth/pair`, `POST /api/auth/logout`
//! - `POST /api/rpc` via `nsh_core::prelude::fetch`
//! - `GET /api/events` WebSocket via `nsh_core` host bridge (`canban:ws:*`) with exponential
//!   backoff reconnect and foreground presence updates.

#![cfg(target_arch = "wasm32")]

use crate::backend::BackendEvent;
use anyhow::{Context, Result, anyhow};
use canban_types::{AppEvent, Config, HostConnectionState, HostSummary, RuntimeState, Snapshot};
use nsh_core::{
    platform::{HttpBody, HttpCache, HttpRequest},
    prelude::*,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const DEFAULT_ORIGIN: &str = "http://127.0.0.1:7421";
const INITIAL_RECONNECT_MS: u64 = 500;
const MAX_RECONNECT_MS: u64 = 15_000;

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
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct WebPushTestResult {
    #[serde(default)]
    delivered: u64,
    #[serde(default)]
    pruned: u64,
    #[serde(default)]
    failed: u64,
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
    ws_installed: bool,
    ws_connected: bool,
    ws_had_open: bool,
    ws_had_disconnect: bool,
    ws_wanted: bool,
    ws_state: Option<Signal<WsConnectionState>>,
    reconnect_ms: u64,
    reconnect_scheduled: bool,
    auth_checking: bool,
    auth_listener: Option<Box<dyn Fn()>>,
    push_installed: bool,
    push_status: Option<Signal<WebPushStatus>>,
    push_busy: Option<Signal<bool>>,
    push_error: Option<Signal<String>>,
    push_test_status: Option<Signal<String>>,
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
            ws_installed: false,
            ws_connected: false,
            ws_had_open: false,
            ws_had_disconnect: false,
            ws_wanted: false,
            ws_state: None,
            reconnect_ms: INITIAL_RECONNECT_MS,
            reconnect_scheduled: false,
            auth_checking: false,
            auth_listener: None,
            push_installed: false,
            push_status: None,
            push_busy: None,
            push_error: None,
            push_test_status: None,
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
}

fn notify_unauthorized() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.authenticated = false;
        st.session_id = None;
        st.ws_wanted = false;
        clear_cached_state(&mut st);
    });
    disconnect_events();
    STATE.with(|s| {
        if let Some(cb) = s.borrow().auth_listener.as_ref() {
            cb();
        }
    });
}

pub fn set_authenticated(status: &WebSessionStatus) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let auth_changed = !status.authenticated
            || st.authenticated != status.authenticated
            || st.session_id != status.session_id;
        st.authenticated = status.authenticated;
        st.session_id = if status.authenticated {
            status.session_id.clone()
        } else {
            None
        };
        if auth_changed {
            clear_cached_state(&mut st);
        }
        if let Some(name) = status.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.host_name = Some(name);
        }
    });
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

pub fn host_summaries() -> Vec<HostSummary> {
    STATE.with(|s| {
        let st = s.borrow();
        if !st.cached_hosts.is_empty() {
            return st.cached_hosts.clone();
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
            connection: HostConnectionState::Connected {
                rtt_ms: 0,
                api_version: 0,
                version: String::new(),
                platform: "web".into(),
            },
            active_agents: 0,
            max_agents: 0,
            project_count: 0,
            reconnect_count: 0,
            last_synced_at: None,
            pending_mutations: 0,
            sync_conflicts: 0,
        }]
    })
}

pub fn config_for_host(_host_id: &str) -> Config {
    STATE.with(|s| s.borrow().cached_config.clone())
}

pub fn resolve_target_host(
    _method: &str,
    _params: &Value,
    _active_project_id: Option<&str>,
) -> String {
    "local".into()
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
        anyhow::bail!("{}", extract_error_message(&val, status));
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
        anyhow::bail!("{}", extract_error_message(&val, status));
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
                s.borrow_mut().last_state_hash = Some(hash.to_owned());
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
        if !snapshot.host_summaries.is_empty() {
            let mut hosts: Vec<HostSummary> = snapshot.host_summaries.values().cloned().collect();
            hosts.sort_by(|a, b| {
                b.is_local
                    .cmp(&a.is_local)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            st.cached_hosts = hosts;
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
        if let Some(sig) = st.ws_state {
            sig
        } else {
            let initial = if st.ws_connected {
                WsConnectionState::Connected
            } else if st.ws_wanted && st.authenticated {
                WsConnectionState::Reconnecting
            } else {
                WsConnectionState::Disconnected
            };
            let sig = signal(initial);
            st.ws_state = Some(sig);
            sig
        }
    })
}

fn set_ws_state(next: WsConnectionState) {
    STATE.with(|s| {
        if let Some(sig) = s.borrow().ws_state {
            let _ = sig.try_set(next);
        }
    });
}

pub fn ws_connection_state() -> WsConnectionState {
    ensure_ws_state_signal().get()
}

pub fn retry_ws_connect() {
    install_ws_bridge();
    let should_connect = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.authenticated || st.ws_connected {
            return false;
        }
        st.ws_wanted = true;
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
        true
    });
    if should_connect {
        set_ws_state(WsConnectionState::Reconnecting);
        host_post("canban:ws:connect", json!({ "path": "/api/events" }));
    }
}

fn schedule_reconnect() {
    let delay_ms = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.ws_wanted || !st.authenticated || st.reconnect_scheduled {
            return None;
        }
        st.reconnect_scheduled = true;
        let current = st.reconnect_ms;
        st.reconnect_ms = (current.saturating_mul(2)).min(MAX_RECONNECT_MS);
        Some(current)
    });
    if let Some(ms) = delay_ms {
        set_ws_state(WsConnectionState::Reconnecting);
        set_timeout(Duration::from_millis(ms), move || {
            let should_connect = STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.reconnect_scheduled = false;
                st.ws_wanted && st.authenticated && !st.ws_connected
            });
            if should_connect {
                set_ws_state(WsConnectionState::Reconnecting);
                host_post("canban:ws:connect", json!({ "path": "/api/events" }));
            }
        });
    }
}

pub fn install_ws_bridge() {
    let _ = ensure_ws_state_signal();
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
        let topic_raw = payload
            .get("topic")
            .and_then(Value::as_str)
            .unwrap_or("state");
        let inner = payload.get("payload").cloned().unwrap_or(Value::Null);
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
        match state {
            "open" => {
                let needs_resync = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.ws_connected = true;
                    st.reconnect_ms = INITIAL_RECONNECT_MS;
                    st.reconnect_scheduled = false;
                    let resync = st.ws_had_open || st.ws_had_disconnect;
                    st.ws_had_open = true;
                    st.ws_had_disconnect = false;
                    resync
                });
                set_ws_state(WsConnectionState::Connected);
                send_presence(FOREGROUND.with(Cell::get));
                if needs_resync {
                    broadcast_event(BackendEvent::local(AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    }));
                }
            }
            "closed" | "error" => {
                let (should_check_auth, next_state) = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.ws_connected = false;
                    st.ws_had_disconnect = true;
                    let next = if st.authenticated && st.ws_wanted {
                        WsConnectionState::Reconnecting
                    } else {
                        WsConnectionState::Disconnected
                    };
                    let check = if st.authenticated && st.ws_wanted && !st.auth_checking {
                        st.auth_checking = true;
                        true
                    } else {
                        false
                    };
                    (check, next)
                });
                set_ws_state(next_state);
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
    let already_connected = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_wanted = true;
        st.reconnect_ms = INITIAL_RECONNECT_MS;
        st.reconnect_scheduled = false;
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
        st.reconnect_scheduled = false;
    });
    set_ws_state(WsConnectionState::Disconnected);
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
        let st = s.borrow();
        st.authenticated && st.ws_wanted && !st.ws_connected
    });
    if should_reconnect {
        set_ws_state(WsConnectionState::Reconnecting);
        host_post("canban:ws:connect", json!({ "path": "/api/events" }));
    }
}

fn set_push_status_val(status: WebPushStatus) {
    STATE.with(|s| {
        if let Some(sig) = s.borrow().push_status {
            let _ = sig.try_set(status);
        }
    });
}

fn set_push_busy_val(busy: bool) {
    STATE.with(|s| {
        if let Some(sig) = s.borrow().push_busy {
            let _ = sig.try_set(busy);
        }
    });
}

fn set_push_error_val(err: impl Into<String>) {
    let msg = err.into();
    STATE.with(|s| {
        if let Some(sig) = s.borrow().push_error {
            let _ = sig.try_set(msg);
        }
    });
}

fn set_push_test_status_val(msg: impl Into<String>) {
    let text = msg.into();
    STATE.with(|s| {
        if let Some(sig) = s.borrow().push_test_status {
            let _ = sig.try_set(text);
        }
    });
}

pub fn install_push_bridge() {
    let already = STATE.with(|s| {
        let mut st = s.borrow_mut();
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

    on_host_event("canban:push:unsubscribed", |payload| {
        let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let endpoint = payload
            .get("endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(endpoint) = endpoint {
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
    spawn(async move {
        match call_local("web.push.vapid_public_key", json!({})).await {
            Ok(val) => {
                let public_key = val
                    .get("public_key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(vapid_public_key) = public_key {
                    host_post(
                        "canban:push:subscribe",
                        json!({ "vapid_public_key": vapid_public_key }),
                    );
                } else {
                    set_push_busy_val(false);
                    set_push_error_val("Missing VAPID public key");
                }
            }
            Err(err) => {
                set_push_busy_val(false);
                set_push_error_val(err.to_string());
            }
        }
    });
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
    set_push_busy_val(true);
    set_push_error_val("");
    set_push_test_status_val("");
    spawn(async move {
        match call_local("web.push.test", json!({})).await {
            Ok(val) => {
                let result: WebPushTestResult = serde_json::from_value(val).unwrap_or_default();
                set_push_busy_val(false);
                if result.delivered > 0 {
                    set_push_test_status_val("Sent");
                } else if result.failed > 0 {
                    set_push_error_val(format!("Delivery failed ({})", result.failed));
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
