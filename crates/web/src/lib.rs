//! HTTP/WebSocket gateway and PWA asset server for Canban WebUI.

pub mod cloudflare;
pub mod controller;
pub mod qr;
pub mod tailscale;

pub use controller::{LiveWebGatewayController, PersistedWebServerConfig};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        ConnectInfo, Path, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use canban_app_server::{AppClient, AppServer, ClientPushEvent, PushEvent};
use canban_types::AppEvent;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc;

pub const DEFAULT_PORT: u16 = 7421;
pub const DEFAULT_BIND: &str = "127.0.0.1";
pub const SESSION_COOKIE_NAME: &str = "canban_web_session";
pub const SESSION_COOKIE_MAX_AGE_SECS: u64 = 2_592_000; // 30 days
pub const WS_CLOSE_SESSION_REVOKED: u16 = 4401;
pub const DEFAULT_WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);

const EMBEDDED_INDEX_HTML: &[u8] = include_bytes!("../assets/index.html");
const EMBEDDED_NSH_JS: &[u8] = include_bytes!("../assets/nsh.min.js");
const EMBEDDED_NSH_JS_BR: &[u8] = include_bytes!("../assets/nsh.min.js.br");
const EMBEDDED_MANIFEST: &[u8] = include_bytes!("../assets/manifest.webmanifest");
const EMBEDDED_SW_JS: &[u8] = include_bytes!("../assets/sw.js");
const EMBEDDED_ICON_SVG: &[u8] = include_bytes!("../assets/icon.svg");
const EMBEDDED_APPLE_TOUCH_ICON_PNG: &[u8] = include_bytes!("../assets/apple-touch-icon.png");
const EMBEDDED_ICON_192_PNG: &[u8] = include_bytes!("../assets/icon-192.png");
const EMBEDDED_ICON_512_PNG: &[u8] = include_bytes!("../assets/icon-512.png");

/// Configuration for the HTTP/WebSocket WebUI gateway.
#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub bind: String,
    pub port: u16,
    pub assets_dir: Option<PathBuf>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND.to_owned(),
            port: DEFAULT_PORT,
            assets_dir: None,
        }
    }
}

/// Backend connection used by the gateway: either an in-process [`AppServer`] or
/// an [`AppClient`] connected to a running local daemon (`app.sock`).
#[derive(Clone)]
pub enum GatewayBackend {
    InProcess(Arc<AppServer>),
    Remote(Arc<AppClient>),
}

/// Normalized event frame forwarded to connected WebSocket clients.
#[derive(Clone, Debug, Serialize)]
pub struct WebEventFrame {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub topic: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
}

/// Internal event stream item delivered to WebSocket connection tasks.
#[derive(Clone, Debug)]
enum GatewayStreamItem {
    Frame(WebEventFrame),
    SessionRevoked(String),
}

impl GatewayBackend {
    pub async fn call(&self, method: String, params: Value) -> Result<Value> {
        match self {
            Self::InProcess(server) => {
                if matches!(method.as_str(), "web.session.verify" | "web.pair.exchange") {
                    canban_types::Failpoints::check_opt(server.failpoints(), &method)
                        .map_err(anyhow::Error::msg)?;
                }
                if server.inline_workers() {
                    server.call(&method, params)
                } else {
                    let server = server.clone();
                    tokio::task::spawn_blocking(move || server.call(&method, params))
                        .await
                        .context("Gateway RPC worker panicked")?
                }
            }
            Self::Remote(client) => {
                let client = client.clone();
                tokio::task::spawn_blocking(move || client.call(&method, params))
                    .await
                    .context("Gateway RPC worker panicked")?
            }
        }
    }

