use std::{
    collections::BTreeMap,
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    protocol::{
        AcpEvent, AcpInitializeParams, AcpInitializeResult, AcpJsonRpcError, AcpJsonRpcId,
        AcpPermissionRequest, AcpPermissionRequestParams, AcpPermissionResponse,
        AcpSessionCancelParams, AcpSessionLoadParams, AcpSessionLoadResult, AcpSessionNewParams,
        AcpSessionNewResult, AcpSessionPromptParams, AcpSessionPromptResult,
        AcpSessionSetModeParams, AcpSessionSetModelParams, AcpSessionUpdateParams,
        PermissionResponder, encode_jsonrpc_error_response, encode_jsonrpc_notification,
        encode_jsonrpc_request, encode_jsonrpc_response,
    },
    transport::{BoxFuture, StructuredSession},
};

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const READ_CHUNK_SIZE: usize = 8192;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_STREAM_CLOSED: i64 = -32099;

type PendingMap =
    BTreeMap<AcpJsonRpcId, oneshot::Sender<std::result::Result<Value, AcpJsonRpcError>>>;

/// Newline-delimited JSON-RPC 2.0 ACP client generic over any `AsyncRead` / `AsyncWrite`.
///
/// Production subprocesses pass child `stdout`/`stdin` pipes; deterministic simulation (`SimAcp`)
/// passes `tokio::io::duplex` streams so both run the exact same wire parser, partial-line
/// buffer, request/response correlator, and interleaved notification/permission router.
pub struct AcpStdioClient<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    next_id: AtomicI64,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    event_rx: Mutex<mpsc::Receiver<AcpEvent>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
    _io: PhantomData<fn() -> (R, W)>,
}

impl<R, W> std::fmt::Debug for AcpStdioClient<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpStdioClient")
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<R, W> Drop for AcpStdioClient<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

