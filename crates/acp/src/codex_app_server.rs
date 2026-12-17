//! Native OpenAI `codex app-server` JSON-RPC 2.0 stdio client implementing [`StructuredSession`].
//!
//! Generic over any `AsyncRead + AsyncWrite` so production child processes (`codex app-server`)
//! and deterministic simulation (`tokio::io::duplex`) execute the exact same wire framing,
//! partial-line buffering, request/response correlation, turn lifecycle translation, streaming
//! notification mapping, and approval handling.

use std::{
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    protocol::{
        ACP_PROTOCOL_VERSION, AcpContentBlock, AcpEvent, AcpImplementationInfo,
        AcpInitializeParams, AcpInitializeResult, AcpJsonRpcError, AcpJsonRpcId,
        AcpMcpServerConfig, AcpPermissionOption, AcpPermissionRequest, AcpPermissionRequestParams,
        AcpPermissionResponse, AcpSessionCancelParams, AcpSessionLoadParams, AcpSessionLoadResult,
        AcpSessionNewParams, AcpSessionNewResult, AcpSessionPromptParams, AcpSessionPromptResult,
        AcpSessionSetModeParams, AcpSessionSetModelParams, AcpSessionUpdateParams,
        PermissionResponder, encode_codex_approval_result, encode_jsonrpc_error_response,
        encode_jsonrpc_notification, encode_jsonrpc_request, encode_jsonrpc_response,
        normalize_reasoning_effort,
    },
    transport::{BoxFuture, StructuredSession},
};

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const READ_CHUNK_SIZE: usize = 8192;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_STREAM_CLOSED: i64 = -32099;
const SKILLS_LIST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CODEX_SKILLS: usize = 500;

type PendingMap =
    BTreeMap<AcpJsonRpcId, oneshot::Sender<std::result::Result<Value, AcpJsonRpcError>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexSkillEntry {
    name: String,
    description: String,
    path: String,
    is_project: bool,
}

#[derive(Default)]
struct CodexSessionState {
    selected_model: Option<String>,
    selected_mode: Option<String>,
    reasoning_effort: Option<String>,
    legacy_mode_effort: Option<String>,
    skills: Vec<CodexSkillEntry>,
}

struct ActiveTurn {
    thread_id: String,
    turn_id: Option<String>,
    done_tx: oneshot::Sender<Result<AcpSessionPromptResult>>,
}

/// Native `codex app-server` JSON-RPC 2.0 client over stdio (`AsyncRead` / `AsyncWrite`).
pub struct CodexAppServerSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    next_id: AtomicI64,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
    state: Mutex<CodexSessionState>,
    event_tx: mpsc::Sender<AcpEvent>,
    event_rx: Mutex<mpsc::Receiver<AcpEvent>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
    _io: PhantomData<fn() -> (R, W)>,
}

impl<R, W> std::fmt::Debug for CodexAppServerSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexAppServerSession")
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl<R, W> Drop for CodexAppServerSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