    fn subscribe_stream(&self) -> mpsc::UnboundedReceiver<GatewayStreamItem> {
        let (tx, rx) = mpsc::unbounded_channel();
        match self {
            Self::InProcess(server) => {
                let mut push_rx = server.subscribe_push();
                tokio::spawn(async move {
                    loop {
                        match push_rx.recv().await {
                            Ok(ev) => {
                                if let Some(item) = item_from_push_event(ev)
                                    && tx.send(item).is_err()
                                {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                let frame = WebEventFrame {
                                    kind: "event",
                                    topic: "resync".to_owned(),
                                    id: None,
                                    payload: Some(json!({ "lagged": skipped })),
                                };
                                if tx.send(GatewayStreamItem::Frame(frame)).is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
            }
            Self::Remote(client) => {
                let mut client_rx = client.subscribe_topics(&["snapshot", "usage"]);
                tokio::spawn(async move {
                    while let Some(ev) = client_rx.recv().await {
                        if let Some(item) = item_from_client_event(ev)
                            && tx.send(item).is_err()
                        {
                            break;
                        }
                    }
                });
            }
        }
        rx
    }
}

fn is_desktop_only_topic(topic: &str) -> bool {
    matches!(topic, "terminals" | "terminal" | "herdr")
}

fn chat_delta_payload(thread_id: String, patch: Option<Value>, message: Option<Value>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("thread_id".to_owned(), json!(thread_id));
    if let Some(patch) = patch {
        map.insert("patch".to_owned(), patch);
    }
    if let Some(message) = message {
        map.insert("message".to_owned(), message);
    }
    Value::Object(map)
}

fn item_from_push_event(ev: PushEvent) -> Option<GatewayStreamItem> {
    match ev {
        PushEvent::StateChanged { topic, .. } if is_desktop_only_topic(topic) => None,
        PushEvent::StateChanged {
            seq,
            topic,
            card_id,
            github_revision,
        } => Some(GatewayStreamItem::Frame(WebEventFrame {
            kind: "event",
            topic: topic.to_owned(),
            id: Some(seq.to_string()),
            payload: Some(json!({
                "card_id": card_id,
                "github_revision": github_revision,
            })),
        })),
        PushEvent::UpdateChanged { .. }
        | PushEvent::UtilitiesChanged { .. }
        | PushEvent::HerdrInstall { .. } => None,
        PushEvent::UsageChanged { seq, state } => Some(GatewayStreamItem::Frame(WebEventFrame {
            kind: "event",
            topic: "usage.changed".to_owned(),
            id: Some(seq.to_string()),
            payload: Some(state),
        })),
        PushEvent::ChatDelta {
            seq,
            thread_id,
            patch,
            message,
        } => Some(GatewayStreamItem::Frame(WebEventFrame {
            kind: "event",
            topic: "chat.delta".to_owned(),
            id: Some(seq.to_string()),
            payload: Some(chat_delta_payload(thread_id, patch, message)),
        })),
        PushEvent::OrchestrationDelta {
            seq,
            thread_id,
            swarm_id,
            run_id,
            board_head_seq,
        } => Some(GatewayStreamItem::Frame(WebEventFrame {
            kind: "event",
            topic: "orchestration.delta".to_owned(),
            id: Some(seq.to_string()),
            payload: Some(json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "run_id": run_id,
                "board_head_seq": board_head_seq,
            })),
        })),
        PushEvent::WebSessionRevoked { session_id, .. } => {
            Some(GatewayStreamItem::SessionRevoked(session_id))
        }
    }
}

fn item_from_client_event(ev: ClientPushEvent) -> Option<GatewayStreamItem> {
    match ev {
        ClientPushEvent::State(AppEvent::Changed { topic, .. }) if is_desktop_only_topic(topic) => {
            None
        }
        ClientPushEvent::State(AppEvent::Changed { topic, card_id }) => {
            Some(GatewayStreamItem::Frame(WebEventFrame {
                kind: "event",
                topic: topic.to_owned(),
                id: None,
                payload: Some(json!({ "card_id": card_id })),
            }))
        }
        ClientPushEvent::UpdateChanged(_)
        | ClientPushEvent::UtilitiesChanged(_)
        | ClientPushEvent::HerdrInstall(_) => None,
        ClientPushEvent::UsageChanged(state) => Some(GatewayStreamItem::Frame(WebEventFrame {
            kind: "event",
            topic: "usage.changed".to_owned(),
            id: None,
            payload: Some(state),
        })),
        ClientPushEvent::ChatDelta {
            seq,
            thread_id,
            patch,
            message,
        } => Some(GatewayStreamItem::Frame(WebEventFrame {
            kind: "event",
            topic: "chat.delta".to_owned(),
            id: Some(seq.to_string()),
            payload: Some(chat_delta_payload(thread_id, patch, message)),
        })),
        ClientPushEvent::OrchestrationDelta {
            seq,
            thread_id,
            swarm_id,
            run_id,
            board_head_seq,
        } => Some(GatewayStreamItem::Frame(WebEventFrame {
            kind: "event",
            topic: "orchestration.delta".to_owned(),
            id: Some(seq.to_string()),
            payload: Some(json!({
                "thread_id": thread_id,
                "swarm_id": swarm_id,
                "run_id": run_id,
                "board_head_seq": board_head_seq,
            })),
        })),
        ClientPushEvent::WebSessionRevoked { session_id, .. } => {
            Some(GatewayStreamItem::SessionRevoked(session_id))
        }
    }
}

/// Returns `true` if `method` is permitted to be invoked over `POST /api/rpc` by an
/// authenticated WebUI session. Blocks admin, local-only, and auth-management RPCs.
pub fn is_rpc_allowed(method: &str) -> bool {
    const ALLOWED_WEB_PUSH: &[&str] = &[
        "web.push.vapid_public_key",
        "web.push.subscribe",
        "web.push.unsubscribe",
        "web.push.status",
        "web.push.test",
    ];
    if ALLOWED_WEB_PUSH.contains(&method) {
        return true;
    }

    const BLOCKED_EXACT: &[&str] = &["app.shutdown", "env.save", "host.set_primary"];
    const BLOCKED_PREFIXES: &[&str] = &[
        "web.",
        "device.",
        "chief.",
        "terminal.",
        "directory.",
        "workspace.file.",
        "herdr.",
        "updater.",
        "update.",
        "mcp.",
        "shell.",
    ];
    if BLOCKED_EXACT.contains(&method) || BLOCKED_PREFIXES.iter().any(|p| method.starts_with(p)) {
        return false;
    }

    const ALLOWED_EXACT: &[&str] = &[
        "app.state",
        "app.ping",
        "runtime.state",
        "config.get",
        "profile.presets",
        "diagnostics.status",
        "diagnostics.logs",
        "utilities.state",
        "usage.state",
        "usage.status",
        "usage.refresh",
        "presence.update",
        "agent.runs.list",
        "agent.run.transcript",
        "agent.run.control",
        "swarm.list",
        "swarm.get",
        "swarm.board.list",
    ];
    const ALLOWED_PREFIXES: &[&str] = &[
        "bot.",
        "channel.",
        "chat.",
        "action.",
        "acp.",
        "project.",
        "card.",
        "comment.",
        "review.",
        "schedule.",
        "reminder.",
        "github.",
        "workflow.",
        "diff.",
        "git.",
        "notification.",
        "notifications.",
        "overview.",
        "timeline.",
        "worktree.",
        "note.",
        "activity.",
        "draft.",
        "report.",
    ];

    ALLOWED_EXACT.contains(&method) || ALLOWED_PREFIXES.iter().any(|p| method.starts_with(p))
}

const CACHE_CONTROL_NO_CACHE: &str = "no-cache";
const CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";

const HASHED_ASSET_ENTRIES: [(&str, &[u8]); 8] = [
    ("index.html", EMBEDDED_INDEX_HTML),
    ("sw.js", EMBEDDED_SW_JS),
    ("manifest.webmanifest", EMBEDDED_MANIFEST),
    ("nsh.js", EMBEDDED_NSH_JS),
    ("icon.svg", EMBEDDED_ICON_SVG),
    ("apple-touch-icon.png", EMBEDDED_APPLE_TOUCH_ICON_PNG),
    ("icon-192.png", EMBEDDED_ICON_192_PNG),
    ("icon-512.png", EMBEDDED_ICON_512_PNG),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct AssetBundleFingerprint {
    wasm: Option<(PathBuf, usize, Option<SystemTime>)>,
    disk_files: [Option<(usize, Option<SystemTime>)>; 8],
}

struct CachedAssetHash {
    fingerprint: AssetBundleFingerprint,
    hash: String,
}

struct CachedStaticAsset {
    source_path: Option<PathBuf>,
    raw_len: usize,
    modified: Option<SystemTime>,
    br_modified: Option<SystemTime>,
    etag: HeaderValue,
    raw_bytes: Bytes,
    gzip_bytes: Option<Bytes>,
    br_bytes: Option<Bytes>,
}

struct GatewayState {
    backend: GatewayBackend,
    assets_dir: Option<PathBuf>,
    ws_keepalive_interval: Duration,
    asset_hash_cache: Mutex<Option<CachedAssetHash>>,
    nsh_js_cache: Mutex<Option<CachedStaticAsset>>,
    wasm_cache: Mutex<Option<CachedStaticAsset>>,
}

/// Builds the Axum router for the Canban WebUI gateway.
pub fn router(backend: GatewayBackend, assets_dir: Option<PathBuf>) -> Router {
    router_with_ws_keepalive(backend, assets_dir, DEFAULT_WS_KEEPALIVE_INTERVAL)
}

/// Builds the Axum router with an explicit WebSocket keepalive verification interval
/// (primarily used by deterministic simulations).
pub fn router_with_ws_keepalive(
    backend: GatewayBackend,
    assets_dir: Option<PathBuf>,
    ws_keepalive_interval: Duration,
) -> Router {
    let state = Arc::new(GatewayState {
        backend,
        assets_dir,
        ws_keepalive_interval,
        asset_hash_cache: Mutex::new(None),
        nsh_js_cache: Mutex::new(None),
        wasm_cache: Mutex::new(None),
    });
    Router::new()
        .route("/api/auth/pair", post(auth_pair))
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/rpc", post(rpc_handler))
        .route("/api/events", get(events_ws_handler))
        .route("/assets/{hash}/{name}", get(serve_versioned_asset))
        .route("/", get(serve_index))
        .route("/index.html", get(serve_index))
        .route("/nsh.js", get(serve_nsh_js))
        .route("/canban_web.wasm", get(serve_wasm))
        .route("/manifest.webmanifest", get(serve_manifest))
        .route("/manifest.json", get(serve_manifest))
        .route("/sw.js", get(serve_sw_js))
        .route("/icon.svg", get(serve_icon_svg))
        .route("/apple-touch-icon.png", get(serve_apple_touch_icon))
        .route(
            "/apple-touch-icon-precomposed.png",
            get(serve_apple_touch_icon),
        )
        .route("/apple-touch-icon-180x180.png", get(serve_apple_touch_icon))
        .route(
            "/apple-touch-icon-180x180-precomposed.png",
            get(serve_apple_touch_icon),
        )
        .route("/favicon.ico", get(serve_favicon))
        .route("/icon-192.png", get(serve_icon_192))
        .route("/icon-512.png", get(serve_icon_512))
        .with_state(state)
}

/// Binds a TCP listener for the gateway and returns `(listener, local_addr, router)`.
pub async fn bind_gateway(
    config: &GatewayConfig,
    backend: GatewayBackend,
) -> Result<(tokio::net::TcpListener, SocketAddr, Router)> {
    let addr = format!("{}:{}", config.bind, config.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind Canban WebUI gateway on {addr}"))?;
    let local_addr = listener.local_addr()?;
    let app = router(backend, config.assets_dir.clone());
    Ok((listener, local_addr, app))
}

/// Serves the bound gateway router until a Ctrl-C shutdown signal is received.
pub async fn serve_until_shutdown(listener: tokio::net::TcpListener, app: Router) -> Result<()> {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .context("Canban WebUI gateway terminated with error")
}

#[derive(Deserialize)]
struct PairRequest {
    code: String,
    #[serde(default)]
    device_label: Option<String>,
}

#[derive(Deserialize)]
struct RpcRequest {
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

struct VerifiedSession {
    session_id: String,
    token: String,
    device_label: String,
    host_name: String,
}

fn normalize_authority(scheme: &str, authority: &str) -> String {
    let lower = authority.trim().to_ascii_lowercase();
    if scheme == "https" {
        lower.strip_suffix(":443").unwrap_or(&lower).to_owned()
    } else if scheme == "http" {
        lower.strip_suffix(":80").unwrap_or(&lower).to_owned()
    } else {
        lower
    }
}

pub fn is_https_request(headers: &HeaderMap, peer_is_loopback: bool) -> bool {
    if !peer_is_loopback {
        return false;
    }
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        && proto.trim().eq_ignore_ascii_case("https")
    {
        return true;
    }
    if let Some(forwarded) = headers.get("forwarded").and_then(|v| v.to_str().ok())
        && forwarded.to_ascii_lowercase().contains("proto=https")
    {
        return true;
    }
    if let Some(cf_visitor) = headers.get("cf-visitor").and_then(|v| v.to_str().ok())
        && let Ok(parsed) = serde_json::from_str::<Value>(cf_visitor)
        && parsed["scheme"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https"))
    {
        return true;
    }
    false
}

/// Strictly validates the `Origin` header on state-changing HTTP endpoints and WebSocket upgrades:
/// - `Origin` MUST be present and must not be `"null"`.
/// - `Origin` scheme must match the effective request scheme (`is_https_request`).
/// - `X-Forwarded-Host` / `X-Forwarded-Proto` are ONLY trusted when the TCP peer is loopback.
/// - `Origin` authority must match the expected host authority.
pub fn validate_origin(
    headers: &HeaderMap,
    peer_is_loopback: bool,
) -> std::result::Result<(), StatusCode> {
    let origin_val = headers.get(header::ORIGIN).ok_or(StatusCode::FORBIDDEN)?;
    let origin_str = origin_val
        .to_str()
        .map_err(|_| StatusCode::FORBIDDEN)?
        .trim();
    if origin_str.is_empty() || origin_str.eq_ignore_ascii_case("null") {
        return Err(StatusCode::FORBIDDEN);
    }

    let (scheme, rest) = if let Some(rest) = origin_str.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = origin_str.strip_prefix("http://") {
        ("http", rest)
    } else {
        return Err(StatusCode::FORBIDDEN);
    };
    let expected_https = is_https_request(headers, peer_is_loopback);
    if (scheme == "https") != expected_https {
        return Err(StatusCode::FORBIDDEN);
    }

    let origin_auth = rest.split('/').next().unwrap_or_default();
    if origin_auth.is_empty() {
        return Err(StatusCode::FORBIDDEN);
    }

    let forwarded_host = if peer_is_loopback {
        headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let expected_host = forwarded_host
        .or_else(|| {
            headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .ok_or(StatusCode::FORBIDDEN)?;

    let norm_origin = normalize_authority(scheme, origin_auth);
    let norm_expected = normalize_authority(scheme, expected_host);
    if norm_origin != norm_expected {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_prefix(&format!("{SESSION_COOKIE_NAME}=")) {
                let token = val.trim();
                if !token.is_empty() {
                    return Some(token.to_owned());
                }
            }
        }
    }
    None
}

fn build_session_cookie(token: &str, secure: bool) -> String {
    if secure {
        format!(
            "{SESSION_COOKIE_NAME}={token}; HttpOnly; Path=/; SameSite=Lax; Max-Age={SESSION_COOKIE_MAX_AGE_SECS}; Secure"
        )
    } else {
        format!(
            "{SESSION_COOKIE_NAME}={token}; HttpOnly; Path=/; SameSite=Lax; Max-Age={SESSION_COOKIE_MAX_AGE_SECS}"
        )
    }
}

fn build_clear_cookie(secure: bool) -> String {
    if secure {
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; Path=/; SameSite=Lax; Max-Age=0; Secure")
    } else {
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; Path=/; SameSite=Lax; Max-Age=0")
    }
}

async fn verify_session(
    state: &GatewayState,
    headers: &HeaderMap,
) -> std::result::Result<Option<VerifiedSession>, (StatusCode, Json<Value>)> {
    let Some(token) = extract_session_cookie(headers) else {
        return Ok(None);
    };
    let resp = state
        .backend
        .call(
            "web.session.verify".to_owned(),
            json!({ "token": token, "touch": true }),
        )
        .await
        .map_err(|err| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": { "message": err.to_string() } })),
            )
        })?;
    if resp["authenticated"].as_bool() == Some(true) {
        let session = &resp["session"];
        Ok(Some(VerifiedSession {
            session_id: session["id"].as_str().unwrap_or_default().to_owned(),
            token,
            device_label: session["device_label"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            host_name: resp["host_name"].as_str().unwrap_or_default().to_owned(),
        }))
    } else {
        Ok(None)
    }
}

fn extract_client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    if peer.ip().is_loopback()
        && let Some(cf_ip) = headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return cf_ip.to_owned();
    }
    peer.ip().to_string()
}

async fn auth_pair(
    State(state): State<Arc<GatewayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<PairRequest>,
) -> Response {
    let peer_is_loopback = peer.ip().is_loopback();
    if let Err(code) = validate_origin(&headers, peer_is_loopback) {
        return (
            code,
            Json(json!({ "error": { "message": "Forbidden origin" } })),
        )
            .into_response();
    }
    let client_ip = extract_client_ip(&headers, peer);
    let result = state
        .backend
        .call(
            "web.pair.exchange".to_owned(),
            json!({
                "code": req.code,
                "device_label": req.device_label.unwrap_or_else(|| "Mobile Web".to_owned()),
                "client_ip": client_ip,
            }),
        )
        .await;
    match result {
        Ok(val) => {
            let token = val["token"].as_str().unwrap_or_default();
            let session = &val["session"];
            let cookie = build_session_cookie(token, is_https_request(&headers, peer_is_loopback));
            let body = json!({
                "authenticated": true,
                "session_id": session["id"],
                "device_label": session["device_label"],
                "host_name": val["host_name"],
            });
            let mut resp = (StatusCode::OK, Json(body)).into_response();
            if let Ok(hv) = HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(header::SET_COOKIE, hv);
            }
            resp
        }
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("Too many failed pairing attempts") {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({
                        "authenticated": false,
                        "error": { "message": msg },
                    })),
                )
                    .into_response()
            } else if msg.contains("Invalid or expired pairing code") {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({
                        "authenticated": false,
                        "error": { "message": msg },
                    })),
                )
                    .into_response()
            } else if msg.contains("code is required") {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "authenticated": false,
                        "error": { "message": msg },
                    })),
                )
                    .into_response()
            } else {
                // Transient backend / database / daemon error: return 503 without
                // claiming `authenticated: false`.
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "error": { "message": msg },
                    })),
                )
                    .into_response()
            }
        }
    }
}