impl<R, W> AcpStdioClient<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    /// Starts background reader and writer tasks over `(reader, writer)`.
    pub fn new(reader: R, writer: W) -> Self {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel::<AcpEvent>(EVENT_CHANNEL_CAPACITY);
        let pending = Arc::new(Mutex::new(PendingMap::new()));

        let writer_pending = Arc::clone(&pending);
        let writer_task = tokio::spawn(run_writer(writer, outbound_rx, writer_pending));

        let reader_pending = Arc::clone(&pending);
        let reader_outbound = outbound_tx.clone();
        let reader_task = tokio::spawn(run_reader(
            reader,
            reader_pending,
            reader_outbound,
            event_tx,
        ));

        Self {
            next_id: AtomicI64::new(1),
            outbound_tx,
            pending,
            event_rx: Mutex::new(event_rx),
            reader_task,
            writer_task,
            _io: PhantomData,
        }
    }

    /// Sends a JSON-RPC 2.0 request and awaits the correlated response.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = AcpJsonRpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let frame = encode_jsonrpc_request(&id, method, params)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().await;
            map.insert(id.clone(), tx);
        }
        if self.outbound_tx.send(frame).await.is_err() {
            let mut map = self.pending.lock().await;
            map.remove(&id);
            bail!("ACP outbound writer closed before sending '{method}'");
        }
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(rpc_err)) => Err(rpc_err.into()),
            Err(_) => bail!("ACP connection closed while awaiting response for '{method}'"),
        }
    }

    /// Sends a JSON-RPC 2.0 notification (no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let frame = encode_jsonrpc_notification(method, params)?;
        self.outbound_tx
            .send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("ACP outbound writer closed before sending '{method}'"))
    }

    pub async fn initialize(&self, params: AcpInitializeParams) -> Result<AcpInitializeResult> {
        let value = self
            .request("initialize", serde_json::to_value(params)?)
            .await?;
        serde_json::from_value(value).context("failed to decode ACP initialize result")
    }

    pub async fn session_new(&self, params: AcpSessionNewParams) -> Result<AcpSessionNewResult> {
        let value = self
            .request("session/new", serde_json::to_value(params)?)
            .await?;
        serde_json::from_value(value).context("failed to decode ACP session/new result")
    }

    pub async fn session_load(&self, params: AcpSessionLoadParams) -> Result<AcpSessionLoadResult> {
        let requested_id = params.session_id.clone();
        let value = self
            .request("session/load", serde_json::to_value(params)?)
            .await?;
        let mut decoded: AcpSessionLoadResult = if value.is_null() {
            AcpSessionLoadResult::default()
        } else {
            serde_json::from_value(value).context("failed to decode ACP session/load result")?
        };
        if decoded.session_id.is_empty() {
            decoded.session_id = requested_id;
        }
        Ok(decoded)
    }

    pub async fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> Result<AcpSessionPromptResult> {
        let value = self
            .request("session/prompt", serde_json::to_value(params)?)
            .await?;
        serde_json::from_value(value).context("failed to decode ACP session/prompt result")
    }

    /// Sends a structured `session/prompt` request with arbitrary content blocks (text, image, resource).
    pub async fn session_prompt_blocks(
        &self,
        session_id: impl Into<String>,
        blocks: Vec<crate::protocol::AcpContentBlock>,
    ) -> Result<AcpSessionPromptResult> {
        self.session_prompt(AcpSessionPromptParams {
            session_id: session_id.into(),
            prompt: blocks,
            meta: None,
        })
        .await
    }

    pub async fn session_cancel(&self, params: AcpSessionCancelParams) -> Result<()> {
        self.notify("session/cancel", serde_json::to_value(params)?)
            .await
    }

    pub async fn session_set_model(&self, params: AcpSessionSetModelParams) -> Result<()> {
        let _ = self
            .request("session/set_model", serde_json::to_value(params)?)
            .await?;
        Ok(())
    }

    pub async fn session_set_mode(&self, params: AcpSessionSetModeParams) -> Result<()> {
        let _ = self
            .request("session/set_mode", serde_json::to_value(params)?)
            .await?;
        Ok(())
    }

    pub async fn set_reasoning_effort(&self, _effort: Option<String>) -> Result<()> {
        Ok(())
    }

    /// Replies to an incoming `session/request_permission` server-to-client request by ID.
    pub async fn respond_permission(
        &self,
        request_id: AcpJsonRpcId,
        response: AcpPermissionResponse,
    ) -> Result<()> {
        let frame = encode_jsonrpc_response(&request_id, serde_json::to_value(response)?)?;
        self.outbound_tx
            .send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("ACP outbound writer is closed"))
    }

    /// Receives the next interleaved ACP event (`session/update`, `session/request_permission`,
    /// protocol error, or stream close).
    pub async fn next_event(&self) -> Option<AcpEvent> {
        let mut rx = self.event_rx.lock().await;
        rx.recv().await
    }

    /// Non-blocking drain of an already-buffered ACP event without awaiting.
    pub fn try_next_event(&self) -> Option<AcpEvent> {
        let mut rx = self.event_rx.try_lock().ok()?;
        rx.try_recv().ok()
    }
}

impl<R, W> StructuredSession for AcpStdioClient<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn initialize(
        &self,
        params: AcpInitializeParams,
    ) -> BoxFuture<'_, Result<AcpInitializeResult>> {
        Box::pin(AcpStdioClient::initialize(self, params))
    }

    fn session_new(
        &self,
        params: AcpSessionNewParams,
    ) -> BoxFuture<'_, Result<AcpSessionNewResult>> {
        Box::pin(AcpStdioClient::session_new(self, params))
    }

    fn session_load(
        &self,
        params: AcpSessionLoadParams,
    ) -> BoxFuture<'_, Result<AcpSessionLoadResult>> {
        Box::pin(AcpStdioClient::session_load(self, params))
    }

    fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> BoxFuture<'_, Result<AcpSessionPromptResult>> {
        Box::pin(AcpStdioClient::session_prompt(self, params))
    }

    fn session_cancel(&self, params: AcpSessionCancelParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(AcpStdioClient::session_cancel(self, params))
    }

    fn session_set_model(&self, params: AcpSessionSetModelParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(AcpStdioClient::session_set_model(self, params))
    }

    fn session_set_mode(&self, params: AcpSessionSetModeParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(AcpStdioClient::session_set_mode(self, params))
    }

    fn set_reasoning_effort(&self, effort: Option<String>) -> BoxFuture<'_, Result<()>> {
        Box::pin(AcpStdioClient::set_reasoning_effort(self, effort))
    }

    fn respond_permission(
        &self,
        request_id: AcpJsonRpcId,
        response: AcpPermissionResponse,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(AcpStdioClient::respond_permission(
            self, request_id, response,
        ))
    }

    fn next_event(&self) -> BoxFuture<'_, Option<AcpEvent>> {
        Box::pin(AcpStdioClient::next_event(self))
    }

    fn try_next_event(&self) -> Option<AcpEvent> {
        AcpStdioClient::try_next_event(self)
    }
}

