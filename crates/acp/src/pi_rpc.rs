//! Native Pi (`pi --mode rpc`) JSONL stdio client implementing [`StructuredSession`].
//!
//! Generic over any `AsyncRead + AsyncWrite` so production child processes (`pi --mode rpc`)
//! and deterministic simulation (`tokio::io::duplex`) execute the exact same strict LF-only
//! JSONL framing, request/response correlation, streaming event translation, tool execution
//! lifecycle, token usage normalization, and abort handling.
//!
//! Note on MCP: Pi's native `--mode rpc` reads user/project MCP servers from
//! `~/.pi/agent/mcp.json` and `.pi/mcp.json` and does not accept per-session `mcpServers` over
//! RPC. Callers requiring per-session scoped `canban mcp` injection may override the runtime
//! binary to `pi-acp`. Canban never weakens [`crate::STRIPPED_ACP_ENV_KEYS`] or mutates user
//! `~/.pi/agent/mcp.json`.

use std::{
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use canban_chat::TokenUsage;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    protocol::{
        ACP_PROTOCOL_VERSION, AcpContentBlock, AcpEvent, AcpImplementationInfo,
        AcpInitializeParams, AcpInitializeResult, AcpJsonRpcId, AcpPermissionResponse,
        AcpSessionCancelParams, AcpSessionLoadParams, AcpSessionLoadResult, AcpSessionNewParams,
        AcpSessionNewResult, AcpSessionPromptParams, AcpSessionPromptResult,
        AcpSessionSetModeParams, AcpSessionSetModelParams, AcpSessionUpdateParams,
    },
    token_usage::encode_canonical_token_usage,
    transport::{BoxFuture, StructuredSession},
};

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const READ_CHUNK_SIZE: usize = 8192;
const RPC_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const COMMANDS_LIST_TIMEOUT: Duration = Duration::from_secs(4);
const PI_DEFAULT_REASONING_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
const EFFORT_TIER_ORDER: &[&str] = &["low", "medium", "high", "xhigh", "max"];

type PendingMap = BTreeMap<String, oneshot::Sender<std::result::Result<Value, String>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct PiModelMeta {
    canonical_id: String,
    provider: String,
    model_id: String,
    wire_thinking_levels: BTreeSet<String>,
}

#[derive(Default)]
struct PiSessionState {
    session_id: Option<String>,
    active_model_key: Option<String>,
    models: Vec<PiModelMeta>,
}

struct ActiveTurn {
    session_id: String,
    cancel_requested: bool,
    aborted_hint: bool,
    usage: TokenUsage,
    done_tx: oneshot::Sender<Result<AcpSessionPromptResult>>,
}

/// Native `pi --mode rpc` JSONL client over stdio (`AsyncRead` / `AsyncWrite`).
pub struct PiRpcSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    next_id: AtomicU64,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
    state: Mutex<PiSessionState>,
    event_tx: mpsc::Sender<AcpEvent>,
    event_rx: Mutex<mpsc::Receiver<AcpEvent>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
    _io: PhantomData<fn() -> (R, W)>,
}

impl<R, W> std::fmt::Debug for PiRpcSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PiRpcSession")
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<R, W> Drop for PiRpcSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

impl<R, W> PiRpcSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    pub fn new(reader: R, writer: W) -> Self {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel::<AcpEvent>(EVENT_CHANNEL_CAPACITY);
        let pending = Arc::new(Mutex::new(PendingMap::new()));
        let active_turn = Arc::new(Mutex::new(None));

        let writer_task = tokio::spawn(run_writer(
            writer,
            outbound_rx,
            Arc::clone(&pending),
            Arc::clone(&active_turn),
        ));
        let reader_task = tokio::spawn(run_reader(
            reader,
            outbound_tx.clone(),
            Arc::clone(&pending),
            Arc::clone(&active_turn),
            event_tx.clone(),
        ));

