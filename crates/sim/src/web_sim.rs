//! Full-stack deterministic WebUI simulation host (`SimWebHost`), fault-injectable
//! `SimWebStorage`, and deterministic RFC 6455 WebSocket client (`SimWsClient`) driving the
//! REAL `canban_ui::web_engine::WebClientEngine` against the REAL `canban_web::router`
//! and REAL `AppServer` + SQLite over cross-host `turmoil::net::TcpStream`.

use anyhow::{Result, anyhow, bail};
use axum::Router;
use canban_ui::web_engine::{
    StorageWriteError, WebClientEngine, WebFuture, WebHost, WebHttpRequest, WebHttpResponse,
    WebRpcError,
};
use canban_web::SESSION_COOKIE_NAME;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, mpsc},
};

use crate::world::{
    ConnectInfoMakeService, SIM_WEB_PORT, SimHttpKeepAlivePool, SimHttpRequest, SimHttpResponse,
    SimWorld, WebHttpWireCall, WebWireLog, extract_session_cookie_token, http1_roundtrip_on_stream,
};

// ============================================================================
// SimWebStorage (shared across tabs & reloads, with quota & read-delay gates)
// ============================================================================

struct SimWebStorageInner {
    entries: BTreeMap<String, String>,
    byte_quota: Option<usize>,
    quota_exceeded_count: usize,
    hold_reads: bool,
    reads_started: usize,
    writes_count: usize,
    next_tab_id: u64,
}

#[derive(Clone)]
pub struct SimWebStorage {
    inner: Arc<Mutex<SimWebStorageInner>>,
    read_gate: Arc<Notify>,
}

impl Default for SimWebStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl SimWebStorage {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SimWebStorageInner {
                entries: BTreeMap::new(),
                byte_quota: None,
                quota_exceeded_count: 0,
                hold_reads: false,
                reads_started: 0,
                writes_count: 0,
                next_tab_id: 0,
            })),
            read_gate: Arc::new(Notify::new()),
        }
    }

    pub fn set_byte_quota(&self, quota: Option<usize>) {
        self.inner.lock().unwrap().byte_quota = quota;
    }

    pub fn set_hold_reads(&self, hold: bool) {
        self.inner.lock().unwrap().hold_reads = hold;
        if !hold {
            self.read_gate.notify_waiters();
        }
    }

    pub fn inject_raw(&self, key: &str, value: Option<&str>) {
        let mut st = self.inner.lock().unwrap();
        match value {
            Some(v) => {
                st.entries.insert(key.to_owned(), v.to_owned());
            }
            None => {
                st.entries.remove(key);
            }
        }
    }

    pub fn get_raw(&self, key: &str) -> Option<String> {
        self.inner.lock().unwrap().entries.get(key).cloned()
    }

    pub fn total_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum()
    }

    pub fn quota_exceeded_count(&self) -> usize {
        self.inner.lock().unwrap().quota_exceeded_count
    }

    pub fn reads_started(&self) -> usize {
        self.inner.lock().unwrap().reads_started
    }

    pub fn writes_count(&self) -> usize {
        self.inner.lock().unwrap().writes_count
    }

    pub fn alloc_tab_id(&self) -> u64 {
        let mut st = self.inner.lock().unwrap();
        st.next_tab_id = st.next_tab_id.saturating_add(1);
        st.next_tab_id
    }

    async fn read(&self, key: String) -> Option<String> {
        loop {
            let held = {
                let mut st = self.inner.lock().unwrap();
                st.reads_started += 1;
                st.hold_reads
            };
            if !held {
                break;
            }
            self.read_gate.notified().await;
        }
        self.inner.lock().unwrap().entries.get(&key).cloned()
    }

    fn write(
        &self,
        key: &str,
        value: Option<String>,
    ) -> std::result::Result<(), StorageWriteError> {
        let mut st = self.inner.lock().unwrap();
        st.writes_count += 1;
        match value {
            None => {
                st.entries.remove(key);
                Ok(())
            }
            Some(val) => {
                if let Some(limit) = st.byte_quota {
                    let cur_other: usize = st
                        .entries
                        .iter()
                        .filter(|(k, _)| k.as_str() != key)
                        .map(|(k, v)| k.len() + v.len())
                        .sum();
                    if cur_other + key.len() + val.len() > limit {
                        st.quota_exceeded_count += 1;
                        return Err(StorageWriteError::QuotaExceeded);
                    }
                }
                st.entries.insert(key.to_owned(), val);
                Ok(())
            }
        }
    }
}