async fn auth_session(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let token = extract_session_cookie(&headers).unwrap_or_default();
    let result = state
        .backend
        .call(
            "web.session.verify".to_owned(),
            json!({ "token": token, "touch": true }),
        )
        .await;
    match result {
        Ok(resp) => {
            if resp["authenticated"].as_bool() == Some(true) {
                let session = &resp["session"];
                (
                    StatusCode::OK,
                    Json(json!({
                        "authenticated": true,
                        "session_id": session["id"],
                        "device_label": session["device_label"],
                        "host_name": resp["host_name"],
                    })),
                )
                    .into_response()
            } else {
                (
                    StatusCode::OK,
                    Json(json!({
                        "authenticated": false,
                    })),
                )
                    .into_response()
            }
        }
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": { "message": err.to_string() },
            })),
        )
            .into_response(),
    }
}

async fn auth_logout(
    State(state): State<Arc<GatewayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let peer_is_loopback = peer.ip().is_loopback();
    if let Err(code) = validate_origin(&headers, peer_is_loopback) {
        return (
            code,
            Json(json!({ "error": { "message": "Forbidden origin" } })),
        )
            .into_response();
    }
    if let Some(token) = extract_session_cookie(&headers) {
        let _ = state
            .backend
            .call("web.session.revoke".to_owned(), json!({ "token": token }))
            .await;
    }
    let clear = build_clear_cookie(is_https_request(&headers, peer_is_loopback));
    let mut resp = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    if let Ok(hv) = HeaderValue::from_str(&clear) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn rpc_handler(
    State(state): State<Arc<GatewayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<RpcRequest>,
) -> Response {
    if let Err(code) = validate_origin(&headers, peer.ip().is_loopback()) {
        return (
            code,
            Json(json!({ "error": { "message": "Forbidden origin" } })),
        )
            .into_response();
    }
    let session = match verify_session(&state, &headers).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "message": "Authentication required" } })),
            )
                .into_response();
        }
        Err(err_resp) => return err_resp.into_response(),
    };
    if !is_rpc_allowed(&req.method) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": { "message": format!("RPC method not permitted over WebUI: {}", req.method) }
            })),
        )
            .into_response();
    }

    let mut params = req.params.unwrap_or_else(|| json!({}));
    if req.method == "app.state" {
        if !params.is_object() {
            params = json!({});
        }
        if let Some(obj) = params.as_object_mut()
            && !obj.contains_key("view")
        {
            obj.insert("view".to_owned(), json!("mobile"));
        }
    }
    if req.method.starts_with("web.push.") {
        if !params.is_object() {
            params = json!({});
        }
        if let Some(obj) = params.as_object_mut() {
            // Strictly scope all Web Push RPCs to the authenticated cookie's session_id.
            obj.insert("session_id".to_owned(), json!(session.session_id));
            if req.method == "web.push.subscribe"
                && obj
                    .get("user_agent")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
                && let Some(ua) = headers
                    .get(header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                obj.insert("user_agent".to_owned(), json!(ua));
            }
        }
    }
    let body = match state.backend.call(req.method, params).await {
        Ok(result) => json!({ "result": result }),
        Err(err) => json!({ "error": { "message": err.to_string() } }),
    };
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    build_compressible_response(
        &headers,
        StatusCode::OK,
        "application/json",
        None,
        bytes,
        GZIP_RPC_THRESHOLD_BYTES,
    )
}

