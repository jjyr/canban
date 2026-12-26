//! Simulated WebUI HTTP/1.1 wire client, keep-alive pool, Axum `turmoil` listener,
//! wire audit log (`WebWireLog`), and WebUI gateway RPC/pairing orchestration on [`SimWorld`].

use super::{
    PRIMARY_CLIENT, SIM_WEB_PORT, SimWorld, WEB_CLIENT_HOST,
    local_driver::is_wire_dedup_audited_rpc,
};
use crate::wire_telemetry::WireChannel;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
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
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
};

/// Private WebUI client runtime, keep-alive pool, and wire-log sub-owner on [`SimWorld`].
///
/// Encapsulates the `"web-client"` Turmoil `LocalSet` command handle, HTTP keep-alive connection
/// pool, deterministic WebSocket connection sequence allocator, and [`WebWireLog`].
pub(super) struct SimWebClientState {
    ws_conn_seq: Arc<AtomicU64>,
    wire_log: WebWireLog,
    client_rt: Arc<Mutex<Option<tokio::runtime::Handle>>>,
    client_cmd_tx: Arc<Mutex<Option<mpsc::UnboundedSender<WebClientCommand>>>>,
    http_pool: Arc<SimHttpKeepAlivePool>,
}

impl SimWebClientState {
    pub(super) fn new(
        client_rt: Arc<Mutex<Option<tokio::runtime::Handle>>>,
        client_cmd_tx: Arc<Mutex<Option<mpsc::UnboundedSender<WebClientCommand>>>>,
        http_pool: Arc<SimHttpKeepAlivePool>,
    ) -> Self {
        Self {
            ws_conn_seq: Arc::new(AtomicU64::new(0)),
            wire_log: WebWireLog::new(),
            client_rt,
            client_cmd_tx,
            http_pool,
        }
    }

    pub(super) fn wire_log(&self) -> &WebWireLog {
        &self.wire_log
    }

    pub(super) fn http_pool(&self) -> Arc<SimHttpKeepAlivePool> {
        Arc::clone(&self.http_pool)
    }

    pub(super) fn clear_host_pool(&self, host: &str) {
        self.http_pool.clear_host(host);
    }

    pub(super) fn client_rt_handle(&self) -> Option<tokio::runtime::Handle> {
        self.client_rt.lock().unwrap().clone()
    }

    pub(super) fn next_ws_connection_id(&self, srv_key: &str, srv_gen: u64) -> String {
        let seq = self.ws_conn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("web-ws:{srv_key}#s{srv_gen}:ws{seq}")
    }

    pub(super) fn spawn_local<F, Fut>(&self, f: F) -> Result<()>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let tx = self
            .client_cmd_tx
            .lock()
            .unwrap()
            .clone()
            .context("Simulated host 'web-client' is not running")?;
        tx.send(WebClientCommand {
            run: Box::new(move || Box::pin(f())),
        })
        .map_err(|_| anyhow!("'web-client' command channel closed"))?;
        Ok(())
    }
}

/// `axum::serve::Listener<Addr = SocketAddr>` (such as `TurmoilAxumListener`) as `ConnectInfo<SocketAddr>`.
#[derive(Clone)]
pub(crate) struct ConnectInfoMakeService(pub axum::Router);

impl<'a, L> tower::Service<axum::serve::IncomingStream<'a, L>> for ConnectInfoMakeService
where
    L: axum::serve::Listener<Addr = SocketAddr>,
{
    type Response = axum::Router;
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<std::result::Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: axum::serve::IncomingStream<'a, L>) -> Self::Future {
        let addr = *req.remote_addr();
        let router = self
            .0
            .clone()
            .layer(axum::Extension(axum::extract::ConnectInfo(addr)));
        std::future::ready(Ok(router))
    }
}

pub(super) struct TurmoilAxumListener(pub(super) turmoil::net::TcpListener);