// ============================================================================
// Single-connection duplex HTTP/1.1 helper (legacy compatibility for ChaosWebClient
// and WebUiSimSession sync refresh shims — zero ServiceExt bypass, zero OS sockets)
// ============================================================================

struct SingleDuplexListener {
    stream: Option<tokio::io::DuplexStream>,
    peer_addr: SocketAddr,
}

impl axum::serve::Listener for SingleDuplexListener {
    type Io = tokio::io::DuplexStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        if let Some(io) = self.stream.take() {
            return (io, self.peer_addr);
        }
        std::future::pending().await
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.peer_addr)
    }
}

/// Runs a full HTTP/1.1 request/response wire exchange against an Axum `Router` over an
/// in-memory `tokio::io::duplex` stream (no `tower::ServiceExt` bypass, no OS sockets).
pub(crate) async fn http1_roundtrip_duplex(
    router: Router,
    peer_addr: SocketAddr,
    default_host: &str,
    req: &SimHttpRequest,
) -> Result<SimHttpResponse> {
    let (mut client_io, server_io) = tokio::io::duplex(256 * 1024);
    let shutdown = Arc::new(Notify::new());
    let shutdown_srv = Arc::clone(&shutdown);
    let listener = SingleDuplexListener {
        stream: Some(server_io),
        peer_addr,
    };
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, ConnectInfoMakeService(router))
            .with_graceful_shutdown(async move {
                shutdown_srv.notified().await;
            })
            .await;
    });
    let res = http1_roundtrip_on_stream(&mut client_io, req, default_host, false).await;
    drop(client_io);
    shutdown.notify_one();
    let _ = srv_task.await;
    res.map(|(resp, _)| resp)
}

// ============================================================================
// SimHttpFault & SimWebHost
// ============================================================================

#[derive(Clone, Debug)]
pub enum SimHttpFault {
    Offline,
    NetworkTimeout,
    SyntheticStatus(u16, String),
    /// Executes the real HTTP request on `canban_web::router` (committing server state
    /// to SQLite!), then drops the response and returns `WebRpcError::NetworkTimeout`.
    DropAckAfterServerCommit,
}

#[derive(Clone)]
enum SimWebTransport {
    /// Real cross-host `turmoil::net::TcpStream` from `"web-client"` to `(host_name, port)`.
    Turmoil {
        host_name: String,
        port: u16,
        pool: Arc<SimHttpKeepAlivePool>,
        wire_log: WebWireLog,
    },
    /// In-memory HTTP/1.1 wire duplex stream used only by legacy `SimWebHost::new` callers
    /// that execute outside `world.web_client_run_local` (e.g. `ChaosWebClient`).
    DuplexRouter {
        router: Router,
        peer_addr: SocketAddr,
    },
}

#[derive(Default)]
struct SimWebHostState {
    online: bool,
    cookie_token: Option<String>,
    faults: BTreeMap<String, VecDeque<SimHttpFault>>,
    recorded_http_calls: Vec<(String, String, Option<String>)>,
    ws_connects: Vec<(u64, String)>,
    ws_sends: Vec<(u64, Value)>,
    ws_closes: Vec<u64>,
    js_socket_gen: u64,
    js_active_socket_gen: Option<u64>,
    dropped_ws_sends: usize,
    theme_syncs: Vec<Value>,
}

#[derive(Clone)]
pub struct SimWebHost {
    transport: SimWebTransport,
    storage: SimWebStorage,
    clock_ms: Arc<AtomicU64>,
    tab_id: u64,
    host_header: String,
    origin_header: String,
    state: Arc<Mutex<SimWebHostState>>,
}