impl<R, W> CodexAppServerSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    /// Starts background reader and writer tasks over `(reader, writer)`.
    pub fn new(reader: R, writer: W) -> Self {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel::<AcpEvent>(EVENT_CHANNEL_CAPACITY);
        let pending = Arc::new(Mutex::new(PendingMap::new()));
        let active_turn = Arc::new(Mutex::new(None));

        let writer_pending = Arc::clone(&pending);
        let writer_active_turn = Arc::clone(&active_turn);
        let writer_task = tokio::spawn(run_writer(
            writer,
            outbound_rx,
            writer_pending,
            writer_active_turn,
        ));

        let reader_pending = Arc::clone(&pending);
        let reader_active_turn = Arc::clone(&active_turn);
        let reader_outbound = outbound_tx.clone();
        let reader_event_tx = event_tx.clone();
        let reader_task = tokio::spawn(run_reader(
            reader,
            reader_pending,
            reader_active_turn,
            reader_outbound,
            reader_event_tx,
        ));

        Self {
            next_id: AtomicI64::new(1),
            outbound_tx,
            pending,
            active_turn,
            state: Mutex::new(CodexSessionState::default()),
            event_tx,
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
            bail!("codex app-server outbound writer closed before sending '{method}'");
        }
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(rpc_err)) => Err(rpc_err.into()),
            Err(_) => {
                bail!("codex app-server connection closed while awaiting response for '{method}'")
            }
        }
    }

    /// Sends a JSON-RPC 2.0 notification (no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let frame = encode_jsonrpc_notification(method, params)?;
        self.outbound_tx.send(frame).await.map_err(|_| {
            anyhow!("codex app-server outbound writer closed before sending '{method}'")
        })
    }

    pub async fn initialize(&self, params: AcpInitializeParams) -> Result<AcpInitializeResult> {
        let client_info = params.client_info.unwrap_or(AcpImplementationInfo {
            name: "canban".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        });
        let value = self
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": client_info.name,
                        "version": client_info.version,
                    }
                }),
            )
            .await?;
        let _ = self.notify("initialized", json!({})).await;
        let version = value
            .get("userAgent")
            .and_then(Value::as_str)
            .unwrap_or("codex-app-server")
            .to_owned();
        Ok(AcpInitializeResult {
            protocol_version: ACP_PROTOCOL_VERSION,
            agent_capabilities: value,
            agent_info: Some(AcpImplementationInfo {
                name: "codex".to_owned(),
                version,
            }),
            auth_methods: Vec::new(),
        })
    }

    pub async fn session_new(&self, params: AcpSessionNewParams) -> Result<AcpSessionNewResult> {
        let cwd = params.cwd;
        let mut req = Map::new();
        if !cwd.trim().is_empty() {
            req.insert("cwd".to_owned(), Value::String(cwd.clone()));
        }
        if let Some(mcp_map) = build_codex_mcp_servers_config(&params.mcp_servers) {
            req.insert("config".to_owned(), json!({ "mcp_servers": mcp_map }));
        }
        let value = self.request("thread/start", Value::Object(req)).await?;
        let thread_id = extract_thread_id(&value)
            .context("codex app-server thread/start result missing thread.id")?;
        self.refresh_available_commands(&thread_id, &cwd).await;
        Ok(AcpSessionNewResult {
            session_id: thread_id,
            modes: None,
            models: None,
        })
    }

    pub async fn session_load(&self, params: AcpSessionLoadParams) -> Result<AcpSessionLoadResult> {
        let requested_id = params.session_id.clone();
        let cwd = params.cwd;
        let mut req = Map::new();
        req.insert("threadId".to_owned(), Value::String(params.session_id));
        if !cwd.trim().is_empty() {
            req.insert("cwd".to_owned(), Value::String(cwd.clone()));
        }
        if let Some(mcp_map) = build_codex_mcp_servers_config(&params.mcp_servers) {
            req.insert("config".to_owned(), json!({ "mcp_servers": mcp_map }));
        }
        let value = self.request("thread/resume", Value::Object(req)).await?;
        let thread_id = extract_thread_id(&value).unwrap_or(requested_id);
        self.refresh_available_commands(&thread_id, &cwd).await;
        Ok(AcpSessionLoadResult {
            session_id: thread_id,
        })
    }

    async fn refresh_available_commands(&self, thread_id: &str, cwd: &str) {
        let trimmed_cwd = cwd.trim();
        let req_params = if trimmed_cwd.is_empty() {
            json!({ "cwds": [] })
        } else {
            json!({ "cwds": [trimmed_cwd] })
        };

        let discovered_skills = match tokio::time::timeout(
            SKILLS_LIST_TIMEOUT,
            self.request("skills/list", req_params),
        )
        .await
        {
            Ok(Ok(val)) => parse_codex_skills_list(&val, trimmed_cwd),
            Ok(Err(_)) | Err(_) => Vec::new(),
        };

        {
            let mut guard = self.state.lock().await;
            guard.skills = discovered_skills.clone();
        }

        let mut available_commands = Vec::with_capacity(1 + discovered_skills.len());
        available_commands.push(json!({
            "name": "compact",
            "description": "Compact the conversation context.",
            "kind": "command",
        }));
        for skill in &discovered_skills {
            if skill.name.eq_ignore_ascii_case("compact") {
                continue;
            }
            let mut entry = json!({
                "name": skill.name,
                "description": skill.description,
                "kind": "skill",
            });
            if skill.is_project {
                entry["scope"] = Value::String("project".to_owned());
            }
            available_commands.push(entry);
        }

        let update = AcpSessionUpdateParams {
            session_id: thread_id.to_owned(),
            update: json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": available_commands,
            }),
            meta: None,
        };
        let _ = self.event_tx.send(AcpEvent::SessionUpdate(update)).await;
    }

    pub async fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> Result<AcpSessionPromptResult> {
        let thread_id = params.session_id;
        let slash_cmd = extract_leading_slash_command(&params.prompt);

        if slash_cmd.is_some_and(|cmd| cmd.eq_ignore_ascii_case("compact")) {
            let (done_tx, done_rx) = oneshot::channel();
            {
                let mut active = self.active_turn.lock().await;
                *active = Some(ActiveTurn {
                    thread_id: thread_id.clone(),
                    turn_id: None,
                    done_tx,
                });
            }
            match self
                .request("thread/compact/start", json!({ "threadId": thread_id }))
                .await
            {
                Ok(compact_res) => {
                    let compact_turn_id = extract_turn_id(&compact_res);
                    if let Some(tid) = compact_turn_id.clone() {
                        let mut active = self.active_turn.lock().await;
                        if let Some(current) = active.as_mut() {
                            current.turn_id = Some(tid);
                        }
                    }
                    // If Codex starts an async compaction turn (returns turnId or emits turn/completed),
                    // await its completion so a delayed `turn/completed` never terminates the next turn.
                    let result = if compact_turn_id.is_some() {
                        done_rx.await.ok().and_then(Result::ok)
                    } else {
                        match tokio::time::timeout(Duration::from_millis(250), done_rx).await {
                            Ok(Ok(Ok(res))) => Some(res),
                            _ => {
                                let mut active = self.active_turn.lock().await;
                                active.take();
                                None
                            }
                        }
                    };
                    let _ = self
                        .event_tx
                        .send(AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                            session_id: thread_id,
                            update: json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": "Compacted conversation context." },
                            }),
                            meta: None,
                        }))
                        .await;
                    return Ok(result.unwrap_or(AcpSessionPromptResult {
                        stop_reason: "end_turn".to_owned(),
                        usage: None,
                        meta: None,
                    }));
                }
                Err(_) => {
                    let mut active = self.active_turn.lock().await;
                    active.take();
                }
            }
        }

        let mut input = build_codex_turn_inputs(&params.prompt);
        if let Some(cmd) = slash_cmd {
            let matched_skill = {
                let guard = self.state.lock().await;
                guard
                    .skills
                    .iter()
                    .find(|s| s.name == cmd)
                    .or_else(|| {
                        guard
                            .skills
                            .iter()
                            .find(|s| s.name.eq_ignore_ascii_case(cmd))
                    })
                    .cloned()
            };
            if let Some(skill) = matched_skill
                && !skill.path.is_empty()
            {
                input.push(json!({
                    "type": "skill",
                    "name": skill.name,
                    "path": skill.path,
                }));
            }
        }
        let (done_tx, done_rx) = oneshot::channel();
        {
            let mut active = self.active_turn.lock().await;
            *active = Some(ActiveTurn {
                thread_id: thread_id.clone(),
                turn_id: None,
                done_tx,
            });
        }

        let mut turn_req = Map::new();
        turn_req.insert("threadId".to_owned(), Value::String(thread_id.clone()));
        turn_req.insert("input".to_owned(), Value::Array(input));
        let (selected_model, selected_mode, effective_effort) = {
            let guard = self.state.lock().await;
            (
                guard.selected_model.clone(),
                guard.selected_mode.clone(),
                guard
                    .reasoning_effort
                    .clone()
                    .or_else(|| guard.legacy_mode_effort.clone()),
            )
        };
        if let Some(model) = selected_model {
            turn_req.insert("model".to_owned(), Value::String(model));
        }
        if let Some(mode) = selected_mode {
            turn_req.insert("approvalPolicy".to_owned(), Value::String(mode));
        }
        if let Some(effort) = effective_effort {
            turn_req.insert("effort".to_owned(), Value::String(effort));
        }
        let start_res = self.request("turn/start", Value::Object(turn_req)).await;

        let start_val = match start_res {
            Ok(val) => val,
            Err(err) => {
                let mut active = self.active_turn.lock().await;
                *active = None;
                return Err(err);
            }
        };

        let turn_id = extract_turn_id(&start_val);
        if let Some(tid) = turn_id {
            let mut active = self.active_turn.lock().await;
            if let Some(current) = active.as_mut()
                && current.thread_id == thread_id
            {
                current.turn_id = Some(tid);
            }
        }

        // If `turn/start` already returned a terminal status (unusual, e.g. synchronous stub),
        // complete immediately if `turn/completed` has not already done so.
        if let Some(status) = start_val
            .get("turn")
            .and_then(|t| t.get("status"))
            .and_then(Value::as_str)
            && matches!(status, "completed" | "interrupted" | "cancelled" | "failed")
        {
            let mut active = self.active_turn.lock().await;
            if let Some(current) = active.take() {
                let _ = current.done_tx.send(build_turn_result(&start_val));
            }
        }

        match done_rx.await {
            Ok(result) => result,
            Err(_) => bail!("codex app-server closed before turn/completed arrived"),
        }
    }

    /// Sends a structured `turn/start` request with arbitrary content blocks (text, image, resource).
    pub async fn session_prompt_blocks(
        &self,
        session_id: impl Into<String>,
        blocks: Vec<AcpContentBlock>,
    ) -> Result<AcpSessionPromptResult> {
        self.session_prompt(AcpSessionPromptParams {
            session_id: session_id.into(),
            prompt: blocks,
            meta: None,
        })
        .await
    }

    pub async fn session_cancel(&self, params: AcpSessionCancelParams) -> Result<()> {
        let (thread_id, turn_id) = {
            let active = self.active_turn.lock().await;
            match active.as_ref() {
                Some(current) => (current.thread_id.clone(), current.turn_id.clone()),
                None => (params.session_id.clone(), None),
            }
        };
        let mut req = Map::new();
        req.insert("threadId".to_owned(), Value::String(thread_id));
        if let Some(tid) = turn_id {
            req.insert("turnId".to_owned(), Value::String(tid));
        }
        let _ = self.request("turn/interrupt", Value::Object(req)).await;
        Ok(())
    }

    pub async fn session_set_model(&self, params: AcpSessionSetModelParams) -> Result<()> {
        let trimmed = params.model_id.trim();
        let mut guard = self.state.lock().await;
        guard.selected_model = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        Ok(())
    }

    pub async fn session_set_mode(&self, params: AcpSessionSetModeParams) -> Result<()> {
        let trimmed = params.mode_id.trim();
        let mut guard = self.state.lock().await;
        if trimmed.is_empty() {
            guard.selected_mode = None;
            guard.legacy_mode_effort = None;
        } else if let Some(effort) = normalize_reasoning_effort(trimmed) {
            // Backward compatibility: legacy callers passing effort levels into `session_set_mode`
            // fall back to `effort` when `reasoning_effort` is unset, without polluting `selected_mode`.
            guard.legacy_mode_effort = Some(effort.to_owned());
        } else {
            guard.selected_mode = Some(trimmed.to_owned());
            guard.legacy_mode_effort = None;
        }
        Ok(())
    }

    pub async fn set_reasoning_effort(&self, effort: Option<String>) -> Result<()> {
        let normalized = effort
            .as_deref()
            .and_then(normalize_reasoning_effort)
            .map(str::to_owned);
        let mut guard = self.state.lock().await;
        guard.reasoning_effort = normalized;
        if effort.is_none() {
            guard.legacy_mode_effort = None;
        }
        Ok(())
    }

    pub async fn respond_permission(
        &self,
        request_id: AcpJsonRpcId,
        response: AcpPermissionResponse,
    ) -> Result<()> {
        let payload = encode_codex_approval_result(&response);
        let frame = encode_jsonrpc_response(&request_id, payload)?;
        self.outbound_tx
            .send(frame)
            .await
            .map_err(|_| anyhow!("codex app-server outbound writer is closed"))
    }

    pub async fn next_event(&self) -> Option<AcpEvent> {
        let mut rx = self.event_rx.lock().await;
        rx.recv().await
    }

    pub fn try_next_event(&self) -> Option<AcpEvent> {
        let mut rx = self.event_rx.try_lock().ok()?;
        rx.try_recv().ok()
    }
}