impl axum::serve::Listener for TurmoilAxumListener {
    type Io = turmoil::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok((stream, addr)) => return (stream, addr),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// Extracts the `canban_web_session` cookie token from a `Set-Cookie` header value.
pub fn extract_session_cookie_token(set_cookie: &str) -> Option<String> {
    let prefix = format!("{}=", canban_web::SESSION_COOKIE_NAME);
    let rest = set_cookie.strip_prefix(&prefix)?;
    let token = rest.split(';').next()?.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
}

// ============================================================================
// WebUI Wire Audit Log (`WebWireLog`) — ready for universal wire-dedup oracles
// ============================================================================

/// Recorded inbound WebSocket frame received over `GET /api/events`.
#[derive(Clone, Debug)]
pub struct WebWsWireFrame {
    pub host: String,
    pub received_at_ms: u64,
    pub topic: String,
    pub seq_id: Option<String>,
    pub seq_num: Option<u64>,
    pub thread_id: Option<String>,
    pub message_id: Option<String>,
    pub patch_kind: Option<String>,
    pub delta_text: Option<String>,
    pub full_message: Option<Value>,
    pub raw_bytes: usize,
    pub frame: Value,
}

/// Recorded HTTP request/response observed over the WebUI gateway wire.
#[derive(Clone, Debug)]
pub struct WebHttpWireCall {
    pub host: String,
    pub at_ms: u64,
    pub http_method: String,
    pub path: String,
    pub rpc_method: Option<String>,
    pub status: u16,
    pub req_bytes: usize,
    pub resp_bytes: usize,
    pub response_json: Option<Value>,
}

#[derive(Debug, Default)]
struct WebWireLogInner {
    ws_frames: Vec<WebWsWireFrame>,
    http_calls: Vec<WebHttpWireCall>,
}

/// Lightweight thread-safe WebUI wire recorder capturing WS `/api/events` frames
/// (`seq`/IDs, `ChatDelta` chunks, `FullMessage` payloads) and HTTP `/api/rpc` calls.
#[derive(Clone, Debug, Default)]
pub struct WebWireLog {
    inner: Arc<Mutex<WebWireLogInner>>,
}

impl WebWireLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_ws_frame(
        &self,
        host: &str,
        received_at_ms: u64,
        raw_bytes: usize,
        frame: &Value,
    ) {
        let topic = frame["topic"].as_str().unwrap_or_default().to_owned();
        let seq_id = frame["id"].as_str().map(str::to_owned);
        let seq_num = seq_id.as_deref().and_then(|s| s.parse::<u64>().ok());
        let payload = &frame["payload"];
        let thread_id = payload["thread_id"].as_str().map(str::to_owned);
        let patch = payload.get("patch");
        let patch_kind = patch
            .and_then(|p| p.get("kind").or_else(|| p.get("type")))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let message_id = patch
            .and_then(|p| {
                p.get("message_id").and_then(Value::as_str).or_else(|| {
                    p.get("message")
                        .and_then(|m| m.get("id"))
                        .and_then(Value::as_str)
                })
            })
            .or_else(|| {
                payload
                    .get("message")
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
            })
            .map(str::to_owned);
        let delta_text = patch
            .and_then(|p| p.get("delta").and_then(Value::as_str))
            .map(str::to_owned);
        let full_message = patch
            .and_then(|p| p.get("message").cloned())
            .or_else(|| payload.get("message").cloned());
        self.inner.lock().unwrap().ws_frames.push(WebWsWireFrame {
            host: host.to_owned(),
            received_at_ms,
            topic,
            seq_id,
            seq_num,
            thread_id,
            message_id,
            patch_kind,
            delta_text,
            full_message,
            raw_bytes,
            frame: frame.clone(),
        });
    }

    pub fn record_http_call(&self, entry: WebHttpWireCall) {
        self.inner.lock().unwrap().http_calls.push(entry);
    }

    pub fn ws_frames(&self) -> Vec<WebWsWireFrame> {
        self.inner.lock().unwrap().ws_frames.clone()
    }

    pub fn http_calls(&self) -> Vec<WebHttpWireCall> {
        self.inner.lock().unwrap().http_calls.clone()
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.ws_frames.clear();
        guard.http_calls.clear();
    }
}

// ============================================================================
// Deterministic HTTP/1.1 Wire Client over `turmoil::net::TcpStream`
// ============================================================================