impl SimWebHost {
    /// Constructs a `SimWebHost` wired over real cross-host `turmoil::net::TcpStream`
    /// from `"web-client"` to `(host_name, SIM_WEB_PORT)`.
    pub fn for_turmoil(
        world: &SimWorld,
        host_name: &str,
        storage: SimWebStorage,
        initial_now_ms: u64,
    ) -> Self {
        Self::for_turmoil_port(world, host_name, SIM_WEB_PORT, storage, initial_now_ms)
    }

    /// Constructs a `SimWebHost` wired over real cross-host `turmoil::net::TcpStream`
    /// from `"web-client"` to `(host_name, port)`.
    pub fn for_turmoil_port(
        world: &SimWorld,
        host_name: &str,
        port: u16,
        storage: SimWebStorage,
        initial_now_ms: u64,
    ) -> Self {
        let resolved = world.resolve_server_host_name(host_name).to_owned();
        let authority = format!("{resolved}:{port}");
        let tab_id = storage.alloc_tab_id();
        Self {
            transport: SimWebTransport::Turmoil {
                host_name: resolved,
                port,
                pool: world.web_http_pool(),
                wire_log: world.web_wire_log().clone(),
            },
            storage,
            clock_ms: Arc::new(AtomicU64::new(initial_now_ms)),
            tab_id,
            host_header: authority.clone(),
            origin_header: format!("http://{authority}"),
            state: Arc::new(Mutex::new(SimWebHostState {
                online: true,
                ..Default::default()
            })),
        }
    }

    /// Legacy compatibility constructor for callers that drive `WebClientEngine` synchronously
    /// outside `SimWorld::web_client_run_local` (e.g. `chaos.rs::ChaosWebClient`).
    /// Speaks real HTTP/1.1 wire framing over an in-memory duplex pipe (zero ServiceExt bypass, zero OS TCP).
    pub fn new(router: Router, storage: SimWebStorage, initial_now_ms: u64) -> Self {
        let tab_id = storage.alloc_tab_id();
        Self {
            transport: SimWebTransport::DuplexRouter {
                router,
                peer_addr: SocketAddr::from(([127, 0, 0, 1], 45_678)),
            },
            storage,
            clock_ms: Arc::new(AtomicU64::new(initial_now_ms)),
            tab_id,
            host_header: "127.0.0.1:7421".to_owned(),
            origin_header: "http://127.0.0.1:7421".to_owned(),
            state: Arc::new(Mutex::new(SimWebHostState {
                online: true,
                ..Default::default()
            })),
        }
    }

    /// Spawns a second browser tab sharing the exact same `SimWebStorage`, transport, clock,
    /// and current cookie token, with independent HTTP fault queue and call log.
    pub fn spawn_tab(&self) -> Self {
        let cookie = self.state.lock().unwrap().cookie_token.clone();
        let online = self.state.lock().unwrap().online;
        let tab_id = self.storage.alloc_tab_id();
        Self {
            transport: self.transport.clone(),
            storage: self.storage.clone(),
            clock_ms: Arc::clone(&self.clock_ms),
            tab_id,
            host_header: self.host_header.clone(),
            origin_header: self.origin_header.clone(),
            state: Arc::new(Mutex::new(SimWebHostState {
                online,
                cookie_token: cookie,
                ..Default::default()
            })),
        }
    }

    /// Simulates a full browser page reload: fresh `WebClientEngine` backed by a fresh
    /// tab host sharing the exact same persisted `SimWebStorage` & session cookie.
    pub fn reload_web_client(&self) -> WebClientEngine<SimWebHost> {
        WebClientEngine::new(self.spawn_tab())
    }

    pub fn storage(&self) -> &SimWebStorage {
        &self.storage
    }

    pub fn set_now_ms(&self, now_ms: u64) {
        self.clock_ms.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let prev = self.clock_ms.fetch_add(delta_ms, Ordering::SeqCst);
        prev.saturating_add(delta_ms)
    }

    pub fn set_online(&self, online: bool) {
        self.state.lock().unwrap().online = online;
    }

    pub fn set_cookie_token(&self, token: Option<String>) {
        self.state.lock().unwrap().cookie_token = token;
    }

    pub fn cookie_token(&self) -> Option<String> {
        self.state.lock().unwrap().cookie_token.clone()
    }

