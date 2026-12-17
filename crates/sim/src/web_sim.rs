//! Full-stack deterministic WebUI simulation host (`SimWebHost`), fault-injectable
//! `SimWebStorage`, and minimal RFC 6455 WebSocket client (`SimWsClient`) driving the
//! REAL `canban_ui::web_engine::WebClientEngine` against the REAL `canban_web::router`
//! and REAL `AppServer` + SQLite.

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Method, Request, header},
};
use canban_ui::web_engine::{
    StorageWriteError, WebClientEngine, WebFuture, WebHost, WebHttpRequest, WebHttpResponse,
    WebRpcError,
};
use canban_web::SESSION_COOKIE_NAME;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Notify,
};
use tower::ServiceExt as _;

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
    router: Router,
    storage: SimWebStorage,
    clock_ms: Arc<AtomicU64>,
    tab_id: u64,
    peer_addr: SocketAddr,
    host_header: String,
    origin_header: String,
    state: Arc<Mutex<SimWebHostState>>,
}

impl SimWebHost {
    pub fn new(router: Router, storage: SimWebStorage, initial_now_ms: u64) -> Self {
        let tab_id = storage.alloc_tab_id();
        Self {
            router,
            storage,
            clock_ms: Arc::new(AtomicU64::new(initial_now_ms)),
            tab_id,
            peer_addr: SocketAddr::from(([127, 0, 0, 1], 45_678)),
            host_header: "127.0.0.1:7421".to_owned(),
            origin_header: "http://127.0.0.1:7421".to_owned(),
            state: Arc::new(Mutex::new(SimWebHostState {
                online: true,
                ..Default::default()
            })),
        }
    }

    /// Spawns a second browser tab sharing the exact same `SimWebStorage`, `Router`, clock,
    /// and current cookie token, with independent HTTP fault queue and call log.
    pub fn spawn_tab(&self) -> Self {
        let cookie = self.state.lock().unwrap().cookie_token.clone();
        let online = self.state.lock().unwrap().online;
        let tab_id = self.storage.alloc_tab_id();
        Self {
            router: self.router.clone(),
            storage: self.storage.clone(),
            clock_ms: Arc::clone(&self.clock_ms),
            tab_id,
            peer_addr: self.peer_addr,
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

fn extract_cookie_token_from_set_cookie(set_cookie: &str) -> Option<String> {
    let prefix = format!("{SESSION_COOKIE_NAME}=");
    let rest = set_cookie.strip_prefix(&prefix)?;
    let token = rest.split(';').next()?.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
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
                st.recorded_http_calls
                    .push((req.method.clone(), req.path.clone(), rpc_method));
            }

            let cookie = this.state.lock().unwrap().cookie_token.clone();
            let http_method = Method::from_bytes(req.method.as_bytes()).unwrap_or(Method::POST);
            let mut builder = Request::builder()
                .method(http_method)
                .uri(&req.path)
                .header(header::HOST, &this.host_header)
                .header(header::ORIGIN, &this.origin_header)
                .header(header::ACCEPT, "application/json");
            if let Some(tok) = cookie {
                builder = builder.header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={tok}"));
            }
            let body = if let Some(payload) = req.body {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&payload).unwrap_or_default())
            } else {
                Body::empty()
            };
            let mut axum_req = builder
                .body(body)
                .map_err(|e| WebRpcError::RpcDomain(format!("build http req: {e}")))?;
            axum_req
                .extensions_mut()
                .insert(ConnectInfo(this.peer_addr));

            let resp =
                this.router.clone().oneshot(axum_req).await.map_err(|e| {
                    WebRpcError::NetworkTimeout(format!("router oneshot error: {e}"))
                })?;
            let status = resp.status().as_u16();
            if let Some(sc) = resp
                .headers()
                .get(header::SET_COOKIE)
                .and_then(|v| v.to_str().ok())
            {
                let parsed_tok = extract_cookie_token_from_set_cookie(sc);
                this.state.lock().unwrap().cookie_token = parsed_tok;
            }
            let raw = to_bytes(resp.into_body(), 4 * 1024 * 1024)
                .await
                .map_err(|e| WebRpcError::NetworkTimeout(format!("read body: {e}")))?;

            if drop_ack_after_commit {
                return Err(WebRpcError::NetworkTimeout(
                    "dropped HTTP ACK after server commit".to_owned(),
                ));
            }

