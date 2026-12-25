//! Target-independent WebUI client engine (`WebClientEngine`), device/session preferences,
//! typed RPC error classification, deterministic WebSocket connection state machine,
//! startup auth retry machine, and quota-resilient storage coordinator.
//!
//! Compiled on BOTH native (for full-stack DST via `crates/sim/src/web_sim.rs`) and `wasm32`
//! (adapted thinly by `crates/ui/src/backend_web.rs`). Contains ZERO `thread_local!` state
//! and ZERO wall-clock calls.

use crate::backend::BackendEvent;
use anyhow::{Result, ensure};
use canban_types::{
    AppEvent, ChatCacheMergeOutcome, ChatDeltaPatch, ChatHistoryCache, ChatMessage,
    ChatOutboxQueue, ChatSyncPlan, Config, HostSummary, QueuedChatSend, ReconnectCoalescer,
    Snapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeSet, fmt, future::Future, pin::Pin, rc::Rc};
use tokio::sync::Notify;

pub const WEB_DEVICE_PREFS_STORAGE_KEY: &str = "canban_web_prefs_v1";
pub const WEB_SESSION_PREFS_STORAGE_KEY: &str = "canban_web_session_v1";
pub const WEB_CHAT_OUTBOX_STORAGE_KEY: &str = "canban_chat_outbox_v1";
pub const WEB_CHAT_CACHE_STORAGE_KEY: &str = "canban_chat_cache_v1";

pub const WS_INITIAL_RECONNECT_MS: u64 = 500;
pub const WS_MAX_RECONNECT_MS: u64 = 15_000;
pub const WS_PING_PROBE_TIMEOUT_MS: u64 = 2_500;
pub const WS_CLOSE_SESSION_REVOKED: u16 = 4401;

pub const STARTUP_AUTH_INITIAL_BACKOFF_MS: u64 = 500;
pub const STARTUP_AUTH_MAX_BACKOFF_MS: u64 = 8_000;
pub const STARTUP_AUTH_RECONNECT_HINT_MS: u64 = 3_000;

pub const DEFAULT_HTTP_TIMEOUT_MS: u64 = 15_000;
pub const AUTH_HTTP_TIMEOUT_MS: u64 = 10_000;
pub const MAX_IDEMPOTENT_READ_RETRIES: u32 = 2;

pub type WebFuture<T> = Pin<Box<dyn Future<Output = T> + 'static>>;

#[derive(Clone, Debug)]
pub struct WebChatDeltaEvent {
    pub seq: Option<u64>,
    pub thread_id: String,
    pub patch: ChatDeltaPatch,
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

// ============================================================================
// Typed RPC Errors
// ============================================================================

/// Structured WebUI transport & RPC error preventing misclassification of transient
/// HTTP/network failures (e.g. 502/503 proxy bodies containing "not found") as permanent
/// domain errors or session expiration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebRpcError {
    NetworkTimeout(String),
    Offline(String),
    TransientHttp(u16, String),
    Unauthorized(String),
    /// Upstream reverse-proxy / SSO gateway (e.g. Cloudflare Access, Authelia, oauth2-proxy)
    /// intercepted an API request with an auth redirect or HTML login wall.
    ProxyAuthRequired(String),
    PermanentHttp(u16, String),
    RpcDomain(String),
}

impl WebRpcError {
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::NetworkTimeout(_) | Self::Offline(_) | Self::TransientHttp(_, _)
        )
    }

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Unauthorized(_))
    }

    pub fn is_proxy_auth_required(&self) -> bool {
        matches!(self, Self::ProxyAuthRequired(_))
    }

    /// Returns `true` if a chat send receiving this error should be permanently dropped
    /// rather than retried in the outbox.
    pub fn is_permanent_chat_send(&self) -> bool {
        !self.is_transient() && !self.is_unauthorized() && !self.is_proxy_auth_required()
    }

    pub fn from_http_status(status: u16, message: impl Into<String>) -> Self {
        let msg = message.into();
        match status {
            401 => Self::Unauthorized(if msg.is_empty() {
                "Session expired".to_owned()
            } else {
                msg
            }),
            408 | 429 | 500..=599 => Self::TransientHttp(status, msg),
            _ => Self::PermanentHttp(status, msg),
        }
    }
}

impl fmt::Display for WebRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NetworkTimeout(msg) => {
                if msg.trim().is_empty() {
                    write!(f, "Network request timed out")
                } else {
                    write!(f, "Network request timed out: {msg}")
                }
            }
            Self::Offline(msg) => {
                if msg.trim().is_empty() {
                    write!(f, "Offline")
                } else {
                    write!(f, "Offline: {msg}")
                }
            }
            Self::TransientHttp(status, msg) => {
                if msg.trim().is_empty() {
                    write!(f, "HTTP {status}")
                } else {
                    write!(f, "HTTP {status}: {msg}")
                }
            }
            Self::Unauthorized(msg) => {
                if msg.trim().is_empty() {
                    write!(f, "Session expired")
                } else {
                    write!(f, "{msg}")
                }
            }
            Self::ProxyAuthRequired(msg) => {
                if msg.trim().is_empty() {
                    write!(f, "Gateway sign-in required")
                } else {
                    write!(f, "{msg}")
                }
            }
            Self::PermanentHttp(status, msg) => {
                if msg.trim().is_empty() {
                    write!(f, "HTTP {status}")
                } else {
                    write!(f, "HTTP {status}: {msg}")
                }
            }
            Self::RpcDomain(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for WebRpcError {}

pub fn extract_http_error_message(val: &Value, status: u16) -> String {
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

/// Returns `true` for read-only idempotent RPC methods that are safe to auto-retry
/// quickly on transient network/5xx errors.
pub fn is_idempotent_read_method(method: &str) -> bool {
    if matches!(
        method,
        "app.state"
            | "app.ping"
            | "runtime.state"
            | "config.get"
            | "profile.presets"
            | "diagnostics.status"
            | "usage.status"
            | "usage.state"
            | "chat.threads.list"
            | "chat.messages.list"
            | "action.list"
            | "timeline.list"
            | "acp.runtimes.list"
            | "acp.commands.list"
            | "git.compare"
            | "git.diff"
            | "git.status"
            | "web.push.status"
            | "web.push.vapid_public_key"
    ) {
        return true;
    }
    method.ends_with(".list")
        || method.ends_with(".get")
        || method.ends_with(".status")
        || method.starts_with("diff.")
        || method.starts_with("overview.")
        || method.starts_with("activity.")
}

// ============================================================================
// Device-Local + Session-Scoped Web Preferences
// ============================================================================

fn default_theme_id() -> String {
    canban_themes::DEFAULT.to_owned()
}

fn default_notification_sound() -> bool {
    true
}

/// Device-local preferences persisted under `canban_web_prefs_v1`.
/// Preserved across logout, 401, and paired session switches.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceWebPrefs {
    #[serde(default = "default_theme_id")]
    pub theme: String,
    #[serde(default = "default_notification_sound")]
    pub notification_sound: bool,
}

impl Default for DeviceWebPrefs {
    fn default() -> Self {
        Self {
            theme: default_theme_id(),
            notification_sound: true,
        }
    }
}

/// Session-scoped preferences persisted under `canban_web_session_v1`.
/// Cleared on logout, 401, or paired session switch.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionWebPrefs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_project: Option<String>,
}

/// Validates a `last_project` ID with the exact same rules as `ClientPreferencesStore`:
/// - Non-empty, `<= 512` bytes, no control characters.
/// - Unqualified local IDs or properly formed `host::<host_id>::<raw_id>` where `host_id != "local"`
///   and `raw_id` is non-empty and not nested-qualified.
pub fn validate_last_project_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control),
        "Invalid last_project ID"
    );
    if id.starts_with(canban_types::QUALIFIED_HOST_PREFIX) {
        let valid_qualified =
            canban_types::split_qualified_host_id(id).is_some_and(|(host_id, raw_id)| {
                !host_id.is_empty()
                    && host_id != "local"
                    && !raw_id.is_empty()
                    && canban_types::split_qualified_host_id(raw_id).is_none()
            });
        ensure!(valid_qualified, "Invalid remote last_project ID");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPrefsConfigureResult {
    pub state: Value,
    pub device_changed: bool,
    pub session_changed: bool,
    pub theme_changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebPreferences {
    pub device: DeviceWebPrefs,
    pub session: SessionWebPrefs,
}

impl WebPreferences {
    pub fn new(session_id: Option<String>) -> Self {
        Self {
            device: DeviceWebPrefs::default(),
            session: SessionWebPrefs {
                session_id,
                last_project: None,
            },
        }
    }

    /// Lossily restores preferences from raw storage strings. Corrupt JSON or invalid
    /// themes/project IDs recover cleanly to defaults without panicking.
    pub fn from_storage_lossy(
        device_raw: Option<&str>,
        session_raw: Option<&str>,
        expected_session_id: Option<&str>,
    ) -> Self {
        let mut device = device_raw
            .and_then(|raw| serde_json::from_str::<DeviceWebPrefs>(raw).ok())
            .unwrap_or_default();
        device.theme = canban_themes::resolve(&device.theme).id.to_owned();

        let session =
            match session_raw.and_then(|raw| serde_json::from_str::<SessionWebPrefs>(raw).ok()) {
                Some(mut parsed) => {
                    let matches_session = match (&parsed.session_id, expected_session_id) {
                        (Some(stored), Some(expected)) => stored == expected,
                        (None, Some(_)) => true,
                        (_, None) => false,
                    };
                    if !matches_session {
                        SessionWebPrefs {
                            session_id: expected_session_id.map(str::to_owned),
                            last_project: None,
                        }
                    } else {
                        if let Some(lp) = &parsed.last_project
                            && validate_last_project_id(lp).is_err()
                        {
                            parsed.last_project = None;
                        }
                        if parsed.session_id.is_none() {
                            parsed.session_id = expected_session_id.map(str::to_owned);
                        }
                        parsed
                    }
                }
                None => SessionWebPrefs {
                    session_id: expected_session_id.map(str::to_owned),
                    last_project: None,
                },
            };

        Self { device, session }
    }

    pub fn device_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.device)
    }

    pub fn session_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.session)
    }

    pub fn theme_sync_payload(&self) -> Value {
        let theme = canban_themes::resolve(&self.device.theme);
        let chrome = theme.chrome();
        json!({
            "theme": theme.id,
            "bg": format!("#{:06x}", chrome[0]),
            "surface": format!("#{:06x}", chrome[1]),
            "text": format!("#{:06x}", chrome[3]),
            "accent": format!("#{:06x}", chrome[6]),
            "dark": !theme.is_light(),
        })
    }

    /// Produces a `utilities.state` JSON response matching `ClientPreferencesStore::state()`.
    pub fn utilities_state_json(&self) -> Value {
        let mut prefs = serde_json::Map::new();
        prefs.insert("theme".to_owned(), json!(self.device.theme));
        if !self.device.notification_sound {
            prefs.insert("notification_sound".to_owned(), json!(false));
        }
        if let Some(lp) = &self.session.last_project {
            prefs.insert("last_project".to_owned(), json!(lp));
        }
        json!({
            "preferences": Value::Object(prefs),
            "awake": false,
            "awake_machine": "web",
            "awake_scope": "client",
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
        })
    }

    /// Validates and applies a `utilities.configure` patch locally without touching host config.
    pub fn configure(&mut self, p: &Value) -> Result<WebPrefsConfigureResult> {
        ensure!(
            p["execution"].is_null(),
            "Desktop utilities require a user action"
        );
        ensure!(
            p.get("board_filter").is_some()
                || p.get("theme").is_some()
                || p.get("last_project").is_some()
                || p.get("notification_sound").is_some()
                || p.get("terminal_font_family").is_some()
                || p.get("terminal_font_size").is_some(),
            "board_filter, theme, last_project, notification_sound, terminal_font_family or terminal_font_size required"
        );
        if let Some(sound) = p.get("notification_sound") {
            ensure!(sound.is_boolean(), "notification_sound must be a boolean");
        }
        if let Some(theme) = p.get("theme") {
            ensure!(
                theme
                    .as_str()
                    .is_some_and(|t| canban_themes::find(t).is_some()),
                "Unknown theme"
            );
        }
        if let Some(project) = p.get("last_project") {
            ensure!(
                project.is_null() || project.is_string(),
                "last_project must be a Project ID or null"
            );
            if let Some(id) = project.as_str() {
                validate_last_project_id(id)?;
            }
        }

        let prev_device = self.device.clone();
        let prev_session = self.session.clone();

        if let Some(sound) = p.get("notification_sound").and_then(Value::as_bool) {
            self.device.notification_sound = sound;
        }
        if let Some(theme) = p.get("theme").and_then(Value::as_str) {
            self.device.theme = theme.to_owned();
        }
        if let Some(project) = p.get("last_project") {
            self.session.last_project = project.as_str().map(str::to_owned);
        }

        let device_changed = self.device != prev_device;
        let session_changed = self.session != prev_session;
        let theme_changed = self.device.theme != prev_device.theme;

        Ok(WebPrefsConfigureResult {
            state: self.utilities_state_json(),
            device_changed,
            session_changed,
            theme_changed,
        })
    }

    /// Updates session scope on login, logout, 401, or session switch.
    /// Returns `true` if session preferences were cleared or modified.
    /// Always preserves `device` preferences (`theme`, `notification_sound`).
    pub fn on_session_change(&mut self, next_session_id: Option<String>) -> bool {
        let should_clear = match (&self.session.session_id, &next_session_id) {
            (_, None) => true,
            (Some(cur), Some(next)) if cur != next => true,
            _ => false,
        };
        if should_clear {
            let had_session_data =
                self.session.last_project.is_some() || self.session.session_id != next_session_id;
            self.session.session_id = next_session_id;
            self.session.last_project = None;
            had_session_data
        } else if self.session.session_id.is_none() && next_session_id.is_some() {
            self.session.session_id = next_session_id;
            false
        } else {
            false
        }
    }
}