    /// Queues an HTTP fault for `target`, which may be an HTTP path (e.g. `"/api/auth/session"`),
    /// an RPC method name (e.g. `"chat.send"` or `"app.state"`), or `"*"` for any request.
    pub fn queue_fault(&self, target: &str, fault: SimHttpFault) {
        self.state
            .lock()
            .unwrap()
            .faults
            .entry(target.to_owned())
            .or_default()
            .push_back(fault);
    }

    pub fn http_calls(&self) -> Vec<(String, String, Option<String>)> {
        self.state.lock().unwrap().recorded_http_calls.clone()
    }

    pub fn rpc_call_count(&self, method: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .recorded_http_calls
            .iter()
            .filter(|(_, _, m)| m.as_deref() == Some(method))
            .count()
    }

    pub fn ws_connects(&self) -> Vec<(u64, String)> {
        self.state.lock().unwrap().ws_connects.clone()
    }

    pub fn ws_sends(&self) -> Vec<(u64, Value)> {
        self.state.lock().unwrap().ws_sends.clone()
    }

    pub fn ws_closes(&self) -> Vec<u64> {
        self.state.lock().unwrap().ws_closes.clone()
    }

    pub fn js_socket_gen(&self) -> u64 {
        self.state.lock().unwrap().js_socket_gen
    }

    pub fn js_active_socket_gen(&self) -> Option<u64> {
        self.state.lock().unwrap().js_active_socket_gen
    }

    pub fn dropped_ws_sends(&self) -> usize {
        self.state.lock().unwrap().dropped_ws_sends
    }

    pub fn theme_syncs(&self) -> Vec<Value> {
        self.state.lock().unwrap().theme_syncs.clone()
    }

    fn pop_matching_fault(&self, path: &str, rpc_method: Option<&str>) -> Option<SimHttpFault> {
        let mut st = self.state.lock().unwrap();
        if let Some(m) = rpc_method
            && let Some(q) = st.faults.get_mut(m)
            && let Some(f) = q.pop_front()
        {
            return Some(f);
        }
        if let Some(q) = st.faults.get_mut(path)
            && let Some(f) = q.pop_front()
        {
            return Some(f);
        }
        if let Some(q) = st.faults.get_mut("*")
            && let Some(f) = q.pop_front()
        {
            return Some(f);
        }
        None
    }
}