        Self {
            next_id: AtomicU64::new(1),
            outbound_tx,
            pending,
            active_turn,
            state: Mutex::new(PiSessionState::default()),
            event_tx,
            event_rx: Mutex::new(event_rx),
            reader_task,
            writer_task,
            _io: PhantomData,
        }
    }

    fn alloc_id(&self) -> String {
        let n = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("canban-{n}")
    }

    async fn send_command(&self, mut payload: Value, timeout: Duration) -> Result<Value> {
        let req_id = self.alloc_id();
        let command_name = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("id".to_owned(), Value::String(req_id.clone()));
        }
        let mut frame = serde_json::to_vec(&payload).context("encode pi rpc command")?;
        frame.push(b'\n');

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(req_id.clone(), tx);

        if self.outbound_tx.send(frame).await.is_err() {
            self.pending.lock().await.remove(&req_id);
            bail!("pi rpc outbound channel closed while sending '{command_name}'");
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(data))) => Ok(data),
            Ok(Ok(Err(err))) => Err(anyhow!("pi rpc '{command_name}' failed: {err}")),
            Ok(Err(_)) => bail!("pi rpc stream closed before '{command_name}' response"),
            Err(_) => {
                self.pending.lock().await.remove(&req_id);
                bail!("pi rpc '{command_name}' timed out after {:?}", timeout);
            }
        }
    }

    async fn current_session_id(&self) -> String {
        self.state
            .lock()
            .await
            .session_id
            .clone()
            .unwrap_or_else(|| "pi-ephemeral".to_owned())
    }

    fn resolve_model_target(
        models: &[PiModelMeta],
        requested: &str,
    ) -> Result<(String, String, String)> {
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            bail!("model_id must not be empty");
        }
        if let Some(found) = models
            .iter()
            .find(|m| m.canonical_id.eq_ignore_ascii_case(trimmed))
        {
            return Ok((
                found.provider.clone(),
                found.model_id.clone(),
                found.canonical_id.clone(),
            ));
        }
        if let Some(found) = models
            .iter()
            .find(|m| m.model_id.eq_ignore_ascii_case(trimmed))
        {
            return Ok((
                found.provider.clone(),
                found.model_id.clone(),
                found.canonical_id.clone(),
            ));
        }
        if let Some((provider, model_id)) = trimmed.split_once('/') {
            let p = provider.trim();
            let m = model_id.trim();
            if !p.is_empty() && !m.is_empty() {
                return Ok((p.to_owned(), m.to_owned(), format!("{p}/{m}")));
            }
        }
        bail!("unknown Pi model '{trimmed}' (expected 'provider/modelId' or a discovered model)")
    }

    fn resolve_wire_thinking_level(
        models: &[PiModelMeta],
        active_model_key: Option<&str>,
        requested: &str,
    ) -> Option<String> {
        let norm = requested.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return None;
        }
        let active_levels = active_model_key.and_then(|key| {
            models
                .iter()
                .find(|m| {
                    m.canonical_id.eq_ignore_ascii_case(key) || m.model_id.eq_ignore_ascii_case(key)
                })
                .map(|m| &m.wire_thinking_levels)
        });
        if let Some(levels) = active_levels
            && !levels.is_empty()
        {
            if levels.contains(&norm) {
                return Some(norm);
            }
            if norm == "xhigh" && levels.contains("max") {
                return Some("max".to_owned());
            }
            if norm == "max" && levels.contains("xhigh") {
                return Some("xhigh".to_owned());
            }
        }
        Some(norm)
    }

    async fn fetch_and_cache_capabilities(&self, state_data: &Value) -> Result<(String, Value)> {
        let session_file = state_data
            .get("sessionFile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let raw_session_id = state_data
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let session_id = session_file
            .or(raw_session_id)
            .unwrap_or_else(|| "pi-ephemeral".to_owned());

        let current_model_id = state_data
            .get("model")
            .and_then(canonical_pi_model_id_from_value);
        let current_effort = state_data
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .and_then(normalize_pi_effort_tier)
            .map(str::to_owned);

        let models_resp = self
            .send_command(
                json!({ "type": "get_available_models" }),
                RPC_REQUEST_TIMEOUT,
            )
            .await
            .unwrap_or_else(|_| json!({ "models": [] }));

        let mut model_metas = Vec::new();
        let mut available_models = Vec::new();
        if let Some(items) = models_resp.get("models").and_then(Value::as_array) {
            for item in items {
                let Some((meta, option_json)) = parse_pi_model_entry(
                    item,
                    current_model_id.as_deref(),
                    current_effort.as_deref(),
                ) else {
                    continue;
                };
                model_metas.push(meta);
                available_models.push(option_json);
            }
        }

        // If `get_available_models` returned empty but `get_state.model` is present, include it.
        if available_models.is_empty()
            && let Some(cur_model) = state_data.get("model")
            && let Some((meta, option_json)) = parse_pi_model_entry(
                cur_model,
                current_model_id.as_deref(),
                current_effort.as_deref(),
            )
        {
            model_metas.push(meta);
            available_models.push(option_json);
        }

        {
            let mut st = self.state.lock().await;
            st.session_id = Some(session_id.clone());
            st.active_model_key = current_model_id.clone();
            st.models = model_metas;
        }

        // Best-effort slash-command / skill discovery.
        if let Ok(cmd_data) = self
            .send_command(json!({ "type": "get_commands" }), COMMANDS_LIST_TIMEOUT)
            .await
            && let Some(commands_json) = build_available_commands_update(&cmd_data)
        {
            let _ = self
                .event_tx
                .try_send(AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                    session_id: session_id.clone(),
                    update: commands_json,
                    meta: None,
                }));
        }

        let mut models_obj = serde_json::Map::new();
        if let Some(cur) = current_model_id {
            models_obj.insert("currentModelId".to_owned(), Value::String(cur));
        }
        if let Some(eff) = current_effort {
            models_obj.insert("currentEffort".to_owned(), Value::String(eff));
        }
        models_obj.insert("availableModels".to_owned(), Value::Array(available_models));

        Ok((session_id, Value::Object(models_obj)))
    }
}