            let parsed: Value = if raw.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&raw).unwrap_or_else(|_| {
                    json!({
                        "error": {
                            "message": String::from_utf8_lossy(&raw).trim().to_owned()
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
// Minimal RFC 6455 WebSocket Client for Live `canban_web::router` WS DST
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SimWsFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<u16>, String),
    Eof,
}

pub struct SimWsClient {
    stream: TcpStream,
    read_buf: Vec<u8>,
}

impl SimWsClient {
    /// Connects to a live `canban_web` gateway `/api/events` endpoint over loopback TCP
    /// using a standard RFC 6455 HTTP/1.1 Upgrade handshake.
    pub async fn connect(addr: SocketAddr, cookie_token: &str) -> Result<Self> {
        let mut stream = TcpStream::connect(addr)
            .await
            .with_context(|| format!("connect SimWsClient to {addr}"))?;
        let req = format!(
            "GET /api/events HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Origin: http://{addr}\r\n\
             Cookie: {SESSION_COOKIE_NAME}={cookie_token}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut read_buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
                .await
                .context("WS handshake read timed out")??;
            ensure!(n > 0, "WS server closed connection during handshake");
            read_buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = read_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            ensure!(read_buf.len() < 16_384, "WS handshake response too large");
        };
        let status_line = String::from_utf8_lossy(&read_buf[..header_end]);
        ensure!(
            status_line.starts_with("HTTP/1.1 101"),
            "expected HTTP/1.1 101 Switching Protocols, got: {status_line}"
        );
        let leftover = read_buf.split_off(header_end);
        Ok(Self {
            stream,
            read_buf: leftover,
        })
    }

    async fn send_masked_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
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
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }

    pub async fn send_text(&mut self, text: &str) -> Result<()> {
        self.send_masked_frame(0x1, text.as_bytes()).await
    }

    pub async fn send_pong(&mut self, payload: &[u8]) -> Result<()> {
        self.send_masked_frame(0xA, payload).await
    }

    async fn read_exact_buffered(&mut self, needed: usize, timeout: Duration) -> Result<bool> {
        let mut tmp = [0u8; 2048];
        while self.read_buf.len() < needed {
            let n = tokio::time::timeout(timeout, self.stream.read(&mut tmp))
                .await
                .map_err(|_| anyhow!("WS frame read timed out after {timeout:?}"))??;
            if n == 0 {
                return Ok(false);
            }
            self.read_buf.extend_from_slice(&tmp[..n]);
        }
        Ok(true)
    }

    pub async fn recv_frame(&mut self, timeout: Duration) -> Result<SimWsFrame> {
        if !self.read_exact_buffered(2, timeout).await? {
            return Ok(SimWsFrame::Eof);
        }
        let b0 = self.read_buf[0];
        let b1 = self.read_buf[1];
        let opcode = b0 & 0x0f;
        let masked = (b1 & 0x80) != 0;
        let len_code = b1 & 0x7f;

        let mut offset = 2usize;
        let payload_len = if len_code < 126 {
            len_code as usize
        } else if len_code == 126 {
            if !self.read_exact_buffered(offset + 2, timeout).await? {
                return Ok(SimWsFrame::Eof);
            }
            let v = u16::from_be_bytes([self.read_buf[offset], self.read_buf[offset + 1]]) as usize;
            offset += 2;
            v
        } else {
            if !self.read_exact_buffered(offset + 8, timeout).await? {
                return Ok(SimWsFrame::Eof);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&self.read_buf[offset..offset + 8]);
            offset += 8;
            u64::from_be_bytes(bytes) as usize
        };

        let mask = if masked {
            if !self.read_exact_buffered(offset + 4, timeout).await? {
                return Ok(SimWsFrame::Eof);
            }
            let m = [
                self.read_buf[offset],
                self.read_buf[offset + 1],
                self.read_buf[offset + 2],
                self.read_buf[offset + 3],
            ];
            offset += 4;
            Some(m)
        } else {
            None
        };

        if !self
            .read_exact_buffered(offset + payload_len, timeout)
            .await?
        {
            return Ok(SimWsFrame::Eof);
        }

        let mut payload = self.read_buf[offset..offset + payload_len].to_vec();
        self.read_buf.drain(..offset + payload_len);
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
}