impl WebHost for SimWebHost {
    fn http_fetch(
        &self,
        req: WebHttpRequest,
    ) -> WebFuture<std::result::Result<WebHttpResponse, WebRpcError>> {
        let this = self.clone();
        Box::pin(async move {
            let rpc_method = req
                .body
                .as_ref()
                .and_then(|b| b.get("method"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_online = this.state.lock().unwrap().online;
            if !is_online {
                return Err(WebRpcError::Offline("simulated browser offline".to_owned()));
            }
            let fault = this.pop_matching_fault(&req.path, rpc_method.as_deref());
            let mut drop_ack_after_commit = false;
            match fault {
                Some(SimHttpFault::Offline) => {
                    return Err(WebRpcError::Offline("injected offline fault".to_owned()));
                }
                Some(SimHttpFault::NetworkTimeout) => {
                    return Err(WebRpcError::NetworkTimeout(
                        "injected network timeout".to_owned(),
                    ));
                }
                Some(SimHttpFault::SyntheticStatus(status, msg)) => {
                    return Ok(WebHttpResponse {
                        status,
                        body: json!({ "error": { "message": msg } }),
                    });
                }
                Some(SimHttpFault::DropAckAfterServerCommit) => {
                    drop_ack_after_commit = true;
                }
                None => {}
            }

            {
                let mut st = this.state.lock().unwrap();
                st.recorded_http_calls.push((
                    req.method.clone(),
                    req.path.clone(),
                    rpc_method.clone(),
                ));
            }

            let cookie = this.state.lock().unwrap().cookie_token.clone();
            let mut wire_headers = vec![
                ("Host".to_owned(), this.host_header.clone()),
                ("Origin".to_owned(), this.origin_header.clone()),
                ("Accept".to_owned(), "application/json".to_owned()),
            ];
            if let Some(tok) = cookie {
                wire_headers.push(("Cookie".to_owned(), format!("{SESSION_COOKIE_NAME}={tok}")));
            }
            let body_bytes = if let Some(payload) = req.body {
                wire_headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
                serde_json::to_vec(&payload).unwrap_or_default()
            } else {
                Vec::new()
            };
            let req_bytes = body_bytes.len();
            let sim_req = SimHttpRequest {
                method: req.method.clone(),
                path: req.path.clone(),
                headers: wire_headers,
                body: body_bytes,
                timeout_ms: 10_000,
            };

            let resp = match &this.transport {
                SimWebTransport::Turmoil {
                    host_name,
                    port,
                    pool,
                    wire_log,
                } => {
                    let resp = pool
                        .roundtrip(host_name, *port, &sim_req)
                        .await
                        .map_err(|e| {
                            WebRpcError::NetworkTimeout(format!("turmoil HTTP error: {e:#}"))
                        })?;
                    let parsed_for_log: Option<Value> = if resp.body.is_empty() {
                        None
                    } else {
                        serde_json::from_slice(&resp.body).ok()
                    };
                    wire_log.record_http_call(WebHttpWireCall {
                        host: host_name.clone(),
                        at_ms: this.now_ms(),
                        http_method: req.method.clone(),
                        path: req.path.clone(),
                        rpc_method: rpc_method.clone(),
                        status: resp.status,
                        req_bytes,
                        resp_bytes: resp.body.len(),
                        response_json: parsed_for_log,
                    });
                    resp
                }
                SimWebTransport::DuplexRouter { router, peer_addr } => {
                    http1_roundtrip_duplex(router.clone(), *peer_addr, &this.host_header, &sim_req)
                        .await
                        .map_err(|e| {
                            WebRpcError::NetworkTimeout(format!("duplex HTTP error: {e:#}"))
                        })?
                }
            };

            let status = resp.status;
            if let Some(sc) = resp.header("set-cookie") {
                let parsed_tok = extract_session_cookie_token(sc);
                this.state.lock().unwrap().cookie_token = parsed_tok;
            }

            if drop_ack_after_commit {
                return Err(WebRpcError::NetworkTimeout(
                    "dropped HTTP ACK after server commit".to_owned(),
                ));
            }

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
        })
    }

    fn ws_connect(&self, socket_gen: u64, path: &str) {
        let mut st = self.state.lock().unwrap();
        // Mirror `index.html`: `canban:ws:connect` calls `detachActiveSocket()` (NO bump)
        // and sets `socketGen = args.gen` (Rust is the monotonic authority).
        st.js_active_socket_gen = Some(socket_gen);
        st.js_socket_gen = socket_gen;
        st.ws_connects.push((socket_gen, path.to_owned()));
    }

    fn ws_send(&self, socket_gen: u64, payload: Value) -> bool {
        let mut st = self.state.lock().unwrap();
        // Mirror `index.html`: drop sends whose `gen` does not match JS `socketGen`.
        if st.js_socket_gen != socket_gen || st.js_active_socket_gen != Some(socket_gen) {
            st.dropped_ws_sends += 1;
            return false;
        }
        st.ws_sends.push((socket_gen, payload));
        true
    }

    fn ws_close(&self, socket_gen: u64) {
        let mut st = self.state.lock().unwrap();
        st.ws_closes.push(socket_gen);
        // Mirror `index.html`: `canban:ws:close` fences `args.gen === socketGen`,
        // detaches active socket, and bumps `socketGen += 1`.
        if st.js_socket_gen == socket_gen {
            st.js_active_socket_gen = None;
            st.js_socket_gen = st.js_socket_gen.saturating_add(1);
        }
    }

    fn storage_get(&self, key: &str) -> WebFuture<Option<String>> {
        let storage = self.storage.clone();
        let key = key.to_owned();
        Box::pin(async move { storage.read(key).await })
    }

    fn storage_set(
        &self,
        key: &str,
        value: Option<String>,
    ) -> WebFuture<std::result::Result<(), StorageWriteError>> {
        let storage = self.storage.clone();
        let key = key.to_owned();
        Box::pin(async move { storage.write(&key, value) })
    }

    fn now_ms(&self) -> u64 {
        self.clock_ms.load(Ordering::SeqCst)
    }

    fn tab_id(&self) -> u64 {
        self.tab_id
    }

    fn is_online(&self) -> bool {
        self.state.lock().unwrap().online
    }

    fn on_theme_sync(&self, payload: Value) {
        self.state.lock().unwrap().theme_syncs.push(payload);
    }
}

// ============================================================================
// Persistent `WebClientEngine<SimWebHost>` Actor on `"web-client"` LocalSet
// ============================================================================

type EngineOpFn =
    Box<dyn FnOnce(WebClientEngine<SimWebHost>) -> Pin<Box<dyn Future<Output = ()>>> + Send>;

/// Handle to a live `!Send` [`WebClientEngine<SimWebHost>`] resident on `"web-client"`'s
/// Turmoil `LocalSet`, allowing scenarios to interleave `SimWorld` operations (`client_call`,
/// `partition`, `advance`) between engine calls over real cross-host `turmoil` TCP.
pub struct SimWebEngineHandle {
    host: SimWebHost,
    tx: mpsc::UnboundedSender<EngineOpFn>,
}

impl SimWebEngineHandle {
    pub fn spawn(world: &mut SimWorld, host: SimWebHost) -> Result<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel::<EngineOpFn>();
        let host_clone = host.clone();
        world.web_client_spawn_local(move || async move {
            let engine = WebClientEngine::new(host_clone);
            while let Some(op) = rx.recv().await {
                op(engine.clone()).await;
            }
        })?;
        // Pump one step so the LocalSet task is initialized.
        world.step_once()?;
        Ok(Self { host, tx })
    }

    pub fn host(&self) -> &SimWebHost {
        &self.host
    }

    pub fn run<T, F, Fut>(&self, world: &mut SimWorld, timeout_ms: u64, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(WebClientEngine<SimWebHost>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + 'static,
    {
        let (res_tx, mut res_rx) = mpsc::unbounded_channel::<Result<T>>();
        self.tx
            .send(Box::new(move |eng| {
                Box::pin(async move {
                    let _ = res_tx.send(f(eng).await);
                })
            }))
            .map_err(|_| anyhow!("SimWebEngineHandle actor closed"))?;
        let start = world.elapsed_ms();
        loop {
            match res_rx.try_recv() {
                Ok(res) => return res,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    bail!("SimWebEngineHandle task dropped without sending result");
                }
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            if world.elapsed_ms().saturating_sub(start) >= timeout_ms {
                bail!("SimWebEngineHandle::run timed out after {timeout_ms}ms virtual time");
            }
            world.step_once()?;
        }
    }
}

// ============================================================================
// Deterministic RFC 6455 WebSocket Client over Cross-Host `turmoil::net::TcpStream`
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimWsFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<u16>, String),
    Eof,
}

enum SimWsOutbound {
    Text(String),
    Pong(Vec<u8>),
    Close,
}

/// Deterministic RFC 6455 WebSocket client executing on `"web-client"` over cross-host
/// `turmoil::net::TcpStream` (zero OS sockets, zero wall-clock sleeps/timeouts).
pub struct SimWsClient {
    outbound_tx: mpsc::UnboundedSender<SimWsOutbound>,
    inbound_rx: mpsc::UnboundedReceiver<Result<SimWsFrame>>,
}

impl SimWsClient {
    /// Connects from `"web-client"` to `(host_name, port)`'s `/api/events` endpoint over
    /// cross-host `turmoil::net::TcpStream` using an RFC 6455 HTTP/1.1 Upgrade handshake.
    pub fn connect(
        world: &mut SimWorld,
        host_name: &str,
        port: u16,
        cookie_token: &str,
    ) -> Result<Self> {
        let target_host = world.resolve_server_host_name(host_name).to_owned();
        let token = cookie_token.to_owned();
        let (ready_tx, mut ready_rx) = mpsc::unbounded_channel::<Result<()>>();
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel::<SimWsOutbound>();
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<Result<SimWsFrame>>();

        world.web_client_spawn_local(move || async move {
            run_turmoil_ws_client(target_host, port, token, ready_tx, outbound_rx, inbound_tx)
                .await;
        })?;

        let start = world.elapsed_ms();
        loop {
            match ready_rx.try_recv() {
                Ok(Ok(())) => {
                    return Ok(Self {
                        outbound_tx,
                        inbound_rx,
                    });
                }
                Ok(Err(err)) => return Err(err),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    bail!(
                        "SimWsClient handshake task exited unexpectedly for '{host_name}:{port}'"
                    );
                }
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            if world.elapsed_ms().saturating_sub(start) >= 10_000 {
                bail!("SimWsClient handshake timed out for '{host_name}:{port}'");
            }
            world.step_once()?;
        }
    }