/// HTTP/1.1 request transmitted over simulated `turmoil::net::TcpStream`.
#[derive(Clone, Debug)]
pub struct SimHttpRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout_ms: u64,
}

impl SimHttpRequest {
    pub fn get(path: impl Into<String>) -> Self {
        Self {
            method: "GET".to_owned(),
            path: path.into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout_ms: 10_000,
        }
    }

    pub fn post_json(path: impl Into<String>, payload: &Value) -> Result<Self> {
        let body = serde_json::to_vec(payload)?;
        Ok(Self {
            method: "POST".to_owned(),
            path: path.into(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body,
            timeout_ms: 10_000,
        })
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_cookie_token(self, token: &str) -> Self {
        self.with_header(
            "Cookie",
            format!("{}={token}", canban_web::SESSION_COOKIE_NAME),
        )
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    fn has_header_ignore_ascii_case(&self, target: &str) -> bool {
        self.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(target))
    }
}

/// HTTP/1.1 response received over simulated `turmoil::net::TcpStream`.
#[derive(Clone, Debug)]
pub struct SimHttpResponse {
    pub status: u16,
    /// Lowercased header names in wire order (preserving repeated headers such as `Set-Cookie`).
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl SimHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn headers_named(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn set_cookie_token(&self) -> Option<String> {
        self.headers_named("set-cookie")
            .into_iter()
            .find_map(extract_session_cookie_token)
    }

    pub fn json(&self) -> Result<Value> {
        if self.body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.body).context("decode HTTP JSON response body")
    }

    pub fn text(&self) -> Result<String> {
        String::from_utf8(self.body.clone()).context("decode HTTP UTF-8 response body")
    }
}

async fn read_until_subslice<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
    needle: &[u8],
    max_bytes: usize,
) -> Result<Option<usize>> {
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = buf.windows(needle.len()).position(|w| w == needle) {
            return Ok(Some(pos));
        }
        if buf.len() >= max_bytes {
            bail!("HTTP header/chunk line exceeded {max_bytes} bytes");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn read_exact_from_buf<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
    needed: usize,
) -> Result<Vec<u8>> {
    let mut tmp = [0u8; 8192];
    while buf.len() < needed {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            bail!(
                "unexpected EOF reading HTTP body ({} of {needed} bytes)",
                buf.len()
            );
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let out: Vec<u8> = buf.drain(..needed).collect();
    Ok(out)
}

/// Executes a single RFC 7230 HTTP/1.1 request/response exchange on an arbitrary async byte stream.
/// Returns `(response, connection_reusable)`.
pub async fn http1_roundtrip_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    req: &SimHttpRequest,
    default_host: &str,
    keep_alive: bool,
) -> Result<(SimHttpResponse, bool)> {
    let mut raw = Vec::with_capacity(256 + req.body.len());
    raw.extend_from_slice(req.method.as_bytes());
    raw.push(b' ');
    raw.extend_from_slice(req.path.as_bytes());
    raw.extend_from_slice(b" HTTP/1.1\r\n");

    if !req.has_header_ignore_ascii_case("host") {
        raw.extend_from_slice(b"Host: ");
        raw.extend_from_slice(default_host.as_bytes());
        raw.extend_from_slice(b"\r\n");
    }
    if !req.has_header_ignore_ascii_case("connection") {
        raw.extend_from_slice(if keep_alive {
            b"Connection: keep-alive\r\n" as &[u8]
        } else {
            b"Connection: close\r\n" as &[u8]
        });
    }
    let need_content_length =
        !req.body.is_empty() || matches!(req.method.as_str(), "POST" | "PUT" | "PATCH");
    if need_content_length && !req.has_header_ignore_ascii_case("content-length") {
        let cl = format!("Content-Length: {}\r\n", req.body.len());
        raw.extend_from_slice(cl.as_bytes());
    }
    for (k, v) in &req.headers {
        raw.extend_from_slice(k.as_bytes());
        raw.extend_from_slice(b": ");
        raw.extend_from_slice(v.as_bytes());
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(b"\r\n");
    raw.extend_from_slice(&req.body);

    stream.write_all(&raw).await?;
    stream.flush().await?;

    let mut buf = Vec::with_capacity(4096);
    let Some(hdr_end) = read_until_subslice(stream, &mut buf, b"\r\n\r\n", 64 * 1024).await? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "HTTP peer closed connection before response headers",
        )
        .into());
    };
    let header_bytes: Vec<u8> = buf.drain(..hdr_end + 4).collect();
    let header_text =
        std::str::from_utf8(&header_bytes[..hdr_end]).context("non-UTF8 HTTP response headers")?;
    let mut lines = header_text.split("\r\n");
    let status_line = lines.next().context("empty HTTP response status line")?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .with_context(|| format!("invalid HTTP status line: {status_line:?}"))?;

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut conn_close = false;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let v = val.trim().to_owned();
            if lower == "content-length" {
                content_length = v.parse::<usize>().ok();
            } else if lower == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if lower == "connection" && v.to_ascii_lowercase().contains("close") {
                conn_close = true;
            }
            headers.push((lower, v));
        }
    }

    let empty_status = matches!(status, 100..=199 | 204 | 304) || req.method == "HEAD";
    let (body, framed) = if empty_status {
        (Vec::new(), true)
    } else if is_chunked {
        let mut decoded = Vec::new();
        loop {
            let Some(line_end) = read_until_subslice(stream, &mut buf, b"\r\n", 16 * 1024).await?
            else {
                bail!("unexpected EOF reading HTTP chunk size");
            };
            let size_bytes: Vec<u8> = buf.drain(..line_end + 2).collect();
            let size_str = std::str::from_utf8(&size_bytes[..line_end])
                .context("invalid UTF-8 HTTP chunk size")?
                .split(';')
                .next()
                .unwrap_or("")
                .trim();
            let chunk_len = usize::from_str_radix(size_str, 16)
                .with_context(|| format!("invalid HTTP chunk size {size_str:?}"))?;
            if chunk_len == 0 {
                // Consume trailing headers / final CRLF.
                loop {
                    let Some(tr_end) =
                        read_until_subslice(stream, &mut buf, b"\r\n", 16 * 1024).await?
                    else {
                        break;
                    };
                    buf.drain(..tr_end + 2);
                    if tr_end == 0 {
                        break;
                    }
                }
                break;
            }
            let chunk = read_exact_from_buf(stream, &mut buf, chunk_len).await?;
            decoded.extend_from_slice(&chunk);
            let _crlf = read_exact_from_buf(stream, &mut buf, 2).await?;
        }
        (decoded, true)
    } else if let Some(len) = content_length {
        (read_exact_from_buf(stream, &mut buf, len).await?, true)
    } else {
        let mut out = buf;
        stream.read_to_end(&mut out).await?;
        (out, false)
    };

    let reusable = keep_alive && framed && !conn_close;
    Ok((
        SimHttpResponse {
            status,
            headers,
            body,
        },
        reusable,
    ))
}