async fn run_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut writer: W,
    mut outbound_rx: mpsc::Receiver<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
) {
    while let Some(frame) = outbound_rx.recv().await {
        if let Err(err) = writer.write_all(&frame).await {
            fail_all_pending(&pending, format!("ACP write failed: {err}")).await;
            return;
        }
        if let Err(err) = writer.flush().await {
            fail_all_pending(&pending, format!("ACP flush failed: {err}")).await;
            return;
        }
    }
}

async fn run_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    pending: Arc<Mutex<PendingMap>>,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<AcpEvent>,
) {
    let mut line_buf: Vec<u8> = Vec::with_capacity(READ_CHUNK_SIZE);
    let mut chunk = [0u8; READ_CHUNK_SIZE];

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                // Handle any trailing unterminated bytes before closing.
                if !line_buf.is_empty() {
                    let trailing = std::mem::take(&mut line_buf);
                    handle_raw_line(&trailing, &pending, &outbound_tx, &event_tx).await;
                }
                fail_all_pending(&pending, "ACP stdio stream closed (EOF)".to_owned()).await;
                let _ = event_tx.send(AcpEvent::Closed { reason: None }).await;
                return;
            }
            Ok(n) => {
                line_buf.extend_from_slice(&chunk[..n]);
                while let Some(newline_pos) = line_buf.iter().position(|&b| b == b'\n') {
                    let mut raw_line: Vec<u8> = line_buf.drain(..=newline_pos).collect();
                    raw_line.pop(); // strip '\n'
                    if raw_line.last() == Some(&b'\r') {
                        raw_line.pop(); // strip optional '\r'
                    }
                    handle_raw_line(&raw_line, &pending, &outbound_tx, &event_tx).await;
                }
            }
            Err(err) => {
                let reason = format!("ACP stdio read error: {err}");
                fail_all_pending(&pending, reason.clone()).await;
                let _ = event_tx
                    .send(AcpEvent::Closed {
                        reason: Some(reason),
                    })
                    .await;
                return;
            }
        }
    }
}