impl<R, W> StructuredSession for PiRpcSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn initialize(
        &self,
        _params: AcpInitializeParams,
    ) -> BoxFuture<'_, Result<AcpInitializeResult>> {
        Box::pin(async move {
            let _state = self
                .send_command(json!({ "type": "get_state" }), RPC_REQUEST_TIMEOUT)
                .await
                .context("pi rpc initialize (get_state) failed")?;
            Ok(AcpInitializeResult {
                protocol_version: ACP_PROTOCOL_VERSION,
                agent_capabilities: json!({
                    "loadSession": true,
                    "promptCapabilities": {
                        "image": true,
                    },
                }),
                agent_info: Some(AcpImplementationInfo {
                    name: "pi".to_owned(),
                    version: String::new(),
                }),
                auth_methods: Vec::new(),
            })
        })
    }

    fn session_new(
        &self,
        _params: AcpSessionNewParams,
    ) -> BoxFuture<'_, Result<AcpSessionNewResult>> {
        Box::pin(async move {
            let state_data = self
                .send_command(json!({ "type": "get_state" }), RPC_REQUEST_TIMEOUT)
                .await
                .context("pi rpc session_new (get_state) failed")?;
            let (session_id, models) = self.fetch_and_cache_capabilities(&state_data).await?;
            Ok(AcpSessionNewResult {
                session_id,
                modes: None,
                models: Some(models),
            })
        })
    }

    fn session_load(
        &self,
        params: AcpSessionLoadParams,
    ) -> BoxFuture<'_, Result<AcpSessionLoadResult>> {
        Box::pin(async move {
            let session_path = params.session_id.trim();
            if session_path.is_empty() {
                bail!("pi rpc session_load requires a non-empty session path");
            }
            let switch_data = self
                .send_command(
                    json!({
                        "type": "switch_session",
                        "sessionPath": session_path,
                    }),
                    RPC_REQUEST_TIMEOUT,
                )
                .await
                .with_context(|| format!("pi rpc switch_session('{session_path}') failed"))?;
            if switch_data.get("cancelled").and_then(Value::as_bool) == Some(true) {
                bail!("pi rpc switch_session('{session_path}') was cancelled");
            }
            let state_data = self
                .send_command(json!({ "type": "get_state" }), RPC_REQUEST_TIMEOUT)
                .await
                .context("pi rpc session_load (get_state) failed")?;
            let (session_id, _) = self.fetch_and_cache_capabilities(&state_data).await?;
            Ok(AcpSessionLoadResult { session_id })
        })
    }

    fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> BoxFuture<'_, Result<AcpSessionPromptResult>> {
        Box::pin(async move {
            let (message, images) = extract_pi_prompt_parts(&params.prompt);
            let session_id = if !params.session_id.trim().is_empty() {
                params.session_id.clone()
            } else {
                self.current_session_id().await
            };

            let (done_tx, done_rx) = oneshot::channel();
            {
                let mut guard = self.active_turn.lock().await;
                if guard.is_some() {
                    bail!("pi rpc session already has an active turn");
                }
                *guard = Some(ActiveTurn {
                    session_id: session_id.clone(),
                    cancel_requested: false,
                    aborted_hint: false,
                    usage: TokenUsage::default(),
                    done_tx,
                });
            }

            let mut cmd = json!({
                "type": "prompt",
                "message": message,
            });
            if !images.is_empty()
                && let Some(obj) = cmd.as_object_mut()
            {
                obj.insert("images".to_owned(), Value::Array(images));
            }

            match self.send_command(cmd, RPC_REQUEST_TIMEOUT).await {
                Ok(data) => {
                    if data.get("disposition").and_then(Value::as_str) == Some("handled") {
                        let _ = self.active_turn.lock().await.take();
                        return Ok(AcpSessionPromptResult {
                            stop_reason: "end_turn".to_owned(),
                            usage: None,
                            meta: None,
                        });
                    }
                }
                Err(err) => {
                    let _ = self.active_turn.lock().await.take();
                    return Err(err);
                }
            }

            match done_rx.await {
                Ok(res) => res,
                Err(_) => bail!("pi rpc session closed before active turn settled"),
            }
        })
    }

    fn session_cancel(&self, _params: AcpSessionCancelParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if let Some(turn) = self.active_turn.lock().await.as_mut() {
                turn.cancel_requested = true;
            }
            let _ = self
                .send_command(json!({ "type": "abort" }), RPC_REQUEST_TIMEOUT)
                .await?;
            Ok(())
        })
    }

    fn supports_native_steer(&self) -> bool {
        false
    }

    fn session_set_model(&self, params: AcpSessionSetModelParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let (provider, model_id, canonical_id) = {
                let st = self.state.lock().await;
                Self::resolve_model_target(&st.models, &params.model_id)?
            };
            self.send_command(
                json!({
                    "type": "set_model",
                    "provider": provider,
                    "modelId": model_id,
                }),
                RPC_REQUEST_TIMEOUT,
            )
            .await?;
            self.state.lock().await.active_model_key = Some(canonical_id);
            Ok(())
        })
    }

    fn session_set_mode(&self, _params: AcpSessionSetModeParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_reasoning_effort(&self, effort: Option<String>) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let Some(raw) = effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return Ok(());
            };
            let wire_level = {
                let st = self.state.lock().await;
                Self::resolve_wire_thinking_level(&st.models, st.active_model_key.as_deref(), raw)
            };
            let Some(level) = wire_level else {
                return Ok(());
            };
            self.send_command(
                json!({
                    "type": "set_thinking_level",
                    "level": level,
                }),
                RPC_REQUEST_TIMEOUT,
            )
            .await?;
            Ok(())
        })
    }

    fn respond_permission(
        &self,
        _request_id: AcpJsonRpcId,
        _response: AcpPermissionResponse,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn next_event(&self) -> BoxFuture<'_, Option<AcpEvent>> {
        Box::pin(async move { self.event_rx.lock().await.recv().await })
    }

    fn try_next_event(&self) -> Option<AcpEvent> {
        self.event_rx
            .try_lock()
            .ok()
            .and_then(|mut rx| rx.try_recv().ok())
    }
}