/// Executes a fresh HTTP/1.1 request (`Connection: close`) over `turmoil::net::TcpStream`
/// from the currently executing Turmoil host runtime.
pub async fn turmoil_http_roundtrip_fresh(
    target_addr: &str,
    req: &SimHttpRequest,
) -> Result<SimHttpResponse> {
    let timeout = Duration::from_millis(req.timeout_ms.max(1));
    tokio::time::timeout(timeout, async {
        let mut stream = turmoil::net::TcpStream::connect(target_addr)
            .await
            .with_context(|| format!("turmoil TCP connect {target_addr}"))?;
        let (resp, _) = http1_roundtrip_on_stream(&mut stream, req, target_addr, false).await?;
        Ok::<SimHttpResponse, anyhow::Error>(resp)
    })
    .await
    .map_err(|_| {
        anyhow!(
            "turmoil HTTP request to {target_addr} timed out after {}ms",
            req.timeout_ms
        )
    })?
}

/// Persistent HTTP/1.1 Keep-Alive connection pool owned by `"web-client"` inside `turmoil`.
/// Mirrors browser HTTP/1.1 connection reuse so warm requests pay exactly 1 simulated WAN hop.
#[derive(Default)]
pub struct SimHttpKeepAlivePool {
    idle: Mutex<BTreeMap<(String, u16), Vec<turmoil::net::TcpStream>>>,
}