    pub fn send_text(&mut self, text: &str) -> Result<()> {
        self.outbound_tx
            .send(SimWsOutbound::Text(text.to_owned()))
            .map_err(|_| anyhow!("SimWsClient closed"))
    }

    pub fn send_pong(&mut self, payload: &[u8]) -> Result<()> {
        self.outbound_tx
            .send(SimWsOutbound::Pong(payload.to_vec()))
            .map_err(|_| anyhow!("SimWsClient closed"))
    }

    /// Deterministically steps `world` until a WebSocket frame arrives or `timeout` virtual time elapses.
    pub fn recv_frame(&mut self, world: &mut SimWorld, timeout: Duration) -> Result<SimWsFrame> {
        let timeout_ms = timeout.as_millis() as u64;
        let start = world.elapsed_ms();
        loop {
            match self.inbound_rx.try_recv() {
                Ok(frame_res) => return frame_res,
                Err(mpsc::error::TryRecvError::Disconnected) => return Ok(SimWsFrame::Eof),
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            if world.elapsed_ms().saturating_sub(start) >= timeout_ms {
                bail!("SimWsClient::recv_frame timed out after {timeout:?} virtual time");
            }
            world.step_once()?;
        }
    }

    pub fn close(&mut self) {
        let _ = self.outbound_tx.send(SimWsOutbound::Close);
    }
}

impl Drop for SimWsClient {
    fn drop(&mut self) {
        self.close();
    }
}

async fn write_masked_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    writer.write_all(&frame).await?;
    writer.flush().await
}

async fn read_exact_buffered<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    read_buf: &mut Vec<u8>,
    needed: usize,
) -> std::io::Result<bool> {
    let mut tmp = [0u8; 2048];
    while read_buf.len() < needed {
        let n = reader.read(&mut tmp).await?;
        if n == 0 {
            return Ok(false);
        }
        read_buf.extend_from_slice(&tmp[..n]);
    }
    Ok(true)
}