// ============================================================================
// Deterministic WebSocket Connection Machine
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsAction {
    Connect { socket_gen: u64, path: String },
    CloseSocket { socket_gen: u64 },
    SendPing { socket_gen: u64 },
    SchedulePingTimeout { probe_gen: u64, delay_ms: u64 },
    ScheduleReconnect { timer_gen: u64, delay_ms: u64 },
    ScheduleBannerGrace { timer_gen: u64, delay_ms: u64 },
    CheckAuthSession,
    TriggerProxyReauth,
    SessionRevoked,
    SendPresence,
    SetOutboxOffline(bool),
    OutboxOnReconnect { now_ms: u64 },
    FlushOutbox,
    Resync,
}

#[derive(Clone, Debug)]
pub struct WsConnectionMachine {
    authenticated: bool,
    wanted: bool,
    online: bool,
    connected: bool,
    had_open: bool,
    had_disconnect: bool,
    active_socket_gen: u64,
    attempt_failed_gen: Option<u64>,
    reconnect_ms: u64,
    reconnect_scheduled: bool,
    reconnect_timer_gen: u64,
    next_retry_at_ms: Option<u64>,
    banner_timer_gen: u64,
    banner_visible: bool,
    auth_checking: bool,
    proxy_auth_required: bool,
    coalescer: ReconnectCoalescer,
    last_ws_seq: Option<u64>,
    seq_at_disconnect: Option<u64>,
    reconnect_epoch: u64,
    ping_probe_gen: u64,
    pending_ping_probe: Option<(u64, u64, u64)>, // (probe_gen, socket_gen, deadline_ms)
}

impl Default for WsConnectionMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl WsConnectionMachine {
    pub fn new() -> Self {
        Self {
            authenticated: false,
            wanted: false,
            online: true,
            connected: false,
            had_open: false,
            had_disconnect: false,
            active_socket_gen: 0,
            attempt_failed_gen: None,
            reconnect_ms: WS_INITIAL_RECONNECT_MS,
            reconnect_scheduled: false,
            reconnect_timer_gen: 0,
            next_retry_at_ms: None,
            banner_timer_gen: 0,
            banner_visible: false,
            auth_checking: false,
            proxy_auth_required: false,
            coalescer: ReconnectCoalescer::default(),
            last_ws_seq: None,
            seq_at_disconnect: None,
            reconnect_epoch: 0,
            ping_probe_gen: 0,
            pending_ping_probe: None,
        }
    }