async fn handle_raw_line(
    raw_bytes: &[u8],
    pending: &Arc<Mutex<PendingMap>>,
    outbound_tx: &mpsc::Sender<Vec<u8>>,
    event_tx: &mpsc::Sender<AcpEvent>,
) {
    let line = match std::str::from_utf8(raw_bytes) {
        Ok(s) => s.trim(),
        Err(err) => {
            let _ = event_tx
                .send(AcpEvent::ProtocolError {
                    message: format!("non-UTF-8 ACP frame: {err}"),
                    raw_line: Some(String::from_utf8_lossy(raw_bytes).into_owned()),
                })
                .await;
            return;
        }
    };

    if line.is_empty() {
        return;
    }

    let value: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            let _ = event_tx
                .send(AcpEvent::ProtocolError {
                    message: format!("malformed ACP JSON frame: {err}"),
                    raw_line: Some(line.to_owned()),
                })
                .await;
            return;
        }
    };

    let Some(obj) = value.as_object() else {
        let _ = event_tx
            .send(AcpEvent::ProtocolError {
                message: "ACP JSON-RPC frame must be an object".to_owned(),
                raw_line: Some(line.to_owned()),
            })
            .await;
        return;
    };

    let method = obj.get("method").and_then(Value::as_str);
    let parsed_id: Option<AcpJsonRpcId> = obj
        .get("id")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    match (method, parsed_id) {
        // Incoming server-to-client JSON-RPC request.
        (Some(method), Some(id)) => {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if method == "session/request_permission" {
                match serde_json::from_value::<AcpPermissionRequestParams>(params) {
                    Ok(mut perm_params) => {
                        if perm_params.meta.is_none() {
                            perm_params.meta = perm_params
                                .tool_call
                                .get("_meta")
                                .filter(|v| !v.is_null())
                                .cloned();
                        }
                        let responder = PermissionResponder::new(id.clone(), outbound_tx.clone());
                        let _ = event_tx
                            .send(AcpEvent::PermissionRequest(AcpPermissionRequest {
                                id,
                                params: perm_params,
                                responder,
                            }))
                            .await;
                    }
                    Err(err) => {
                        if let Ok(frame) = encode_jsonrpc_error_response(
                            &id,
                            ERR_INVALID_PARAMS,
                            &format!("invalid session/request_permission params: {err}"),
                        ) {
                            let _ = outbound_tx.send(frame).await;
                        }
                        let _ = event_tx
                            .send(AcpEvent::ProtocolError {
                                message: format!(
                                    "invalid session/request_permission params: {err}"
                                ),
                                raw_line: Some(line.to_owned()),
                            })
                            .await;
                    }
                }
            } else if let Ok(frame) = encode_jsonrpc_error_response(
                &id,
                ERR_METHOD_NOT_FOUND,
                &format!("unsupported client method '{method}'"),
            ) {
                let _ = outbound_tx.send(frame).await;
            }
        }
        // Incoming server-to-client notification.
        (Some(method), None) => {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if method == "session/update" {
                match serde_json::from_value::<AcpSessionUpdateParams>(params) {
                    Ok(mut update) => {
                        if update.meta.is_none() {
                            update.meta =
                                update.update.get("_meta").filter(|v| !v.is_null()).cloned();
                        }
                        let _ = event_tx.send(AcpEvent::SessionUpdate(update)).await;
                    }
                    Err(err) => {
                        let _ = event_tx
                            .send(AcpEvent::ProtocolError {
                                message: format!("invalid session/update notification: {err}"),
                                raw_line: Some(line.to_owned()),
                            })
                            .await;
                    }
                }
            } else {
                let _ = event_tx
                    .send(AcpEvent::Notification {
                        method: method.to_owned(),
                        params,
                    })
                    .await;
            }
        }
        // Response to an earlier client request.
        (None, Some(id)) => {
            let sender = {
                let mut map = pending.lock().await;
                map.remove(&id)
            };
            let Some(sender) = sender else {
                let _ = event_tx
                    .send(AcpEvent::ProtocolError {
                        message: format!("unmatched ACP response id {id:?}"),
                        raw_line: Some(line.to_owned()),
                    })
                    .await;
                return;
            };
            if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
                let rpc_err = serde_json::from_value::<AcpJsonRpcError>(err_val.clone())
                    .unwrap_or_else(|_| AcpJsonRpcError {
                        code: -32603,
                        message: err_val.to_string(),
                        data: None,
                    });
                let _ = sender.send(Err(rpc_err));
            } else {
                let result = obj.get("result").cloned().unwrap_or(Value::Null);
                let _ = sender.send(Ok(result));
            }
        }
        (None, None) => {
            let _ = event_tx
                .send(AcpEvent::ProtocolError {
                    message: "ACP frame missing both 'method' and 'id'".to_owned(),
                    raw_line: Some(line.to_owned()),
                })
                .await;
        }
    }
}

async fn fail_all_pending(pending: &Arc<Mutex<PendingMap>>, message: String) {
    let drained: Vec<_> = {
        let mut map = pending.lock().await;
        std::mem::take(&mut *map).into_values().collect()
    };
    for tx in drained {
        let _ = tx.send(Err(AcpJsonRpcError {
            code: ERR_STREAM_CLOSED,
            message: message.clone(),
            data: None,
        }));
    }
}