impl<R, W> StructuredSession for CodexAppServerSession<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    fn initialize(
        &self,
        params: AcpInitializeParams,
    ) -> BoxFuture<'_, Result<AcpInitializeResult>> {
        Box::pin(CodexAppServerSession::initialize(self, params))
    }

    fn session_new(
        &self,
        params: AcpSessionNewParams,
    ) -> BoxFuture<'_, Result<AcpSessionNewResult>> {
        Box::pin(CodexAppServerSession::session_new(self, params))
    }

    fn session_load(
        &self,
        params: AcpSessionLoadParams,
    ) -> BoxFuture<'_, Result<AcpSessionLoadResult>> {
        Box::pin(CodexAppServerSession::session_load(self, params))
    }

    fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> BoxFuture<'_, Result<AcpSessionPromptResult>> {
        Box::pin(CodexAppServerSession::session_prompt(self, params))
    }

    fn session_cancel(&self, params: AcpSessionCancelParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(CodexAppServerSession::session_cancel(self, params))
    }

    fn session_set_model(&self, params: AcpSessionSetModelParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(CodexAppServerSession::session_set_model(self, params))
    }

    fn session_set_mode(&self, params: AcpSessionSetModeParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(CodexAppServerSession::session_set_mode(self, params))
    }

    fn set_reasoning_effort(&self, effort: Option<String>) -> BoxFuture<'_, Result<()>> {
        Box::pin(CodexAppServerSession::set_reasoning_effort(self, effort))
    }

    fn respond_permission(
        &self,
        request_id: AcpJsonRpcId,
        response: AcpPermissionResponse,
    ) -> BoxFuture<'_, Result<()>> {
        Box::pin(CodexAppServerSession::respond_permission(
            self, request_id, response,
        ))
    }

    fn next_event(&self) -> BoxFuture<'_, Option<AcpEvent>> {
        Box::pin(CodexAppServerSession::next_event(self))
    }

    fn try_next_event(&self) -> Option<AcpEvent> {
        CodexAppServerSession::try_next_event(self)
    }
}