async fn events_ws_handler(
    State(state): State<Arc<GatewayState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(code) = validate_origin(&headers, peer.ip().is_loopback()) {
        return (
            code,
            Json(json!({ "error": { "message": "Forbidden origin" } })),
        )
            .into_response();
    }
    let session = match verify_session(&state, &headers).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "message": "Authentication required" } })),
            )
                .into_response();
        }
        Err(err_resp) => return err_resp.into_response(),
    };
    let backend = state.backend.clone();
    let keepalive_interval = state.ws_keepalive_interval;
    let _ = (&session.device_label, &session.host_name);
    let session_id = session.session_id;
    let session_token = session.token;
    ws.on_upgrade(move |socket| {
        handle_events_socket(
            socket,
            backend,
            session_id,
            session_token,
            keepalive_interval,
        )
    })
}

fn revoked_close_frame() -> Message {
    Message::Close(Some(CloseFrame {
        code: WS_CLOSE_SESSION_REVOKED,
        reason: "Session revoked".into(),
    }))
}

async fn handle_events_socket(
    socket: WebSocket,
    backend: GatewayBackend,
    session_id: String,
    session_token: String,
    keepalive_interval: Duration,
) {
    const MAX_MISSED_PONGS: u8 = 2;

    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut events_rx = backend.subscribe_stream();
    let mut ping_interval = tokio::time::interval(keepalive_interval);
    ping_interval.tick().await;

    // Dedicated ordered presence worker so inbound presence frames never block `events_rx -> ws_tx`.
    let (presence_tx, mut presence_rx) = tokio::sync::watch::channel::<Option<bool>>(None);
    let presence_task = {
        let presence_backend = backend.clone();
        let presence_sid = session_id.clone();
        tokio::spawn(async move {
            while presence_rx.changed().await.is_ok() {
                let foreground = *presence_rx.borrow_and_update();
                if let Some(fg) = foreground {
                    let _ = presence_backend
                        .call(
                            "web.presence.set".to_owned(),
                            json!({
                                "session_id": presence_sid,
                                "foreground": fg,
                            }),
                        )
                        .await;
                }
            }
            let _ = presence_backend
                .call(
                    "web.presence.set".to_owned(),
                    json!({
                        "session_id": presence_sid,
                        "foreground": false,
                    }),
                )
                .await;
        })
    };

    // Async session verification channel so `web.session.verify` never HoL-blocks `chat.delta`.
    // `Some(true)` = authenticated, `Some(false)` = definitely revoked, `None` = transient error.
    let (verify_done_tx, mut verify_done_rx) = tokio::sync::mpsc::channel::<Option<bool>>(1);
    let mut verify_in_flight = false;
    let mut last_pong = tokio::time::Instant::now();
    let mut missed_pongs: u8 = 0;

    loop {
        tokio::select! {
            biased;
            _ = ping_interval.tick() => {
                // Close dead half-open sockets that miss consecutive keepalive Pongs.
                if missed_pongs >= MAX_MISSED_PONGS
                    || tokio::time::Instant::now().saturating_duration_since(last_pong)
                        >= keepalive_interval.saturating_mul(u32::from(MAX_MISSED_PONGS) + 1)
                {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    break;
                }
                // Re-verify session concurrently so revoked sessions cannot linger without
                // head-of-line blocking outbound `chat.delta` frames, while surviving transient
                // backend errors without falsely revoking the socket.
                if !verify_in_flight {
                    verify_in_flight = true;
                    let verify_backend = backend.clone();
                    let verify_token = session_token.clone();
                    let done_tx = verify_done_tx.clone();
                    tokio::spawn(async move {
                        let outcome = match verify_backend
                            .call(
                                "web.session.verify".to_owned(),
                                json!({ "token": verify_token, "touch": false }),
                            )
                            .await
                        {
                            Ok(v) if v["authenticated"].as_bool() == Some(true) => Some(true),
                            Ok(_) => Some(false),
                            Err(_) => None,
                        };
                        let _ = done_tx.send(outcome).await;
                    });
                }
                if ws_tx.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
                missed_pongs = missed_pongs.saturating_add(1);
            }
            maybe_outcome = verify_done_rx.recv() => {
                verify_in_flight = false;
                if matches!(maybe_outcome, Some(Some(false))) {
                    let _ = ws_tx.send(revoked_close_frame()).await;
                    break;
                }
            }
            maybe_item = events_rx.recv() => {
                let Some(item) = maybe_item else {
                    break;
                };
                match item {
                    GatewayStreamItem::SessionRevoked(revoked_id) => {
                        if revoked_id == session_id {
                            let _ = ws_tx.send(revoked_close_frame()).await;
                            break;
                        }
                    }
                    GatewayStreamItem::Frame(frame) => {
                        if let Ok(text) = serde_json::to_string(&frame)
                            && ws_tx.send(Message::Text(text.into())).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
            maybe_msg = ws_rx.next() => {
                match maybe_msg {
                    Some(Ok(Message::Text(text))) => {
                        last_pong = tokio::time::Instant::now();
                        missed_pongs = 0;
                        if let Ok(v) = serde_json::from_str::<Value>(text.as_str()) {
                            match v["type"].as_str() {
                                Some("ping") => {
                                    if ws_tx
                                        .send(Message::Text(r#"{"type":"pong"}"#.into()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Some("presence") => {
                                    if let Some(foreground) = v["foreground"].as_bool() {
                                        let _ = presence_tx.send(Some(foreground));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_pong = tokio::time::Instant::now();
                        missed_pongs = 0;
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_pong = tokio::time::Instant::now();
                        missed_pongs = 0;
                    }
                    Some(Ok(Message::Binary(_))) => {
                        last_pong = tokio::time::Instant::now();
                        missed_pongs = 0;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
        }
    }

    drop(presence_tx);
    let _ = presence_task.await;
}

const GZIP_RPC_THRESHOLD_BYTES: usize = 1024;

fn accepts_encoding(headers: &HeaderMap, target: &str) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|token| {
            let mut parts = token.split(';');
            let encoding = parts.next().unwrap_or_default().trim();
            if !encoding.eq_ignore_ascii_case(target) {
                return false;
            }
            for param in parts {
                let mut kv = param.splitn(2, '=');
                if kv
                    .next()
                    .is_some_and(|k| k.trim().eq_ignore_ascii_case("q"))
                {
                    let Some(q) = kv.next().and_then(|v| v.trim().parse::<f32>().ok()) else {
                        return false;
                    };
                    if !q.is_finite() || q <= 0.0 {
                        return false;
                    }
                }
            }
            true
        })
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    accepts_encoding(headers, "gzip")
}

fn gzip_compress(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).ok()?;
    encoder.finish().ok()
}

fn gzip_compress_best(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes).ok()?;
    encoder.finish().ok()
}

fn build_compressible_response(
    headers: &HeaderMap,
    status: StatusCode,
    content_type: &'static str,
    cache_control: Option<&'static str>,
    bytes: Vec<u8>,
    min_compress_bytes: usize,
) -> Response {
    let should_compress = bytes.len() > min_compress_bytes && accepts_gzip(headers);
    let (body, compressed) = if should_compress {
        match gzip_compress(&bytes) {
            Some(gz) if gz.len() < bytes.len() => (gz, true),
            _ => (bytes, false),
        }
    } else {
        (bytes, false)
    };
    let mut resp = (status, body).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(cc) = cache_control {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
    }
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if compressed {
        resp.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    resp
}

fn compute_asset_etag(raw_bytes: &[u8]) -> HeaderValue {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in raw_bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let tag = format!("\"{hash:016x}-{}\"", raw_bytes.len());
    HeaderValue::from_str(&tag).expect("hex ETag is valid ASCII")
}

fn if_none_match_matches(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let Ok(expected) = etag.to_str() else {
        return false;
    };
    let expected = expected.strip_prefix("W/").unwrap_or(expected).trim();
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|part| part.trim())
        .any(|candidate| {
            candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate).trim() == expected
        })
}

#[allow(clippy::too_many_arguments)]
fn build_precompressed_response(
    headers: &HeaderMap,
    status: StatusCode,
    content_type: &'static str,
    cache_control: Option<&'static str>,
    etag: Option<&HeaderValue>,
    raw_bytes: Bytes,
    gzip_bytes: Option<Bytes>,
    br_bytes: Option<Bytes>,
) -> Response {
    if status == StatusCode::OK
        && let Some(tag) = etag
        && if_none_match_matches(headers, tag)
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        resp.headers_mut().insert(header::ETAG, tag.clone());
        if let Some(cc) = cache_control {
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
        }
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        return resp;
    }
    let raw_len = raw_bytes.len();
    let (body, content_encoding) = if accepts_encoding(headers, "br")
        && let Some(br) = br_bytes
    {
        (br, Some("br"))
    } else if accepts_encoding(headers, "gzip")
        && let Some(gz) = gzip_bytes
    {
        (gz, Some("gzip"))
    } else {
        (raw_bytes, None)
    };
    let mut resp = (status, body).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(cc) = cache_control {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
    }
    if let Some(tag) = etag {
        resp.headers_mut().insert(header::ETAG, tag.clone());
    }
    if let Ok(val) = HeaderValue::from_str(&raw_len.to_string()) {
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-canban-raw-size"), val);
    }
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Some(encoding) = content_encoding {
        resp.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
    resp
}

fn fnv1a_128_update(mut hash: u128, bytes: &[u8]) -> u128 {
    const FNV1A_128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    for &b in bytes {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(FNV1A_128_PRIME);
    }
    hash
}

fn asset_bundle_fingerprint(assets_dir: Option<&PathBuf>) -> AssetBundleFingerprint {
    let wasm = find_wasm_path(assets_dir);
    let mut disk_files = [None; 8];
    if let Some(dir) = assets_dir {
        for (slot, (name, _)) in disk_files.iter_mut().zip(HASHED_ASSET_ENTRIES.iter()) {
            let path = dir.join(name);
            if let Ok(meta) = std::fs::metadata(&path)
                && meta.is_file()
            {
                *slot = Some((meta.len() as usize, meta.modified().ok()));
            }
        }
    }
    AssetBundleFingerprint { wasm, disk_files }
}

fn compute_asset_bundle_hash(
    assets_dir: Option<&PathBuf>,
    wasm_path: Option<&std::path::Path>,
) -> String {
    const FNV1A_128_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    let mut hash = FNV1A_128_OFFSET;
    for (name, embedded) in HASHED_ASSET_ENTRIES {
        let disk_bytes = assets_dir.and_then(|dir| std::fs::read(dir.join(name)).ok());
        let bytes = disk_bytes.as_deref().unwrap_or(embedded);
        hash = fnv1a_128_update(hash, name.as_bytes());
        hash = fnv1a_128_update(hash, &[0]);
        hash = fnv1a_128_update(hash, &(bytes.len() as u64).to_le_bytes());
        hash = fnv1a_128_update(hash, bytes);
    }
    let wasm_bytes = wasm_path
        .and_then(|path| std::fs::read(path).ok())
        .unwrap_or_default();
    hash = fnv1a_128_update(hash, b"canban_web.wasm\0");
    hash = fnv1a_128_update(hash, &(wasm_bytes.len() as u64).to_le_bytes());
    hash = fnv1a_128_update(hash, &wasm_bytes);

    let folded = (hash ^ (hash >> 64)) & 0x0000_ffff_ffff_ffff;
    format!("{folded:012x}")
}

fn active_asset_hash(state: &GatewayState) -> String {
    let fingerprint = asset_bundle_fingerprint(state.assets_dir.as_ref());
    if let Ok(guard) = state.asset_hash_cache.lock()
        && let Some(cached) = guard.as_ref()
        && cached.fingerprint == fingerprint
    {
        return cached.hash.clone();
    }
    let wasm_path = fingerprint.wasm.as_ref().map(|(p, _, _)| p.as_path());
    let hash = compute_asset_bundle_hash(state.assets_dir.as_ref(), wasm_path);
    if let Ok(mut guard) = state.asset_hash_cache.lock() {
        *guard = Some(CachedAssetHash {
            fingerprint,
            hash: hash.clone(),
        });
    }
    hash
}

fn render_asset_template(raw: &[u8], asset_hash: &str) -> Vec<u8> {
    let asset_base = format!("/assets/{asset_hash}");
    String::from_utf8_lossy(raw)
        .replace("{{ASSET_BASE}}", &asset_base)
        .replace("{{ASSET_HASH}}", asset_hash)
        .into_bytes()
}

fn load_asset_bytes(
    assets_dir: Option<&PathBuf>,
    filename: &str,
    embedded: &'static [u8],
) -> Vec<u8> {
    assets_dir
        .and_then(|dir| std::fs::read(dir.join(filename)).ok())
        .unwrap_or_else(|| embedded.to_vec())
}

fn load_asset(
    assets_dir: Option<&PathBuf>,
    filename: &str,
    embedded: &'static [u8],
    content_type: &'static str,
    cache_control: &'static str,
) -> Response {
    let bytes = load_asset_bytes(assets_dir, filename, embedded);
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    resp
}

fn serve_rendered_asset(
    headers: &HeaderMap,
    assets_dir: Option<&PathBuf>,
    filename: &str,
    embedded: &'static [u8],
    content_type: &'static str,
    asset_hash: &str,
    cache_control: &'static str,
) -> Response {
    let raw = load_asset_bytes(assets_dir, filename, embedded);
    let bytes = render_asset_template(&raw, asset_hash);
    let etag = compute_asset_etag(&bytes);
    if if_none_match_matches(headers, &etag) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        resp.headers_mut().insert(header::ETAG, etag);
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        return resp;
    }
    let (body, compressed) = if accepts_gzip(headers) {
        match gzip_compress(&bytes) {
            Some(gz) if gz.len() < bytes.len() => (gz, true),
            _ => (bytes, false),
        }
    } else {
        (bytes, false)
    };
    let mut resp = (StatusCode::OK, body).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    resp.headers_mut().insert(header::ETAG, etag);
    resp.headers_mut()
        .insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if compressed {
        resp.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    resp
}

fn find_wasm_path(assets_dir: Option<&PathBuf>) -> Option<(PathBuf, usize, Option<SystemTime>)> {
    let mut candidates = Vec::new();
    if let Some(dir) = assets_dir {
        candidates.push(dir.join("canban_web.wasm"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("canban_web.wasm"));
        if let Some(bundle_root) = dir.parent() {
            candidates.push(bundle_root.join("Resources/canban_web.wasm"));
            candidates.push(bundle_root.join("share/canban_web.wasm"));
        }
    }
    candidates.push(PathBuf::from(
        "target/wasm32-unknown-unknown/wasm-release/canban_web.wasm",
    ));
    candidates.push(PathBuf::from(
        "target/wasm32-unknown-unknown/release/canban_web.wasm",
    ));
    candidates.push(PathBuf::from("crates/web/assets/canban_web.wasm"));
    for path in candidates {
        if let Ok(meta) = std::fs::metadata(&path)
            && meta.is_file()
            && meta.len() > 0
        {
            return Some((path, meta.len() as usize, meta.modified().ok()));
        }
    }
    None
}

fn sibling_br_path(path: &std::path::Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".br");
    PathBuf::from(os)
}

fn sibling_br_modified(
    source_path: Option<&std::path::Path>,
    raw_len: usize,
    raw_modified: Option<SystemTime>,
) -> Option<SystemTime> {
    let path = sibling_br_path(source_path?);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() as usize >= raw_len {
        return None;
    }
    let br_mtime = meta.modified().ok();
    if let (Some(raw_t), Some(br_t)) = (raw_modified, br_mtime)
        && br_t < raw_t
    {
        return None;
    }
    br_mtime
}

fn load_sibling_br(
    source_path: Option<&std::path::Path>,
    raw_len: usize,
    raw_modified: Option<SystemTime>,
) -> (Option<Bytes>, Option<SystemTime>) {
    let Some(path) = source_path.map(sibling_br_path) else {
        return (None, None);
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return (None, None);
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() as usize >= raw_len {
        return (None, None);
    }
    let br_mtime = meta.modified().ok();
    if let (Some(raw_t), Some(br_t)) = (raw_modified, br_mtime)
        && br_t < raw_t
    {
        return (None, None);
    }
    match std::fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() && bytes.len() < raw_len => {
            (Some(Bytes::from(bytes)), br_mtime)
        }
        _ => (None, None),
    }
}

fn load_cached_static_asset(
    cache: &Mutex<Option<CachedStaticAsset>>,
    source_path: Option<PathBuf>,
    expected_len: usize,
    modified: Option<SystemTime>,
    embedded: Option<&'static [u8]>,
    embedded_br: Option<&'static [u8]>,
) -> Option<(Bytes, Option<Bytes>, Option<Bytes>, HeaderValue)> {
    let expected_br_modified = sibling_br_modified(source_path.as_deref(), expected_len, modified);
    if let Ok(guard) = cache.lock()
        && let Some(entry) = guard.as_ref()
        && entry.source_path == source_path
        && entry.raw_len == expected_len
        && entry.modified == modified
        && entry.br_modified == expected_br_modified
    {
        return Some((
            entry.raw_bytes.clone(),
            entry.gzip_bytes.clone(),
            entry.br_bytes.clone(),
            entry.etag.clone(),
        ));
    }

    let raw_bytes = match &source_path {
        Some(path) => Bytes::from(std::fs::read(path).ok()?),
        None => Bytes::from_static(embedded?),
    };
    let actual_len = raw_bytes.len();
    let etag = compute_asset_etag(&raw_bytes);
    let gzip_bytes = gzip_compress_best(&raw_bytes)
        .filter(|gz| gz.len() < actual_len)
        .map(Bytes::from);
    let (br_bytes, br_modified) = match source_path.as_deref() {
        Some(path) => load_sibling_br(Some(path), actual_len, modified),
        None => (
            embedded_br
                .filter(|br| !br.is_empty() && br.len() < actual_len)
                .map(Bytes::from_static),
            None,
        ),
    };

    if let Ok(mut guard) = cache.lock() {
        *guard = Some(CachedStaticAsset {
            source_path,
            raw_len: actual_len,
            modified,
            br_modified,
            etag: etag.clone(),
            raw_bytes: raw_bytes.clone(),
            gzip_bytes: gzip_bytes.clone(),
            br_bytes: br_bytes.clone(),
        });
    }
    Some((raw_bytes, gzip_bytes, br_bytes, etag))
}

async fn serve_versioned_asset(
    State(state): State<Arc<GatewayState>>,
    Path((hash, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let active_hash = active_asset_hash(&state);
    if hash != active_hash {
        return StatusCode::NOT_FOUND.into_response();
    }
    match name.as_str() {
        "nsh.js" => serve_nsh_js_with_cache(&state, &headers, CACHE_CONTROL_IMMUTABLE),
        "canban_web.wasm" => serve_wasm_with_cache(state, &headers, CACHE_CONTROL_IMMUTABLE).await,
        "manifest.webmanifest" => serve_rendered_asset(
            &headers,
            state.assets_dir.as_ref(),
            "manifest.webmanifest",
            EMBEDDED_MANIFEST,
            "application/manifest+json; charset=utf-8",
            &active_hash,
            CACHE_CONTROL_IMMUTABLE,
        ),
        "icon.svg" => load_asset(
            state.assets_dir.as_ref(),
            "icon.svg",
            EMBEDDED_ICON_SVG,
            "image/svg+xml",
            CACHE_CONTROL_IMMUTABLE,
        ),
        "apple-touch-icon.png" => load_asset(
            state.assets_dir.as_ref(),
            "apple-touch-icon.png",
            EMBEDDED_APPLE_TOUCH_ICON_PNG,
            "image/png",
            CACHE_CONTROL_IMMUTABLE,
        ),
        "icon-192.png" => load_asset(
            state.assets_dir.as_ref(),
            "icon-192.png",
            EMBEDDED_ICON_192_PNG,
            "image/png",
            CACHE_CONTROL_IMMUTABLE,
        ),
        "icon-512.png" => load_asset(
            state.assets_dir.as_ref(),
            "icon-512.png",
            EMBEDDED_ICON_512_PNG,
            "image/png",
            CACHE_CONTROL_IMMUTABLE,
        ),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_index(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let active_hash = active_asset_hash(&state);
    serve_rendered_asset(
        &headers,
        state.assets_dir.as_ref(),
        "index.html",
        EMBEDDED_INDEX_HTML,
        "text/html; charset=utf-8",
        &active_hash,
        CACHE_CONTROL_NO_CACHE,
    )
}

fn serve_nsh_js_with_cache(
    state: &GatewayState,
    headers: &HeaderMap,
    cache_control: &'static str,
) -> Response {
    let disk_source = state.assets_dir.as_ref().and_then(|dir| {
        let path = dir.join("nsh.js");
        let meta = std::fs::metadata(&path).ok()?;
        meta.is_file()
            .then(|| (path, meta.len() as usize, meta.modified().ok()))
    });
    let (source_path, expected_len, modified, embedded, embedded_br) = match disk_source {
        Some((path, len, mtime)) => (Some(path), len, mtime, None, None),
        None => (
            None,
            EMBEDDED_NSH_JS.len(),
            None,
            Some(EMBEDDED_NSH_JS),
            Some(EMBEDDED_NSH_JS_BR),
        ),
    };
    let (raw_bytes, gzip_bytes, br_bytes, etag) = load_cached_static_asset(
        &state.nsh_js_cache,
        source_path,
        expected_len,
        modified,
        embedded,
        embedded_br,
    )
    .unwrap_or_else(|| {
        let raw = Bytes::from_static(EMBEDDED_NSH_JS);
        let tag = compute_asset_etag(&raw);
        let br = (!EMBEDDED_NSH_JS_BR.is_empty() && EMBEDDED_NSH_JS_BR.len() < raw.len())
            .then(|| Bytes::from_static(EMBEDDED_NSH_JS_BR));
        (raw, None, br, tag)
    });
    build_precompressed_response(
        headers,
        StatusCode::OK,
        "application/javascript; charset=utf-8",
        Some(cache_control),
        Some(&etag),
        raw_bytes,
        gzip_bytes,
        br_bytes,
    )
}

async fn serve_nsh_js(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    serve_nsh_js_with_cache(&state, &headers, CACHE_CONTROL_NO_CACHE)
}

async fn serve_wasm_with_cache(
    state: Arc<GatewayState>,
    headers: &HeaderMap,
    cache_control: &'static str,
) -> Response {
    let Some((path, expected_len, modified)) = find_wasm_path(state.assets_dir.as_ref()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "canban_web.wasm is not available; build canban-web-app for wasm32-unknown-unknown or pass --assets-dir",
        )
            .into_response();
    };
    let expected_br_modified = sibling_br_modified(Some(path.as_path()), expected_len, modified);
    let cached = {
        state.wasm_cache.lock().ok().and_then(|guard| {
            let entry = guard.as_ref()?;
            if entry.source_path.as_ref() == Some(&path)
                && entry.raw_len == expected_len
                && entry.modified == modified
                && entry.br_modified == expected_br_modified
            {
                Some((
                    entry.raw_bytes.clone(),
                    entry.gzip_bytes.clone(),
                    entry.br_bytes.clone(),
                    entry.etag.clone(),
                ))
            } else {
                None
            }
        })
    };
    let asset = match cached {
        Some(hit) => Some(hit),
        None => {
            let inline =
                matches!(&state.backend, GatewayBackend::InProcess(s) if s.inline_workers());
            if inline {
                load_cached_static_asset(
                    &state.wasm_cache,
                    Some(path),
                    expected_len,
                    modified,
                    None,
                    None,
                )
            } else {
                let state_bg = Arc::clone(&state);
                tokio::task::spawn_blocking(move || {
                    load_cached_static_asset(
                        &state_bg.wasm_cache,
                        Some(path),
                        expected_len,
                        modified,
                        None,
                        None,
                    )
                })
                .await
                .ok()
                .flatten()
            }
        }
    };
    match asset {
        Some((raw_bytes, gzip_bytes, br_bytes, etag)) => build_precompressed_response(
            headers,
            StatusCode::OK,
            "application/wasm",
            Some(cache_control),
            Some(&etag),
            raw_bytes,
            gzip_bytes,
            br_bytes,
        ),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "canban_web.wasm is not available; build canban-web-app for wasm32-unknown-unknown or pass --assets-dir",
        )
            .into_response(),
    }
}

async fn serve_wasm(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    serve_wasm_with_cache(state, &headers, CACHE_CONTROL_NO_CACHE).await
}

async fn serve_manifest(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let active_hash = active_asset_hash(&state);
    serve_rendered_asset(
        &headers,
        state.assets_dir.as_ref(),
        "manifest.webmanifest",
        EMBEDDED_MANIFEST,
        "application/manifest+json; charset=utf-8",
        &active_hash,
        CACHE_CONTROL_NO_CACHE,
    )
}

async fn serve_sw_js(State(state): State<Arc<GatewayState>>, headers: HeaderMap) -> Response {
    let active_hash = active_asset_hash(&state);
    serve_rendered_asset(
        &headers,
        state.assets_dir.as_ref(),
        "sw.js",
        EMBEDDED_SW_JS,
        "application/javascript; charset=utf-8",
        &active_hash,
        CACHE_CONTROL_NO_CACHE,
    )
}

async fn serve_icon_svg(State(state): State<Arc<GatewayState>>) -> Response {
    load_asset(
        state.assets_dir.as_ref(),
        "icon.svg",
        EMBEDDED_ICON_SVG,
        "image/svg+xml",
        CACHE_CONTROL_NO_CACHE,
    )
}

async fn serve_apple_touch_icon(State(state): State<Arc<GatewayState>>) -> Response {
    load_asset(
        state.assets_dir.as_ref(),
        "apple-touch-icon.png",
        EMBEDDED_APPLE_TOUCH_ICON_PNG,
        "image/png",
        CACHE_CONTROL_NO_CACHE,
    )
}

async fn serve_favicon(State(state): State<Arc<GatewayState>>) -> Response {
    load_asset(
        state.assets_dir.as_ref(),
        "icon-192.png",
        EMBEDDED_ICON_192_PNG,
        "image/png",
        CACHE_CONTROL_NO_CACHE,
    )
}

async fn serve_icon_192(State(state): State<Arc<GatewayState>>) -> Response {
    load_asset(
        state.assets_dir.as_ref(),
        "icon-192.png",
        EMBEDDED_ICON_192_PNG,
        "image/png",
        CACHE_CONTROL_NO_CACHE,
    )
}

async fn serve_icon_512(State(state): State<Arc<GatewayState>>) -> Response {
    load_asset(
        state.assets_dir.as_ref(),
        "icon-512.png",
        EMBEDDED_ICON_512_PNG,
        "image/png",
        CACHE_CONTROL_NO_CACHE,
    )
}