impl SimHttpKeepAlivePool {
    pub fn clear(&self) {
        self.idle.lock().unwrap().clear();
    }

    pub fn clear_host(&self, host: &str) {
        self.idle.lock().unwrap().retain(|(h, _), _| h != host);
    }

    pub async fn roundtrip(
        &self,
        target_host: &str,
        port: u16,
        req: &SimHttpRequest,
    ) -> Result<SimHttpResponse> {
        let key = (target_host.to_owned(), port);
        let default_host = format!("{target_host}:{port}");
        let timeout = Duration::from_millis(req.timeout_ms.max(1));
        tokio::time::timeout(timeout, async {
            let cached = self.idle.lock().unwrap().get_mut(&key).and_then(Vec::pop);
            if let Some(mut stream) = cached {
                match http1_roundtrip_on_stream(&mut stream, req, &default_host, true).await {
                    Ok((resp, reusable)) => {
                        if reusable {
                            let mut map = self.idle.lock().unwrap();
                            let entry = map.entry(key).or_default();
                            if entry.len() < 4 {
                                entry.push(stream);
                            }
                        }
                        return Ok(resp);
                    }
                    Err(err) if err.downcast_ref::<std::io::Error>().is_some() => {
                        // Idle keep-alive stream closed or reset (e.g. server bounce) — redial once.
                    }
                    Err(err) => return Err(err),
                }
            }
            let mut stream = turmoil::net::TcpStream::connect((target_host, port))
                .await
                .with_context(|| format!("turmoil TCP connect {target_host}:{port}"))?;
            let (resp, reusable) =
                http1_roundtrip_on_stream(&mut stream, req, &default_host, true).await?;
            if reusable {
                let mut map = self.idle.lock().unwrap();
                let entry = map.entry(key).or_default();
                if entry.len() < 4 {
                    entry.push(stream);
                }
            }
            Ok(resp)
        })
        .await
        .map_err(|_| {
            anyhow!(
                "turmoil HTTP keep-alive request to {target_host}:{port} timed out after {}ms",
                req.timeout_ms
            )
        })?
    }
}

type WebClientLocalTaskFn = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()>>> + Send>;

pub(super) struct WebClientCommand {
    pub(super) run: WebClientLocalTaskFn,
}

/// Guard for an auxiliary `canban_web` router bound on a server's `turmoil::net::TcpListener`.
/// Dropping the guard gracefully shuts down the auxiliary listener.
pub struct SimWebRouterGuard {
    stop_tx: Option<mpsc::UnboundedSender<()>>,
}