fn build_codex_mcp_servers_config(servers: &[AcpMcpServerConfig]) -> Option<Value> {
    if servers.is_empty() {
        return None;
    }
    let mut map = Map::new();
    for server in servers {
        let mut env_obj = Map::new();
        for entry in &server.env {
            env_obj.insert(entry.name.clone(), Value::String(entry.value.clone()));
        }
        let mut entry = Map::new();
        entry.insert("command".to_owned(), Value::String(server.command.clone()));
        entry.insert(
            "args".to_owned(),
            Value::Array(server.args.iter().cloned().map(Value::String).collect()),
        );
        if !env_obj.is_empty() {
            entry.insert("env".to_owned(), Value::Object(env_obj));
        }
        map.insert(server.name.clone(), Value::Object(entry));
    }
    Some(Value::Object(map))
}

fn build_codex_turn_inputs(blocks: &[AcpContentBlock]) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| match block {
            AcpContentBlock::Text { text } => json!({
                "type": "text",
                "text": text,
            }),
            AcpContentBlock::Image { data, mime_type } => json!({
                "type": "image",
                "url": format!("data:{mime_type};base64,{data}"),
            }),
            AcpContentBlock::Resource { uri, text, .. } => json!({
                "type": "text",
                "text": text.as_deref().unwrap_or(uri.as_str()),
            }),
        })
        .collect()
}

