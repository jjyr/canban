//! Deterministic Mounted Mobile WebUI DST Harness (`WebUiSimSession`).
//!
//! Mounts REAL `canban_ui::mobile::screen(ui, state)` on top of:
//! - REAL `canban_ui::web_sync::WebSyncEngine` (`canban-sync` `Outbox` + `ReadCache` +
//!   `ReconnectCoalescer` + `parse_ws_event_frame`)
//! - REAL `canban_web::router(GatewayBackend::InProcess(server), None)` served over
//!   cross-host `turmoil::net::TcpStream` from `"web-client"` to `(host_name, SIM_WEB_PORT)`
//!   (`POST /api/auth/pair`, `POST /api/rpc`, and RFC 6455 `GET /api/events`)
//! - Deterministic virtual-clock WAN HTTP & WebSocket `/api/events` delay queues (supporting
//!   symmetric/asymmetric uplink/downlink latency, offline/reconnect transitions, and simulated
//!   browser `localStorage` JSON reload).
//!
//! Zero OS sockets, zero `tower::ServiceExt` bypasses, zero wall-clock sleeps, zero `HashMap`
//! iteration order hazards, and zero `OnceLock` global backend usage.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use canban_types::{
    ChatMessage, HostConnectionState, HostSummary, Snapshot, SyncAction, SyncItemView,
};
use canban_ui::{
    backend::{BackendEvent, UiBackend},
    chats::state::{self as chats_state, AcpRuntimesState},
    mobile::{self, MobileState, MobileTab},
    navigation,
    presenter::Ui,
    terminals,
    web_sync::{MAX_CONCURRENT_OUTBOX_IN_FLIGHT, PendingReplay, ReplayOutcome, WebSyncEngine},
};
use canban_web::SESSION_COOKIE_NAME;
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, NodeId, element::Root, prelude::*, time::Clock,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    sync::mpsc,
};

use crate::{
    ui_probe::{SimMountedTree, SimPropHandle, new_headless_core},
    wire_telemetry::{WireChannel, WireDedupAudit},
    world::{SIM_WEB_PORT, SimHttpRequest, SimWorld, WEB_CLIENT_HOST, WebHttpWireCall, WebWireLog},
};

fn is_audited_web_rpc(method: &str) -> bool {
    matches!(
        method,
        "app.state" | "chat.messages.list" | "timeline.list" | "card.list"
    )
}

fn record_ws_frame_to_dedup(wire_dedup: &WireDedupAudit, conn_id: &str, frame: &Value) {
    if frame.get("type").and_then(Value::as_str) != Some("event") {
        return;
    }
    let topic = frame.get("topic").and_then(Value::as_str).unwrap_or("");
    let frame_seq = frame.get("id").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    });
    let payload = &frame["payload"];
    if topic == "chat.delta" {
        let thread_id = payload
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let patch = payload.get("patch").filter(|v| !v.is_null());
        let message = payload.get("message").filter(|v| !v.is_null());
        wire_dedup.record_chat_delta_from_wire(
            WireChannel::WebMobile,
            conn_id,
            frame_seq,
            thread_id,
            patch,
            message,
        );
    } else if !matches!(
        topic,
        "" | "usage.changed" | "orchestration.delta" | "resync"
    ) {
        let card_id = payload.get("card_id").and_then(Value::as_str);
        wire_dedup.record_state_changed(WireChannel::WebMobile, conn_id, topic, card_id);
    }
}

/// Inbound frame or lifecycle event received over a REAL RFC 6455 WebSocket connection to
/// `canban_web::router`'s `GET /api/events` endpoint running inside `turmoil`.
#[derive(Debug, Clone)]
pub enum SimWsInbound {
    Frame { received_at_ms: u64, frame: Value },
    Closed(Option<u16>),
}

enum SimWebWsOutbound {
    Text(String),
    Close,
}

/// Real RFC 6455 WebSocket client executing on `"web-client"` connected over cross-host
/// `turmoil::net::TcpStream` to `canban-web`'s `GET /api/events` handler
/// (`events_ws_handler` -> `handle_events_socket` -> `item_from_push_event`).
pub struct SimWebWsClient {
    inbound_rx: mpsc::UnboundedReceiver<SimWsInbound>,
    outbound_tx: mpsc::UnboundedSender<SimWebWsOutbound>,
    wire_log: WebWireLog,
    wire_conn_id: String,
}

impl SimWebWsClient {
    /// Connects from `"web-client"` to `(host_name, SIM_WEB_PORT)`'s `canban_web::router`
    /// (`GET /api/events`) inside `turmoil`'s virtual-clock runtime and deterministically steps
    /// `world` until HTTP 101 Switching Protocols completes.
    pub fn connect(world: &mut SimWorld, host_name: &str, session_token: &str) -> Result<Self> {
        Self::connect_with_log(world, host_name, session_token, WebWireLog::new())
    }

    /// Connects from `"web-client"` to `(host_name, SIM_WEB_PORT)`'s `GET /api/events`,
    /// recording every received WS frame into `wire_log`, `world.web_wire_log()`, and
    /// `world.wire_dedup_audit()`.
    pub fn connect_with_log(
        world: &mut SimWorld,
        host_name: &str,
        session_token: &str,
        wire_log: WebWireLog,
    ) -> Result<Self> {
        let target_host = world.resolve_server_host_name(host_name).to_owned();
        let clock_ms = world.shared_elapsed_ms();
        let token = session_token.to_owned();
        let world_wire_log = world.web_wire_log().clone();
        let session_wire_log = wire_log.clone();
        let wire_dedup = world.wire_dedup_audit();
        let wire_conn_id = world.next_web_ws_connection_id(&target_host);
        let ws_conn_id = wire_conn_id.clone();
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let (ready_tx, mut ready_rx) = mpsc::unbounded_channel::<Result<()>>();
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<SimWebWsOutbound>();

        let task = Rfc6455EventsTask {
            target_host,
            port: SIM_WEB_PORT,
            token,
            clock_ms,
            inbound_tx,
            ready_tx,
            outbound_rx,
            wire_audit: Rfc6455WireAudit {
                session_wire_log,
                world_wire_log,
                wire_dedup,
                wire_conn_id: ws_conn_id,
            },
        };

        world.web_client_spawn_local(move || async move {
            let _ = task.run().await;
        })?;

        // Deterministically step `turmoil` until the real `events_ws_handler` 101 upgrade completes.
        for _ in 0..400 {
            match ready_rx.try_recv() {
                Ok(Ok(())) => {
                    return Ok(Self {
                        inbound_rx,
                        outbound_tx,
                        wire_log,
                        wire_conn_id,
                    });
                }
                Ok(Err(err)) => return Err(err),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    bail!(
                        "SimWebWsClient handshake task exited unexpectedly for host '{host_name}'"
                    );
                }
                Err(mpsc::error::TryRecvError::Empty) => {
                    world.step_once()?;
                }
            }
        }
        bail!("SimWebWsClient timed out waiting for HTTP 101 upgrade on host '{host_name}'")
    }

    /// Verifies `GET /api/events` rejects unauthenticated (`401`) and bad-origin (`403`) upgrades
    /// directly through `canban_web::router`'s `events_ws_handler` over cross-host
    /// `turmoil::net::TcpStream` from `"web-client"` to `(host_name, SIM_WEB_PORT)`.
    pub fn assert_events_guards(
        world: &mut SimWorld,
        host_name: &str,
        session_token: &str,
    ) -> Result<()> {
        let target_host = world.resolve_server_host_name(host_name).to_owned();
        let token = session_token.to_owned();
        world.web_client_run_local(15_000, move || async move {
            let valid_origin = format!("http://{target_host}:{SIM_WEB_PORT}");
            // 1. Missing cookie -> 401 Unauthorized.
            let status_no_cookie =
                raw_ws_upgrade_status(&target_host, SIM_WEB_PORT, &valid_origin, None).await?;
            ensure!(
                status_no_cookie == 401,
                "GET /api/events without session cookie must return 401, got {status_no_cookie}"
            );
            // 2. Cross-origin request -> 403 Forbidden.
            let status_bad_origin = raw_ws_upgrade_status(
                &target_host,
                SIM_WEB_PORT,
                "https://evil.example",
                Some(&token),
            )
            .await?;
            ensure!(
                status_bad_origin == 403,
                "GET /api/events with cross-origin header must return 403, got {status_bad_origin}"
            );
            Ok(())
        })
    }

    pub fn wire_log(&self) -> &WebWireLog {
        &self.wire_log
    }

    pub fn wire_connection_id(&self) -> &str {
        &self.wire_conn_id
    }

    pub fn try_recv(&mut self) -> Option<SimWsInbound> {
        self.inbound_rx.try_recv().ok()
    }

    pub fn send_text(&mut self, text: &str) -> Result<()> {
        self.outbound_tx
            .send(SimWebWsOutbound::Text(text.to_owned()))
            .map_err(|_| anyhow!("SimWebWsClient closed"))
    }

    pub fn set_presence(&mut self, foreground: bool) -> Result<()> {
        let payload = json!({
            "type": "presence",
            "foreground": foreground,
        })
        .to_string();
        self.send_text(&payload)
    }

    pub fn close(&mut self) {
        let _ = self.outbound_tx.send(SimWebWsOutbound::Close);
    }
}

impl Drop for SimWebWsClient {
    fn drop(&mut self) {
        self.close();
    }
}

