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
    time::Duration,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const DEFAULT_ORIGIN: &str = "http://127.0.0.1:7421";
const INITIAL_RECONNECT_MS: u64 = 500;
const MAX_RECONNECT_MS: u64 = 15_000;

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

struct WebState {
    origin: Option<String>,
    authenticated: bool,
    host_name: Option<String>,
    cached_config: Config,
    cached_hosts: Vec<HostSummary>,
    subscribers: Vec<UnboundedSender<BackendEvent>>,
    ws_installed: bool,
    ws_connected: bool,
    ws_had_open: bool,
    ws_wanted: bool,
    reconnect_ms: u64,
    reconnect_scheduled: bool,
    auth_checking: bool,
    auth_listener: Option<Box<dyn Fn()>>,
}

impl Default for WebState {
    fn default() -> Self {
        Self {
            origin: None,
            authenticated: false,
            host_name: None,
            cached_config: Config::default(),
            cached_hosts: Vec::new(),
            subscribers: Vec::new(),
            ws_installed: false,
            ws_connected: false,
            ws_had_open: false,
            ws_wanted: false,
            reconnect_ms: INITIAL_RECONNECT_MS,
            reconnect_scheduled: false,
            auth_checking: false,
            auth_listener: None,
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

fn notify_unauthorized() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.authenticated = false;
        st.ws_wanted = false;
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
        st.authenticated = status.authenticated;
        if let Some(name) = status.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.host_name = Some(name);
        }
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

pub async fn merged_snapshot() -> Result<Snapshot> {
    let val = call_routed("app.state", json!({}), None).await?;
    let snapshot: Snapshot = serde_json::from_value(val).context("decode app.state snapshot")?;
    STATE.with(|s| {
        let mut st = s.borrow_mut();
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
    Ok(snapshot)
}

pub async fn merged_runtime_state() -> Result<Option<RuntimeState>> {
    match call_routed("runtime.state", json!({}), None).await {
        Ok(val) => {
            let state: RuntimeState =
                serde_json::from_value(val).context("decode runtime.state")?;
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
        set_timeout(Duration::from_millis(ms), move || {
            let should_connect = STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.reconnect_scheduled = false;
                st.ws_wanted && st.authenticated && !st.ws_connected
            });
            if should_connect {
                host_post("canban:ws:connect", json!({ "path": "/api/events" }));
            }
        });
    }
}

pub fn install_ws_bridge() {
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
                let was_reconnect = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.ws_connected = true;
                    st.reconnect_ms = INITIAL_RECONNECT_MS;
                    let prev = st.ws_had_open;
                    st.ws_had_open = true;
                    prev
                });
                send_presence(FOREGROUND.with(Cell::get));
                if was_reconnect {
                    broadcast_event(BackendEvent::local(AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    }));
                }
            }
            "closed" | "error" => {
                let should_check_auth = STATE.with(|s| {
                    let mut st = s.borrow_mut();
                    st.ws_connected = false;
                    if st.authenticated && st.ws_wanted && !st.auth_checking {
                        st.auth_checking = true;
                        true
                    } else {
                        false
                    }
                });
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
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_wanted = true;
        st.reconnect_ms = INITIAL_RECONNECT_MS;
    });
    host_post("canban:ws:connect", json!({ "path": "/api/events" }));
}

pub fn disconnect_events() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.ws_wanted = false;
        st.ws_connected = false;
        st.reconnect_scheduled = false;
    });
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
        host_post("canban:ws:connect", json!({ "path": "/api/events" }));
    }
}