async fn run_writer<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut outbound_rx: mpsc::Receiver<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
) {
    while let Some(frame) = outbound_rx.recv().await {
        if let Err(err) = writer.write_all(&frame).await {
            fail_inflight(
                &pending,
                &active_turn,
                &format!("pi rpc stdin write failed: {err}"),
            )
            .await;
            break;
        }
        if let Err(err) = writer.flush().await {
            fail_inflight(
                &pending,
                &active_turn,
                &format!("pi rpc stdin flush failed: {err}"),
            )
            .await;
            break;
        }
    }
}

async fn fail_inflight(
    pending: &Arc<Mutex<PendingMap>>,
    active_turn: &Arc<Mutex<Option<ActiveTurn>>>,
    reason: &str,
) {
    {
        let mut map = pending.lock().await;
        for (_, tx) in std::mem::take(&mut *map) {
            let _ = tx.send(Err(reason.to_owned()));
        }
    }
    if let Some(turn) = active_turn.lock().await.take() {
        let _ = turn.done_tx.send(Err(anyhow!("{reason}")));
    }
}

async fn run_reader<R: AsyncRead + Unpin>(
    mut reader: R,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
    event_tx: mpsc::Sender<AcpEvent>,
) {
    let mut buf = Vec::with_capacity(READ_CHUNK_SIZE);
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    let mut close_reason = "pi rpc stdout closed".to_owned();

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                // Strict LF-only JSONL framing (never split on Unicode U+2028/U+2029).
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let mut line: Vec<u8> = buf.drain(..=pos).collect();
                    line.pop(); // strip '\n'
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    if line.is_empty() {
                        continue;
                    }
                    handle_wire_line(&line, &outbound_tx, &pending, &active_turn, &event_tx).await;
                }
            }
            Err(err) => {
                close_reason = format!("pi rpc stdout read error: {err}");
                break;
            }
        }
    }

    // Flush any remaining pending requests and active turn on EOF/error, and emit
    // `AcpEvent::Closed` so `next_event()` never hangs while `self.event_tx` is still alive.
    fail_inflight(&pending, &active_turn, &close_reason).await;
    let _ = event_tx
        .send(AcpEvent::Closed {
            reason: Some(close_reason),
        })
        .await;
}