fn parse_codex_skills_list(val: &Value, cwd: &str) -> Vec<CodexSkillEntry> {
    let Some(data) = val.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let cwd_path = (!cwd.is_empty()).then(|| std::path::Path::new(cwd));
    let mut seen = BTreeSet::new();
    let mut skills = Vec::new();
    for entry in data {
        let Some(items) = entry.get("skills").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            if skills.len() >= MAX_CODEX_SKILLS {
                return skills;
            }
            let enabled = item.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if !enabled {
                continue;
            }
            let Some(raw_name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let name = raw_name.trim().trim_start_matches('/').trim();
            if name.is_empty() {
                continue;
            }
            let name = name.to_owned();
            if !seen.insert(name.clone()) {
                continue;
            }
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            let raw_scope = item
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            let is_project = raw_scope.eq_ignore_ascii_case("repo")
                || raw_scope.eq_ignore_ascii_case("project")
                || (!path.is_empty()
                    && cwd_path.is_some_and(|root| std::path::Path::new(&path).starts_with(root)));
            skills.push(CodexSkillEntry {
                name,
                description,
                path,
                is_project,
            });
        }
    }
    skills
}

fn extract_leading_slash_command(blocks: &[AcpContentBlock]) -> Option<&str> {
    for block in blocks {
        if let AcpContentBlock::Text { text } = block {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.starts_with("[System Context]") {
                continue;
            }
            let rest = trimmed.strip_prefix('/')?;
            let cmd = rest.split_whitespace().next()?;
            return (!cmd.is_empty()).then_some(cmd);
        }
    }
    None
}