async fn read_next_ws_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    read_buf: &mut Vec<u8>,
) -> Result<SimWsFrame> {
    if !read_exact_buffered(reader, read_buf, 2).await? {
        return Ok(SimWsFrame::Eof);
    }
    let b0 = read_buf[0];
    let b1 = read_buf[1];
    let opcode = b0 & 0x0f;
    let masked = (b1 & 0x80) != 0;
    let len_code = b1 & 0x7f;

    let mut offset = 2usize;
    let payload_len = if len_code < 126 {
        len_code as usize
    } else if len_code == 126 {
        if !read_exact_buffered(reader, read_buf, offset + 2).await? {
            return Ok(SimWsFrame::Eof);
        }
        let v = u16::from_be_bytes([read_buf[offset], read_buf[offset + 1]]) as usize;
        offset += 2;
        v
    } else {
        if !read_exact_buffered(reader, read_buf, offset + 8).await? {
            return Ok(SimWsFrame::Eof);
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&read_buf[offset..offset + 8]);
        offset += 8;
        u64::from_be_bytes(bytes) as usize
    };

    let mask = if masked {
        if !read_exact_buffered(reader, read_buf, offset + 4).await? {
            return Ok(SimWsFrame::Eof);
        }
        let m = [
            read_buf[offset],
            read_buf[offset + 1],
            read_buf[offset + 2],
            read_buf[offset + 3],
        ];
        offset += 4;
        Some(m)
    } else {
        None
    };

    if !read_exact_buffered(reader, read_buf, offset + payload_len).await? {
        return Ok(SimWsFrame::Eof);
    }

    let mut payload = read_buf[offset..offset + payload_len].to_vec();
    read_buf.drain(..offset + payload_len);
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }

    match opcode {
        0x1 => Ok(SimWsFrame::Text(
            String::from_utf8_lossy(&payload).into_owned(),
        )),
        0x8 => {
            if payload.len() >= 2 {
                let code = u16::from_be_bytes([payload[0], payload[1]]);
                let reason = String::from_utf8_lossy(&payload[2..]).into_owned();
                Ok(SimWsFrame::Close(Some(code), reason))
            } else {
                Ok(SimWsFrame::Close(None, String::new()))
            }
        }
        0x9 => Ok(SimWsFrame::Ping(payload)),
        0xA => Ok(SimWsFrame::Pong(payload)),
        other => bail!("unsupported WS opcode {other:#x}"),
    }
}