async fn handle_wire_line(
    line: &[u8],
    outbound_tx: &mpsc::Sender<Vec<u8>>,
    pending: &Arc<Mutex<PendingMap>>,
    active_turn: &Arc<Mutex<Option<ActiveTurn>>>,
    event_tx: &mpsc::Sender<AcpEvent>,
) {
    let Ok(record) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    let Some(rec_type) = record.get("type").and_then(Value::as_str) else {
        return;
    };

    match rec_type {
        "response" => {
            let Some(req_id) = record.get("id").and_then(Value::as_str) else {
                return;
            };
            let tx = pending.lock().await.remove(req_id);
            if let Some(tx) = tx {
                let success = record
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if success {
                    let data = record.get("data").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(data));
                } else {
                    let err = record
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_owned();
                    let _ = tx.send(Err(err));
                }
            }
        }
        "extension_ui_request" => {
            // Auto-cancel interactive dialog requests so headless RPC never deadlocks.
            let method = record.get("method").and_then(Value::as_str).unwrap_or("");
            if matches!(method, "confirm" | "select" | "input" | "editor")
                && let Some(id) = record.get("id").and_then(Value::as_str)
            {
                let reply = json!({
                    "type": "extension_ui_response",
                    "id": id,
                    "cancelled": true,
                });
                if let Ok(mut frame) = serde_json::to_vec(&reply) {
                    frame.push(b'\n');
                    let _ = outbound_tx.try_send(frame);
                }
            }
        }
        "message_update" => {
            let session_id = {
                let mut guard = active_turn.lock().await;
                if let Some(turn) = guard.as_mut() {
                    if let Some(u) = record.get("usage").and_then(parse_pi_usage) {
                        turn.usage = u;
                    }
                    Some(turn.session_id.clone())
                } else {
                    None
                }
            };
            let Some(session_id) = session_id else {
                return;
            };
            let Some(ev) = record.get("assistantMessageEvent") else {
                return;
            };
            let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "text_delta" => {
                    if let Some(delta) = ev.get("delta").and_then(Value::as_str)
                        && !delta.is_empty()
                    {
                        let _ = event_tx
                            .send(AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                                session_id,
                                update: json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": delta },
                                }),
                                meta: None,
                            }))
                            .await;
                    }
                }
                "thinking_delta" => {
                    if let Some(delta) = ev.get("delta").and_then(Value::as_str)
                        && !delta.is_empty()
                    {
                        let _ = event_tx
                            .send(AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                                session_id,
                                update: json!({
                                    "sessionUpdate": "agent_thought_chunk",
                                    "content": { "type": "text", "text": delta },
                                }),
                                meta: None,
                            }))
                            .await;
                    }
                }
                _ => {}
            }
        }
        "message_end" => {
            let mut guard = active_turn.lock().await;
            if let Some(turn) = guard.as_mut()
                && let Some(msg) = record.get("message")
            {
                if let Some(u) = msg.get("usage").and_then(parse_pi_usage) {
                    turn.usage = u;
                }
                if msg
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.eq_ignore_ascii_case("aborted"))
                {
                    turn.aborted_hint = true;
                }
            }
        }
        "tool_execution_start" => {
            let session_id = active_turn
                .lock()
                .await
                .as_ref()
                .map(|t| t.session_id.clone());
            let Some(session_id) = session_id else {
                return;
            };
            let tool_call_id = record
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let tool_name = record
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let args = record.get("args").cloned().unwrap_or(Value::Null);
            let _ = event_tx
                .send(AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                    session_id,
                    update: json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": tool_call_id,
                        "title": tool_name,
                        "status": "in_progress",
                        "rawInput": args,
                    }),
                    meta: None,
                }))
                .await;
        }
        "tool_execution_update" => {
            let session_id = active_turn
                .lock()
                .await
                .as_ref()
                .map(|t| t.session_id.clone());
            let Some(session_id) = session_id else {
                return;
            };
            let tool_call_id = record
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let partial = record.get("partialResult").cloned().unwrap_or(Value::Null);
            let _ = event_tx
                .send(AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                    session_id,
                    update: json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": tool_call_id,
                        "status": "in_progress",
                        "rawOutput": partial,
                    }),
                    meta: None,
                }))
                .await;
        }
        "tool_execution_end" => {
            let session_id = active_turn
                .lock()
                .await
                .as_ref()
                .map(|t| t.session_id.clone());
            let Some(session_id) = session_id else {
                return;
            };
            let tool_call_id = record
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let is_error = record
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result = record.get("result").cloned().unwrap_or(Value::Null);
            let _ = event_tx
                .send(AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                    session_id,
                    update: json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": tool_call_id,
                        "status": if is_error { "failed" } else { "completed" },
                        "rawOutput": result,
                    }),
                    meta: None,
                }))
                .await;
        }
        "agent_settled" => {
            let aborted = record
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(turn) = active_turn.lock().await.take() {
                let cancelled = aborted || turn.cancel_requested || turn.aborted_hint;
                let usage =
                    (!turn.usage.is_empty()).then(|| encode_canonical_token_usage(&turn.usage));
                let _ = turn.done_tx.send(Ok(AcpSessionPromptResult {
                    stop_reason: if cancelled {
                        "cancelled".to_owned()
                    } else {
                        "end_turn".to_owned()
                    },
                    usage,
                    meta: None,
                }));
            }
        }
        _ => {}
    }
}