impl SimWebRouterGuard {
    pub fn stop(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for SimWebRouterGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl SimWorld {
    pub fn web_wire_log(&self) -> &WebWireLog {
        self.web.wire_log()
    }

    /// Allocates a fresh deterministic `WireDedupAudit` connection ID for a new WebUI WebSocket
    /// stream to `host_name`.
    pub fn next_web_ws_connection_id(&self, host_name: &str) -> String {
        let srv_key = self.resolve_server_name(host_name);
        let srv_gen = self
            .servers
            .get(srv_key)
            .map(|s| s.boot_generation.load(Ordering::SeqCst))
            .unwrap_or(0);
        self.web.next_ws_connection_id(srv_key, srv_gen)
    }

    pub fn web_http_pool(&self) -> Arc<SimHttpKeepAlivePool> {
        self.web.http_pool()
    }

    pub fn web_client_rt_handle(&self) -> Option<tokio::runtime::Handle> {
        self.web.client_rt_handle()
    }

    /// Spawns a `!Send` or `Send` task onto `"web-client"`'s Turmoil `LocalSet` without waiting.
    pub fn web_client_spawn_local<F, Fut>(&self, f: F) -> Result<()>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        self.web.spawn_local(f)
    }

    /// Executes an async operation (including `!Send` `WebClientEngine` futures) inside
    /// `"web-client"`'s Turmoil `LocalSet`, stepping `sim.step()` deterministically until it resolves.
    pub fn web_client_run_local<T, F, Fut>(&mut self, timeout_ms: u64, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + 'static,
    {
        let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Result<T>>();
        self.web_client_spawn_local(move || async move {
            let _ = done_tx.send(f().await);
        })?;
        let deadline = self
            .sim
            .elapsed()
            .saturating_add(Duration::from_millis(timeout_ms));
        loop {
            match done_rx.try_recv() {
                Ok(res) => return res,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    bail!("SimWorld::web_client_run_local task dropped without sending result");
                }
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            if self.sim.elapsed() >= deadline {
                bail!(
                    "{}",
                    self.trace.format_failure_with_state(
                        &format!(
                            "SimWorld::web_client_run_local timed out after {timeout_ms}ms virtual time"
                        ),
                        Some(&self.state_summary()),
                    )
                );
            }
            self.step_once()?;
        }
    }

    /// Executes an HTTP/1.1 request from `"web-client"` to `(host_name, port)` over cross-host
    /// `turmoil::net::TcpStream` using `"web-client"`'s persistent HTTP/1.1 keep-alive pool.
    pub fn web_http_request_on_port(
        &mut self,
        host_name: &str,
        port: u16,
        req: SimHttpRequest,
    ) -> Result<SimHttpResponse> {
        let target_host = self.resolve_server_name(host_name).to_owned();
        let pool = self.web.http_pool();
        let timeout_ms = req.timeout_ms.saturating_add(5_000);
        let target_clone = target_host.clone();
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            WEB_CLIENT_HOST,
            "web.http",
            format!("{} {}:{} {}", req.method, target_host, port, req.path),
        );
        self.web_client_run_local(timeout_ms, move || async move {
            pool.roundtrip(&target_clone, port, &req).await
        })
    }

    /// Executes an HTTP/1.1 request from `"web-client"` to `(host_name, SIM_WEB_PORT)` over
    /// cross-host `turmoil::net::TcpStream`.
    pub fn web_http_request(
        &mut self,
        host_name: &str,
        req: SimHttpRequest,
    ) -> Result<SimHttpResponse> {
        self.web_http_request_on_port(host_name, SIM_WEB_PORT, req)
    }

    /// Executes a fresh HTTP/1.1 request (`Connection: close`) over `turmoil::net::TcpStream`
    /// from an explicit Turmoil `source_host` (`"web-client"`, a server host such as
    /// `"local-server"` dialing `"127.0.0.1:7682"` to simulate a local loopback reverse proxy,
    /// or a client host such as `"ui-client"` to simulate a second distinct non-loopback peer).
    pub fn web_http_request_from_host(
        &mut self,
        source_host: &str,
        target_addr: &str,
        req: SimHttpRequest,
    ) -> Result<SimHttpResponse> {
        let addr_owned = target_addr.to_owned();
        let timeout_ms = req.timeout_ms.saturating_add(5_000);
        self.trace.record_actor(
            self.step_count(),
            self.elapsed_ms(),
            source_host,
            "web.http",
            format!("{} {} {}", req.method, target_addr, req.path),
        );
        if source_host == WEB_CLIENT_HOST {
            return self.web_client_run_local(timeout_ms, move || async move {
                turmoil_http_roundtrip_fresh(&addr_owned, &req).await
            });
        }
        if self.clients.contains_key(source_host) {
            return self.client_run_on(source_host, timeout_ms, move |_| async move {
                turmoil_http_roundtrip_fresh(&addr_owned, &req).await
            });
        }
        let srv_rt = self
            .server_rt_handle(source_host)
            .with_context(|| format!("Unknown or stopped source host '{source_host}'"))?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Result<SimHttpResponse>>();
        srv_rt.spawn(async move {
            let _ = tx.send(turmoil_http_roundtrip_fresh(&addr_owned, &req).await);
        });
        let deadline = self
            .sim
            .elapsed()
            .saturating_add(Duration::from_millis(timeout_ms));
        loop {
            match rx.try_recv() {
                Ok(res) => return res,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    bail!("web_http_request_from_host({source_host}) task dropped");
                }
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            if self.sim.elapsed() >= deadline {
                bail!("web_http_request_from_host({source_host} -> {target_addr}) timed out");
            }
            self.step_once()?;
        }
    }

    /// Executes an authenticated `POST /api/rpc` call from `"web-client"` to
    /// `(host_name, SIM_WEB_PORT)` over real cross-host `turmoil::net::TcpStream`, recording the
    /// HTTP call in `world.web_wire_log()` and returning `(result, raw_response_bytes)`.
    pub fn web_rpc_raw(
        &mut self,
        host_name: &str,
        session_token: &str,
        method: &str,
        params: Value,
    ) -> Result<(Value, usize)> {
        let target_host = self.resolve_server_name(host_name).to_owned();
        let authority = format!("{target_host}:{SIM_WEB_PORT}");
        let payload = json!({
            "method": method,
            "params": params,
        });
        let req = SimHttpRequest::post_json("/api/rpc", &payload)?
            .with_header("Host", &authority)
            .with_header("Origin", format!("http://{authority}"))
            .with_cookie_token(session_token);
        let req_bytes = req.body.len();
        let resp = self.web_http_request(&target_host, req)?;
        let raw_len = resp.body.len();
        let parsed: Value = if resp.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&resp.body).with_context(|| {
                format!(
                    "decode /api/rpc response for {method} on {target_host} (status={})",
                    resp.status
                )
            })?
        };
        self.web.wire_log().record_http_call(WebHttpWireCall {
            host: target_host.clone(),
            at_ms: self.now_ms(),
            http_method: "POST".to_owned(),
            path: "/api/rpc".to_owned(),
            rpc_method: Some(method.to_owned()),
            status: resp.status,
            req_bytes,
            resp_bytes: raw_len,
            response_json: Some(parsed.clone()),
        });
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
        if is_wire_dedup_audited_rpc(method) {
            self.telemetry.wire_dedup().record_rpc_response(
                WireChannel::WebMobile,
                WEB_CLIENT_HOST,
                &target_host,
                method,
                &params,
                &result,
            );
        }
        Ok((result, raw_len))
    }

    /// Executes an authenticated `POST /api/rpc` call from `"web-client"` to
    /// `(host_name, SIM_WEB_PORT)` over real cross-host `turmoil::net::TcpStream`.
    pub fn web_rpc(
        &mut self,
        host_name: &str,
        session_token: &str,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        self.web_rpc_raw(host_name, session_token, method, params)
            .map(|(v, _)| v)
    }

    /// Exchanges a pairing code over real cross-host `turmoil::net::TcpStream`
    /// (`POST /api/auth/pair` from `"web-client"` to `(host_name, SIM_WEB_PORT)`),
    /// returning `(session_id, session_token)`.
    pub fn web_pair_exchange(
        &mut self,
        host_name: &str,
        code: &str,
        device_label: &str,
    ) -> Result<(String, String)> {
        let target_host = self.resolve_server_name(host_name).to_owned();
        let authority = format!("{target_host}:{SIM_WEB_PORT}");
        let req = SimHttpRequest::post_json(
            "/api/auth/pair",
            &json!({
                "code": code,
                "device_label": device_label,
            }),
        )?
        .with_header("Host", &authority)
        .with_header("Origin", format!("http://{authority}"));
        let req_bytes = req.body.len();
        let resp = self.web_http_request(&target_host, req)?;
        let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        self.web.wire_log().record_http_call(WebHttpWireCall {
            host: target_host.clone(),
            at_ms: self.now_ms(),
            http_method: "POST".to_owned(),
            path: "/api/auth/pair".to_owned(),
            rpc_method: Some("web.pair.exchange".to_owned()),
            status: resp.status,
            req_bytes,
            resp_bytes: resp.body.len(),
            response_json: Some(parsed.clone()),
        });
        if resp.status != 200 || parsed["authenticated"].as_bool() != Some(true) {
            let msg = parsed["error"]["message"]
                .as_str()
                .unwrap_or("pairing exchange failed");
            bail!("HTTP {} {msg}", resp.status);
        }
        let session_id = parsed["session_id"]
            .as_str()
            .context("POST /api/auth/pair missing session_id")?
            .to_owned();
        let session_token = resp
            .set_cookie_token()
            .context("POST /api/auth/pair missing Set-Cookie session token")?;
        Ok((session_id, session_token))
    }

    /// Creates a pairing code via Desktop `MultiHostClient` (`web.pair.create`) and exchanges it
    /// from `"web-client"` over real cross-host `turmoil::net::TcpStream` (`POST /api/auth/pair`).
    pub fn web_pair_via_desktop(
        &mut self,
        host_name: &str,
        device_label: &str,
    ) -> Result<(String, String)> {
        let target_host = self.resolve_server_name(host_name).to_owned();
        let client_host_id = self.client_host_id_for_server(&target_host).to_owned();
        let pair_res = if self.client_named(PRIMARY_CLIENT).is_some()
            && (client_host_id != "local" || self.config.desktop_local)
        {
            let params = json!({ "host_id": client_host_id, "ttl_secs": 300 });
            match self.client_call("web.pair.create", params.clone(), None) {
                Ok(res) => res,
                Err(err) => {
                    let msg = format!("{err:#}").to_ascii_lowercase();
                    let is_transient_conn = msg.contains("closed multiplexed rpc stream")
                        || msg.contains("broken pipe")
                        || msg.contains("connection reset")
                        || msg.contains("not connected")
                        || msg.contains("unexpected eof")
                        || msg.contains("early eof");
                    if !is_transient_conn {
                        return Err(err);
                    }
                    // A previously half-open/RST yamux connection may surface on the first
                    // post-repair RPC before `MultiHostClient` reconnects; wait for recovery
                    // and retry once.
                    let _ = self.advance(Duration::from_millis(100));
                    let hid = client_host_id.clone();
                    let _ = self.wait_until(20_000, |w| {
                        Ok(w.client_host_summaries()
                            .iter()
                            .any(|s| s.id == hid && s.is_connected()))
                    });
                    self.client_call("web.pair.create", params, None)?
                }
            }
        } else {
            // [B-SETUP] Standalone/headless host fallback when no Desktop client is connected to
            // mint the pairing code before exchanging it over real Turmoil HTTP.
            self.server_call(&target_host, "web.pair.create", json!({ "ttl_secs": 300 }))?
        };
        let code = pair_res["code"]
            .as_str()
            .context("web.pair.create missing code")?
            .to_owned();
        self.web_pair_exchange(&target_host, &code, device_label)
    }

    /// Binds an auxiliary `canban_web` router on `(host_name, port)` inside `host_name`'s Turmoil
    /// runtime using real `TurmoilAxumListener` + `ConnectInfo<SocketAddr>`.
    pub fn spawn_web_router_on(
        &mut self,
        host_name: &str,
        port: u16,
        router: axum::Router,
    ) -> Result<SimWebRouterGuard> {
        let key = self.resolve_server_name(host_name).to_owned();
        let rt = self
            .server_rt_handle(&key)
            .with_context(|| format!("Server '{key}' runtime missing for spawn_web_router_on"))?;
        let (ready_tx, mut ready_rx) = mpsc::unbounded_channel::<Result<()>>();
        let (stop_tx, mut stop_rx) = mpsc::unbounded_channel::<()>();
        rt.spawn(async move {
            let listener = match turmoil::net::TcpListener::bind(("0.0.0.0", port)).await {
                Ok(l) => l,
                Err(err) => {
                    let _ = ready_tx.send(Err(anyhow!("bind turmoil web port {port}: {err}")));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            let _ = axum::serve(
                TurmoilAxumListener(listener),
                ConnectInfoMakeService(router),
            )
            .with_graceful_shutdown(async move {
                let _ = stop_rx.recv().await;
            })
            .await;
        });
        for _ in 0..200 {
            match ready_rx.try_recv() {
                Ok(Ok(())) => {
                    return Ok(SimWebRouterGuard {
                        stop_tx: Some(stop_tx),
                    });
                }
                Ok(Err(err)) => return Err(err),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    bail!("spawn_web_router_on({key}:{port}) task exited unexpectedly");
                }
                Err(mpsc::error::TryRecvError::Empty) => {
                    self.step_once()?;
                }
            }
        }
        bail!("spawn_web_router_on({key}:{port}) timed out binding listener")
    }
}