async fn run_turmoil_ws_client(
    target_host: String,
    port: u16,
    cookie_token: String,
    ready_tx: mpsc::UnboundedSender<Result<()>>,
    mut outbound_rx: mpsc::UnboundedReceiver<SimWsOutbound>,
    inbound_tx: mpsc::UnboundedSender<Result<SimWsFrame>>,
) {
    let stream = match turmoil::net::TcpStream::connect((target_host.as_str(), port)).await {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(anyhow!(
                "connect SimWsClient to {target_host}:{port}: {err}"
            )));
            return;
        }
    };
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let authority = format!("{target_host}:{port}");
    let req = format!(
        "GET /api/events HTTP/1.1\r\n\
         Host: {authority}\r\n\
         Origin: http://{authority}\r\n\
         Cookie: {SESSION_COOKIE_NAME}={cookie_token}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    if let Err(err) = write_half.write_all(req.as_bytes()).await {
        let _ = ready_tx.send(Err(anyhow!("SimWsClient handshake write failed: {err}")));
        return;
    }
    let _ = write_half.flush().await;

    let mut read_buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        match read_half.read(&mut tmp).await {
            Ok(0) => {
                let _ = ready_tx.send(Err(anyhow!("WS server closed connection during handshake")));
                return;
            }
            Ok(n) => {
                read_buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = read_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if read_buf.len() >= 16_384 {
                    let _ = ready_tx.send(Err(anyhow!("WS handshake response too large")));
                    return;
                }
            }
            Err(err) => {
                let _ = ready_tx.send(Err(anyhow!("WS handshake read error: {err}")));
                return;
            }
        }
    };
    let status_line = String::from_utf8_lossy(&read_buf[..header_end]);
    if !status_line.starts_with("HTTP/1.1 101") {
        let _ = ready_tx.send(Err(anyhow!(
            "expected HTTP/1.1 101 Switching Protocols, got: {status_line}"
        )));
        return;
    }
    let mut leftover = read_buf.split_off(header_end);
    let _ = ready_tx.send(Ok(()));

    loop {
        tokio::select! {
            biased;
            out = outbound_rx.recv() => {
                match out {
                    Some(SimWsOutbound::Text(txt)) => {
                        if write_masked_frame(&mut write_half, 0x1, txt.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(SimWsOutbound::Pong(payload)) => {
                        if write_masked_frame(&mut write_half, 0xA, &payload).await.is_err() {
                            break;
                        }
                    }
                    Some(SimWsOutbound::Close) | None => {
                        let _ = write_masked_frame(&mut write_half, 0x8, &1000u16.to_be_bytes()).await;
                        break;
                    }
                }
            }
            frame_res = read_next_ws_frame(&mut read_half, &mut leftover) => {
                match frame_res {
                    Ok(frame) => {
                        let is_terminal = matches!(frame, SimWsFrame::Close(_, _) | SimWsFrame::Eof);
                        if inbound_tx.send(Ok(frame)).is_err() || is_terminal {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = inbound_tx.send(Err(err));
                        break;
                    }
                }
            }
        }
    }
}