fn canonical_pi_model_id_from_value(model: &Value) -> Option<String> {
    let id = model
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let provider = model
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match provider {
        Some(p) if !id.starts_with(&format!("{p}/")) => Some(format!("{p}/{id}")),
        _ => Some(id.to_owned()),
    }
}

fn normalize_pi_effort_tier(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

fn parse_pi_model_entry(
    item: &Value,
    current_model_id: Option<&str>,
    current_effort: Option<&str>,
) -> Option<(PiModelMeta, Value)> {
    let raw_id = item
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let provider = item
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let canonical_id = if !provider.is_empty() && !raw_id.starts_with(&format!("{provider}/")) {
        format!("{provider}/{raw_id}")
    } else {
        raw_id.clone()
    };
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&raw_id)
        .to_owned();

    let mut wire_thinking_levels = BTreeSet::new();
    let mut supported_efforts: Vec<String> = Vec::new();
    if let Some(map) = item.get("thinkingLevelMap").and_then(Value::as_object) {
        for (k, v) in map {
            if v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                let key_lc = k.trim().to_ascii_lowercase();
                wire_thinking_levels.insert(key_lc.clone());
                if let Some(tier) = normalize_pi_effort_tier(&key_lc)
                    && !supported_efforts.iter().any(|e| e == tier)
                {
                    supported_efforts.push(tier.to_owned());
                }
            }
        }
        supported_efforts.sort_by_key(|eff| {
            EFFORT_TIER_ORDER
                .iter()
                .position(|c| c == eff)
                .unwrap_or(usize::MAX)
        });
    } else if item.get("reasoning").and_then(Value::as_bool) == Some(true) {
        for &tier in PI_DEFAULT_REASONING_EFFORTS {
            wire_thinking_levels.insert(tier.to_owned());
            supported_efforts.push(tier.to_owned());
        }
    }

    let is_current = current_model_id.is_some_and(|c| c.eq_ignore_ascii_case(&canonical_id));
    let default_effort = if is_current {
        current_effort
            .filter(|eff| supported_efforts.iter().any(|s| s == eff))
            .map(str::to_owned)
    } else {
        None
    };

    let mut option = json!({
        "modelId": canonical_id,
        "name": name,
    });
    if let Some(obj) = option.as_object_mut() {
        if !supported_efforts.is_empty() {
            obj.insert("supportedEfforts".to_owned(), json!(supported_efforts));
        }
        if let Some(def_eff) = default_effort {
            obj.insert("defaultEffort".to_owned(), Value::String(def_eff));
        }
    }

    Some((
        PiModelMeta {
            canonical_id,
            provider,
            model_id: raw_id,
            wire_thinking_levels,
        },
        option,
    ))
}