    pub fn set_authenticated(&mut self, authenticated: bool) {
        self.authenticated = authenticated;
        if !authenticated {
            self.wanted = false;
            self.connected = false;
            self.pending_ping_probe = None;
            self.auth_checking = false;
            self.proxy_auth_required = false;
            self.banner_visible = false;
            self.reconnect_scheduled = false;
            self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
            self.next_retry_at_ms = None;
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn is_wanted(&self) -> bool {
        self.wanted
    }

    pub fn is_online(&self) -> bool {
        self.online
    }

    pub fn had_disconnect(&self) -> bool {
        self.had_disconnect
    }

    pub fn has_attempt_failed(&self) -> bool {
        self.attempt_failed_gen.is_some()
    }

    pub fn is_ping_probe_pending(&self) -> bool {
        self.pending_ping_probe.is_some()
    }

    pub fn state(&self) -> WsConnectionState {
        if self.connected {
            WsConnectionState::Connected
        } else if self.authenticated && self.wanted && !self.proxy_auth_required {
            WsConnectionState::Reconnecting
        } else {
            WsConnectionState::Disconnected
        }
    }

    pub fn proxy_auth_required(&self) -> bool {
        self.proxy_auth_required
    }

    pub fn clear_proxy_auth_required(&mut self) {
        self.proxy_auth_required = false;
    }

    pub fn on_proxy_auth_required(&mut self) -> Vec<WsAction> {
        self.proxy_auth_required = true;
        self.connected = false;
        self.pending_ping_probe = None;
        self.auth_checking = false;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;
        self.banner_timer_gen = self.banner_timer_gen.wrapping_add(1);
        if self.authenticated && self.wanted {
            self.banner_visible = true;
        }
        Vec::new()
    }

    pub fn force_close_for_proxy_auth(&mut self) -> Vec<WsAction> {
        let prev_gen = self.active_socket_gen;
        let _ = self.on_proxy_auth_required();
        self.active_socket_gen = self.active_socket_gen.wrapping_add(1);
        vec![WsAction::CloseSocket {
            socket_gen: prev_gen,
        }]
    }

    pub fn banner_visible(&self) -> bool {
        self.banner_visible
    }

    pub fn reconnect_epoch(&self) -> u64 {
        self.reconnect_epoch
    }

    pub fn active_socket_gen(&self) -> u64 {
        self.active_socket_gen
    }

    pub fn next_retry_at_ms(&self) -> Option<u64> {
        self.next_retry_at_ms
    }

    pub fn ping_probe_deadline_ms(&self) -> Option<u64> {
        self.pending_ping_probe.map(|(_, _, deadline)| deadline)
    }

    pub fn pending_ping_probe_gen(&self) -> Option<u64> {
        self.pending_ping_probe.map(|(pgen, _, _)| pgen)
    }

    pub fn last_ws_seq(&self) -> Option<u64> {
        self.last_ws_seq
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.coalescer.consecutive_failures()
    }

    pub fn on_ws_event_seq(&mut self, seq: u64) {
        self.last_ws_seq = Some(self.last_ws_seq.map_or(seq, |prev| prev.max(seq)));
    }

    pub fn mark_resynced(&mut self, now_ms: u64) {
        self.coalescer.mark_resynced(now_ms);
    }

    pub fn clear_seq_state(&mut self) {
        self.last_ws_seq = None;
        self.seq_at_disconnect = None;
    }

    fn spawn_connect(&mut self) -> WsAction {
        self.active_socket_gen = self.active_socket_gen.wrapping_add(1).max(1);
        self.attempt_failed_gen = None;
        self.pending_ping_probe = None;
        self.connected = false;
        WsAction::Connect {
            socket_gen: self.active_socket_gen,
            path: "/api/events".to_owned(),
        }
    }

    pub fn connect(&mut self) -> Vec<WsAction> {
        let mut actions = Vec::new();
        self.wanted = true;
        self.reconnect_ms = WS_INITIAL_RECONNECT_MS;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;
        if !self.authenticated || !self.online {
            return actions;
        }
        actions.push(self.spawn_connect());
        actions
    }

    pub fn disconnect(&mut self) -> Vec<WsAction> {
        let prev_gen = self.active_socket_gen;
        self.wanted = false;
        self.connected = false;
        self.had_disconnect = false;
        self.attempt_failed_gen = None;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;
        self.banner_timer_gen = self.banner_timer_gen.wrapping_add(1);
        self.banner_visible = false;
        self.auth_checking = false;
        self.proxy_auth_required = false;
        self.pending_ping_probe = None;
        self.coalescer = ReconnectCoalescer::default();
        self.seq_at_disconnect = None;
        self.active_socket_gen = self.active_socket_gen.wrapping_add(1);
        vec![WsAction::CloseSocket {
            socket_gen: prev_gen,
        }]
    }

    pub fn reconnect_now(&mut self) -> Vec<WsAction> {
        if !self.authenticated {
            return Vec::new();
        }
        if self.proxy_auth_required {
            return vec![WsAction::TriggerProxyReauth];
        }
        self.wanted = true;
        self.reconnect_ms = WS_INITIAL_RECONNECT_MS;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;
        if self.connected {
            vec![WsAction::Resync]
        } else if self.online {
            vec![self.spawn_connect()]
        } else {
            Vec::new()
        }
    }

    pub fn on_ws_open(&mut self, socket_gen: u64, now_ms: u64) -> Vec<WsAction> {
        if socket_gen != self.active_socket_gen {
            return Vec::new();
        }
        self.connected = true;
        self.proxy_auth_required = false;
        self.attempt_failed_gen = None;
        self.reconnect_ms = WS_INITIAL_RECONNECT_MS;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;
        self.banner_timer_gen = self.banner_timer_gen.wrapping_add(1);
        self.banner_visible = false;
        self.pending_ping_probe = None;
        self.coalescer.on_connected(now_ms);

        let is_recovery = self.had_open || self.had_disconnect;
        let seq_advanced = match (self.seq_at_disconnect, self.last_ws_seq) {
            (Some(before), Some(cur)) => cur > before,
            _ => false,
        };
        self.had_open = true;
        self.had_disconnect = false;
        self.seq_at_disconnect = None;
        if is_recovery {
            self.reconnect_epoch = self.reconnect_epoch.saturating_add(1);
        }

        let mut actions = vec![
            WsAction::SendPresence,
            WsAction::OutboxOnReconnect { now_ms },
        ];
        if is_recovery
            && self
                .coalescer
                .should_resync_on_reconnect(now_ms, seq_advanced)
        {
            actions.push(WsAction::Resync);
        }
        actions
    }

    pub fn on_ws_closed(
        &mut self,
        socket_gen: u64,
        close_code: Option<u16>,
        now_ms: u64,
    ) -> Vec<WsAction> {
        if socket_gen != self.active_socket_gen {
            return Vec::new();
        }
        // Explicit server revocation close code `4401` ALWAYS forces immediate logout,
        // even if a browser `error` event already fired for this `socket_gen`.
        if close_code == Some(WS_CLOSE_SESSION_REVOKED) {
            self.authenticated = false;
            self.wanted = false;
            self.connected = false;
            self.pending_ping_probe = None;
            self.banner_visible = false;
            self.reconnect_scheduled = false;
            self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
            self.next_retry_at_ms = None;
            self.auth_checking = false;
            return vec![WsAction::SessionRevoked];
        }
        self.handle_transient_socket_failure(socket_gen, now_ms)
    }

    pub fn on_ws_error(&mut self, socket_gen: u64, now_ms: u64) -> Vec<WsAction> {
        if socket_gen != self.active_socket_gen {
            return Vec::new();
        }
        self.handle_transient_socket_failure(socket_gen, now_ms)
    }

    fn handle_transient_socket_failure(&mut self, socket_gen: u64, now_ms: u64) -> Vec<WsAction> {
        // Dedup browser `error` + `closed` pair for the same `socket_gen`.
        if self.attempt_failed_gen == Some(socket_gen) {
            return Vec::new();
        }
        self.attempt_failed_gen = Some(socket_gen);
        self.connected = false;
        self.had_disconnect = true;
        self.pending_ping_probe = None;
        if self.seq_at_disconnect.is_none() {
            self.seq_at_disconnect = self.last_ws_seq;
        }
        self.coalescer.on_disconnect(now_ms);

        let mut actions = Vec::new();
        let active_want = self.authenticated && self.wanted;
        let show_now = active_want && self.coalescer.should_show_banner(now_ms);
        self.banner_visible = show_now;

        if !show_now && active_want {
            let delay = self
                .coalescer
                .disconnected_since_ms()
                .map(|since| {
                    since
                        .saturating_add(self.coalescer.banner_grace_ms)
                        .saturating_sub(now_ms)
                })
                .unwrap_or(self.coalescer.banner_grace_ms)
                .max(1);
            self.banner_timer_gen = self.banner_timer_gen.wrapping_add(1);
            actions.push(WsAction::ScheduleBannerGrace {
                timer_gen: self.banner_timer_gen,
                delay_ms: delay,
            });
        }

        if !active_want || !self.online {
            return actions;
        }

        if !self.auth_checking {
            self.auth_checking = true;
            actions.push(WsAction::CheckAuthSession);
        } else if let Some(act) = self.schedule_reconnect_action(now_ms) {
            actions.push(act);
        }
        actions
    }

    /// Invoked after `WsAction::CheckAuthSession` finishes.
    pub fn on_auth_check_complete(
        &mut self,
        res: &Result<WebSessionStatus, WebRpcError>,
        now_ms: u64,
    ) -> Vec<WsAction> {
        self.auth_checking = false;
        match res {
            Ok(session) if !session.authenticated => {
                self.set_authenticated(false);
                vec![WsAction::SessionRevoked]
            }
            Err(WebRpcError::Unauthorized(_)) => {
                self.set_authenticated(false);
                vec![WsAction::SessionRevoked]
            }
            Err(WebRpcError::ProxyAuthRequired(_)) => self.on_proxy_auth_required(),
            Ok(_) => {
                let was_proxy_blocked = self.proxy_auth_required;
                self.proxy_auth_required = false;
                if was_proxy_blocked && self.wanted && self.online && !self.connected {
                    self.reconnect_ms = WS_INITIAL_RECONNECT_MS;
                    self.reconnect_scheduled = false;
                    self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
                    self.next_retry_at_ms = None;
                    return vec![self.spawn_connect()];
                }
                if let Some(act) = self.schedule_reconnect_action(now_ms) {
                    vec![act]
                } else {
                    Vec::new()
                }
            }
            _ => {
                if self.proxy_auth_required {
                    return Vec::new();
                }
                // Transient backend/network failure -> schedule reconnect.
                if let Some(act) = self.schedule_reconnect_action(now_ms) {
                    vec![act]
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn schedule_reconnect_action(&mut self, now_ms: u64) -> Option<WsAction> {
        if !self.wanted
            || !self.authenticated
            || !self.online
            || self.connected
            || self.reconnect_scheduled
            || self.proxy_auth_required
        {
            return None;
        }
        self.reconnect_scheduled = true;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        let timer_gen = self.reconnect_timer_gen;
        let delay_ms = self.reconnect_ms;
        self.reconnect_ms = delay_ms.saturating_mul(2).min(WS_MAX_RECONNECT_MS);
        self.next_retry_at_ms = Some(now_ms.saturating_add(delay_ms));
        Some(WsAction::ScheduleReconnect {
            timer_gen,
            delay_ms,
        })
    }

    pub fn on_reconnect_timer(&mut self, timer_gen: u64) -> Vec<WsAction> {
        if timer_gen != self.reconnect_timer_gen {
            return Vec::new();
        }
        self.reconnect_scheduled = false;
        self.next_retry_at_ms = None;
        if self.wanted
            && self.authenticated
            && self.online
            && !self.connected
            && !self.proxy_auth_required
        {
            vec![self.spawn_connect()]
        } else {
            Vec::new()
        }
    }

    pub fn on_banner_grace_timer(&mut self, timer_gen: u64, now_ms: u64) -> bool {
        if timer_gen != self.banner_timer_gen {
            return false;
        }
        let should_show = self.authenticated
            && self.wanted
            && !self.connected
            && self.coalescer.should_show_banner(now_ms);
        if should_show {
            self.banner_visible = true;
        }
        should_show
    }

    /// Called when the browser tab/PWA returns to foreground (`visibilitychange` / `pageshow`).
    /// Resets backoff, cancels stale timers, triggers a 2.5s ping probe if currently connected
    /// (to detect half-open zombie mobile sockets), or immediately reconnects if disconnected.
    pub fn on_foreground(&mut self, now_ms: u64) -> Vec<WsAction> {
        if !self.authenticated || !self.wanted {
            return Vec::new();
        }
        self.reconnect_ms = WS_INITIAL_RECONNECT_MS;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;

        if !self.online {
            return Vec::new();
        }

        if self.proxy_auth_required {
            if !self.auth_checking {
                self.auth_checking = true;
                return vec![WsAction::CheckAuthSession];
            }
            return Vec::new();
        }

        if self.connected {
            self.start_ping_probe(now_ms)
        } else {
            vec![self.spawn_connect()]
        }
    }

    fn start_ping_probe(&mut self, now_ms: u64) -> Vec<WsAction> {
        self.start_ping_probe_with_timeout(now_ms, WS_PING_PROBE_TIMEOUT_MS, true)
    }

    /// Initiates a liveness ping probe on the active connected socket with an explicit timeout.
    pub fn start_ping_probe_with_timeout(
        &mut self,
        now_ms: u64,
        timeout_ms: u64,
        include_presence: bool,
    ) -> Vec<WsAction> {
        if !self.authenticated || !self.wanted || !self.connected || !self.online {
            return Vec::new();
        }
        self.ping_probe_gen = self.ping_probe_gen.wrapping_add(1).max(1);
        let probe_gen = self.ping_probe_gen;
        let socket_gen = self.active_socket_gen;
        let delay_ms = timeout_ms.max(1);
        self.pending_ping_probe = Some((probe_gen, socket_gen, now_ms.saturating_add(delay_ms)));
        let mut actions = Vec::with_capacity(3);
        if include_presence {
            actions.push(WsAction::SendPresence);
        }
        actions.push(WsAction::SendPing { socket_gen });
        actions.push(WsAction::SchedulePingTimeout {
            probe_gen,
            delay_ms,
        });
        actions
    }

    /// Handles an incoming `{"type":"pong"}` frame for `socket_gen`.
    pub fn on_ws_pong(&mut self, socket_gen: u64, now_ms: u64) -> Vec<WsAction> {
        self.on_ws_frame_activity(socket_gen, now_ms)
    }

    /// Confirms liveness on receipt of any valid WebSocket frame (`pong` or event) on `socket_gen`,
    /// cancelling any pending ping probe and emitting outbox flush / resync actions if a probe was active.
    pub fn on_ws_frame_activity(&mut self, socket_gen: u64, now_ms: u64) -> Vec<WsAction> {
        if socket_gen != self.active_socket_gen {
            return Vec::new();
        }
        let Some((_, expected_sock, _)) = self.pending_ping_probe else {
            return Vec::new();
        };
        if expected_sock != socket_gen {
            return Vec::new();
        }
        self.pending_ping_probe = None;
        let mut actions = vec![WsAction::FlushOutbox];
        if self.coalescer.should_resync_on_reconnect(now_ms, false) {
            actions.push(WsAction::Resync);
        }
        actions
    }

    /// Handles expiry of a ping probe timeout (`WS_PING_PROBE_TIMEOUT_MS = 2500ms`).
    /// Forces immediate close of the zombie socket and opens a fresh generation.
    pub fn on_ping_timeout(&mut self, probe_gen: u64, now_ms: u64) -> Vec<WsAction> {
        let Some((active_probe, zombie_sock, _)) = self.pending_ping_probe else {
            return Vec::new();
        };
        if active_probe != probe_gen || zombie_sock != self.active_socket_gen {
            return Vec::new();
        }
        self.pending_ping_probe = None;
        self.connected = false;
        self.had_disconnect = true;
        if self.seq_at_disconnect.is_none() {
            self.seq_at_disconnect = self.last_ws_seq;
        }
        self.coalescer.on_disconnect(now_ms);
        self.reconnect_ms = WS_INITIAL_RECONNECT_MS;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;

        let mut actions = vec![WsAction::CloseSocket {
            socket_gen: zombie_sock,
        }];
        if self.authenticated && self.wanted && self.online {
            actions.push(self.spawn_connect());
        }
        actions
    }

    /// Handles browser `online` / `offline` network transitions.
    pub fn on_network_change(&mut self, online: bool, now_ms: u64) -> Vec<WsAction> {
        let prev = self.online;
        self.online = online;
        if !online {
            // Cancel pending backoff timers and pause outbox so offline time burns zero attempts.
            let mut actions = Vec::new();
            self.pending_ping_probe = None;
            if self.connected {
                let prev_gen = self.active_socket_gen;
                self.connected = false;
                self.had_disconnect = true;
                if self.seq_at_disconnect.is_none() {
                    self.seq_at_disconnect = self.last_ws_seq;
                }
                self.coalescer.on_disconnect(now_ms);
                self.active_socket_gen = self.active_socket_gen.wrapping_add(1);
                actions.push(WsAction::CloseSocket {
                    socket_gen: prev_gen,
                });
            }
            self.reconnect_scheduled = false;
            self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
            self.next_retry_at_ms = None;
            self.banner_timer_gen = self.banner_timer_gen.wrapping_add(1);
            self.banner_visible = self.authenticated && self.wanted;
            actions.push(WsAction::SetOutboxOffline(true));
            return actions;
        }

        let mut actions = vec![WsAction::SetOutboxOffline(false)];
        if !self.authenticated || !self.wanted {
            return actions;
        }
        self.reconnect_ms = WS_INITIAL_RECONNECT_MS;
        self.reconnect_scheduled = false;
        self.reconnect_timer_gen = self.reconnect_timer_gen.wrapping_add(1);
        self.next_retry_at_ms = None;

        if self.proxy_auth_required {
            if !self.auth_checking {
                self.auth_checking = true;
                actions.push(WsAction::CheckAuthSession);
            }
            return actions;
        }

        if !self.connected {
            actions.push(self.spawn_connect());
        } else if !prev {
            // Returning online while socket thinks it's still connected (e.g. WiFi->5G):
            // probe liveness immediately.
            actions.extend(self.start_ping_probe(now_ms));
        }
        actions
    }
}

// ============================================================================
// Startup Auth Retry Machine
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupAuthDecision {
    Authenticated(WebSessionStatus),
    Unauthenticated,
    UnauthenticatedWithError(String),
    ProxyAuthRequired(String),
    RetryAfter { delay_ms: u64, show_hint: bool },
}

#[derive(Clone, Debug)]
pub struct StartupAuthMachine {
    started_at_ms: u64,
    backoff_ms: u64,
    attempts: u32,
}

impl StartupAuthMachine {
    pub fn new(now_ms: u64) -> Self {
        Self {
            started_at_ms: now_ms,
            backoff_ms: STARTUP_AUTH_INITIAL_BACKOFF_MS,
            attempts: 0,
        }
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn should_show_reconnecting_hint(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.started_at_ms) >= STARTUP_AUTH_RECONNECT_HINT_MS
    }

    pub fn reset_backoff(&mut self) {
        self.backoff_ms = STARTUP_AUTH_INITIAL_BACKOFF_MS;
    }

    pub fn on_result(
        &mut self,
        result: &Result<WebSessionStatus, WebRpcError>,
        now_ms: u64,
    ) -> StartupAuthDecision {
        self.attempts = self.attempts.saturating_add(1);
        match result {
            Ok(session) if session.authenticated => {
                StartupAuthDecision::Authenticated(session.clone())
            }
            Ok(_) | Err(WebRpcError::Unauthorized(_)) => StartupAuthDecision::Unauthenticated,
            Err(WebRpcError::ProxyAuthRequired(msg)) => {
                StartupAuthDecision::ProxyAuthRequired(msg.clone())
            }
            Err(err) if err.is_transient() => {
                let delay_ms = self.backoff_ms;
                self.backoff_ms = delay_ms.saturating_mul(2).min(STARTUP_AUTH_MAX_BACKOFF_MS);
                let show_hint = self.should_show_reconnecting_hint(now_ms);
                StartupAuthDecision::RetryAfter {
                    delay_ms,
                    show_hint,
                }
            }
            Err(err) => StartupAuthDecision::UnauthenticatedWithError(err.to_string()),
        }
    }
}

// ============================================================================
// Storage & Host Traits
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageWriteError {
    QuotaExceeded,
    Unavailable(String),
}

#[derive(Clone, Debug)]
pub struct WebHttpRequest {
    pub method: String,
    pub path: String,
    pub body: Option<Value>,
    pub timeout_ms: u64,
}

#[derive(Clone, Debug)]
pub struct WebHttpResponse {
    pub status: u16,
    pub body: Value,
}

/// Platform host abstraction implemented by `BrowserWebHost` (`wasm32`) and `SimWebHost` (DST).
pub trait WebHost: Clone + 'static {
    fn http_fetch(&self, req: WebHttpRequest) -> WebFuture<Result<WebHttpResponse, WebRpcError>>;
    fn ws_connect(&self, socket_gen: u64, path: &str);
    fn ws_send(&self, socket_gen: u64, payload: Value) -> bool;
    fn ws_close(&self, socket_gen: u64);
    fn storage_get(&self, key: &str) -> WebFuture<Option<String>>;
    fn storage_set(
        &self,
        key: &str,
        value: Option<String>,
    ) -> WebFuture<Result<(), StorageWriteError>>;
    fn now_ms(&self) -> u64;
    fn tab_id(&self) -> u64 {
        0
    }
    fn is_online(&self) -> bool {
        true
    }
    fn is_foreground(&self) -> bool {
        true
    }
    fn on_theme_sync(&self, _payload: Value) {}
}

#[derive(Serialize, Deserialize)]
pub struct PersistedChatOutbox {
    #[serde(default)]
    pub session_id: Option<String>,
    pub queue: ChatOutboxQueue,
}

// ============================================================================
// Coalesced Storage Coordinator + Full WebClientEngine
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadPhase {
    Unloaded,
    Loading,
    Loaded,
}

/// Coordinates coalesced async storage loading, in-memory delta/outbox merge without
/// clobbering, `QuotaExceeded` priority eviction (`chat_cache` first, preserving `outbox`
/// & `prefs`), lossy corrupt-JSON recovery, and session-switch/401 cleanup.
pub struct WebStorageCoordinator {
    load_phase: LoadPhase,
    load_gen: u64,
    loaded_session: Option<String>,
    device_dirty: bool,
    session_dirty: bool,
    outbox_dirty: bool,
    cache_dirty: bool,
    prefs: WebPreferences,
    outbox: ChatOutboxQueue,
    chat_cache: ChatHistoryCache,
    load_notify: Rc<Notify>,
}

impl WebStorageCoordinator {
    pub fn new() -> Self {
        Self {
            load_phase: LoadPhase::Unloaded,
            load_gen: 0,
            loaded_session: None,
            device_dirty: false,
            session_dirty: false,
            outbox_dirty: false,
            cache_dirty: false,
            prefs: WebPreferences::default(),
            outbox: ChatOutboxQueue::new(),
            chat_cache: ChatHistoryCache::new(None),
            load_notify: Rc::new(Notify::new()),
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.load_phase == LoadPhase::Loaded
    }

    pub fn prefs(&self) -> &WebPreferences {
        &self.prefs
    }

    pub fn prefs_mut(&mut self) -> &mut WebPreferences {
        &mut self.prefs
    }

    pub fn outbox(&self) -> &ChatOutboxQueue {
        &self.outbox
    }

    pub fn outbox_mut(&mut self) -> &mut ChatOutboxQueue {
        &mut self.outbox
    }

    pub fn chat_cache(&self) -> &ChatHistoryCache {
        &self.chat_cache
    }

    pub fn chat_cache_mut(&mut self) -> &mut ChatHistoryCache {
        &mut self.chat_cache
    }

    /// Merges raw storage snapshots into in-memory state WITHOUT clobbering newer in-memory
    /// preferences, outbox items, or chat cache entries.
    pub fn apply_loaded_snapshot(
        &mut self,
        expected_session: Option<&str>,
        device_raw: Option<&str>,
        session_raw: Option<&str>,
        outbox_raw: Option<&str>,
        cache_raw: Option<&str>,
    ) {
        let loaded_prefs =
            WebPreferences::from_storage_lossy(device_raw, session_raw, expected_session);
        if !self.device_dirty {
            self.prefs.device = loaded_prefs.device;
        }
        if !self.session_dirty {
            self.prefs.session = loaded_prefs.session;
        } else if self.prefs.session.session_id.is_none() {
            self.prefs.session.session_id = expected_session.map(str::to_owned);
        }

        // Merge persisted outbox (only if session matches), preserving any newly enqueued
        // in-memory items in FIFO order after persisted ones.
        if let Some(raw) = outbox_raw
            && let Some((stored_session, mut loaded_queue)) =
                serde_json::from_str::<PersistedChatOutbox>(raw)
                    .ok()
                    .map(|p| (p.session_id, p.queue))
                    .or_else(|| ChatOutboxQueue::from_json(raw).ok().map(|q| (None, q)))
        {
            let session_matches = match (&stored_session, expected_session) {
                (Some(a), Some(b)) => a.as_str() == b,
                (None, Some(_)) => true,
                (_, None) => false,
            };
            if session_matches && !loaded_queue.is_empty() {
                let offline = self.outbox.is_offline();
                for item in self.outbox.items().iter().cloned() {
                    loaded_queue.enqueue(item);
                }
                loaded_queue.set_offline(offline);
                self.outbox = loaded_queue;
            }
        }

        // Merge persisted chat cache, preserving any newer in-memory thread entries or deltas.
        if let Some(raw) = cache_raw {
            let mut loaded_cache = ChatHistoryCache::from_json_lossy(raw, expected_session);
            let in_mem = std::mem::replace(
                &mut self.chat_cache,
                ChatHistoryCache::new(expected_session.map(str::to_owned)),
            );
            for (tid, entry) in in_mem.threads {
                let replace = loaded_cache.threads.get(&tid).is_none_or(|existing| {
                    entry.max_sequence > existing.max_sequence
                        || (entry.max_sequence == existing.max_sequence
                            && entry.last_accessed_ms >= existing.last_accessed_ms)
                });
                if replace {
                    loaded_cache.threads.insert(tid, entry);
                }
            }
            self.chat_cache = loaded_cache;
        } else {
            self.chat_cache.session_id = expected_session.map(str::to_owned);
        }

        self.load_phase = LoadPhase::Loaded;
        self.loaded_session = expected_session.map(str::to_owned);
    }

    /// Clears session-scoped data (`chat_cache`, `outbox`, `session_prefs`) while strictly
    /// preserving `device_prefs` (`theme`, `notification_sound`), bumping `load_gen` and
    /// waking any parked storage-load waiters so stale loads cannot corrupt state.
    pub fn clear_session_scoped(&mut self, next_session: Option<String>) {
        self.prefs.on_session_change(next_session.clone());
        let offline = self.outbox.is_offline();
        self.outbox = ChatOutboxQueue::new();
        self.outbox.set_offline(offline);
        self.chat_cache = ChatHistoryCache::new(next_session.clone());
        self.session_dirty = false;
        self.outbox_dirty = false;
        self.cache_dirty = false;
        self.load_phase = LoadPhase::Unloaded;
        self.load_gen = self.load_gen.wrapping_add(1);
        self.loaded_session = next_session;
        self.load_notify.notify_waiters();
    }
}

impl Default for WebStorageCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

struct WebEngineInner {
    authenticated: bool,
    session_id: Option<String>,
    host_name: Option<String>,
    cached_config: Config,
    cached_hosts: Vec<HostSummary>,
    last_state_hash: Option<String>,
    cached_snapshot: Option<Snapshot>,
    last_delta_seq: Option<u64>,
    outbox_key_seq: u64,
    chat_send_trigger_turn: Option<bool>,
    ws: WsConnectionMachine,
    storage: WebStorageCoordinator,
    emitted_events: Vec<BackendEvent>,
    emitted_chat_deltas: Vec<WebChatDeltaEvent>,
}

impl WebEngineInner {
    fn new() -> Self {
        Self {
            authenticated: false,
            session_id: None,
            host_name: None,
            cached_config: Config::default(),
            cached_hosts: Vec::new(),
            last_state_hash: None,
            cached_snapshot: None,
            last_delta_seq: None,
            outbox_key_seq: 0,
            chat_send_trigger_turn: None,
            ws: WsConnectionMachine::new(),
            storage: WebStorageCoordinator::new(),
            emitted_events: Vec::new(),
            emitted_chat_deltas: Vec::new(),
        }
    }

    fn clear_runtime_caches(&mut self) {
        self.last_state_hash = None;
        self.cached_snapshot = None;
        self.cached_config = Config::default();
        self.cached_hosts.clear();
        self.last_delta_seq = None;
        self.ws.clear_seq_state();
    }
}

/// Full target-independent WebUI client engine driving any [`WebHost`] implementation.
#[derive(Clone)]
pub struct WebClientEngine<H: WebHost> {
    host: H,
    inner: Rc<RefCell<WebEngineInner>>,
}

impl<H: WebHost> WebClientEngine<H> {
    pub fn new(host: H) -> Self {
        let mut inner = WebEngineInner::new();
        let online = host.is_online();
        inner.ws.online = online;
        inner.storage.outbox.set_offline(!online);
        Self {
            host,
            inner: Rc::new(RefCell::new(inner)),
        }
    }

    pub fn set_chat_send_trigger_turn(&self, trigger: Option<bool>) {
        self.inner.borrow_mut().chat_send_trigger_turn = trigger;
    }

    pub fn host(&self) -> &H {
        &self.host
    }

    pub fn is_authenticated(&self) -> bool {
        self.inner.borrow().authenticated
    }

    pub fn session_id(&self) -> Option<String> {
        self.inner.borrow().session_id.clone()
    }

    pub fn ws_state(&self) -> WsConnectionState {
        self.inner.borrow().ws.state()
    }

    pub fn ws_banner_visible(&self) -> bool {
        self.inner.borrow().ws.banner_visible()
    }

    pub fn proxy_auth_required(&self) -> bool {
        self.inner.borrow().ws.proxy_auth_required()
    }

    pub fn on_proxy_auth_required(&self) -> Vec<WsAction> {
        self.inner.borrow_mut().ws.on_proxy_auth_required()
    }

    pub fn reconnect_epoch(&self) -> u64 {
        self.inner.borrow().ws.reconnect_epoch()
    }

    pub fn active_socket_gen(&self) -> u64 {
        self.inner.borrow().ws.active_socket_gen()
    }

    pub fn preferences(&self) -> WebPreferences {
        self.inner.borrow().storage.prefs.clone()
    }

    pub fn outbox_len(&self) -> usize {
        self.inner.borrow().storage.outbox.len()
    }

    pub fn outbox_items(&self) -> Vec<QueuedChatSend> {
        self.inner.borrow().storage.outbox.items().to_vec()
    }

    pub fn pending_outbox_for_thread(&self, thread_id: &str) -> Vec<(QueuedChatSend, bool)> {
        let st = self.inner.borrow();
        st.storage
            .outbox
            .pending_for_thread(thread_id)
            .into_iter()
            .map(|i| {
                (
                    i.clone(),
                    st.storage.outbox.is_in_flight(&i.client_request_key),
                )
            })
            .collect()
    }

    pub fn cached_chat_messages(&self, thread_id: &str) -> Vec<ChatMessage> {
        self.inner.borrow().storage.chat_cache.messages(thread_id)
    }

    pub fn cached_config(&self) -> Config {
        self.inner.borrow().cached_config.clone()
    }

    pub fn cached_hosts(&self) -> Vec<HostSummary> {
        self.inner.borrow().cached_hosts.clone()
    }

    pub fn cached_snapshot(&self) -> Option<Snapshot> {
        self.inner.borrow().cached_snapshot.clone()
    }

    pub fn host_name(&self) -> Option<String> {
        self.inner.borrow().host_name.clone()
    }

    pub fn clear_snapshot_hash(&self) {
        let mut st = self.inner.borrow_mut();
        st.last_state_hash = None;
        st.cached_snapshot = None;
    }

    pub fn ws_next_retry_at_ms(&self) -> Option<u64> {
        self.inner.borrow().ws.next_retry_at_ms()
    }

    pub fn ws_is_connected(&self) -> bool {
        self.inner.borrow().ws.is_connected()
    }

    pub fn ws_is_wanted(&self) -> bool {
        self.inner.borrow().ws.is_wanted()
    }

    pub fn ws_is_online(&self) -> bool {
        self.inner.borrow().ws.is_online()
    }

    pub fn ws_had_disconnect(&self) -> bool {
        self.inner.borrow().ws.had_disconnect()
    }

    pub fn ws_attempt_failed(&self) -> bool {
        self.inner.borrow().ws.has_attempt_failed()
    }

    pub fn ws_ping_probe_pending(&self) -> bool {
        self.inner.borrow().ws.is_ping_probe_pending()
    }

    pub fn last_state_hash(&self) -> Option<String> {
        self.inner.borrow().last_state_hash.clone()
    }

    pub fn set_cached_config(&self, config: Config) {
        self.inner.borrow_mut().cached_config = config;
    }

    pub fn set_cached_hosts(&self, hosts: Vec<HostSummary>) {
        self.inner.borrow_mut().cached_hosts = hosts;
    }

    pub fn mark_ws_resynced(&self) {
        let now = self.host.now_ms();
        self.inner.borrow_mut().ws.mark_resynced(now);
    }

    pub fn clear_proxy_auth_required(&self) {
        self.inner.borrow_mut().ws.clear_proxy_auth_required();
    }

    pub fn mark_proxy_auth_required(&self) -> Vec<WsAction> {
        let actions = self.inner.borrow_mut().ws.force_close_for_proxy_auth();
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn send_presence(&self, foreground: bool) {
        let sock_gen = {
            let st = self.inner.borrow();
            st.ws.is_connected().then(|| st.ws.active_socket_gen())
        };
        if let Some(sock_gen) = sock_gen {
            let _ = self.host.ws_send(
                sock_gen,
                json!({
                    "type": "presence",
                    "foreground": foreground,
                }),
            );
        }
    }

    pub fn start_ping_probe_with_timeout(
        &self,
        timeout_ms: u64,
        include_presence: bool,
    ) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.start_ping_probe_with_timeout(
            now,
            timeout_ms,
            include_presence,
        );
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_ws_frame_activity(&self, socket_gen: u64) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self
            .inner
            .borrow_mut()
            .ws
            .on_ws_frame_activity(socket_gen, now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    /// Synchronously updates authentication state and returns `(clear_storage, auth_changed, session_switched)`
    /// so synchronous callers (e.g. WASM event handlers) can spawn async storage cleanup without blocking.
    pub fn set_authenticated_sync(&self, status: &WebSessionStatus) -> (bool, bool, bool) {
        let mut st = self.inner.borrow_mut();
        let next_session = if status.authenticated {
            status.session_id.clone()
        } else {
            None
        };
        let session_switched = st.session_id.is_some() && st.session_id != next_session;
        let auth_changed = !status.authenticated
            || st.authenticated != status.authenticated
            || st.session_id != next_session;
        st.authenticated = status.authenticated;
        st.session_id = next_session.clone();
        st.ws.set_authenticated(status.authenticated);
        if auth_changed {
            st.clear_runtime_caches();
        }
        if let Some(name) = status.host_name.clone().filter(|n| !n.trim().is_empty()) {
            st.host_name = Some(name);
        }
        let clear_storage = if !status.authenticated || session_switched {
            st.storage.clear_session_scoped(next_session);
            true
        } else {
            if st.storage.chat_cache.session_id != st.session_id {
                st.storage.chat_cache.session_id = st.session_id.clone();
            }
            if st.storage.prefs.session.session_id.is_none() && st.session_id.is_some() {
                st.storage.prefs.session.session_id = st.session_id.clone();
            }
            false
        };
        (clear_storage, auth_changed, session_switched)
    }

    /// Synchronously revokes local authentication and disconnects the WebSocket.
    pub fn handle_unauthorized_sync(&self) -> Vec<WsAction> {
        let ws_actions = {
            let mut st = self.inner.borrow_mut();
            st.authenticated = false;
            st.session_id = None;
            st.clear_runtime_caches();
            st.storage.clear_session_scoped(None);
            st.ws.set_authenticated(false);
            st.ws.disconnect()
        };
        self.apply_ws_host_actions(&ws_actions);
        ws_actions
    }

    pub fn decode_snapshot_envelope(
        val: Value,
    ) -> std::result::Result<(Option<Config>, Snapshot), WebRpcError> {
        let config = val
            .get("config")
            .and_then(|c| serde_json::from_value::<Config>(c.clone()).ok());
        let envelope_hash = val
            .get("state_hash")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let snap_val = val.get("snapshot").cloned().unwrap_or(val);
        let mut snapshot: Snapshot = serde_json::from_value(snap_val)
            .map_err(|e| WebRpcError::RpcDomain(format!("decode app.state snapshot: {e}")))?;
        if snapshot.state_hash.is_none() {
            snapshot.state_hash = envelope_hash;
        }
        Ok((config, snapshot))
    }

    pub fn is_storage_loaded(&self) -> bool {
        let st = self.inner.borrow();
        st.storage.is_loaded() && st.storage.loaded_session == st.session_id
    }

    pub fn on_ws_event_seq(&self, seq: u64) {
        self.inner.borrow_mut().ws.on_ws_event_seq(seq);
    }

    pub fn is_duplicate_chat_delta_seq(&self, seq: u64) -> bool {
        let mut st = self.inner.borrow_mut();
        if st.last_delta_seq.is_some_and(|prev| seq <= prev) {
            true
        } else {
            st.last_delta_seq = Some(seq);
            false
        }
    }

    pub fn next_outbox_wakeup_ms(&self) -> Option<u64> {
        let st = self.inner.borrow();
        if !st.authenticated {
            return None;
        }
        st.storage.outbox.next_wakeup_ms()
    }

    pub fn plan_chat_thread_sync(
        &self,
        thread_id: &str,
        server_last_seq: u64,
        open_actions_changed: bool,
        force_full: bool,
    ) -> ChatSyncPlan {
        self.inner.borrow().storage.chat_cache.plan_sync(
            thread_id,
            server_last_seq,
            open_actions_changed,
            force_full,
        )
    }

    pub fn store_chat_full_page_sync(&self, thread_id: &str, messages: Vec<ChatMessage>) -> bool {
        let now = self.host.now_ms();
        let mut st = self.inner.borrow_mut();
        st.storage
            .chat_cache
            .store_full_page(thread_id, messages, now);
        let ready = st.authenticated
            && st.storage.is_loaded()
            && st.storage.loaded_session == st.session_id;
        if !ready {
            st.storage.cache_dirty = true;
        }
        ready
    }

    pub fn merge_chat_incremental_page_sync(
        &self,
        thread_id: &str,
        after_sequence: u64,
        fetched: Vec<ChatMessage>,
    ) -> (ChatCacheMergeOutcome, Vec<ChatMessage>, bool) {
        let now = self.host.now_ms();
        let mut st = self.inner.borrow_mut();
        let outcome =
            st.storage
                .chat_cache
                .merge_incremental_page(thread_id, after_sequence, fetched, now);
        let merged = st.storage.chat_cache.messages(thread_id);
        let merged_ok = matches!(outcome, ChatCacheMergeOutcome::Merged { .. });
        let ready = st.authenticated
            && st.storage.is_loaded()
            && st.storage.loaded_session == st.session_id;
        if merged_ok && !ready {
            st.storage.cache_dirty = true;
        }
        (outcome, merged, merged_ok && ready)
    }

    pub fn prepend_chat_earlier_page_sync(
        &self,
        thread_id: &str,
        fetched: Vec<ChatMessage>,
    ) -> (Vec<ChatMessage>, bool) {
        let now = self.host.now_ms();
        let mut st = self.inner.borrow_mut();
        st.storage
            .chat_cache
            .prepend_earlier_page(thread_id, fetched, now);
        let merged = st.storage.chat_cache.messages(thread_id);
        let ready = st.authenticated
            && st.storage.is_loaded()
            && st.storage.loaded_session == st.session_id;
        if !ready {
            st.storage.cache_dirty = true;
        }
        (merged, ready)
    }

    pub fn apply_cached_chat_delta_sync(
        &self,
        thread_id: &str,
        patch: &ChatDeltaPatch,
    ) -> (bool, bool) {
        let now = self.host.now_ms();
        let should_persist_patch = matches!(patch, ChatDeltaPatch::FullMessage { .. });
        let mut st = self.inner.borrow_mut();
        let applied = st
            .storage
            .chat_cache
            .apply_delta_patch(thread_id, patch, now);
        let ready = st.authenticated
            && st.storage.is_loaded()
            && st.storage.loaded_session == st.session_id;
        if applied && should_persist_patch && !ready {
            st.storage.cache_dirty = true;
        }
        (applied, applied && should_persist_patch && ready)
    }

    pub fn prune_chat_cache_threads_sync(&self, valid_ids: &BTreeSet<String>) -> bool {
        let mut st = self.inner.borrow_mut();
        let before = st.storage.chat_cache.threads.len();
        st.storage.chat_cache.retain_threads(valid_ids);
        let changed = st.storage.chat_cache.threads.len() != before;
        let ready = st.authenticated
            && st.storage.is_loaded()
            && st.storage.loaded_session == st.session_id;
        if changed && !ready {
            st.storage.cache_dirty = true;
        }
        changed && ready
    }

    pub fn enqueue_chat_send_sync(
        &self,
        thread_id: String,
        content: String,
        steer: bool,
    ) -> (String, bool) {
        let now = self.host.now_ms();
        let mut st = self.inner.borrow_mut();
        st.outbox_key_seq = st.outbox_key_seq.wrapping_add(1);
        let key = format!(
            "web-chat:{}:{now}:{}",
            self.host.tab_id(),
            st.outbox_key_seq
        );
        st.storage.outbox.enqueue(QueuedChatSend {
            client_request_key: key.clone(),
            thread_id,
            content,
            steer,
            queued_at_ms: now,
            attempts: 0,
            next_retry_at_ms: now,
            last_error: None,
        });
        let ready = st.storage.is_loaded() && st.storage.loaded_session == st.session_id;
        if !ready {
            st.storage.outbox_dirty = true;
        }
        (key, ready)
    }

    pub async fn persist_outbox_now(&self) {
        self.persist_outbox().await;
    }

    pub async fn persist_chat_cache_now(&self) {
        self.persist_chat_cache().await;
    }

    pub fn reconnect_now(&self) -> Vec<WsAction> {
        let actions = self.inner.borrow_mut().ws.reconnect_now();
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub async fn on_auth_check_complete(
        &self,
        res: &std::result::Result<WebSessionStatus, WebRpcError>,
    ) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.on_auth_check_complete(res, now);
        self.apply_ws_host_actions(&actions);
        if actions.contains(&WsAction::SessionRevoked) {
            self.handle_unauthorized().await;
        }
        actions
    }

    pub fn take_emitted_events(&self) -> Vec<BackendEvent> {
        std::mem::take(&mut self.inner.borrow_mut().emitted_events)
    }

    pub fn take_emitted_chat_deltas(&self) -> Vec<WebChatDeltaEvent> {
        std::mem::take(&mut self.inner.borrow_mut().emitted_chat_deltas)
    }

    /// Coalesced async load of all storage keys (`device_prefs`, `session_prefs`, `outbox`,
    /// `chat_cache`). Multiple concurrent callers coalesce onto a single storage read batch,
    /// fenced by monotonic `load_gen` so concurrent session switches or `401` invalidations
    /// can never let a stale load corrupt or overwrite active state.
    pub async fn ensure_storage_loaded(&self) {
        loop {
            let (phase, notify, expected_session, my_gen) = {
                let mut st = self.inner.borrow_mut();
                let current_session = st.session_id.clone();
                if st.storage.load_phase == LoadPhase::Loaded
                    && st.storage.loaded_session == current_session
                {
                    return;
                }
                if st.storage.load_phase == LoadPhase::Loading {
                    (
                        LoadPhase::Loading,
                        Rc::clone(&st.storage.load_notify),
                        current_session,
                        st.storage.load_gen,
                    )
                } else {
                    st.storage.load_gen = st.storage.load_gen.wrapping_add(1);
                    st.storage.load_phase = LoadPhase::Loading;
                    (
                        LoadPhase::Unloaded,
                        Rc::clone(&st.storage.load_notify),
                        current_session,
                        st.storage.load_gen,
                    )
                }
            };

            if phase == LoadPhase::Loading {
                notify.notified().await;
                continue;
            }

            let device_raw = self.host.storage_get(WEB_DEVICE_PREFS_STORAGE_KEY).await;
            let session_raw = self.host.storage_get(WEB_SESSION_PREFS_STORAGE_KEY).await;
            let outbox_raw = self.host.storage_get(WEB_CHAT_OUTBOX_STORAGE_KEY).await;
            let cache_raw = self.host.storage_get(WEB_CHAT_CACHE_STORAGE_KEY).await;

            let (theme_payload, needs_persist_outbox, needs_persist_cache, needs_persist_session) = {
                let mut st = self.inner.borrow_mut();
                if st.storage.load_gen != my_gen {
                    // Superseded by a concurrent `handle_unauthorized` or session switch:
                    // do NOT touch `load_phase` because the newer generation owns it.
                    continue;
                }
                if st.session_id != expected_session {
                    // Session changed while loading; release lock and retry under the new session.
                    st.storage.load_phase = LoadPhase::Unloaded;
                    notify.notify_waiters();
                    continue;
                }
                st.storage.apply_loaded_snapshot(
                    expected_session.as_deref(),
                    device_raw.as_deref(),
                    session_raw.as_deref(),
                    outbox_raw.as_deref(),
                    cache_raw.as_deref(),
                );
                let persist_outbox = st.authenticated && st.storage.outbox_dirty;
                let persist_session = st.authenticated && st.storage.session_dirty;
                let persist_cache = st.authenticated && st.storage.cache_dirty;
                st.storage.outbox_dirty = false;
                st.storage.session_dirty = false;
                st.storage.cache_dirty = false;
                (
                    st.storage.prefs.theme_sync_payload(),
                    persist_outbox,
                    persist_cache,
                    persist_session,
                )
            };

            self.host.on_theme_sync(theme_payload);
            notify.notify_waiters();

            if needs_persist_session {
                self.persist_session_prefs().await;
            }
            if needs_persist_outbox {
                self.persist_outbox().await;
            }
            if needs_persist_cache {
                self.persist_chat_cache().await;
            }
            return;
        }
    }

    async fn persist_device_prefs(&self) {
        let payload = {
            let st = self.inner.borrow();
            st.storage.prefs.device_json().ok()
        };
        let Some(raw) = payload else {
            return;
        };
        if let Err(StorageWriteError::QuotaExceeded) = self
            .host
            .storage_set(WEB_DEVICE_PREFS_STORAGE_KEY, Some(raw.clone()))
            .await
        {
            self.evict_chat_cache_for_quota().await;
            let _ = self
                .host
                .storage_set(WEB_DEVICE_PREFS_STORAGE_KEY, Some(raw))
                .await;
        }
    }

    async fn persist_session_prefs(&self) {
        let payload = {
            let st = self.inner.borrow();
            if st.storage.prefs.session.last_project.is_none()
                && st.storage.prefs.session.session_id.is_none()
            {
                None
            } else {
                st.storage.prefs.session_json().ok()
            }
        };
        if let Err(StorageWriteError::QuotaExceeded) = self
            .host
            .storage_set(WEB_SESSION_PREFS_STORAGE_KEY, payload.clone())
            .await
        {
            self.evict_chat_cache_for_quota().await;
            let _ = self
                .host
                .storage_set(WEB_SESSION_PREFS_STORAGE_KEY, payload)
                .await;
        }
    }

    async fn persist_outbox(&self) {
        let payload = {
            let st = self.inner.borrow();
            if st.storage.outbox.is_empty() {
                None
            } else {
                let wrapped = PersistedChatOutbox {
                    session_id: st.session_id.clone(),
                    queue: st.storage.outbox.clone(),
                };
                serde_json::to_string(&wrapped).ok()
            }
        };
        if let Err(StorageWriteError::QuotaExceeded) = self
            .host
            .storage_set(WEB_CHAT_OUTBOX_STORAGE_KEY, payload.clone())
            .await
        {
            self.evict_chat_cache_for_quota().await;
            let _ = self
                .host
                .storage_set(WEB_CHAT_OUTBOX_STORAGE_KEY, payload)
                .await;
        }
    }

    async fn persist_chat_cache(&self) {
        loop {
            let payload = {
                let mut st = self.inner.borrow_mut();
                if st.storage.chat_cache.threads.is_empty() {
                    None
                } else {
                    Some(st.storage.chat_cache.to_json_bounded())
                }
            };
            match self
                .host
                .storage_set(WEB_CHAT_CACHE_STORAGE_KEY, payload)
                .await
            {
                Ok(()) => return,
                Err(StorageWriteError::QuotaExceeded) => {
                    // Evict oldest half of threads from chat_cache; never touch outbox or prefs.
                    let remaining = {
                        let mut st = self.inner.borrow_mut();
                        let len = st.storage.chat_cache.threads.len();
                        if len <= 1 {
                            st.storage.chat_cache.threads.clear();
                            0
                        } else {
                            let evict_count = (len / 2).max(1);
                            let mut by_age: Vec<(u64, String)> = st
                                .storage
                                .chat_cache
                                .threads
                                .iter()
                                .map(|(tid, e)| (e.last_accessed_ms, tid.clone()))
                                .collect();
                            by_age.sort();
                            for (_, tid) in by_age.into_iter().take(evict_count) {
                                st.storage.chat_cache.threads.remove(&tid);
                            }
                            st.storage.chat_cache.threads.len()
                        }
                    };
                    if remaining == 0 {
                        let _ = self
                            .host
                            .storage_set(WEB_CHAT_CACHE_STORAGE_KEY, None)
                            .await;
                        return;
                    }
                }
                Err(StorageWriteError::Unavailable(_)) => return,
            }
        }
    }

    async fn evict_chat_cache_for_quota(&self) {
        {
            let mut st = self.inner.borrow_mut();
            st.storage.chat_cache.threads.clear();
        }
        let _ = self
            .host
            .storage_set(WEB_CHAT_CACHE_STORAGE_KEY, None)
            .await;
    }

    async fn clear_session_storage(&self) {
        let _ = self
            .host
            .storage_set(WEB_SESSION_PREFS_STORAGE_KEY, None)
            .await;
        let _ = self
            .host
            .storage_set(WEB_CHAT_OUTBOX_STORAGE_KEY, None)
            .await;
        let _ = self
            .host
            .storage_set(WEB_CHAT_CACHE_STORAGE_KEY, None)
            .await;
    }

    /// Updates authentication state, clearing session-scoped caches/outbox/last_project
    /// on logout or session switch while preserving device `theme`.
    pub async fn set_authenticated(&self, status: &WebSessionStatus) {
        let clear_storage = {
            let mut st = self.inner.borrow_mut();
            let next_session = if status.authenticated {
                status.session_id.clone()
            } else {
                None
            };
            let session_switched = st.session_id.is_some() && st.session_id != next_session;
            let auth_changed = !status.authenticated
                || st.authenticated != status.authenticated
                || st.session_id != next_session;
            st.authenticated = status.authenticated;
            st.session_id = next_session.clone();
            st.ws.set_authenticated(status.authenticated);
            if auth_changed {
                st.clear_runtime_caches();
            }
            if let Some(name) = status.host_name.clone().filter(|n| !n.trim().is_empty()) {
                st.host_name = Some(name);
            }
            if !status.authenticated || session_switched {
                st.storage.clear_session_scoped(next_session);
                true
            } else {
                if st.storage.chat_cache.session_id != st.session_id {
                    st.storage.chat_cache.session_id = st.session_id.clone();
                }
                if st.storage.prefs.session.session_id.is_none() && st.session_id.is_some() {
                    st.storage.prefs.session.session_id = st.session_id.clone();
                }
                false
            }
        };
        if clear_storage {
            self.clear_session_storage().await;
        }
        if status.authenticated {
            self.ensure_storage_loaded().await;
        }
    }

    pub async fn handle_unauthorized(&self) {
        let ws_actions = {
            let mut st = self.inner.borrow_mut();
            st.authenticated = false;
            st.session_id = None;
            st.clear_runtime_caches();
            st.storage.clear_session_scoped(None);
            st.ws.set_authenticated(false);
            st.ws.disconnect()
        };
        self.clear_session_storage().await;
        self.apply_ws_host_actions(&ws_actions);
    }

    pub async fn auth_session(&self) -> std::result::Result<WebSessionStatus, WebRpcError> {
        let resp = self
            .host
            .http_fetch(WebHttpRequest {
                method: "GET".to_owned(),
                path: "/api/auth/session".to_owned(),
                body: None,
                timeout_ms: AUTH_HTTP_TIMEOUT_MS,
            })
            .await?;
        if !(200..300).contains(&resp.status) {
            let msg = extract_http_error_message(&resp.body, resp.status);
            if resp.status == 401 {
                let unauth = WebSessionStatus::default();
                self.set_authenticated(&unauth).await;
                return Ok(unauth);
            }
            return Err(WebRpcError::from_http_status(resp.status, msg));
        }
        let session: WebSessionStatus = serde_json::from_value(resp.body)
            .map_err(|e| WebRpcError::RpcDomain(format!("decode /api/auth/session: {e}")))?;
        self.set_authenticated(&session).await;
        Ok(session)
    }

    pub async fn auth_pair(
        &self,
        code: &str,
        device_label: &str,
    ) -> std::result::Result<WebSessionStatus, WebRpcError> {
        let resp = self
            .host
            .http_fetch(WebHttpRequest {
                method: "POST".to_owned(),
                path: "/api/auth/pair".to_owned(),
                body: Some(json!({
                    "code": code.trim(),
                    "device_label": device_label,
                })),
                timeout_ms: AUTH_HTTP_TIMEOUT_MS,
            })
            .await?;
        if !(200..300).contains(&resp.status) {
            let msg = extract_http_error_message(&resp.body, resp.status);
            return Err(WebRpcError::from_http_status(resp.status, msg));
        }
        let session: WebSessionStatus = serde_json::from_value(resp.body)
            .map_err(|e| WebRpcError::RpcDomain(format!("decode /api/auth/pair: {e}")))?;
        self.set_authenticated(&session).await;
        Ok(session)
    }

    pub async fn auth_logout(&self) {
        let _ = self
            .host
            .http_fetch(WebHttpRequest {
                method: "POST".to_owned(),
                path: "/api/auth/logout".to_owned(),
                body: Some(json!({})),
                timeout_ms: AUTH_HTTP_TIMEOUT_MS,
            })
            .await;
        self.handle_unauthorized().await;
    }

    /// Calls `utilities.state` locally after awaiting coalesced storage load.
    pub async fn local_utilities_state(&self) -> Value {
        self.ensure_storage_loaded().await;
        self.inner.borrow().storage.prefs.utilities_state_json()
    }

    /// Calls `utilities.configure` locally after awaiting coalesced storage load.
    /// Never sends `utilities.configure` over HTTP to `/api/rpc`.
    pub async fn local_utilities_configure(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, WebRpcError> {
        self.ensure_storage_loaded().await;
        let (res, theme_payload) = {
            let mut st = self.inner.borrow_mut();
            let cfg_res = st
                .storage
                .prefs
                .configure(params)
                .map_err(|e| WebRpcError::RpcDomain(e.to_string()))?;
            if cfg_res.device_changed {
                st.storage.device_dirty = true;
            }
            if cfg_res.session_changed {
                st.storage.session_dirty = true;
            }
            let payload = cfg_res
                .theme_changed
                .then(|| st.storage.prefs.theme_sync_payload());
            (cfg_res, payload)
        };
        if res.device_changed {
            self.persist_device_prefs().await;
            self.inner.borrow_mut().storage.device_dirty = false;
        }
        if res.session_changed {
            self.persist_session_prefs().await;
            self.inner.borrow_mut().storage.session_dirty = false;
        }
        if let Some(payload) = theme_payload {
            self.host.on_theme_sync(payload);
        }
        Ok(res.state)
    }

    /// Invokes a gateway RPC with local interception of `utilities.state`/`utilities.configure`,
    /// typed error mapping, 401 session cleanup, and idempotent read auto-retry (up to 2 retries
    /// on transient errors while online).
    pub async fn call_routed(
        &self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, WebRpcError> {
        if method == "utilities.state" {
            return Ok(self.local_utilities_state().await);
        }
        if method == "utilities.configure" {
            return self.local_utilities_configure(&params).await;
        }

        let projected = crate::with_ui_projection(method, params);
        let max_attempts = if is_idempotent_read_method(method) {
            1 + MAX_IDEMPOTENT_READ_RETRIES
        } else {
            1
        };

        let mut attempt = 0;
        loop {
            attempt += 1;
            let res = self.call_rpc_once(method, projected.clone()).await;
            match res {
                Ok(val) => return Ok(val),
                Err(err) if err.is_unauthorized() => {
                    self.handle_unauthorized().await;
                    return Err(err);
                }
                Err(err)
                    if err.is_transient() && attempt < max_attempts && self.host.is_online() =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn call_rpc_once(
        &self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, WebRpcError> {
        let timeout_ms = if crate::web_sync::is_heavy_read_rpc(method) {
            crate::web_sync::HEAVY_READ_BASE_HTTP_TIMEOUT_MS
        } else {
            DEFAULT_HTTP_TIMEOUT_MS
        };
        let resp = self
            .host
            .http_fetch(WebHttpRequest {
                method: "POST".to_owned(),
                path: "/api/rpc".to_owned(),
                body: Some(json!({
                    "method": method,
                    "params": params,
                })),
                timeout_ms,
            })
            .await?;
        if resp.status == 401 {
            return Err(WebRpcError::Unauthorized("Session expired".to_owned()));
        }
        if !(200..300).contains(&resp.status) {
            let msg = extract_http_error_message(&resp.body, resp.status);
            return Err(WebRpcError::from_http_status(resp.status, msg));
        }
        if let Some(err) = resp.body.get("error").filter(|v| !v.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| err.as_str())
                .unwrap_or("RPC failed")
                .to_owned();
            return Err(WebRpcError::RpcDomain(msg));
        }
        Ok(resp.body.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn merged_snapshot_if_changed(
        &self,
    ) -> std::result::Result<Option<Snapshot>, WebRpcError> {
        let last_hash = self.inner.borrow().last_state_hash.clone();
        let mut params = json!({ "view": "mobile" });
        if let Some(hash) = last_hash {
            params["if_none_match"] = json!(hash);
        }
        let val = self.call_routed("app.state", params).await?;
        let now = self.host.now_ms();
        if val.get("unchanged").and_then(Value::as_bool) == Some(true) {
            let mut st = self.inner.borrow_mut();
            if let Some(hash) = val.get("state_hash").and_then(Value::as_str) {
                st.last_state_hash = Some(hash.to_owned());
            }
            st.ws.mark_resynced(now);
            return Ok(None);
        }
        let (config, snapshot) = Self::decode_snapshot_envelope(val)?;
        let should_persist_cache = {
            let mut st = self.inner.borrow_mut();
            if let Some(cfg) = config {
                st.cached_config = cfg;
            }
            st.cached_snapshot = Some(snapshot.clone());
            st.ws.mark_resynced(now);
            if !snapshot.host_summaries.is_empty() {
                let mut hosts: Vec<HostSummary> =
                    snapshot.host_summaries.values().cloned().collect();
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
                let before = st.storage.chat_cache.threads.len();
                st.storage.chat_cache.retain_threads(&valid_ids);
                st.authenticated
                    && st.storage.is_loaded()
                    && st.storage.chat_cache.threads.len() != before
            } else {
                false
            }
        };
        if should_persist_cache {
            self.persist_chat_cache().await;
        }
        Ok(Some(snapshot))
    }

    pub fn commit_snapshot_hash(&self, hash: Option<String>) {
        self.inner.borrow_mut().last_state_hash = hash;
    }

    /// Enqueues an outbound chat message, persisting immediately when storage is loaded
    /// (or marking `outbox_dirty` so `ensure_storage_loaded` merges & persists without clobbering).
    pub async fn enqueue_chat_send(
        &self,
        thread_id: String,
        content: String,
        steer: bool,
    ) -> String {
        let now = self.host.now_ms();
        let (key, loaded) = {
            let mut st = self.inner.borrow_mut();
            st.outbox_key_seq = st.outbox_key_seq.wrapping_add(1);
            let key = format!(
                "web-chat:{}:{now}:{}",
                self.host.tab_id(),
                st.outbox_key_seq
            );
            st.storage.outbox.enqueue(QueuedChatSend {
                client_request_key: key.clone(),
                thread_id,
                content,
                steer,
                queued_at_ms: now,
                attempts: 0,
                next_retry_at_ms: now,
                last_error: None,
            });
            if !st.storage.is_loaded() {
                st.storage.outbox_dirty = true;
            }
            (key, st.storage.is_loaded())
        };
        if loaded {
            self.persist_outbox().await;
        }
        key
    }

    /// Attempts to send all currently ready FIFO outbox items once (up to per-thread head).
    /// Returns `(acked_count, transient_failures, permanent_failures)`.
    pub async fn flush_outbox_once(&self) -> (usize, usize, usize) {
        self.ensure_storage_loaded().await;
        let mut acked = 0usize;
        let mut transient = 0usize;
        let mut permanent = 0usize;

        loop {
            let next_item = {
                let mut st = self.inner.borrow_mut();
                if !st.authenticated {
                    None
                } else {
                    let now = self.host.now_ms();
                    if let Some(item) = st.storage.outbox.peek_ready(now).cloned() {
                        st.storage.outbox.mark_in_flight(&item.client_request_key);
                        Some(item)
                    } else {
                        None
                    }
                }
            };
            let Some(item) = next_item else {
                break;
            };
            // RAII guard ensures `in_flight` is cleared even if this future is cancelled mid-await.
            struct InFlightGuard {
                inner: Rc<RefCell<WebEngineInner>>,
                key: Option<String>,
            }
            impl Drop for InFlightGuard {
                fn drop(&mut self) {
                    if let Some(k) = self.key.take()
                        && let Ok(mut st) = self.inner.try_borrow_mut()
                    {
                        st.storage.outbox.clear_in_flight(&k);
                    }
                }
            }
            let mut in_flight_guard = InFlightGuard {
                inner: Rc::clone(&self.inner),
                key: Some(item.client_request_key.clone()),
            };
            let method = if item.steer {
                "chat.steer"
            } else {
                "chat.send"
            };
            let trigger_turn = self.inner.borrow().chat_send_trigger_turn;
            let mut params = json!({
                "thread_id": item.thread_id,
                "text": item.content,
                "client_request_key": item.client_request_key,
            });
            if let Some(flag) = trigger_turn {
                params["trigger_turn"] = json!(flag);
            }
            match self.call_routed(method, params).await {
                Ok(val) => {
                    acked += 1;
                    let patch_to_cache = val
                        .get("message")
                        .and_then(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
                        .map(|message| ChatDeltaPatch::FullMessage { message });
                    let cache_changed = {
                        let mut st = self.inner.borrow_mut();
                        st.storage.outbox.ack_sent(&item.client_request_key);
                        in_flight_guard.key = None;
                        if let Some(patch) = patch_to_cache {
                            let applied = st.storage.chat_cache.apply_delta_patch(
                                &item.thread_id,
                                &patch,
                                self.host.now_ms(),
                            );
                            st.emitted_chat_deltas.push(WebChatDeltaEvent {
                                seq: None,
                                thread_id: item.thread_id.clone(),
                                patch,
                            });
                            applied
                        } else {
                            false
                        }
                    };
                    self.persist_outbox().await;
                    if cache_changed {
                        self.persist_chat_cache().await;
                    }
                }
                Err(err) => {
                    if err.is_unauthorized() {
                        in_flight_guard.key = None;
                        break;
                    }
                    let now = self.host.now_ms();
                    let is_perm = err.is_permanent_chat_send();
                    {
                        let mut st = self.inner.borrow_mut();
                        if !st.authenticated {
                            in_flight_guard.key = None;
                            break;
                        }
                        if is_perm {
                            permanent += 1;
                            st.storage
                                .outbox
                                .mark_permanent_failure(&item.client_request_key, err.to_string());
                        } else {
                            transient += 1;
                            let _ = st.storage.outbox.mark_transient_failure(
                                &item.client_request_key,
                                now,
                                err.to_string(),
                            );
                        }
                        in_flight_guard.key = None;
                    }
                    self.persist_outbox().await;
                }
            }
        }
        (acked, transient, permanent)
    }

    pub async fn store_chat_full_page(&self, thread_id: &str, messages: Vec<ChatMessage>) {
        if self.store_chat_full_page_sync(thread_id, messages) {
            self.persist_chat_cache().await;
        }
    }

    pub async fn apply_cached_chat_delta(&self, thread_id: &str, patch: &ChatDeltaPatch) -> bool {
        let (applied, should_persist) = self.apply_cached_chat_delta_sync(thread_id, patch);
        if should_persist {
            self.persist_chat_cache().await;
        }
        applied
    }

    /// Synchronizes a chat thread from server into `chat_cache` + persistent storage using
    /// `ChatHistoryCache::plan_sync` (UpToDate / Incremental / FullPage + GapDetected fallback).
    pub async fn sync_chat_thread(
        &self,
        thread_id: &str,
        server_last_seq: u64,
        open_actions_changed: bool,
        force_full: bool,
    ) -> std::result::Result<Vec<ChatMessage>, WebRpcError> {
        self.ensure_storage_loaded().await;
        let plan = self.inner.borrow().storage.chat_cache.plan_sync(
            thread_id,
            server_last_seq,
            open_actions_changed,
            force_full,
        );
        match plan {
            ChatSyncPlan::UpToDate => Ok(self.cached_chat_messages(thread_id)),
            ChatSyncPlan::Incremental {
                after_sequence,
                limit,
            } => {
                let val = self
                    .call_routed(
                        "chat.messages.list",
                        json!({
                            "thread_id": thread_id,
                            "after_sequence": after_sequence,
                            "limit": limit,
                        }),
                    )
                    .await?;
                let fetched: Vec<ChatMessage> = serde_json::from_value(val["messages"].clone())
                    .map_err(|e| {
                        WebRpcError::RpcDomain(format!("decode incremental messages: {e}"))
                    })?;
                let now = self.host.now_ms();
                let outcome = self
                    .inner
                    .borrow_mut()
                    .storage
                    .chat_cache
                    .merge_incremental_page(thread_id, after_sequence, fetched, now);
                match outcome {
                    ChatCacheMergeOutcome::Merged { .. } => {
                        self.persist_chat_cache().await;
                        Ok(self.cached_chat_messages(thread_id))
                    }
                    ChatCacheMergeOutcome::GapDetected => {
                        let full = self
                            .call_routed(
                                "chat.messages.list",
                                json!({ "thread_id": thread_id, "limit": limit }),
                            )
                            .await?;
                        let full_msgs: Vec<ChatMessage> =
                            serde_json::from_value(full["messages"].clone()).map_err(|e| {
                                WebRpcError::RpcDomain(format!("decode gap fallback messages: {e}"))
                            })?;
                        self.store_chat_full_page(thread_id, full_msgs).await;
                        Ok(self.cached_chat_messages(thread_id))
                    }
                }
            }
            ChatSyncPlan::FullPage { limit } => {
                let val = self
                    .call_routed(
                        "chat.messages.list",
                        json!({ "thread_id": thread_id, "limit": limit }),
                    )
                    .await?;
                let full_msgs: Vec<ChatMessage> = serde_json::from_value(val["messages"].clone())
                    .map_err(|e| {
                    WebRpcError::RpcDomain(format!("decode full messages: {e}"))
                })?;
                self.store_chat_full_page(thread_id, full_msgs).await;
                Ok(self.cached_chat_messages(thread_id))
            }
        }
    }

    // ---- WebSocket lifecycle wrappers ----

    fn apply_ws_host_actions(&self, actions: &[WsAction]) {
        for action in actions {
            match action {
                WsAction::Connect { socket_gen, path } => {
                    self.host.ws_connect(*socket_gen, path);
                }
                WsAction::CloseSocket { socket_gen } => {
                    self.host.ws_close(*socket_gen);
                }
                WsAction::SendPing { socket_gen } => {
                    let _ = self.host.ws_send(*socket_gen, json!({ "type": "ping" }));
                }
                WsAction::SendPresence => {
                    let sock_gen = self.inner.borrow().ws.active_socket_gen();
                    let _ = self.host.ws_send(
                        sock_gen,
                        json!({
                            "type": "presence",
                            "foreground": self.host.is_foreground(),
                        }),
                    );
                }
                WsAction::SetOutboxOffline(offline) => {
                    self.inner.borrow_mut().storage.outbox.set_offline(*offline);
                }
                WsAction::OutboxOnReconnect { now_ms } => {
                    self.inner.borrow_mut().storage.outbox.on_reconnect(*now_ms);
                }
                WsAction::Resync => {
                    self.inner
                        .borrow_mut()
                        .emitted_events
                        .push(BackendEvent::local(AppEvent::Changed {
                            topic: "resync",
                            card_id: None,
                        }));
                }
                WsAction::SchedulePingTimeout { .. }
                | WsAction::ScheduleReconnect { .. }
                | WsAction::ScheduleBannerGrace { .. }
                | WsAction::CheckAuthSession
                | WsAction::TriggerProxyReauth
                | WsAction::SessionRevoked
                | WsAction::FlushOutbox => {}
            }
        }
    }

    pub fn connect_ws(&self) -> Vec<WsAction> {
        let actions = self.inner.borrow_mut().ws.connect();
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn disconnect_ws(&self) -> Vec<WsAction> {
        let actions = self.inner.borrow_mut().ws.disconnect();
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_ws_open(&self, socket_gen: u64) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.on_ws_open(socket_gen, now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_ws_closed_sync(&self, socket_gen: u64, close_code: Option<u16>) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self
            .inner
            .borrow_mut()
            .ws
            .on_ws_closed(socket_gen, close_code, now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub async fn on_ws_closed(&self, socket_gen: u64, close_code: Option<u16>) -> Vec<WsAction> {
        let actions = self.on_ws_closed_sync(socket_gen, close_code);
        if actions.contains(&WsAction::SessionRevoked) {
            self.handle_unauthorized().await;
        }
        actions
    }

    pub fn on_ws_error(&self, socket_gen: u64) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.on_ws_error(socket_gen, now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_ws_pong(&self, socket_gen: u64) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.on_ws_pong(socket_gen, now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_ws_ping_timeout(&self, probe_gen: u64) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.on_ping_timeout(probe_gen, now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_ws_reconnect_timer(&self, timer_gen: u64) -> Vec<WsAction> {
        let actions = self.inner.borrow_mut().ws.on_reconnect_timer(timer_gen);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_ws_banner_timer(&self, timer_gen: u64) -> bool {
        let now = self.host.now_ms();
        self.inner
            .borrow_mut()
            .ws
            .on_banner_grace_timer(timer_gen, now)
    }

    pub fn on_foreground(&self) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.on_foreground(now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn on_network_change(&self, online: bool) -> Vec<WsAction> {
        let now = self.host.now_ms();
        let actions = self.inner.borrow_mut().ws.on_network_change(online, now);
        self.apply_ws_host_actions(&actions);
        actions
    }

    pub fn ws_machine_snapshot(&self) -> (WsConnectionState, bool, u64, Option<u64>, Option<u64>) {
        let st = self.inner.borrow();
        (
            st.ws.state(),
            st.ws.banner_visible(),
            st.ws.reconnect_epoch(),
            st.ws.next_retry_at_ms(),
            st.ws.ping_probe_deadline_ms(),
        )
    }

    pub fn pending_ping_probe_gen(&self) -> Option<u64> {
        self.inner.borrow().ws.pending_ping_probe_gen()
    }
}

pub fn parse_chat_delta_payload(inner: &Value, seq: Option<u64>) -> Option<WebChatDeltaEvent> {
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

/// Ensures `anyhow::Error` carries the typed [`WebRpcError`] so callers can inspect it
/// via `downcast_ref::<WebRpcError>()` or its clean `Display` string.
pub fn into_anyhow_rpc_error(err: WebRpcError) -> anyhow::Error {
    anyhow::Error::new(err)
}

/// Convenience helper for restoring `last_project` from `WebPreferences` against a snapshot's
/// project list using `crate::projects::selection::restore`.
pub fn restore_project_from_prefs(
    projects: &[canban_types::Project],
    prefs_state: &Value,
) -> Option<String> {
    let saved = prefs_state["preferences"]["last_project"].as_str();
    crate::projects::selection::restore(projects, saved)
}