fn extract_thread_id(val: &Value) -> Option<String> {
    val.get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| val.get("threadId").and_then(Value::as_str))
        .or_else(|| val.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_turn_id(val: &Value) -> Option<String> {
    val.get("turn")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| val.get("turnId").and_then(Value::as_str))
        .or_else(|| val.get("id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_turn_result(params: &Value) -> Result<AcpSessionPromptResult> {
    let turn = params.get("turn").unwrap_or(params);
    let status = turn
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    if status == "failed" {
        let message = turn
            .get("error")
            .and_then(|e| {
                e.get("message")
                    .and_then(Value::as_str)
                    .or_else(|| e.as_str())
            })
            .unwrap_or("codex app-server turn failed");
        bail!("{message}");
    }
    let stop_reason = match status {
        "completed" => "end_turn".to_owned(),
        "interrupted" | "cancelled" => "cancelled".to_owned(),
        other => other.to_owned(),
    };
    let usage = turn.get("usage").or_else(|| params.get("usage")).cloned();
    Ok(AcpSessionPromptResult {
        stop_reason,
        usage,
        meta: None,
    })
}

async fn run_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut writer: W,
    mut outbound_rx: mpsc::Receiver<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
) {
    while let Some(frame) = outbound_rx.recv().await {
        if let Err(err) = writer.write_all(&frame).await {
            let msg = format!("codex app-server write failed: {err}");
            fail_all_pending(&pending, &active_turn, msg).await;
            return;
        }
        if let Err(err) = writer.flush().await {
            let msg = format!("codex app-server flush failed: {err}");
            fail_all_pending(&pending, &active_turn, msg).await;
            return;
        }
    }
}

async fn run_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<AcpEvent>,
) {
    let mut line_buf: Vec<u8> = Vec::with_capacity(READ_CHUNK_SIZE);
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    let mut streamed_text_items: BTreeSet<String> = BTreeSet::new();

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                if !line_buf.is_empty() {
                    let trailing = std::mem::take(&mut line_buf);
                    handle_raw_line(
                        &trailing,
                        &pending,
                        &active_turn,
                        &outbound_tx,
                        &event_tx,
                        &mut streamed_text_items,
                    )
                    .await;
                }
                fail_all_pending(
                    &pending,
                    &active_turn,
                    "codex app-server stdio stream closed (EOF)".to_owned(),
                )
                .await;
                let _ = event_tx.send(AcpEvent::Closed { reason: None }).await;
                return;
            }
            Ok(n) => {
                line_buf.extend_from_slice(&chunk[..n]);
                while let Some(newline_pos) = line_buf.iter().position(|&b| b == b'\n') {
                    let mut raw_line: Vec<u8> = line_buf.drain(..=newline_pos).collect();
                    raw_line.pop();
                    if raw_line.last() == Some(&b'\r') {
                        raw_line.pop();
                    }
                    handle_raw_line(
                        &raw_line,
                        &pending,
                        &active_turn,
                        &outbound_tx,
                        &event_tx,
                        &mut streamed_text_items,
                    )
                    .await;
                }
            }
            Err(err) => {
                let reason = format!("codex app-server stdio read error: {err}");
                fail_all_pending(&pending, &active_turn, reason.clone()).await;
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
    active_turn: &Arc<Mutex<Option<ActiveTurn>>>,
    outbound_tx: &mpsc::Sender<Vec<u8>>,
    event_tx: &mpsc::Sender<AcpEvent>,
    streamed_text_items: &mut BTreeSet<String>,
) {
    let line = match std::str::from_utf8(raw_bytes) {
        Ok(s) => s.trim(),
        Err(err) => {
            let _ = event_tx
                .send(AcpEvent::ProtocolError {
                    message: format!("non-UTF-8 codex app-server frame: {err}"),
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
                    message: format!("malformed codex app-server JSON frame: {err}"),
                    raw_line: Some(line.to_owned()),
                })
                .await;
            return;
        }
    };

    let Some(obj) = value.as_object() else {
        let _ = event_tx
            .send(AcpEvent::ProtocolError {
                message: "codex app-server JSON-RPC frame must be an object".to_owned(),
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
        // Server-to-client approval requests.
        (Some(method), Some(id)) => {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if let Some(perm_params) = translate_codex_approval_request(method, &params) {
                let responder =
                    PermissionResponder::new_codex_approval(id.clone(), outbound_tx.clone());
                let _ = event_tx
                    .send(AcpEvent::PermissionRequest(AcpPermissionRequest {
                        id,
                        params: perm_params,
                        responder,
                    }))
                    .await;
            } else if let Ok(frame) = encode_jsonrpc_error_response(
                &id,
                ERR_METHOD_NOT_FOUND,
                &format!("unsupported codex client method '{method}'"),
            ) {
                let _ = outbound_tx.send(frame).await;
            }
        }
        // Server-to-client notifications.
        (Some(method), None) => {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if method == "turn/completed" {
                let completed_turn_id = extract_turn_id(&params);
                let mut guard = active_turn.lock().await;
                let matches_active = match (guard.as_ref(), completed_turn_id.as_deref()) {
                    (Some(current), Some(cid)) => {
                        current.turn_id.as_deref().is_none_or(|tid| tid == cid)
                    }
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if matches_active {
                    streamed_text_items.clear();
                    let turn_result = build_turn_result(&params);
                    if let Some(current) = guard.take() {
                        let _ = current.done_tx.send(turn_result);
                    }
                }
                return;
            }
            if method == "error" {
                let message = params
                    .get("error")
                    .and_then(|e| {
                        e.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| e.as_str())
                    })
                    .or_else(|| params.get("message").and_then(Value::as_str))
                    .unwrap_or("codex app-server error")
                    .to_owned();
                let _ = event_tx
                    .send(AcpEvent::ProtocolError {
                        message,
                        raw_line: Some(line.to_owned()),
                    })
                    .await;
                return;
            }
            if let Some(update) = translate_codex_notification(method, &params, streamed_text_items)
            {
                let _ = event_tx.send(AcpEvent::SessionUpdate(update)).await;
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
                        message: format!("unmatched codex app-server response id {id:?}"),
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
                    message: "codex app-server frame missing both 'method' and 'id'".to_owned(),
                    raw_line: Some(line.to_owned()),
                })
                .await;
        }
    }
}

fn translate_codex_approval_request(
    method: &str,
    params: &Value,
) -> Option<AcpPermissionRequestParams> {
    let (default_title, kind) = match method {
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            let cmd = params
                .get("command")
                .and_then(Value::as_str)
                .map(|c| format!("Run `{c}`"))
                .unwrap_or_else(|| "Run shell command".to_owned());
            (cmd, "execute")
        }
        "item/fileChange/requestApproval" | "applyPatchApproval" => {
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Apply file changes")
                .to_owned();
            (reason, "edit")
        }
        _ => return None,
    };

    let session_id = params
        .get("threadId")
        .or_else(|| params.get("conversationId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let tool_call_id = params
        .get("itemId")
        .or_else(|| params.get("callId"))
        .and_then(Value::as_str)
        .unwrap_or("codex-approval")
        .to_owned();

    Some(AcpPermissionRequestParams {
        session_id,
        tool_call: json!({
            "toolCallId": tool_call_id,
            "title": default_title,
            "kind": kind,
            "rawInput": params,
        }),
        options: vec![
            AcpPermissionOption {
                option_id: "allow_once".to_owned(),
                name: "Allow once".to_owned(),
                kind: "allow_once".to_owned(),
            },
            AcpPermissionOption {
                option_id: "allow_always".to_owned(),
                name: "Allow for session".to_owned(),
                kind: "allow_always".to_owned(),
            },
            AcpPermissionOption {
                option_id: "reject_once".to_owned(),
                name: "Decline".to_owned(),
                kind: "reject_once".to_owned(),
            },
        ],
        meta: None,
    })
}

fn translate_codex_notification(
    method: &str,
    params: &Value,
    streamed_text_items: &mut BTreeSet<String>,
) -> Option<AcpSessionUpdateParams> {
    let session_id = params
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    match method {
        "item/agentMessage/delta" => {
            let delta = params.get("delta").and_then(Value::as_str)?;
            if delta.is_empty() {
                return None;
            }
            if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                streamed_text_items.insert(item_id.to_owned());
            }
            Some(AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": delta },
                }),
                meta: None,
            })
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            let delta = params.get("delta").and_then(Value::as_str)?;
            if delta.is_empty() {
                return None;
            }
            Some(AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": delta },
                }),
                meta: None,
            })
        }
        "item/started" => {
            let item = params.get("item")?;
            let item_type = item.get("type").and_then(Value::as_str)?;
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("codex-item");
            if matches!(
                item_type,
                "collabAgentToolCall" | "agent_spawn" | "subagent"
            ) {
                return Some(build_codex_subagent_update(
                    session_id, item, item_id, "running",
                ));
            }
            let (title, raw_input) = match item_type {
                "commandExecution" => (
                    item.get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("Run command")
                        .to_owned(),
                    item.clone(),
                ),
                "fileChange" => ("Edit files".to_owned(), item.clone()),
                "mcpToolCall" => (
                    item.get("tool")
                        .or_else(|| item.get("server"))
                        .and_then(Value::as_str)
                        .unwrap_or("MCP tool")
                        .to_owned(),
                    item.get("arguments")
                        .cloned()
                        .unwrap_or_else(|| item.clone()),
                ),
                _ => return None,
            };
            Some(AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": item_id,
                    "title": title,
                    "status": "running",
                    "rawInput": raw_input,
                }),
                meta: None,
            })
        }
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
            let item_id = params
                .get("itemId")
                .and_then(Value::as_str)
                .unwrap_or("codex-item");
            let delta = params.get("delta").and_then(Value::as_str)?;
            if delta.is_empty() {
                return None;
            }
            Some(AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": item_id,
                    "status": "running",
                    "rawOutput": delta,
                }),
                meta: None,
            })
        }
        "item/completed" => {
            let item = params.get("item")?;
            let item_type = item.get("type").and_then(Value::as_str)?;
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("codex-item");
            match item_type {
                "agentMessage" => {
                    if streamed_text_items.contains(item_id) {
                        return None;
                    }
                    let text = item.get("text").and_then(Value::as_str)?;
                    if text.is_empty() {
                        return None;
                    }
                    Some(AcpSessionUpdateParams {
                        session_id,
                        update: json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text },
                        }),
                        meta: None,
                    })
                }
                "commandExecution" | "fileChange" | "mcpToolCall" => {
                    let status = match item
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("completed")
                    {
                        "failed" | "declined" | "error" => "failed",
                        _ => "completed",
                    };
                    let output = item
                        .get("aggregatedOutput")
                        .or_else(|| item.get("result"))
                        .or_else(|| item.get("changes"))
                        .cloned();
                    let error = item
                        .get("error")
                        .and_then(|e| {
                            e.get("message")
                                .and_then(Value::as_str)
                                .or_else(|| e.as_str())
                        })
                        .map(str::to_owned);
                    let mut upd = json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": item_id,
                        "status": status,
                    });
                    if let Some(out) = output {
                        upd["rawOutput"] = out;
                    }
                    if let Some(err) = error {
                        upd["error"] = Value::String(err);
                    }
                    Some(AcpSessionUpdateParams {
                        session_id,
                        update: upd,
                        meta: None,
                    })
                }
                "collabAgentToolCall" | "agent_spawn" | "subagent" => {
                    let default_status = match item
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("completed")
                    {
                        "failed" | "declined" | "error" => "failed",
                        "cancelled" | "canceled" | "interrupted" => "cancelled",
                        _ => "completed",
                    };
                    Some(build_codex_subagent_update(
                        session_id,
                        item,
                        item_id,
                        default_status,
                    ))
                }
                _ => None,
            }
        }
        "item/collabAgentToolCall/delta"
        | "collabAgentToolCall/delta"
        | "collabAgentToolCall"
        | "agent_spawn"
        | "subagent_started"
        | "subagent_delta"
        | "subagent_completed"
        | "subagent/started"
        | "subagent/delta"
        | "subagent/completed"
        | "subagent/update" => {
            let src = params.get("item").unwrap_or(params);
            let default_id = params
                .get("itemId")
                .or_else(|| params.get("subagentId"))
                .or_else(|| params.get("callId"))
                .and_then(Value::as_str)
                .unwrap_or("codex-subagent");
            let default_status = match method {
                "subagent_completed" | "subagent/completed" => "completed",
                _ => "running",
            };
            Some(build_codex_subagent_update(
                session_id,
                src,
                default_id,
                default_status,
            ))
        }
        "turn/plan/updated" => {
            let entries: Vec<Value> = params
                .get("plan")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|step| {
                    let content = step.get("step").and_then(Value::as_str)?;
                    let status = step
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("pending");
                    Some(json!({ "content": content, "status": status }))
                })
                .collect();
            Some(AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "plan",
                    "entries": entries,
                }),
                meta: None,
            })
        }
        _ => None,
    }
}