fn build_available_commands_update(cmd_data: &Value) -> Option<Value> {
    let items = cmd_data.get("commands").and_then(Value::as_array)?;
    let mut out = Vec::new();
    for item in items {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        out.push(json!({
            "name": name,
            "description": description,
        }));
    }
    if out.is_empty() {
        return None;
    }
    Some(json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": out,
    }))
}

fn extract_pi_prompt_parts(blocks: &[AcpContentBlock]) -> (String, Vec<Value>) {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            AcpContentBlock::Text { text } => {
                if !text.is_empty() {
                    text_parts.push(text.clone());
                }
            }
            AcpContentBlock::Resource { uri, text, .. } => {
                if let Some(t) = text.as_deref().filter(|s| !s.is_empty()) {
                    text_parts.push(format!("[{uri}]\n{t}"));
                } else if !uri.is_empty() {
                    text_parts.push(format!("[{uri}]"));
                }
            }
            AcpContentBlock::Image { data, mime_type } => {
                images.push(json!({
                    "type": "image",
                    "data": data,
                    "mimeType": mime_type,
                }));
            }
        }
    }
    (text_parts.join("\n"), images)
}

fn parse_pi_usage(raw: &Value) -> Option<TokenUsage> {
    let obj = raw.as_object()?;
    let read_u64 = |key: &str| {
        obj.get(key)
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
            })
            .unwrap_or(0)
    };
    let usage = TokenUsage {
        uncached_input_tokens: read_u64("input"),
        cached_read_tokens: read_u64("cacheRead"),
        cached_write_tokens: read_u64("cacheWrite"),
        output_tokens: read_u64("output"),
        thought_tokens: read_u64("thinking"),
    };
    (!usage.is_empty()).then_some(usage)
}