async fn raw_ws_upgrade_status(
    target_host: &str,
    port: u16,
    origin: &str,
    token: Option<&str>,
) -> Result<u16> {
    let mut stream = turmoil::net::TcpStream::connect((target_host, port))
        .await
        .with_context(|| {
            format!("connect turmoil TcpStream to {target_host}:{port} for guard check")
        })?;
    let authority = format!("{target_host}:{port}");
    let mut req = format!(
        "GET /api/events HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Origin: {origin}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n"
    );
    if let Some(tok) = token {
        req.push_str(&format!("Cookie: {SESSION_COOKIE_NAME}={tok}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .with_context(|| format!("invalid HTTP status line from /api/events: {status_line:?}"))?;
    Ok(code)
}

async fn write_masked_ws_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut hdr = Vec::with_capacity(14 + payload.len());
    hdr.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        hdr.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        hdr.push(0x80 | 126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(0x80 | 127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    hdr.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        hdr.push(b ^ mask[i % 4]);
    }
    writer.write_all(&hdr).await?;
    writer.flush().await
}

async fn read_rfc6455_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(bool, u8, Vec<u8>)>> {
    let mut first2 = [0u8; 2];
    match reader.read_exact(&mut first2).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let fin = (first2[0] & 0x80) != 0;
    let opcode = first2[0] & 0x0f;
    let masked = (first2[1] & 0x80) != 0;
    let len7 = first2[1] & 0x7f;
    let payload_len: usize = match len7 {
        0..=125 => usize::from(len7),
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext).await?;
            usize::from(u16::from_be_bytes(ext))
        }
        _ => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).await?;
            usize::try_from(u64::from_be_bytes(ext)).unwrap_or(0)
        }
    };
    let mask_key = if masked {
        let mut m = [0u8; 4];
        reader.read_exact(&mut m).await?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    if let Some(m) = mask_key {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok(Some((fin, opcode, payload)))
}

/// Wire-level telemetry logs and dedup audit handles attached to a simulated WebSocket stream.
struct Rfc6455WireAudit {
    session_wire_log: WebWireLog,
    world_wire_log: WebWireLog,
    wire_dedup: Arc<WireDedupAudit>,
    wire_conn_id: String,
}

impl Rfc6455WireAudit {
    fn record_ws_frame(&self, target_host: &str, ts_ms: u64, byte_len: usize, frame: &Value) {
        self.session_wire_log
            .record_ws_frame(target_host, ts_ms, byte_len, frame);
        self.world_wire_log
            .record_ws_frame(target_host, ts_ms, byte_len, frame);
        record_ws_frame_to_dedup(&self.wire_dedup, &self.wire_conn_id, frame);
    }
}

/// Stateful RFC 6455 `/api/events` WebSocket client task running on `turmoil::net`.
struct Rfc6455EventsTask {
    target_host: String,
    port: u16,
    token: String,
    clock_ms: Arc<AtomicU64>,
    inbound_tx: mpsc::UnboundedSender<SimWsInbound>,
    ready_tx: mpsc::UnboundedSender<Result<()>>,
    outbound_rx: mpsc::UnboundedReceiver<SimWebWsOutbound>,
    wire_audit: Rfc6455WireAudit,
}

impl Rfc6455EventsTask {
    fn sim_now_ms(&self) -> u64 {
        let elapsed_ms = turmoil::sim_elapsed()
            .map(|d| d.as_millis() as u64)
            .unwrap_or_else(|| self.clock_ms.load(Ordering::SeqCst));
        crate::clock::SIM_EPOCH_BASE_MS.saturating_add(elapsed_ms)
    }

    fn dispatch_text_frame(&self, bytes: &[u8]) {
        if let Ok(val) = serde_json::from_slice::<Value>(bytes) {
            let ts = self.sim_now_ms();
            self.wire_audit
                .record_ws_frame(&self.target_host, ts, bytes.len(), &val);
            let _ = self.inbound_tx.send(SimWsInbound::Frame {
                received_at_ms: ts,
                frame: val,
            });
        }
    }

    async fn run(mut self) -> Result<()> {
        let stream =
            match turmoil::net::TcpStream::connect((self.target_host.as_str(), self.port)).await {
                Ok(s) => s,
                Err(err) => {
                    let _ = self.ready_tx.send(Err(anyhow!(
                        "connect {}:{} failed: {err}",
                        self.target_host,
                        self.port
                    )));
                    return Ok(());
                }
            };
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);

        let authority = format!("{}:{}", self.target_host, self.port);
        let req = format!(
            "GET /api/events HTTP/1.1\r\n\
             Host: {authority}\r\n\
             Origin: http://{authority}\r\n\
             Cookie: {SESSION_COOKIE_NAME}={}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             \r\n",
            self.token
        );
        if let Err(err) = write_half.write_all(req.as_bytes()).await {
            let _ = self
                .ready_tx
                .send(Err(anyhow!("write WS upgrade request failed: {err}")));
            return Ok(());
        }
        let _ = write_half.flush().await;

        let mut status_line = String::new();
        if let Err(err) = reader.read_line(&mut status_line).await {
            let _ = self
                .ready_tx
                .send(Err(anyhow!("read WS upgrade status failed: {err}")));
            return Ok(());
        }
        if !status_line.contains(" 101 ") {
            let _ = self.ready_tx.send(Err(anyhow!(
                "GET /api/events expected 101 Switching Protocols, got: {}",
                status_line.trim()
            )));
            return Ok(());
        }
        // Drain response headers up to the blank CRLF line.
        loop {
            let mut line = String::new();
            if let Err(err) = reader.read_line(&mut line).await {
                let _ = self
                    .ready_tx
                    .send(Err(anyhow!("read WS upgrade header failed: {err}")));
                return Ok(());
            }
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
        }
        let _ = self.ready_tx.send(Ok(()));

        let mut frag_buf: Vec<u8> = Vec::new();
        let mut in_text_frag = false;
        loop {
            tokio::select! {
                biased;
                out = self.outbound_rx.recv() => {
                    match out {
                        Some(SimWebWsOutbound::Text(text)) => {
                            let _ = write_masked_ws_frame(&mut write_half, 0x1, text.as_bytes()).await;
                        }
                        Some(SimWebWsOutbound::Close) | None => {
                            let _ = write_masked_ws_frame(&mut write_half, 0x8, &1000u16.to_be_bytes()).await;
                            break;
                        }
                    }
                }
                frame_res = read_rfc6455_frame(&mut reader) => {
                    match frame_res {
                        Ok(Some((fin, opcode, payload))) => match opcode {
                            0x1 => {
                                if fin {
                                    self.dispatch_text_frame(&payload);
                                } else {
                                    frag_buf.clear();
                                    frag_buf.extend_from_slice(&payload);
                                    in_text_frag = true;
                                }
                            }
                            0x0 => {
                                if in_text_frag {
                                    frag_buf.extend_from_slice(&payload);
                                    if fin {
                                        in_text_frag = false;
                                        self.dispatch_text_frame(&frag_buf);
                                        frag_buf.clear();
                                    }
                                }
                            }
                            0x9 => {
                                // Keepalive Ping -> reply immediately with masked Pong.
                                let _ = write_masked_ws_frame(&mut write_half, 0xA, &payload).await;
                            }
                            0xA => {}
                            0x8 => {
                                let code = if payload.len() >= 2 {
                                    Some(u16::from_be_bytes([payload[0], payload[1]]))
                                } else {
                                    None
                                };
                                let _ = self.inbound_tx.send(SimWsInbound::Closed(code));
                                break;
                            }
                            _ => {}
                        },
                        Ok(None) | Err(_) => {
                            let _ = self.inbound_tx.send(SimWsInbound::Closed(None));
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

const WEBUI_ACT_CONTROL: &str = "__webui_sim_control";

#[derive(Debug)]
struct WebRpcRequest {
    method: &'static str,
    params: Value,
    response: mpsc::UnboundedSender<Result<Value>>,
}

#[derive(Clone, Debug)]
pub struct WebRecordedRpc {
    pub method: &'static str,
    pub params: Value,
    pub queued_offline: bool,
}

enum InFlightWebRpc {
    WaitingUplink {
        rpc_id: u64,
        method: &'static str,
        params: Value,
        exec_at_ms: u64,
        downlink_ms: u64,
        timeout_ms: u64,
        deadline_ms: u64,
        response: mpsc::UnboundedSender<Result<Value>>,
        outbox_op_id: Option<String>,
        is_snapshot_refresh: bool,
    },
    InFlightTurmoil {
        rpc_id: u64,
        method: &'static str,
        params: Value,
        downlink_ms: u64,
        timeout_ms: u64,
        deadline_ms: u64,
        rx: mpsc::UnboundedReceiver<(Result<Value>, usize)>,
        response: Option<mpsc::UnboundedSender<Result<Value>>>,
        outbox_op_id: Option<String>,
        is_snapshot_refresh: bool,
    },
    WaitingDownlink {
        rpc_id: u64,
        method: &'static str,
        params: Value,
        reply_at_ms: u64,
        timeout_ms: u64,
        deadline_ms: u64,
        result: Result<Value>,
        response: Option<mpsc::UnboundedSender<Result<Value>>>,
        outbox_op_id: Option<String>,
        is_snapshot_refresh: bool,
    },
}

struct PendingWsFrame {
    deliver_at_ms: u64,
    frame: Value,
}

/// Deterministic `UiBackend` backed by REAL `canban_ui::web_sync::WebSyncEngine` and
/// authenticated `canban_web::router` (`POST /api/rpc`).
struct SimWebUiBackend {
    engine: Arc<Mutex<WebSyncEngine>>,
    last_state_hash: Mutex<Option<String>>,
    refresh_requested: Arc<AtomicBool>,
    world_now_ms: Arc<AtomicU64>,
    backend_tx: mpsc::UnboundedSender<BackendEvent>,
    backend_rx: Mutex<Option<mpsc::UnboundedReceiver<BackendEvent>>>,
    offline: Arc<Mutex<bool>>,
    host_id: String,
    host_name: String,
    blocking_done: Arc<(Mutex<u64>, Condvar)>,
}

impl SimWebUiBackend {
    fn new(
        engine: Arc<Mutex<WebSyncEngine>>,
        initial_state_hash: Option<String>,
        refresh_requested: Arc<AtomicBool>,
        world_now_ms: Arc<AtomicU64>,
        offline: Arc<Mutex<bool>>,
        host_name: String,
    ) -> Self {
        let (backend_tx, backend_rx) = mpsc::unbounded_channel();
        Self {
            engine,
            last_state_hash: Mutex::new(initial_state_hash),
            refresh_requested,
            world_now_ms,
            backend_tx,
            backend_rx: Mutex::new(Some(backend_rx)),
            offline,
            host_id: "local".to_owned(),
            host_name,
            blocking_done: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }

    fn set_state_hash(&self, hash: Option<String>) {
        *self.last_state_hash.lock().unwrap() = hash;
    }

    fn last_state_hash(&self) -> Option<String> {
        self.last_state_hash.lock().unwrap().clone()
    }

    fn raw_server_host_summary(&self, base: &Snapshot) -> HostSummary {
        HostSummary {
            id: self.host_id.clone(),
            name: self.host_name.clone(),
            is_local: false,
            transport_label: "web".to_owned(),
            endpoint_label: "http://127.0.0.1:4000".to_owned(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 0,
                api_version: 123,
                version: "sim-web".to_owned(),
                platform: "wasm".to_owned(),
            },
            active_agents: 0,
            max_agents: 4,
            project_count: base.projects.len(),
            reconnect_count: 0,
            last_synced_at: None,
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        }
    }

    fn ws_connection_state(
        eng: &WebSyncEngine,
        is_offline: bool,
        now_ms: u64,
    ) -> (HostConnectionState, Option<u64>) {
        let cached_at = eng
            .snapshot_cached_at_ms
            .or(eng.health.snapshot_cached_at_ms);
        let ws_retry_at = eng.next_retry_wakeup_ms();
        if is_offline {
            (
                HostConnectionState::Offline {
                    error: "WebSocket disconnected".to_owned(),
                    cached_at,
                },
                ws_retry_at,
            )
        } else {
            (
                HostConnectionState::Connected {
                    rtt_ms: eng.health.effective_rtt_ms(now_ms),
                    api_version: 123,
                    version: "sim-web".to_owned(),
                    platform: "wasm".to_owned(),
                },
                ws_retry_at,
            )
        }
    }

    fn project_cached_snapshot(&self) -> Snapshot {
        let eng = self.engine.lock().unwrap();
        let is_offline = *self.offline.lock().unwrap();
        let now_ms = self.world_now_ms.load(Ordering::SeqCst);
        let mut base = eng.last_server_snapshot.clone().unwrap_or_default();
        if base.client.host_summaries.is_empty() {
            base.client
                .host_summaries
                .insert(self.host_id.clone(), self.raw_server_host_summary(&base));
        }
        let (ws_conn, ws_retry_at) = Self::ws_connection_state(&eng, is_offline, now_ms);
        eng.project_snapshot_with_health(&base, !is_offline, &ws_conn, ws_retry_at, now_ms)
    }

    fn blocking_epoch(&self) -> u64 {
        *self.blocking_done.0.lock().unwrap()
    }

    fn notify_blocking_done(&self) {
        let mut epoch = self.blocking_done.0.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        self.blocking_done.1.notify_all();
    }

    fn wait_blocking_tick(&self, seen: &mut u64, wait: Duration) {
        let guard = self.blocking_done.0.lock().unwrap();
        if *guard != *seen {
            *seen = *guard;
            return;
        }
        let (next, _) = self.blocking_done.1.wait_timeout(guard, wait).unwrap();
        *seen = *next;
    }

    fn push_event(&self, ev: BackendEvent) {
        let _ = self.backend_tx.send(ev);
    }

    fn current_host_summaries(&self) -> Vec<HostSummary> {
        let eng = self.engine.lock().unwrap();
        let is_offline = *self.offline.lock().unwrap();
        let now_ms = self.world_now_ms.load(Ordering::SeqCst);
        let base = eng.last_server_snapshot.clone().unwrap_or_default();
        let (ws_conn, ws_retry_at) = Self::ws_connection_state(&eng, is_offline, now_ms);
        let mut host = base
            .client
            .summary_for_host(&self.host_id)
            .cloned()
            .unwrap_or_else(|| self.raw_server_host_summary(&base));
        eng.overlay_host_health(&mut host, !is_offline, &ws_conn, ws_retry_at, now_ms, true);
        vec![host]
    }
}

impl UiBackend for SimWebUiBackend {
    fn inline_blocking(&self) -> bool {
        true
    }

    fn call_routed(
        &self,
        method: &str,
        params: Value,
        _active_project_id: Option<&str>,
    ) -> Result<Value> {
        let now_ms = self.world_now_ms.load(Ordering::SeqCst);
        let mut eng = self.engine.lock().unwrap();
        if let Some(cached) = eng.cached_read(method, &params, now_ms) {
            return Ok(cached);
        }
        if *self.offline.lock().unwrap()
            && let Some(res) = eng.try_enqueue_offline(method, &params, now_ms)
        {
            return res;
        }
        Err(anyhow!(
            "synchronous call_routed unsupported in WebUiSimSession for {method}"
        ))
    }

    fn call_local(&self, method: &str, params: Value) -> Result<Value> {
        self.call_routed(method, params, None)
    }

    fn call_all_hosts(&self, _method: &str, _params: Value) -> Vec<(String, Result<Value>)> {
        Vec::new()
    }

    fn merged_snapshot(&self) -> Result<Snapshot> {
        if !*self.offline.lock().unwrap() {
            // Queue a real WAN `POST /api/rpc app.state` refresh via `WebUiSimSession::step_world`
            // so `StateChanged` refreshes honor full `wan_uplink_ms + wan_downlink_ms` instead of
            // teleporting future server state at 0ms.
            self.refresh_requested.store(true, Ordering::SeqCst);
        }
        let snap = self.project_cached_snapshot();
        self.notify_blocking_done();
        Ok(snap)
    }

    fn merged_runtime_state(&self) -> Result<Option<canban_types::RuntimeState>> {
        self.notify_blocking_done();
        Ok(None)
    }

    fn host_summaries(&self) -> Vec<HostSummary> {
        let res = self.current_host_summaries();
        self.notify_blocking_done();
        res
    }

    fn config_for_host(&self, _host_id: &str) -> canban_types::Config {
        canban_types::Config::default()
    }

    fn resolve_target_host(
        &self,
        _method: &str,
        _params: &Value,
        _active_project_id: Option<&str>,
    ) -> String {
        self.host_id.clone()
    }

    fn cached_read(
        &self,
        method: &str,
        params: &Value,
        _active_project_id: Option<&str>,
    ) -> Option<Value> {
        let now_ms = self.world_now_ms.load(Ordering::SeqCst);
        self.engine
            .lock()
            .unwrap()
            .cached_read(method, params, now_ms)
    }

    fn server_notice(&self) -> Option<String> {
        None
    }

    fn subscribe(&self) -> mpsc::UnboundedReceiver<BackendEvent> {
        self.backend_rx
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| mpsc::unbounded_channel().1)
    }

    fn home_for(&self, _host_id: &str) -> String {
        String::new()
    }

    fn local_home(&self) -> Option<PathBuf> {
        None
    }

    fn has_host_registry(&self) -> bool {
        false
    }

    fn saved_hosts(&self) -> Vec<canban_types::SavedHost> {
        Vec::new()
    }

    fn reconnect_host(&self, _host_id: Option<&str>) {}

    fn poll_remotes_once(&self) {}

    fn sync_items(&self) -> Vec<SyncItemView> {
        self.engine.lock().unwrap().sync_items()
    }

    fn sync_action(&self, _host_id: &str, mutation_id: &str, action: SyncAction) -> Result<()> {
        let now_ms = self.world_now_ms.load(Ordering::SeqCst);
        self.engine
            .lock()
            .unwrap()
            .sync_action(mutation_id, action, now_ms)
    }

    fn capabilities(&self) -> canban_client::ClientCapabilities {
        canban_client::ClientCapabilities::mobile()
    }

    fn on_foreground(&self) {}

    fn remote_client(&self) -> Option<Arc<canban_client::RemoteClient>> {
        None
    }
}

pub type WebMountedTree = SimMountedTree;

type WebMobileAction = Box<dyn FnOnce(Ui, MobileState) + Send>;

#[derive(Default)]
struct WebUiDriverState {
    backend: Option<Arc<SimWebUiBackend>>,
    next: Option<WebMobileAction>,
    requests: VecDeque<WebRpcRequest>,
    backend_rx: Option<mpsc::UnboundedReceiver<BackendEvent>>,
    world_now_ms: Arc<AtomicU64>,
}

type WebUiDriver = SimPropHandle<WebUiDriverState>;

#[derive(Clone, PartialEq, Props)]
struct WebUiSimAppProps {
    #[prop(default)]
    initial_snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    driver: Prop<WebUiDriver>,
}

#[component]
fn WebUiSimApp(props: WebUiSimAppProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let (world_now_ms, backend) = {
        let state = driver.lock();
        (
            state.world_now_ms.clone(),
            state
                .backend
                .clone()
                .expect("WebUiDriver backend initialized"),
        )
    };
    let ui = Ui::with_clock(move || world_now_ms.load(Ordering::SeqCst));
    let state = MobileState::new();
    let backend_arc: Arc<dyn UiBackend> = backend.clone();
    ui.set_backend(backend_arc);
    let req_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, _project| {
            let (response, mut receive) = mpsc::unbounded_channel();
            req_driver.lock().requests.push_back(WebRpcRequest {
                method,
                params,
                response,
            });
            async move {
                receive
                    .recv()
                    .await
                    .ok_or_else(|| anyhow!("WebUI RPC channel closed"))?
            }
        },
    );
    if let Some(rx) = ui.subscribe_backend() {
        driver.lock().backend_rx = Some(rx);
    }

    let initial: Snapshot =
        serde_json::from_value(props.initial_snapshot.get_untracked()).expect("initial snapshot");
    let first_proj = initial
        .projects
        .first()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    let hosts = backend.host_summaries();

    batch(move || {
        ui.onboarded.set(true);
        ui.window_size.set((393.0, 852.0));
        ui.narrow.set(true);
        ui.runtime_clock.set(now_ms);
        ui.utility_clock.set(now_ms / 1000);
        ui.project.set(first_proj);
        ui.hosts.set(hosts);
        ui.chats
            .acp_runtimes
            .set(AcpRuntimesState::fallback_preview());
        ui.snapshot.set(initial);
        ui.snapshot_ready.set(true);
        state.select_tab(MobileTab::Chats);
    });

    chats_state::init(ui);
    navigation::watch(ui);
    terminals::watch(ui);

    let authed = signal(true);
    state.set_web_layout_preview(true);
    view()
        .size_full()
        .child(
            view()
                .absolute()
                .w(px(0.))
                .h(px(0.))
                .label(WEBUI_ACT_CONTROL)
                .on_press(move |_: &()| {
                    let action = driver.lock().next.take().expect("queued WebUI action");
                    action(ui, state);
                }),
        )
        // Mirror `CanbanWeb`'s outer `dynamic(phase)` boundary WITHOUT `untracked`:
        // any accidental tracked signal read inside `mobile::screen` (such as reading
        // keyboard height during screen construction) will re-run this outer `dynamic`
        // and immediately trip `ZeroRebuildWatch`.
        .child(dynamic(move || {
            let _ = authed.get();
            mobile::screen(ui, state).into_element()
        }))
}

#[derive(Debug, Clone)]
struct ZeroRebuildWatch {
    context: String,
    nodes: Vec<(String, NodeId)>,
}

/// Mounted Mobile WebUI session (`mobile::screen` + `WebSyncEngine` + real `canban-web` gateway
/// over cross-host `turmoil::net::TcpStream` from `"web-client"` to `(host_name, SIM_WEB_PORT)`).
pub struct WebUiSimSession {
    core: Core<ApproxTextEngine>,
    pub mounted: WebMountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: WebUiDriver,
    engine: Arc<Mutex<WebSyncEngine>>,
    offline: Arc<Mutex<bool>>,
    host_name: String,
    wire_log: WebWireLog,
    wire_dedup: Arc<WireDedupAudit>,
    session_id: String,
    session_token: String,
    ws_client: Option<SimWebWsClient>,
    offline_partition_applied: bool,
    wan_uplink_ms: u64,
    wan_downlink_ms: u64,
    wan_bandwidth_bps: Option<u64>,
    enforce_http_timeouts: bool,
    http_timeout_override_ms: Option<u64>,
    pub http_timeouts_triggered: usize,
    in_flight: Vec<InFlightWebRpc>,
    pending_ws: VecDeque<PendingWsFrame>,
    pub stale_chat_list_override: Option<Value>,
    pub rpc_log: Vec<WebRecordedRpc>,
    pub ws_chat_deltas_delivered: usize,
    pub ws_state_changed_delivered: usize,
    pub ws_last_close_code: Option<u16>,
    pub http_app_state_calls: Arc<AtomicUsize>,
    pub http_app_state_unchanged: Arc<AtomicUsize>,
    refresh_requested: Arc<AtomicBool>,
    text_input_seq: u32,
    next_health_rpc_id: u64,
    zero_rebuild_watch: Option<ZeroRebuildWatch>,
    zero_rebuild_pumps_checked: usize,
}

impl WebUiSimSession {
    /// Authenticates a real `web_session` on `host_name` (Desktop `web.pair.create` + cross-host
    /// `turmoil` `POST /api/auth/pair`), verifies real `GET /api/events` & `POST /api/rpc` guards
    /// over cross-host `turmoil` TCP from `"web-client"` to `(host_name, SIM_WEB_PORT)`, and
    /// mounts real `mobile::screen(ui, state)`.
    pub fn new(
        world: &mut SimWorld,
        host_name: &str,
        seed: u64,
        wan_uplink_ms: u64,
        wan_downlink_ms: u64,
    ) -> Result<Self> {
        let target_host = world.resolve_server_host_name(host_name).to_owned();
        ensure!(
            world.server(&target_host).is_some(),
            "WebUiSimSession: server '{host_name}' is not running"
        );

        let wire_log = WebWireLog::new();
        let wire_dedup = world.wire_dedup_audit();

        // Pair a real authenticated WebUI session via Desktop `web.pair.create` + cross-host
        // `turmoil::net::TcpStream` `POST /api/auth/pair` from `"web-client"` to `(target_host, SIM_WEB_PORT)`.
        let (session_id, session_token) =
            world.web_pair_via_desktop(&target_host, &format!("SimWebUI-{seed}"))?;

        // Verify real `GET /api/events` auth (401) and origin (403) guards over cross-host turmoil TCP!
        SimWebWsClient::assert_events_guards(world, &target_host, &session_token)?;

        // Connect a REAL RFC 6455 WebSocket from `"web-client"` to `(target_host, SIM_WEB_PORT)`!
        let ws_client = SimWebWsClient::connect_with_log(
            world,
            &target_host,
            &session_token,
            wire_log.clone(),
        )?;

        // Verify unauthenticated `POST /api/rpc` is rejected with 401 Unauthorized over cross-host turmoil TCP.
        let authority = format!("{target_host}:{SIM_WEB_PORT}");
        let unauth_req =
            SimHttpRequest::post_json("/api/rpc", &json!({ "method": "app.state", "params": {} }))?
                .with_header("Host", &authority)
                .with_header("Origin", format!("http://{authority}"));
        let unauth_resp = world.web_http_request(&target_host, unauth_req)?;
        ensure!(
            unauth_resp.status == 401,
            "canban-web POST /api/rpc without cookie must return 401, got {}",
            unauth_resp.status
        );

        // Fetch initial mobile snapshot through real cross-host `turmoil` `POST /api/rpc`.
        // Mark a fresh browser session bootstrap so initial `app.state` does not collide with
        // an earlier session's watermark (`world.web_rpc_raw` records the response into `wire_dedup`).
        wire_dedup.note_client_reset(WEB_CLIENT_HOST, &target_host);
        let (init_state, init_raw_bytes) = world.web_rpc_raw(
            &target_host,
            &session_token,
            "app.state",
            json!({ "view": "mobile" }),
        )?;
        let now_ms = world.now_ms();
        wire_log.record_http_call(WebHttpWireCall {
            host: target_host.clone(),
            at_ms: now_ms,
            http_method: "POST".to_owned(),
            path: "/api/rpc".to_owned(),
            rpc_method: Some("app.state".to_owned()),
            status: 200,
            req_bytes: 0,
            resp_bytes: init_raw_bytes,
            response_json: Some(init_state.clone()),
        });
        let initial_snap: Snapshot = serde_json::from_value(init_state["snapshot"].clone())
            .context("deserialize initial WebUI mobile snapshot")?;
        let initial_hash = init_state["state_hash"]
            .as_str()
            .or(initial_snap.state_hash.as_deref())
            .map(str::to_owned);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;

        let mut eng = WebSyncEngine::new();
        eng.reset_for_session(Some(session_id.clone()));
        eng.update_server_snapshot_at(initial_snap.clone(), now_ms);
        eng.health.record_ws_frame(now_ms);
        let _ = eng.on_ws_open(false, now_ms);
        eng.mark_resynced(now_ms);
        let engine = Arc::new(Mutex::new(eng));
        let offline = Arc::new(Mutex::new(false));
        let world_now_ms = Arc::new(AtomicU64::new(now_ms));
        let http_app_state_calls = Arc::new(AtomicUsize::new(1));
        let http_app_state_unchanged = Arc::new(AtomicUsize::new(0));
        let refresh_requested = Arc::new(AtomicBool::new(false));

        let backend = Arc::new(SimWebUiBackend::new(
            engine.clone(),
            initial_hash,
            refresh_requested.clone(),
            world_now_ms.clone(),
            offline.clone(),
            target_host.clone(),
        ));

        let (mut core, clock) = new_headless_core(393., 852., now_ms);
        let _time = clock.enter();
        let _rt = runtime.enter();
        core.set_tree_order_tracking(true);

        let driver = WebUiDriver::new(WebUiDriverState {
            backend: Some(backend),
            next: None,
            requests: VecDeque::new(),
            backend_rx: None,
            world_now_ms,
        });
        let capture = driver.clone();
        let initial_val = serde_json::to_value(initial_snap)?;
        core.mount_root(&Root::new::<WebUiSimApp>(move || WebUiSimAppProps {
            initial_snapshot: initial_val.clone().into(),
            now_ms: now_ms.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = WebMountedTree::default();
        mounted.pump_web(&mut core, &clock)?;
        drop(_rt);

        let mut session = Self {
            core,
            mounted,
            clock,
            runtime,
            driver,
            engine,
            offline,
            host_name: target_host,
            wire_log,
            wire_dedup,
            session_id,
            session_token,
            ws_client: Some(ws_client),
            offline_partition_applied: false,
            wan_uplink_ms: 0,
            wan_downlink_ms: 0,
            wan_bandwidth_bps: None,
            enforce_http_timeouts: true,
            http_timeout_override_ms: None,
            http_timeouts_triggered: 0,
            in_flight: Vec::new(),
            pending_ws: VecDeque::new(),
            stale_chat_list_override: None,
            rpc_log: Vec::new(),
            ws_chat_deltas_delivered: 0,
            ws_state_changed_delivered: 0,
            ws_last_close_code: None,
            http_app_state_calls,
            http_app_state_unchanged,
            refresh_requested,
            text_input_seq: 0,
            next_health_rpc_id: 1,
            zero_rebuild_watch: None,
            zero_rebuild_pumps_checked: 0,
        };
        session.set_wan_latency(world, wan_uplink_ms, wan_downlink_ms);
        Ok(session)
    }

    pub fn wire_log(&self) -> &WebWireLog {
        &self.wire_log
    }

    pub fn host_name(&self) -> &str {
        &self.host_name
    }

    pub fn ws_wire_connection_id(&self) -> Option<&str> {
        self.ws_client
            .as_ref()
            .map(SimWebWsClient::wire_connection_id)
    }

    /// Returns the WebUI's authoritative merged `Snapshot` (`WebSyncEngine` server snapshot
    /// overlaid with any pending outbox mutations) for direct parity checks via
    /// [`crate::oracle::assert_webui_snapshot_converged`].
    pub fn merged_snapshot(&self) -> Snapshot {
        let eng = self.engine.lock().unwrap();
        let base = eng.last_server_snapshot.clone().unwrap_or_default();
        eng.project_snapshot(&base)
    }

    /// Returns the WebUI's `ReadCache` `chat.messages.list` messages for `thread_id` (empty if
    /// not yet cached), suitable for [`crate::oracle_bots::assert_chat_messages_content_complete`].
    pub fn read_cache_thread_messages(
        &self,
        thread_id: &str,
        now_ms: u64,
    ) -> Result<Vec<ChatMessage>> {
        let params = json!({ "thread_id": thread_id });
        let cached = self
            .engine
            .lock()
            .unwrap()
            .cached_read("chat.messages.list", &params, now_ms);
        let Some(val) = cached else {
            return Ok(Vec::new());
        };
        serde_json::from_value(val.get("messages").cloned().unwrap_or_else(|| json!([])))
            .with_context(|| format!("decode WebUI ReadCache messages for thread '{thread_id}'"))
    }

    /// Returns the WebUI's authoritative merged `(Snapshot, Vec<ChatMessage>)` for `thread_id`,
    /// reading the projected `WebSyncEngine` `Snapshot` and `ReadCache` messages (falling back to
    /// mounted `ui.chats.threads[thread_id].messages` only when `ReadCache` has no entry yet).
    pub fn authoritative_snapshot_and_thread_messages(
        &mut self,
        thread_id: &str,
        now_ms: u64,
    ) -> Result<(Snapshot, Vec<ChatMessage>)> {
        let snap = self.merged_snapshot();
        let cached = self.read_cache_thread_messages(thread_id, now_ms)?;
        if !cached.is_empty() {
            return Ok((snap, cached));
        }
        let tid = thread_id.to_owned();
        let ui_msgs = self.read(move |ui, _| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .map(|st| st.messages.clone())
                    .unwrap_or_default()
            })
        })?;
        Ok((snap, ui_msgs))
    }

    pub fn engine(&self) -> &Arc<Mutex<WebSyncEngine>> {
        &self.engine
    }

    pub fn session_token(&self) -> &str {
        &self.session_token
    }

    /// Applies real Turmoil WAN link latency between `WEB_CLIENT_HOST` and `self.host_name`.
    /// Symmetric latency (`min(uplink_ms, downlink_ms)`) is enforced directly on the Turmoil
    /// TCP/WS link so HTTP `/api/rpc`, WS `/api/events`, and `refresh_server_snapshot_world`
    /// all traverse real WAN latency; any asymmetric excess is queued on the slower direction.
    pub fn set_wan_latency(&mut self, world: &mut SimWorld, uplink_ms: u64, downlink_ms: u64) {
        let base_ms = uplink_ms.min(downlink_ms);
        world.set_link_latency(
            WEB_CLIENT_HOST,
            &self.host_name,
            Duration::from_millis(base_ms),
        );
        self.wan_uplink_ms = uplink_ms.saturating_sub(base_ms);
        self.wan_downlink_ms = downlink_ms.saturating_sub(base_ms);
    }

    /// Applies deterministic downlink WAN bandwidth throttling (`bytes/sec`) for HTTP `/api/rpc`
    /// responses, adding `wire_bytes * 1000 / bps` ms of virtual transfer time per response.
    pub fn set_wan_bandwidth_bps(&mut self, bytes_per_sec: Option<u64>) {
        self.wan_bandwidth_bps = bytes_per_sec.filter(|&bps| bps > 0);
    }

    /// Overrides the client HTTP RPC timeout (`ms`) for fault-injection tests; pass `None` to
    /// use `WebNetworkHealth::adaptive_http_timeout_ms(method)` (the production default).
    pub fn set_http_timeout_override_ms(&mut self, timeout_ms: Option<u64>) {
        self.http_timeout_override_ms = timeout_ms;
    }

    /// Seeds a realistic large-history chat thread on `host_name` directly via storage with
    /// `msg_count` messages, each containing a `Text` marker (`{marker_prefix}-{seq}`) and a
    /// high-entropy `ToolCall.output` payload of roughly `payload_bytes_per_msg` bytes so wire
    /// transfer sizes exercise byte-budgeted pagination and slow-WAN bandwidth throttling.
    pub fn seed_large_chat_history_thread(
        world: &mut SimWorld,
        host_name: &str,
        session_token: &str,
        title: &str,
        marker_prefix: &str,
        msg_count: usize,
        payload_bytes_per_msg: usize,
    ) -> Result<String> {
        let created = world.web_rpc(
            host_name,
            session_token,
            "chat.thread.create",
            json!({
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "title": title,
            }),
        )?;
        let tid = created["thread"]["id"]
            .as_str()
            .context("seed_large_chat_history_thread: missing thread.id")?
            .to_owned();
        for idx in 1..=msg_count {
            // Deterministic pseudo-random printable payload so gzip retains realistic size.
            let mut blob = String::with_capacity(payload_bytes_per_msg);
            let mut state = (idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_5A5A;
            const ALPHABET: &[u8] =
                b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 _-./:=+";
            while blob.len() < payload_bytes_per_msg {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let ch = ALPHABET[(state as usize) % ALPHABET.len()] as char;
                blob.push(ch);
            }
            let is_user = idx % 2 == 1;
            let parts = if is_user {
                vec![canban_types::ChatContentPart::Text {
                    text: format!("{marker_prefix}-{idx} user prompt"),
                }]
            } else {
                vec![
                    canban_types::ChatContentPart::ToolCall {
                        id: format!("tool-{idx}"),
                        name: "read_file".to_owned(),
                        arguments: json!({ "path": format!("src/module_{idx}.rs") }),
                        status: "completed".to_owned(),
                        output: Some(json!({ "content": blob })),
                        error: None,
                    },
                    canban_types::ChatContentPart::Text {
                        text: format!("{marker_prefix}-{idx} assistant reply"),
                    },
                ]
            };
            // [B-SETUP] Bulk-seed synthetic large-history fixture messages directly on the server
            // before exercising WebUI pagination and slow-WAN bandwidth throttling.
            world.server_call(
                host_name,
                "chat.send",
                json!({
                    "thread_id": &tid,
                    "sender_kind": if is_user { "user" } else { "bot" },
                    "sender_id": if is_user { "user" } else { canban_types::MAIN_BOT_ID },
                    "parts": parts,
                    "trigger_turn": false,
                }),
            )?;
        }
        Ok(tid)
    }

    fn effective_http_timeout_ms(&self, method: &str) -> u64 {
        if let Some(ov) = self.http_timeout_override_ms {
            return ov.max(1_000);
        }
        self.engine
            .lock()
            .unwrap()
            .health
            .adaptive_http_timeout_ms(method)
    }

    pub fn set_offline(&mut self, world: &mut SimWorld, offline: bool) -> Result<()> {
        let now_ms = world.now_ms();
        *self.offline.lock().unwrap() = offline;
        {
            let mut eng = self.engine.lock().unwrap();
            if offline {
                eng.on_ws_disconnect(now_ms);
            } else {
                let _ = eng.on_ws_open(true, now_ms);
                eng.on_reconnect(now_ms);
            }
        }
        if offline {
            if !world.is_partitioned(WEB_CLIENT_HOST, &self.host_name) {
                self.offline_partition_applied = true;
            }
            world.partition(WEB_CLIENT_HOST, &self.host_name);
            world.web_http_pool().clear_host(&self.host_name);
            if let Some(mut ws) = self.ws_client.take() {
                ws.close();
            }
            // Drop any in-flight WAN WS frames while disconnected.
            self.pending_ws.clear();
        } else {
            if self.offline_partition_applied {
                world.repair(WEB_CLIENT_HOST, &self.host_name);
                self.offline_partition_applied = false;
            }
            world.web_http_pool().clear_host(&self.host_name);
            self.wire_dedup
                .note_transport_reconnect(WEB_CLIENT_HOST, &self.host_name);
            // Open a brand-new real WS `/api/events` connection from `"web-client"` over turmoil TCP!
            self.ws_client = Some(SimWebWsClient::connect_with_log(
                world,
                &self.host_name,
                &self.session_token,
                self.wire_log.clone(),
            )?);
        }
        self.push_projected_snapshot_to_ui(now_ms)
    }

    /// Reconnects the real cross-host WS `/api/events` stream and clears pooled HTTP sockets
    /// after `world.bounce_server`.
    pub fn rebind_after_server_restart(&mut self, world: &mut SimWorld) -> Result<()> {
        let now_ms = world.now_ms();
        ensure!(
            world.server(&self.host_name).is_some(),
            "WebUiSimSession: server '{}' missing after restart",
            self.host_name
        );
        world.web_http_pool().clear_host(&self.host_name);
        self.wire_dedup
            .note_client_reset(WEB_CLIENT_HOST, &self.host_name);
        if let Some(mut ws) = self.ws_client.take() {
            ws.close();
        }
        self.pending_ws.clear();
        {
            let mut eng = self.engine.lock().unwrap();
            eng.on_ws_disconnect(now_ms);
            let _ = eng.on_ws_open_plan(true, now_ms);
        }
        self.ws_client = Some(SimWebWsClient::connect_with_log(
            world,
            &self.host_name,
            &self.session_token,
            self.wire_log.clone(),
        )?);
        Ok(())
    }

    /// Simulates a full browser page reload via `WebSyncEngine::export_snapshot_json` /
    /// `import_snapshot_json`, `export_outbox_json` / `import_outbox_json`, and
    /// `export_cache_json` / `import_cache_json` (no in-RAM snapshot clone).
    pub fn simulate_browser_reload(&mut self, now_ms: u64) -> Result<(bool, bool)> {
        self.clear_zero_rebuild_watch();
        let (outbox_json, cache_json, snap_json) = {
            let eng = self.engine.lock().unwrap();
            (
                eng.export_outbox_json(),
                eng.export_cache_json(),
                eng.export_snapshot_json(),
            )
        };
        let mut fresh = WebSyncEngine::new();
        fresh.reset_for_session(Some(self.session_id.clone()));
        let restored_snap = snap_json
            .as_deref()
            .is_some_and(|raw| fresh.import_snapshot_json(raw, now_ms));
        ensure!(
            snap_json.is_none() || restored_snap,
            "simulate_browser_reload failed to hydrate persisted snapshot JSON"
        );
        let restored_outbox = outbox_json
            .as_deref()
            .is_some_and(|raw| fresh.import_outbox_json(raw));
        let restored_cache = cache_json
            .as_deref()
            .is_some_and(|raw| fresh.import_cache_json(raw));
        *self.engine.lock().unwrap() = fresh;
        self.wire_dedup
            .note_client_reset(WEB_CLIENT_HOST, &self.host_name);
        self.push_projected_snapshot_to_ui(now_ms)?;
        Ok((restored_outbox, restored_cache))
    }

    pub fn push_projected_snapshot_to_ui(&mut self, now_ms: u64) -> Result<()> {
        let backend = self
            .driver
            .lock()
            .backend
            .clone()
            .context("WebUI backend missing")?;
        let projected = backend.project_cached_snapshot();
        let hosts = backend.host_summaries();
        self.sync_clock_to(now_ms);
        self.act(move |ui, _| {
            ui.hosts.set(hosts);
            ui.runtime_clock.set(now_ms);
            ui.utility_clock.set(now_ms / 1000);
            ui.accept_snapshot(projected);
        })
    }

    /// Executes `POST /api/rpc app.state` (using `if_none_match` whenever a cached `state_hash`
    /// is present) over real cross-host `turmoil::net::TcpStream` from `"web-client"` to
    /// `(self.host_name, SIM_WEB_PORT)`.
    pub fn refresh_server_snapshot_world(&mut self, world: &mut SimWorld) -> Result<()> {
        let _ = self.refresh_server_snapshot_if_changed_world(world)?;
        Ok(())
    }

    fn has_in_flight_snapshot_refresh(&self) -> bool {
        self.in_flight.iter().any(|item| match item {
            InFlightWebRpc::WaitingUplink {
                is_snapshot_refresh,
                ..
            }
            | InFlightWebRpc::InFlightTurmoil {
                is_snapshot_refresh,
                ..
            }
            | InFlightWebRpc::WaitingDownlink {
                is_snapshot_refresh,
                ..
            } => *is_snapshot_refresh,
        })
    }

    /// Executes `POST /api/rpc app.state` with `if_none_match` over real cross-host
    /// `turmoil::net::TcpStream` from `"web-client"` to `(self.host_name, SIM_WEB_PORT)`.
    /// Coalesces with any already in-flight `app.state` refresh first so two concurrent
    /// requests never send the same stale `if_none_match` ETag.
    pub fn refresh_server_snapshot_if_changed_world(
        &mut self,
        world: &mut SimWorld,
    ) -> Result<(bool, usize)> {
        if self.has_in_flight_snapshot_refresh() {
            self.pump_until(world, 15_000, true, |sess, _| {
                Ok(!sess.has_in_flight_snapshot_refresh())
            })?;
        }
        let etag = self
            .driver
            .lock()
            .backend
            .as_ref()
            .and_then(|b| b.last_state_hash());
        let mut params = json!({ "view": "mobile" });
        if let Some(h) = etag {
            params["if_none_match"] = json!(h);
        }
        let (val, raw_len) =
            world.web_rpc_raw(&self.host_name, &self.session_token, "app.state", params)?;
        self.refresh_requested.store(false, Ordering::SeqCst);
        let now_ms = world.now_ms();
        self.wire_log.record_http_call(WebHttpWireCall {
            host: self.host_name.clone(),
            at_ms: now_ms,
            http_method: "POST".to_owned(),
            path: "/api/rpc".to_owned(),
            rpc_method: Some("app.state".to_owned()),
            status: 200,
            req_bytes: 0,
            resp_bytes: raw_len,
            response_json: Some(val.clone()),
        });
        self.apply_if_changed_snapshot(val, now_ms)
    }

    fn apply_if_changed_snapshot(&mut self, val: Value, now_ms: u64) -> Result<(bool, usize)> {
        self.http_app_state_calls.fetch_add(1, Ordering::SeqCst);
        let result_bytes = serde_json::to_vec(&val)?.len();
        if val["unchanged"].as_bool() == Some(true) {
            self.http_app_state_unchanged.fetch_add(1, Ordering::SeqCst);
            if let Some(h) = val["state_hash"].as_str()
                && let Some(backend) = self.driver.lock().backend.clone()
            {
                backend.set_state_hash(Some(h.to_owned()));
            }
            self.engine
                .lock()
                .unwrap()
                .health
                .record_snapshot_synced(now_ms);
            return Ok((true, result_bytes));
        }
        let snap: Snapshot = serde_json::from_value(val["snapshot"].clone())?;
        if let Some(backend) = self.driver.lock().backend.clone() {
            backend.set_state_hash(
                val["state_hash"]
                    .as_str()
                    .or(snap.state_hash.as_deref())
                    .map(str::to_owned),
            );
        }
        self.engine
            .lock()
            .unwrap()
            .update_server_snapshot_at(snap, now_ms);
        self.push_projected_snapshot_to_ui(now_ms)?;
        Ok((false, result_bytes))
    }

    fn check_zero_rebuild(&mut self, changes: &crate::ui_probe::MountChanges) -> Result<()> {
        let Some(watch) = &self.zero_rebuild_watch else {
            return Ok(());
        };
        self.zero_rebuild_pumps_checked += 1;
        for (name, id) in &watch.nodes {
            let deleted = changes.deleted.contains(id);
            let detached = changes.detached.contains(id);
            let recreated = changes.created.contains(id);
            let missing = !self.mounted.nodes.contains_key(id);
            ensure!(
                !deleted && !detached && !recreated && !missing,
                "WebUI 0-REBUILD VIOLATION [{}]: component {name:?} ({id:?}) was rebuilt/unmounted \
                 (deleted={deleted}, detached={detached}, recreated={recreated}, missing={missing}; \
                 frame created={} detached={} deleted={})",
                watch.context,
                changes.created.len(),
                changes.detached.len(),
                changes.deleted.len(),
            );
        }
        Ok(())
    }

    fn find_composer_input(&self) -> Result<NodeId> {
        self.mounted
            .input_by_placeholder("Message, #Task, @agent, /command…")
            .or_else(|| self.mounted.input_by_placeholder("Queue follow-up…"))
            .or_else(|| {
                self.mounted
                    .input_by_placeholder("Message (queues offline)…")
            })
            .or_else(|| self.mounted.input_by_placeholder("Reply as @"))
            .context("missing mounted WebUI chat composer input")
    }

    /// Arms continuous 0-rebuild verification on the mounted chat composer container and
    /// `<textarea>` input across every subsequent `pump()` / `event()` until cleared.
    pub fn watch_chat_composer_zero_rebuild(&mut self, context: impl Into<String>) -> Result<()> {
        let input_id = self.find_composer_input()?;
        let composer_id = self
            .mounted
            .node("Chat composer")
            .context("missing mounted WebUI 'Chat composer' container")?;
        self.zero_rebuild_watch = Some(ZeroRebuildWatch {
            context: context.into(),
            nodes: vec![
                ("Chat composer".to_owned(), composer_id),
                ("Chat composer input".to_owned(), input_id),
            ],
        });
        Ok(())
    }

    pub fn clear_zero_rebuild_watch(&mut self) {
        self.zero_rebuild_watch = None;
    }

    pub fn zero_rebuild_pumps_checked(&self) -> usize {
        self.zero_rebuild_pumps_checked
    }

    /// Simulates the Mobile WebUI `index.html` `visualViewport` keyboard host event
    /// (`canban:viewport:keyboard`) and `#app` height resize.
    pub fn set_web_keyboard(&mut self, open: bool, height: f32) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        let effective_h = if open && height > 0.0 { height } else { 0.0 };
        self.core.host_event(
            "canban:viewport:keyboard",
            &json!({ "open": open, "height": effective_h }),
        );
        self.core.set_viewport(nsh_core::geometry::size(
            px(393.0),
            px((852.0 - effective_h).max(200.0)),
        ));
        let changes = self.mounted.pump_web_changes(&mut self.core, &self.clock)?;
        self.check_zero_rebuild(&changes)
    }

    /// Dispatches `EventKind::Focus` on the mounted chat composer input.
    pub fn focus_composer(&mut self) -> Result<()> {
        let input = self.find_composer_input()?;
        self.event(input, EventKind::Focus, &EventPayload::None)
    }

    /// Dispatches `EventKind::Blur` on the mounted chat composer input.
    pub fn blur_composer(&mut self) -> Result<()> {
        let input = self.find_composer_input()?;
        self.event(input, EventKind::Blur, &EventPayload::None)
    }

    pub fn pump(&mut self) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        let changes = self.mounted.pump_web_changes(&mut self.core, &self.clock)?;
        self.check_zero_rebuild(&changes)
    }

    fn event(&mut self, node: NodeId, kind: EventKind, payload: &EventPayload) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        ensure!(
            self.core.component_event(node, kind, payload),
            "{kind:?} handler missing on {node:?}"
        );
        let changes = self.mounted.pump_web_changes(&mut self.core, &self.clock)?;
        self.check_zero_rebuild(&changes)
    }

    pub fn press(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .node(label)
            .with_context(|| format!("missing WebUI control {label:?}"))?;
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    /// Presses a visible mounted button (matched by label or text) and asserts it is NOT disabled.
    pub fn press_enabled_button(&mut self, label: &str) -> Result<()> {
        let node = self
            .mounted
            .find_button(label)
            .with_context(|| format!("missing mounted WebUI button {label:?}"))?;
        ensure!(
            !self.mounted.is_disabled(node),
            "mounted WebUI button {label:?} is disabled (expected enabled)"
        );
        self.event(node, EventKind::Press, &EventPayload::None)
    }

    pub fn type_composer(&mut self, text: &str) -> Result<()> {
        let input = self
            .mounted
            .input_by_placeholder("Message, #Task, @agent, /command…")
            .or_else(|| self.mounted.input_by_placeholder("Queue follow-up…"))
            .or_else(|| {
                self.mounted
                    .input_by_placeholder("Message (queues offline)…")
            })
            .or_else(|| self.mounted.input_by_placeholder("Reply as @"))
            .context("missing mounted WebUI chat composer input")?;
        self.text_input_seq = self.text_input_seq.wrapping_add(1);
        self.mounted.set_input_value(input, text);
        self.event(
            input,
            EventKind::ChangeText,
            &EventPayload::Text {
                text: text.to_owned(),
                count: self.text_input_seq,
            },
        )
    }

    pub fn act(&mut self, action: impl FnOnce(Ui, MobileState) + Send + 'static) -> Result<()> {
        self.driver.lock().next.replace(Box::new(action));
        self.press(WEBUI_ACT_CONTROL)
    }

    pub fn read<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(Ui, MobileState) -> T + Send + 'static,
    ) -> Result<T> {
        let result = Arc::new(Mutex::new(None));
        let out = result.clone();
        self.act(move |ui, st| {
            out.lock().unwrap().replace(read(ui, st));
        })?;
        result
            .lock()
            .unwrap()
            .take()
            .context("WebUI observation missing")
    }

    fn sync_clock_to(&self, target_ms: u64) {
        self.driver
            .lock()
            .world_now_ms
            .store(target_ms, Ordering::SeqCst);
        let cur = self.clock.unix_ms() as u64;
        if target_ms > cur {
            self.clock
                .advance_to(self.clock.now() + Duration::from_millis(target_ms - cur));
        }
    }

    fn flush_ui_requests(&mut self, now_ms: u64) -> Result<bool> {
        let queued: Vec<WebRpcRequest> = self.driver.lock().requests.drain(..).collect();
        if queued.is_empty() {
            return Ok(false);
        }
        let is_offline = *self.offline.lock().unwrap();
        let mut projected_dirty = false;
        let mut delivered_immediate = false;
        for req in queued {
            if !is_offline
                && req.method == "chat.messages.list"
                && let Some(stale) = self.stale_chat_list_override.take()
            {
                self.rpc_log.push(WebRecordedRpc {
                    method: req.method,
                    params: req.params.clone(),
                    queued_offline: false,
                });
                let _ = self.engine.lock().unwrap().record_online_read(
                    req.method,
                    &req.params,
                    &stale,
                    now_ms,
                );
                let _ = req.response.send(Ok(stale));
                delivered_immediate = true;
                continue;
            }
            let decision = canban_sync::classify_remote_mutation(req.method, &req.params);
            let is_queueable = matches!(decision, canban_sync::QueueDecision::Queue(_));
            // Faithfully mirror `backend_web::call_routed`: route ALL queueable mutations through
            // `WebSyncEngine::try_enqueue_offline` at t=0ms, tagging online enqueues with
            // `optimistic_online: true` so `mobile/chats.rs` & `presenter.rs` distinguish them
            // from true offline queuing.
            if is_queueable {
                let maybe_enqueued = self.engine.lock().unwrap().try_enqueue_offline(
                    req.method,
                    &req.params,
                    now_ms,
                );
                if let Some(mut res) = maybe_enqueued {
                    if !is_offline
                        && let Ok(ref mut receipt) = res
                        && let Some(obj) = receipt.as_object_mut()
                    {
                        obj.insert("optimistic_online".into(), json!(true));
                    }
                    self.rpc_log.push(WebRecordedRpc {
                        method: req.method,
                        params: req.params,
                        queued_offline: is_offline,
                    });
                    projected_dirty = true;
                    let _ = req.response.send(res);
                    delivered_immediate = true;
                    continue;
                }
            }
            if is_offline {
                if let canban_sync::QueueDecision::RejectOffline(msg) = decision {
                    self.rpc_log.push(WebRecordedRpc {
                        method: req.method,
                        params: req.params,
                        queued_offline: true,
                    });
                    let _ = req.response.send(Err(anyhow!("{msg}")));
                    delivered_immediate = true;
                    continue;
                }
                let cached =
                    self.engine
                        .lock()
                        .unwrap()
                        .cached_read(req.method, &req.params, now_ms);
                self.rpc_log.push(WebRecordedRpc {
                    method: req.method,
                    params: req.params,
                    queued_offline: true,
                });
                let _ = req
                    .response
                    .send(cached.ok_or_else(|| anyhow!("offline: {} unavailable", req.method)));
                delivered_immediate = true;
                continue;
            }

            let rpc_id = self.alloc_health_rpc_id();
            let wire_params = {
                let mut eng = self.engine.lock().unwrap();
                eng.health.record_rpc_start(rpc_id, now_ms);
                eng.prepare_online_mutation_params(req.method, req.params, now_ms)
            };
            self.rpc_log.push(WebRecordedRpc {
                method: req.method,
                params: wire_params.clone(),
                queued_offline: false,
            });
            let timeout_ms = self.effective_http_timeout_ms(req.method);
            self.in_flight.push(InFlightWebRpc::WaitingUplink {
                rpc_id,
                method: req.method,
                params: wire_params,
                exec_at_ms: now_ms.saturating_add(self.wan_uplink_ms),
                downlink_ms: self.wan_downlink_ms,
                timeout_ms,
                deadline_ms: now_ms.saturating_add(timeout_ms),
                response: req.response,
                outbox_op_id: None,
                is_snapshot_refresh: false,
            });
        }
        if projected_dirty {
            self.push_projected_snapshot_to_ui(now_ms)?;
        }
        if delivered_immediate {
            self.pump()?;
        }
        Ok(delivered_immediate)
    }

    fn alloc_health_rpc_id(&mut self) -> u64 {
        let id = self.next_health_rpc_id;
        self.next_health_rpc_id = self.next_health_rpc_id.wrapping_add(1).max(1);
        id
    }

    fn pump_outbox_replay(&mut self, now_ms: u64) {
        if *self.offline.lock().unwrap() {
            return;
        }
        let batch: Vec<PendingReplay> = self
            .engine
            .lock()
            .unwrap()
            .next_ready_replays(now_ms, MAX_CONCURRENT_OUTBOX_IN_FLIGHT);
        for replay in batch {
            let rpc_id = self.alloc_health_rpc_id();
            self.engine
                .lock()
                .unwrap()
                .health
                .record_rpc_start(rpc_id, now_ms);
            let timeout_ms = self.effective_http_timeout_ms(replay.method);
            let (dummy_tx, _dummy_rx) = mpsc::unbounded_channel();
            self.in_flight.push(InFlightWebRpc::WaitingUplink {
                rpc_id,
                method: replay.method,
                params: replay.params,
                exec_at_ms: now_ms.saturating_add(self.wan_uplink_ms),
                downlink_ms: self.wan_downlink_ms,
                timeout_ms,
                deadline_ms: now_ms.saturating_add(timeout_ms),
                response: dummy_tx,
                outbox_op_id: Some(replay.mutation_id),
                is_snapshot_refresh: false,
            });
        }
    }

    fn pump_snapshot_refresh(&mut self, now_ms: u64) {
        if *self.offline.lock().unwrap() {
            self.refresh_requested.store(false, Ordering::SeqCst);
            return;
        }
        let has_in_flight_refresh = self.in_flight.iter().any(|item| match item {
            InFlightWebRpc::WaitingUplink {
                is_snapshot_refresh,
                ..
            }
            | InFlightWebRpc::InFlightTurmoil {
                is_snapshot_refresh,
                ..
            }
            | InFlightWebRpc::WaitingDownlink {
                is_snapshot_refresh,
                ..
            } => *is_snapshot_refresh,
        });
        if has_in_flight_refresh || !self.refresh_requested.swap(false, Ordering::SeqCst) {
            return;
        }
        let etag = self
            .driver
            .lock()
            .backend
            .as_ref()
            .and_then(|b| b.last_state_hash());
        let mut params = json!({ "view": "mobile" });
        if let Some(h) = etag {
            params["if_none_match"] = json!(h);
        }
        let rpc_id = self.alloc_health_rpc_id();
        self.engine
            .lock()
            .unwrap()
            .health
            .record_rpc_start(rpc_id, now_ms);
        let timeout_ms = self.effective_http_timeout_ms("app.state");
        let (dummy_tx, _dummy_rx) = mpsc::unbounded_channel();
        self.in_flight.push(InFlightWebRpc::WaitingUplink {
            rpc_id,
            method: "app.state",
            params,
            exec_at_ms: now_ms.saturating_add(self.wan_uplink_ms),
            downlink_ms: self.wan_downlink_ms,
            timeout_ms,
            deadline_ms: now_ms.saturating_add(timeout_ms),
            response: dummy_tx,
            outbox_op_id: None,
            is_snapshot_refresh: true,
        });
    }

    fn drain_server_push_to_wan_ws(&mut self) -> Result<()> {
        let is_offline = *self.offline.lock().unwrap();
        let Some(ws) = self.ws_client.as_mut() else {
            return Ok(());
        };
        while let Some(ev) = ws.try_recv() {
            match ev {
                SimWsInbound::Frame {
                    received_at_ms,
                    frame,
                } => {
                    if is_offline {
                        continue;
                    }
                    self.pending_ws.push_back(PendingWsFrame {
                        deliver_at_ms: received_at_ms.saturating_add(self.wan_downlink_ms),
                        frame,
                    });
                }
                SimWsInbound::Closed(code) => {
                    self.ws_last_close_code = code;
                }
            }
        }
        Ok(())
    }

    fn deliver_ready_ws_frames(&mut self, now_ms: u64, include_host_events: bool) -> Result<bool> {
        if *self.offline.lock().unwrap() {
            return Ok(false);
        }
        let backend = self
            .driver
            .lock()
            .backend
            .clone()
            .context("WebUI backend missing")?;
        while let Some(front) = self.pending_ws.front() {
            if front.deliver_at_ms > now_ms {
                break;
            }
            let item = self.pending_ws.pop_front().unwrap();
            let parsed = {
                let mut eng = self.engine.lock().unwrap();
                eng.health.record_ws_frame(now_ms);
                eng.parse_ws_event_frame(&item.frame, now_ms)
            };
            if let Some(ev) = parsed {
                match &ev {
                    BackendEvent::ChatDelta { .. } => {
                        self.ws_chat_deltas_delivered += 1;
                        backend.push_event(ev);
                    }
                    BackendEvent::Host { .. } => {
                        self.ws_state_changed_delivered += 1;
                        if include_host_events {
                            backend.push_event(ev);
                        }
                    }
                    _ => {
                        if include_host_events {
                            backend.push_event(ev);
                        }
                    }
                }
            }
        }

        let mut drained = Vec::new();
        {
            let mut guard = self.driver.lock();
            if let Some(rx) = guard.backend_rx.as_mut() {
                while let Ok(ev) = rx.try_recv() {
                    drained.push(ev);
                }
            }
        }
        let had_events = !drained.is_empty();
        if had_events {
            self.act(move |ui, _| {
                canban_ui::handle_backend_events(ui, drained);
            })?;
            if include_host_events {
                self.wait_refresh_settled()?;
            }
        }
        Ok(had_events)
    }

    /// Triggers a real `canban_ui::presenter::refresh(ui)` pass and waits until it settles.
    pub fn trigger_presenter_refresh(&mut self) -> Result<()> {
        self.act(|ui, _| {
            canban_ui::presenter::refresh(ui);
        })?;
        self.wait_refresh_settled()
    }

    fn wait_refresh_settled(&mut self) -> Result<()> {
        let backend = self
            .driver
            .lock()
            .backend
            .clone()
            .context("WebUI backend missing")?;
        let mut seen = backend.blocking_epoch();
        for _ in 0..500 {
            self.pump()?;
            if !self.read(|ui, _| ui.refreshing.get_untracked())? {
                return Ok(());
            }
            backend.wait_blocking_tick(&mut seen, Duration::from_millis(10));
        }
        bail!("WebUI refresh task did not settle deterministically within 5s")
    }

    pub fn step_world(&mut self, world: &mut SimWorld, include_host_events: bool) -> Result<()> {
        let now_before = world.now_ms();
        self.flush_ui_requests(now_before)?;
        self.pump_outbox_replay(now_before);
        self.pump_snapshot_refresh(now_before);

        // Dispatch ready HTTP `/api/rpc` calls over real cross-host `turmoil::net::TcpStream`
        // from `"web-client"` to `(self.host_name, SIM_WEB_PORT)` BEFORE stepping world, so
        // warm keep-alive requests arrive on the server in the very next virtual tick!
        let is_offline = *self.offline.lock().unwrap();
        let mut next_flight = Vec::with_capacity(self.in_flight.len());
        let mut completed_outbox_or_ui = Vec::new();
        for item in self.in_flight.drain(..) {
            if is_offline {
                match item {
                    InFlightWebRpc::WaitingUplink {
                        rpc_id,
                        method,
                        params,
                        response,
                        outbox_op_id,
                        is_snapshot_refresh,
                        ..
                    } => {
                        completed_outbox_or_ui.push((
                            rpc_id,
                            method,
                            params,
                            Err(anyhow!("WebUI offline: network partitioned")),
                            Some(response),
                            outbox_op_id,
                            is_snapshot_refresh,
                        ));
                    }
                    InFlightWebRpc::InFlightTurmoil {
                        rpc_id,
                        method,
                        params,
                        response,
                        outbox_op_id,
                        is_snapshot_refresh,
                        ..
                    }
                    | InFlightWebRpc::WaitingDownlink {
                        rpc_id,
                        method,
                        params,
                        response,
                        outbox_op_id,
                        is_snapshot_refresh,
                        ..
                    } => {
                        completed_outbox_or_ui.push((
                            rpc_id,
                            method,
                            params,
                            Err(anyhow!("WebUI offline: network partitioned")),
                            response,
                            outbox_op_id,
                            is_snapshot_refresh,
                        ));
                    }
                }
                continue;
            }
            match item {
                InFlightWebRpc::WaitingUplink {
                    rpc_id,
                    method,
                    params,
                    exec_at_ms,
                    downlink_ms,
                    timeout_ms,
                    deadline_ms,
                    response,
                    outbox_op_id,
                    is_snapshot_refresh,
                } => {
                    if self.enforce_http_timeouts && now_before >= deadline_ms {
                        self.http_timeouts_triggered += 1;
                        completed_outbox_or_ui.push((
                            rpc_id,
                            method,
                            params,
                            Err(anyhow!("Request timed out after {timeout_ms}ms")),
                            Some(response),
                            outbox_op_id,
                            is_snapshot_refresh,
                        ));
                    } else if exec_at_ms <= now_before {
                        let pool = world.web_http_pool();
                        let target_host = self.host_name.clone();
                        let session_token = self.session_token.clone();
                        let params_for_wire = params.clone();
                        let session_wire_log = self.wire_log.clone();
                        let world_wire_log = world.web_wire_log().clone();
                        let wire_dedup = Arc::clone(&self.wire_dedup);
                        let clock_ms = world.shared_elapsed_ms();
                        let (res_tx, res_rx) = mpsc::unbounded_channel::<(Result<Value>, usize)>();
                        world.web_client_spawn_local(move || async move {
                            let mut wire_bytes = 0usize;
                            let res = async {
                                let authority = format!("{target_host}:{SIM_WEB_PORT}");
                                let req = SimHttpRequest::post_json(
                                    "/api/rpc",
                                    &json!({
                                        "method": method,
                                        "params": &params_for_wire,
                                    }),
                                )?
                                .with_header("Host", &authority)
                                .with_header("Origin", format!("http://{authority}"))
                                .with_cookie_token(&session_token);
                                let req_bytes = req.body.len();
                                let resp = pool.roundtrip(&target_host, SIM_WEB_PORT, &req).await?;
                                let raw_len = resp.body.len();
                                wire_bytes = raw_len;
                                let parsed: Value = serde_json::from_slice(&resp.body)
                                    .with_context(|| {
                                        format!(
                                            "decode /api/rpc response for {method} (status={})",
                                            resp.status
                                        )
                                    })?;
                                let elapsed_ms = turmoil::sim_elapsed()
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or_else(|| clock_ms.load(Ordering::SeqCst));
                                let at_ms =
                                    crate::clock::SIM_EPOCH_BASE_MS.saturating_add(elapsed_ms);
                                let log_entry = WebHttpWireCall {
                                    host: target_host.clone(),
                                    at_ms,
                                    http_method: "POST".to_owned(),
                                    path: "/api/rpc".to_owned(),
                                    rpc_method: Some(method.to_owned()),
                                    status: resp.status,
                                    req_bytes,
                                    resp_bytes: raw_len,
                                    response_json: Some(parsed.clone()),
                                };
                                session_wire_log.record_http_call(log_entry.clone());
                                world_wire_log.record_http_call(log_entry);
                                if !(200..300).contains(&resp.status) {
                                    let msg = parsed
                                        .get("error")
                                        .and_then(|e| e.get("message"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("gateway error");
                                    bail!("HTTP {} {msg}", resp.status);
                                }
                                if let Some(err) = parsed.get("error") {
                                    let msg = err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("rpc error");
                                    bail!("{msg}");
                                }
                                let result = parsed.get("result").cloned().unwrap_or(Value::Null);
                                if is_audited_web_rpc(method) {
                                    wire_dedup.record_rpc_response(
                                        WireChannel::WebMobile,
                                        WEB_CLIENT_HOST,
                                        &target_host,
                                        method,
                                        &params_for_wire,
                                        &result,
                                    );
                                }
                                Ok(result)
                            }
                            .await;
                            let _ = res_tx.send((res, wire_bytes));
                        })?;
                        next_flight.push(InFlightWebRpc::InFlightTurmoil {
                            rpc_id,
                            method,
                            params,
                            downlink_ms,
                            timeout_ms,
                            deadline_ms,
                            rx: res_rx,
                            response: Some(response),
                            outbox_op_id,
                            is_snapshot_refresh,
                        });
                    } else {
                        next_flight.push(InFlightWebRpc::WaitingUplink {
                            rpc_id,
                            method,
                            params,
                            exec_at_ms,
                            downlink_ms,
                            timeout_ms,
                            deadline_ms,
                            response,
                            outbox_op_id,
                            is_snapshot_refresh,
                        });
                    }
                }
                InFlightWebRpc::InFlightTurmoil {
                    rpc_id,
                    method,
                    params,
                    downlink_ms,
                    timeout_ms,
                    deadline_ms,
                    mut rx,
                    response,
                    outbox_op_id,
                    is_snapshot_refresh,
                } => {
                    if self.enforce_http_timeouts && now_before >= deadline_ms {
                        self.http_timeouts_triggered += 1;
                        completed_outbox_or_ui.push((
                            rpc_id,
                            method,
                            params,
                            Err(anyhow!("Request timed out after {timeout_ms}ms")),
                            response,
                            outbox_op_id,
                            is_snapshot_refresh,
                        ));
                        continue;
                    }
                    match rx.try_recv() {
                        Ok((res, wire_bytes)) => {
                            let transfer_ms = self
                                .wan_bandwidth_bps
                                .filter(|&bps| bps > 0)
                                .map_or(0, |bps| (wire_bytes as u64).saturating_mul(1_000) / bps);
                            let total_downlink = downlink_ms.saturating_add(transfer_ms);
                            if total_downlink == 0 {
                                completed_outbox_or_ui.push((
                                    rpc_id,
                                    method,
                                    params,
                                    res,
                                    response,
                                    outbox_op_id,
                                    is_snapshot_refresh,
                                ));
                            } else {
                                next_flight.push(InFlightWebRpc::WaitingDownlink {
                                    rpc_id,
                                    method,
                                    params,
                                    reply_at_ms: now_before.saturating_add(total_downlink),
                                    timeout_ms,
                                    deadline_ms,
                                    result: res,
                                    response,
                                    outbox_op_id,
                                    is_snapshot_refresh,
                                });
                            }
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            completed_outbox_or_ui.push((
                                rpc_id,
                                method,
                                params,
                                Err(anyhow!("turmoil WebUI HTTP task closed unexpectedly")),
                                response,
                                outbox_op_id,
                                is_snapshot_refresh,
                            ));
                        }
                        Err(mpsc::error::TryRecvError::Empty) => {
                            next_flight.push(InFlightWebRpc::InFlightTurmoil {
                                rpc_id,
                                method,
                                params,
                                downlink_ms,
                                timeout_ms,
                                deadline_ms,
                                rx,
                                response,
                                outbox_op_id,
                                is_snapshot_refresh,
                            });
                        }
                    }
                }
                InFlightWebRpc::WaitingDownlink {
                    rpc_id,
                    method,
                    params,
                    reply_at_ms,
                    timeout_ms,
                    deadline_ms,
                    result,
                    response,
                    outbox_op_id,
                    is_snapshot_refresh,
                } => {
                    if self.enforce_http_timeouts
                        && now_before >= deadline_ms
                        && reply_at_ms > deadline_ms
                    {
                        self.http_timeouts_triggered += 1;
                        completed_outbox_or_ui.push((
                            rpc_id,
                            method,
                            params,
                            Err(anyhow!("Request timed out after {timeout_ms}ms")),
                            response,
                            outbox_op_id,
                            is_snapshot_refresh,
                        ));
                    } else if reply_at_ms <= now_before {
                        completed_outbox_or_ui.push((
                            rpc_id,
                            method,
                            params,
                            result,
                            response,
                            outbox_op_id,
                            is_snapshot_refresh,
                        ));
                    } else {
                        next_flight.push(InFlightWebRpc::WaitingDownlink {
                            rpc_id,
                            method,
                            params,
                            reply_at_ms,
                            timeout_ms,
                            deadline_ms,
                            result,
                            response,
                            outbox_op_id,
                            is_snapshot_refresh,
                        });
                    }
                }
            }
        }
        self.in_flight = next_flight;

        let had_completed = !completed_outbox_or_ui.is_empty();
        let mut should_refresh_ui_snap = false;
        for (rpc_id, method, params, res, response, outbox_op_id, is_snapshot_refresh) in
            completed_outbox_or_ui
        {
            {
                let mut eng = self.engine.lock().unwrap();
                if res.is_ok() {
                    eng.health.record_rpc_ok(rpc_id, now_before);
                } else {
                    eng.health.record_rpc_transport_error(rpc_id, now_before);
                }
            }
            if is_snapshot_refresh {
                self.http_app_state_calls.fetch_add(1, Ordering::SeqCst);
                if let Ok(val) = res {
                    if val["unchanged"].as_bool() == Some(true) {
                        self.http_app_state_unchanged.fetch_add(1, Ordering::SeqCst);
                        if let Some(h) = val["state_hash"].as_str()
                            && let Some(backend) = self.driver.lock().backend.clone()
                        {
                            backend.set_state_hash(Some(h.to_owned()));
                        }
                        self.engine
                            .lock()
                            .unwrap()
                            .health
                            .record_snapshot_synced(now_before);
                    } else if let Ok(snap) =
                        serde_json::from_value::<Snapshot>(val["snapshot"].clone())
                    {
                        if let Some(h) = val["state_hash"].as_str().or(snap.state_hash.as_deref())
                            && let Some(backend) = self.driver.lock().backend.clone()
                        {
                            backend.set_state_hash(Some(h.to_owned()));
                        }
                        self.engine
                            .lock()
                            .unwrap()
                            .update_server_snapshot_at(snap, now_before);
                        should_refresh_ui_snap = true;
                    }
                }
            } else if let Some(op_id) = outbox_op_id {
                let mut replay_delta: Option<(String, Value)> = None;
                {
                    let mut eng = self.engine.lock().unwrap();
                    match res {
                        Ok(val) => {
                            let outcome = eng.record_replay_ok(&op_id, &val, now_before);
                            if let ReplayOutcome::Applied {
                                emitted_chat_delta, ..
                            } = outcome
                            {
                                should_refresh_ui_snap = true;
                                if emitted_chat_delta
                                    && let Some(msg_val) = val.get("message")
                                    && let Some(tid) = msg_val
                                        .get("thread_id")
                                        .and_then(Value::as_str)
                                        .or_else(|| params.get("thread_id").and_then(Value::as_str))
                                {
                                    replay_delta = Some((tid.to_owned(), msg_val.clone()));
                                }
                            }
                        }
                        Err(err) => {
                            let _ =
                                eng.record_replay_err(&op_id, &err.to_string(), false, now_before);
                        }
                    }
                }
                if let Some((tid, msg_val)) = replay_delta
                    && let Some(backend) = self.driver.lock().backend.clone()
                {
                    backend.push_event(BackendEvent::ChatDelta {
                        host_id: "local".to_owned(),
                        thread_id: tid,
                        patch: None,
                        message: Some(msg_val),
                    });
                }
            } else {
                if let Ok(ref val) = res {
                    let mut eng = self.engine.lock().unwrap();
                    let _ = eng.record_online_read(method, &params, val, now_before);
                    let _ = eng.record_online_mutation(method, &params, val, now_before);
                }
                if let Some(tx) = response {
                    let _ = tx.send(res);
                }
            }
        }
        if should_refresh_ui_snap {
            self.push_projected_snapshot_to_ui(now_before)?;
        }

        world.step_once()?;
        let now_after = world.now_ms();
        self.sync_clock_to(now_after);
        self.drain_server_push_to_wan_ws()?;
        let had_ws_events = self.deliver_ready_ws_frames(now_after, include_host_events)?;
        if had_completed || should_refresh_ui_snap || had_ws_events {
            self.pump()?;
        }
        self.flush_ui_requests(now_after)?;
        self.pump_outbox_replay(now_after);
        self.pump_snapshot_refresh(now_after);
        Ok(())
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn pump_until<F>(
        &mut self,
        world: &mut SimWorld,
        timeout_ms: u64,
        include_host_events: bool,
        mut pred: F,
    ) -> Result<()>
    where
        F: FnMut(&mut Self, &SimWorld) -> Result<bool>,
    {
        let start = world.now_ms();
        loop {
            if pred(self, world)? {
                return Ok(());
            }
            if world.now_ms().saturating_sub(start) >= timeout_ms {
                let op_err = self
                    .read(|ui, _| ui.operation_error.get_untracked())
                    .unwrap_or_default();
                let rpc_methods: Vec<&'static str> =
                    self.rpc_log.iter().map(|r| r.method).collect();
                bail!(
                    "WebUiSimSession::pump_until timed out after {timeout_ms}ms virtual time \
                     (in_flight={}, pending_ws={}, ws_deltas={}, op_err={op_err:?}, rpcs={rpc_methods:?})",
                    self.in_flight.len(),
                    self.pending_ws.len(),
                    self.ws_chat_deltas_delivered
                );
            }
            self.step_world(world, include_host_events)?;
        }
    }

    pub fn has_in_flight_or_pending(&self) -> bool {
        !self.in_flight.is_empty()
            || self.refresh_requested.load(Ordering::SeqCst)
            || !self.driver.lock().requests.is_empty()
            || self.engine.lock().unwrap().pending_count() > 0
    }
}

/// Extracts concatenated plain text from a `ChatMessage`.
pub fn web_msg_text(msg: &ChatMessage) -> String {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            canban_types::ChatContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}