fn normalize_codex_subagent_status(raw: &str) -> &str {
    match raw.trim() {
        "inProgress" | "in_progress" | "started" | "running" => "running",
        "completed" | "done" | "succeeded" => "completed",
        "failed" | "declined" | "error" => "failed",
        "cancelled" | "canceled" | "interrupted" => "cancelled",
        other if !other.is_empty() => other,
        _ => "running",
    }
}

fn extract_codex_text_field(val: &Value) -> Option<String> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            val.get("summary")
                .or_else(|| val.get("text"))
                .or_else(|| val.get("message"))
                .or_else(|| val.get("result"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

fn build_codex_subagent_update(
    session_id: String,
    src: &Value,
    default_id: &str,
    default_status: &str,
) -> AcpSessionUpdateParams {
    let subagent_id = src
        .get("subagentId")
        .or_else(|| src.get("subagent_id"))
        .or_else(|| src.get("callId"))
        .or_else(|| src.get("itemId"))
        .or_else(|| src.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_id);

    let args = src.get("arguments").or_else(|| src.get("rawInput"));

    let role = src
        .get("role")
        .or_else(|| src.get("agentRole"))
        .or_else(|| src.get("agent_role"))
        .or_else(|| src.get("agent"))
        .or_else(|| src.get("agentType"))
        .or_else(|| src.get("subagentType"))
        .or_else(|| {
            args.and_then(|a| {
                a.get("role")
                    .or_else(|| a.get("agent"))
                    .or_else(|| a.get("agent_type"))
            })
        })
        .or_else(|| src.get("tool"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let model = src
        .get("model")
        .or_else(|| args.and_then(|a| a.get("model")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let status = src
        .get("status")
        .and_then(Value::as_str)
        .map(normalize_codex_subagent_status)
        .unwrap_or(default_status);

    let task = src
        .get("task")
        .or_else(|| src.get("prompt"))
        .or_else(|| src.get("description"))
        .or_else(|| {
            args.and_then(|a| {
                a.get("task")
                    .or_else(|| a.get("prompt"))
                    .or_else(|| a.get("description"))
            })
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let latest_activity = src
        .get("latestActivity")
        .or_else(|| src.get("latest_activity"))
        .or_else(|| src.get("activity"))
        .or_else(|| src.get("delta"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let summary = src
        .get("summary")
        .or_else(|| src.get("result"))
        .or_else(|| src.get("output"))
        .or_else(|| src.get("aggregatedOutput"))
        .and_then(extract_codex_text_field);

    let error = src.get("error").and_then(extract_codex_text_field);

    let mut update = json!({
        "sessionUpdate": "subagent_update",
        "subagentId": subagent_id,
        "status": status,
    });
    if let Some(r) = role {
        update["role"] = Value::String(r.to_owned());
    }
    if let Some(m) = model {
        update["model"] = Value::String(m.to_owned());
    }
    if let Some(t) = task {
        update["task"] = Value::String(t.to_owned());
    }
    if let Some(a) = latest_activity {
        update["latestActivity"] = Value::String(a.to_owned());
    }
    if let Some(s) = summary {
        update["summary"] = Value::String(s);
    }
    if let Some(e) = error {
        update["error"] = Value::String(e);
    }

    AcpSessionUpdateParams {
        session_id,
        update,
        meta: None,
    }
}

async fn fail_all_pending(
    pending: &Arc<Mutex<PendingMap>>,
    active_turn: &Arc<Mutex<Option<ActiveTurn>>>,
    message: String,
) {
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
    let mut turn_guard = active_turn.lock().await;
    if let Some(current) = turn_guard.take() {
        let _ = current.done_tx.send(Err(anyhow!("{message}")));
    }
}
