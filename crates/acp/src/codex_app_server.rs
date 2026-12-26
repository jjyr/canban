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
use canban_chat::TokenUsage;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot},
    task::JoinHandle,
};

use crate::{
    normalize::{AgentRunControlAction, ChildTranscriptItem, ChildTranscriptPage},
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
const MODELS_LIST_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_CODEX_MODEL_LIST_PAGES: usize = 10;
const CODEX_MODEL_LIST_PAGE_LIMIT: usize = 100;
const MAX_CODEX_SKILLS: usize = 500;
const MAX_CHILD_TRANSCRIPT_SCAN_ITEMS: usize = 2000;
const MAX_CHILD_TRANSCRIPT_PAGE_ROUNDS: usize = 40;
const MAX_KNOWN_CHILD_THREADS: usize = 512;
const MAX_PENDING_SPAWNS: usize = 256;

struct PendingRequest {
    tx: oneshot::Sender<std::result::Result<Value, AcpJsonRpcError>>,
    /// When `Some((thread_id, expected_turn_id))` (set strictly for parent-turn
    /// `turn/steer`), `run_reader` emits `AcpEvent::SteerBoundary` in stdout FIFO
    /// order upon receiving an `Ok` response only if `active_turn` still matches
    /// that exact `(thread_id, expected_turn_id)`.
    steer_boundary_target: Option<(String, String)>,
}

type PendingMap = BTreeMap<AcpJsonRpcId, PendingRequest>;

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
    root_thread_id: Arc<Mutex<Option<String>>>,
    resumed_threads: Arc<Mutex<BTreeSet<String>>>,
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
        let root_thread_id = Arc::new(Mutex::new(None));
        let resumed_threads = Arc::new(Mutex::new(BTreeSet::new()));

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
        let reader_root_thread = Arc::clone(&root_thread_id);
        let reader_resumed_threads = Arc::clone(&resumed_threads);
        let reader_outbound = outbound_tx.clone();
        let reader_event_tx = event_tx.clone();
        let reader_task = tokio::spawn(run_reader(
            reader,
            reader_pending,
            reader_active_turn,
            reader_root_thread,
            reader_resumed_threads,
            reader_outbound,
            reader_event_tx,
        ));

        Self {
            next_id: AtomicI64::new(1),
            outbound_tx,
            pending,
            active_turn,
            root_thread_id,
            resumed_threads,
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
        self.request_inner(method, params, None).await
    }

    async fn request_inner(
        &self,
        method: &str,
        params: Value,
        steer_boundary_target: Option<(String, String)>,
    ) -> Result<Value> {
        let id = AcpJsonRpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let frame = encode_jsonrpc_request(&id, method, params)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().await;
            map.insert(
                id.clone(),
                PendingRequest {
                    tx,
                    steer_boundary_target,
                },
            );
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
        let read_only = params
            .meta
            .as_ref()
            .and_then(|m| m.get("canban"))
            .and_then(|c| c.get("readOnly"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if read_only {
            req.insert("sandbox".to_owned(), Value::String("read-only".to_owned()));
        }
        let value = self.request("thread/start", Value::Object(req)).await?;
        let thread_id = extract_thread_id(&value)
            .context("codex app-server thread/start result missing thread.id")?;
        *self.root_thread_id.lock().await = Some(thread_id.clone());
        let (_, mut models) = tokio::join!(
            self.refresh_available_commands(&thread_id, &cwd),
            self.fetch_models_list(),
        );
        let thread_obj = value.get("thread");
        let thread_model = non_empty_str(&value, &["model"])
            .or_else(|| thread_obj.and_then(|t| non_empty_str(t, &["model"])))
            .map(str::to_owned);
        let thread_effort = non_empty_str(
            &value,
            &[
                "reasoningEffort",
                "reasoning_effort",
                "effort",
                "modelReasoningEffort",
                "model_reasoning_effort",
            ],
        )
        .or_else(|| {
            thread_obj.and_then(|t| {
                non_empty_str(
                    t,
                    &[
                        "reasoningEffort",
                        "reasoning_effort",
                        "effort",
                        "modelReasoningEffort",
                        "model_reasoning_effort",
                    ],
                )
            })
        })
        .and_then(normalize_reasoning_effort)
        .map(str::to_owned);
        if thread_model.is_some() || thread_effort.is_some() {
            match models.as_mut().and_then(Value::as_object_mut) {
                Some(obj) => {
                    if let Some(m) = thread_model {
                        let prev_model = obj
                            .get("currentModelId")
                            .and_then(Value::as_str)
                            .map(str::trim);
                        if thread_effort.is_none()
                            && prev_model.is_some_and(|pm| !pm.eq_ignore_ascii_case(&m))
                        {
                            // Do not carry the previous default model's effort onto a different
                            // `thread/start` model; normalization will derive it from the model's
                            // own `defaultReasoningEffort`.
                            obj.remove("currentReasoningEffort");
                        }
                        obj.insert("currentModelId".to_owned(), Value::String(m));
                    }
                    if let Some(e) = thread_effort {
                        obj.insert("currentReasoningEffort".to_owned(), Value::String(e));
                    }
                }
                None => {
                    let mut obj = Map::new();
                    obj.insert("availableModels".to_owned(), Value::Array(Vec::new()));
                    if let Some(m) = thread_model {
                        obj.insert("currentModelId".to_owned(), Value::String(m));
                    }
                    if let Some(e) = thread_effort {
                        obj.insert("currentReasoningEffort".to_owned(), Value::String(e));
                    }
                    models = Some(Value::Object(obj));
                }
            }
        }
        Ok(AcpSessionNewResult {
            session_id: thread_id,
            modes: None,
            models,
        })
    }

    async fn fetch_models_list(&self) -> Option<Value> {
        let mut all_items: Vec<Value> = Vec::new();
        let _ = tokio::time::timeout(MODELS_LIST_TIMEOUT, async {
            let mut cursor: Option<String> = None;
            let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
            for _ in 0..MAX_CODEX_MODEL_LIST_PAGES {
                let mut req = Map::new();
                req.insert("limit".to_owned(), json!(CODEX_MODEL_LIST_PAGE_LIMIT));
                if let Some(ref c) = cursor {
                    req.insert("cursor".to_owned(), Value::String(c.clone()));
                }
                let Ok(val) = self.request("model/list", Value::Object(req)).await else {
                    break;
                };
                if let Some(items) = val
                    .get("data")
                    .or_else(|| val.get("models"))
                    .and_then(Value::as_array)
                {
                    all_items.extend(items.iter().cloned());
                }
                let next_cursor = val
                    .get("nextCursor")
                    .or_else(|| val.get("next_cursor"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                match next_cursor {
                    Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                    _ => break,
                }
            }
        })
        .await;
        if all_items.is_empty() {
            return None;
        }
        parse_codex_model_list(&json!({ "data": all_items }))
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
        *self.root_thread_id.lock().await = Some(thread_id.clone());
        self.resumed_threads.lock().await.insert(thread_id.clone());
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
        let read_only = params
            .meta
            .as_ref()
            .and_then(|m| m.get("canban"))
            .and_then(|c| c.get("readOnly"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if read_only {
            turn_req.insert("sandboxPolicy".to_owned(), json!({ "type": "readOnly" }));
            turn_req.insert(
                "approvalPolicy".to_owned(),
                Value::String("on-request".to_owned()),
            );
        } else if let Some(mode) = selected_mode {
            turn_req.insert("approvalPolicy".to_owned(), Value::String(mode));
        }
        if let Some(effort) = effective_effort {
            turn_req.insert("effort".to_owned(), Value::String(effort));
        }
        if let Some(meta) = params.meta {
            turn_req.insert("_meta".to_owned(), meta);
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
                let _ = current.done_tx.send(build_turn_result(&start_val, None));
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

    pub async fn session_steer(
        &self,
        params: crate::protocol::AcpSessionSteerParams,
    ) -> Result<crate::protocol::AcpSessionSteerResult> {
        let (thread_id, expected_turn_id) = {
            let active = self.active_turn.lock().await;
            match active.as_ref() {
                Some(current) => {
                    let Some(turn_id) = current.turn_id.clone() else {
                        bail!("codex active turn has no assigned turnId yet for native steer");
                    };
                    (current.thread_id.clone(), turn_id)
                }
                None => bail!("codex session has no active turn to steer"),
            }
        };
        let inputs = build_codex_turn_inputs(&params.prompt);
        if inputs.is_empty() {
            bail!("steer input must not be empty");
        }
        let mut req = Map::new();
        req.insert("threadId".to_owned(), Value::String(thread_id.clone()));
        req.insert(
            "expectedTurnId".to_owned(),
            Value::String(expected_turn_id.clone()),
        );
        req.insert("input".to_owned(), Value::Array(inputs));
        if let Some(meta_val) = params.meta {
            req.insert("_meta".to_owned(), meta_val);
        }
        // Emit `AcpEvent::SteerBoundary` strictly from `run_reader` when the `Ok` JSON-RPC
        // response to `turn/steer` is read on stdout AND `active_turn` still matches this exact
        // `(thread_id, expected_turn_id)`, so in-flight pre-steer deltas stay before the boundary,
        // rejected `-32002` steers emit no boundary, and delayed responses never leak onto a later turn.
        let resp = self
            .request_inner(
                "turn/steer",
                Value::Object(req),
                Some((thread_id, expected_turn_id.clone())),
            )
            .await?;
        let turn_id = resp
            .get("turnId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(Some(expected_turn_id));
        Ok(crate::protocol::AcpSessionSteerResult { turn_id })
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

    async fn find_child_turn(
        &self,
        child_thread_id: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let resp = self
            .request(
                "thread/turns/list",
                json!({
                    "threadId": child_thread_id,
                    "itemsView": "notLoaded",
                    "sortDirection": "desc",
                    "limit": 10,
                }),
            )
            .await?;
        let data = resp
            .get("data")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut in_progress = None;
        let mut latest = None;
        for turn in data {
            let Some(tid) = turn
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if latest.is_none() {
                latest = Some(tid.to_owned());
            }
            if turn.get("status").and_then(Value::as_str) == Some("inProgress") {
                in_progress = Some(tid.to_owned());
                break;
            }
        }
        Ok((in_progress, latest))
    }

    /// Fetches a paginated transcript for a live Codex child thread via `thread/read`
    /// (`includeTurns: false`), `thread/turns/list`, and paginated `thread/items/list`.
    pub async fn fetch_child_transcript(
        &self,
        child_thread_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<ChildTranscriptPage> {
        let thread_id = child_thread_id.trim();
        if thread_id.is_empty() {
            bail!("codex child threadId is required");
        }
        let page_limit = limit.clamp(1, 200);

        let thread_resp = self
            .request(
                "thread/read",
                json!({
                    "threadId": thread_id,
                    "includeTurns": false,
                }),
            )
            .await?;
        let fallback_created_at = thread_resp
            .get("thread")
            .and_then(|t| t.get("createdAt"))
            .and_then(Value::as_u64)
            .map(|sec| sec.saturating_mul(1000))
            .unwrap_or(0);

        let trimmed_cursor = cursor.map(str::trim).filter(|c| !c.is_empty());

        // Validate paginated turns metadata on the initial page per Codex v0.174 contract
        // without paying a redundant RPC round-trip on every subsequent page.
        if trimmed_cursor.is_none() {
            let _turns_resp = self
                .request(
                    "thread/turns/list",
                    json!({
                        "threadId": thread_id,
                        "itemsView": "notLoaded",
                        "sortDirection": "asc",
                        "limit": 100,
                    }),
                )
                .await?;
        }

        let before_seq = trimmed_cursor
            .and_then(|c| c.strip_prefix("before:"))
            .and_then(|n| n.parse::<u64>().ok());
        let after_seq = trimmed_cursor
            .and_then(|c| c.strip_prefix("after:"))
            .and_then(|n| n.parse::<u64>().ok());
        let encoded_codex_cursor: Option<(u64, &str)> = trimmed_cursor
            .and_then(|c| c.strip_prefix("codex:"))
            .and_then(|rest| rest.split_once(':'))
            .and_then(|(base, wire)| {
                let base_seq = base.parse::<u64>().ok()?;
                let wire = wire.trim();
                (!wire.is_empty()).then_some((base_seq, wire))
            });
        let opaque_cursor =
            if before_seq.is_none() && after_seq.is_none() && encoded_codex_cursor.is_none() {
                trimmed_cursor
            } else {
                None
            };

        if before_seq.is_none() && after_seq.is_none() {
            let (base_seq, wire_cursor) = match encoded_codex_cursor {
                Some((base, wc)) => (base, Some(wc)),
                None => (0, opaque_cursor),
            };
            let mut req = Map::new();
            req.insert("threadId".to_owned(), Value::String(thread_id.to_owned()));
            req.insert("sortDirection".to_owned(), Value::String("asc".to_owned()));
            req.insert("limit".to_owned(), json!(page_limit));
            if let Some(c) = wire_cursor {
                req.insert("cursor".to_owned(), Value::String(c.to_owned()));
            }
            let items_resp = self
                .request("thread/items/list", Value::Object(req))
                .await?;
            let entries = items_resp
                .get("data")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let raw_next_cursor = items_resp
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let overflow = entries.len() > page_limit;
            let items: Vec<ChildTranscriptItem> = entries
                .iter()
                .take(page_limit)
                .enumerate()
                .map(|(idx, entry)| {
                    map_codex_thread_item_entry(
                        entry,
                        base_seq.saturating_add(idx as u64).saturating_add(1),
                        fallback_created_at,
                    )
                })
                .collect();
            let last_seq = items.last().map(|it| it.sequence).unwrap_or(base_seq);
            let has_more = !items.is_empty() && (overflow || raw_next_cursor.is_some());
            // Encode `base_seq` into the returned cursor so passing `next_cursor` back
            // preserves strictly monotonic sequence numbers in O(page_limit) without rescans.
            let next_cursor = if !has_more {
                None
            } else if !overflow && let Some(wc) = raw_next_cursor {
                Some(format!("codex:{last_seq}:{wc}"))
            } else {
                Some(format!("after:{last_seq}"))
            };
            return Ok(ChildTranscriptPage {
                child_session_id: thread_id.to_owned(),
                items,
                has_more,
                next_cursor,
            });
        }

        // Sequence-anchored pagination (`before:<seq>` or `after:<seq>`): scan ascending
        // pages from `thread/items/list` with bounded rounds and assign deterministic 1-based
        // monotonic sequences across the child thread.
        let batch_limit = page_limit.clamp(50, 200);
        let mut all_items: Vec<ChildTranscriptItem> = Vec::new();
        let mut wire_cursor: Option<String> = None;
        let mut server_has_more = false;
        let stop_after = match (after_seq, before_seq) {
            (Some(a), _) => (a as usize)
                .saturating_add(page_limit)
                .saturating_add(1)
                .min(MAX_CHILD_TRANSCRIPT_SCAN_ITEMS),
            (None, Some(b)) => (b as usize).min(MAX_CHILD_TRANSCRIPT_SCAN_ITEMS),
            (None, None) => page_limit,
        };

        for _ in 0..MAX_CHILD_TRANSCRIPT_PAGE_ROUNDS {
            let mut req = Map::new();
            req.insert("threadId".to_owned(), Value::String(thread_id.to_owned()));
            req.insert("sortDirection".to_owned(), Value::String("asc".to_owned()));
            req.insert("limit".to_owned(), json!(batch_limit));
            if let Some(ref c) = wire_cursor {
                req.insert("cursor".to_owned(), Value::String(c.clone()));
            }
            let items_resp = self
                .request("thread/items/list", Value::Object(req))
                .await?;
            let entries = items_resp
                .get("data")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for entry in entries {
                if all_items.len() >= MAX_CHILD_TRANSCRIPT_SCAN_ITEMS {
                    break;
                }
                let seq = (all_items.len() as u64) + 1;
                all_items.push(map_codex_thread_item_entry(entry, seq, fallback_created_at));
            }
            wire_cursor = items_resp
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            server_has_more = wire_cursor.is_some();
            if wire_cursor.is_none() || entries.is_empty() || all_items.len() >= stop_after {
                break;
            }
        }

        if let Some(after) = after_seq {
            let filtered: Vec<ChildTranscriptItem> = all_items
                .into_iter()
                .filter(|it| it.sequence > after)
                .collect();
            let filtered_len = filtered.len();
            let items: Vec<ChildTranscriptItem> = filtered.into_iter().take(page_limit).collect();
            let last_seq = items.last().map(|it| it.sequence).unwrap_or(after);
            let within_scan_cap = (last_seq as usize) < MAX_CHILD_TRANSCRIPT_SCAN_ITEMS;
            let has_more = !items.is_empty()
                && (filtered_len > page_limit || (server_has_more && within_scan_cap));
            let next_cursor = if has_more {
                Some(format!("after:{last_seq}"))
            } else {
                None
            };
            return Ok(ChildTranscriptPage {
                child_session_id: thread_id.to_owned(),
                items,
                has_more,
                next_cursor,
            });
        }

        let before = before_seq.unwrap_or(u64::MAX);
        let filtered: Vec<ChildTranscriptItem> = all_items
            .into_iter()
            .filter(|it| it.sequence < before)
            .collect();
        let has_more = filtered.len() > page_limit;
        let skip = filtered.len().saturating_sub(page_limit);
        let items: Vec<ChildTranscriptItem> = filtered.into_iter().skip(skip).collect();
        let next_cursor = if has_more {
            items.first().map(|it| format!("before:{}", it.sequence))
        } else {
            None
        };
        Ok(ChildTranscriptPage {
            child_session_id: thread_id.to_owned(),
            items,
            has_more,
            next_cursor,
        })
    }

    /// Issues an interactive control action (`steer`, `interrupt`, `cancel`, `resume`) against
    /// a live Codex child thread using verified Codex v0.174 JSON-RPC methods (`turn/steer`,
    /// `turn/interrupt`, `thread/unsubscribe`, `thread/resume` + `turn/start`).
    pub async fn control_child(
        &self,
        child_thread_id: &str,
        action: AgentRunControlAction,
    ) -> Result<Value> {
        self.control_child_with_meta(child_thread_id, action, None)
            .await
    }

    pub async fn control_child_with_meta(
        &self,
        child_thread_id: &str,
        action: AgentRunControlAction,
        meta: Option<Value>,
    ) -> Result<Value> {
        let thread_id = child_thread_id.trim();
        if thread_id.is_empty() {
            bail!("codex child threadId is required");
        }

        match action {
            AgentRunControlAction::Steer { text } => {
                let prompt = text.trim();
                if prompt.is_empty() {
                    bail!("steer text must not be empty");
                }
                let (in_progress_turn_id, _) = self.find_child_turn(thread_id).await?;
                let expected_turn_id = in_progress_turn_id.with_context(|| {
                    format!("codex child thread '{thread_id}' has no active turn to steer")
                })?;
                let mut steer_req = Map::new();
                steer_req.insert("threadId".to_owned(), Value::String(thread_id.to_owned()));
                steer_req.insert(
                    "expectedTurnId".to_owned(),
                    Value::String(expected_turn_id.clone()),
                );
                steer_req.insert(
                    "input".to_owned(),
                    json!([{ "type": "text", "text": prompt }]),
                );
                if let Some(meta_val) = meta {
                    steer_req.insert("_meta".to_owned(), meta_val);
                }
                let resp = self.request("turn/steer", Value::Object(steer_req)).await?;
                let turn_id = resp
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or(&expected_turn_id);
                Ok(json!({
                    "method": "turn/steer",
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "result": resp,
                }))
            }
            AgentRunControlAction::Interrupt => {
                let (in_progress_turn_id, _) = self.find_child_turn(thread_id).await?;
                if let Some(turn_id) = in_progress_turn_id {
                    let resp = self
                        .request(
                            "turn/interrupt",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                            }),
                        )
                        .await?;
                    Ok(json!({
                        "method": "turn/interrupt",
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "result": resp,
                    }))
                } else {
                    Ok(json!({
                        "method": "turn/interrupt",
                        "threadId": thread_id,
                        "noop": true,
                    }))
                }
            }
            AgentRunControlAction::Cancel => {
                if let Ok((Some(turn_id), _)) = self.find_child_turn(thread_id).await {
                    let _ = self
                        .request(
                            "turn/interrupt",
                            json!({
                                "threadId": thread_id,
                                "turnId": turn_id,
                            }),
                        )
                        .await;
                }
                let resp = self
                    .request("thread/unsubscribe", json!({ "threadId": thread_id }))
                    .await?;
                Ok(json!({
                    "method": "thread/unsubscribe",
                    "threadId": thread_id,
                    "result": resp,
                }))
            }
            AgentRunControlAction::Resume { text } => {
                let resume_resp = self
                    .request(
                        "thread/resume",
                        json!({
                            "threadId": thread_id,
                            "excludeTurns": true,
                        }),
                    )
                    .await?;
                let started_turn_id = if let Some(prompt) =
                    text.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    let mut start_req = Map::new();
                    start_req.insert("threadId".to_owned(), Value::String(thread_id.to_owned()));
                    start_req.insert(
                        "input".to_owned(),
                        json!([{ "type": "text", "text": prompt }]),
                    );
                    if let Some(meta_val) = meta {
                        start_req.insert("_meta".to_owned(), meta_val);
                    }
                    let start_resp = self.request("turn/start", Value::Object(start_req)).await?;
                    extract_turn_id(&start_resp)
                } else {
                    None
                };
                Ok(json!({
                    "method": "thread/resume",
                    "threadId": thread_id,
                    "turnId": started_turn_id,
                    "result": resume_resp,
                }))
            }
        }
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

    fn supports_native_steer(&self) -> bool {
        true
    }

    fn session_steer(
        &self,
        params: crate::protocol::AcpSessionSteerParams,
    ) -> BoxFuture<'_, Result<crate::protocol::AcpSessionSteerResult>> {
        Box::pin(CodexAppServerSession::session_steer(self, params))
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

    fn fetch_child_transcript(
        &self,
        child_session_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> BoxFuture<'_, Result<ChildTranscriptPage>> {
        let child_id = child_session_id.to_owned();
        let cursor = cursor.map(str::to_owned);
        Box::pin(async move {
            CodexAppServerSession::fetch_child_transcript(self, &child_id, cursor.as_deref(), limit)
                .await
        })
    }

    fn control_child(
        &self,
        child_session_id: &str,
        action: AgentRunControlAction,
    ) -> BoxFuture<'_, Result<Value>> {
        let child_id = child_session_id.to_owned();
        Box::pin(async move { CodexAppServerSession::control_child(self, &child_id, action).await })
    }

    fn control_child_with_meta(
        &self,
        child_session_id: &str,
        action: AgentRunControlAction,
        meta: Option<Value>,
    ) -> BoxFuture<'_, Result<Value>> {
        let child_id = child_session_id.to_owned();
        Box::pin(async move {
            CodexAppServerSession::control_child_with_meta(self, &child_id, action, meta).await
        })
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

fn build_turn_result(
    params: &Value,
    turn_usage_delta: Option<TokenUsage>,
) -> Result<AcpSessionPromptResult> {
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
    let usage = turn_usage_delta
        .map(|u| crate::token_usage::encode_canonical_token_usage(&u))
        .or_else(|| turn.get("usage").or_else(|| params.get("usage")).cloned());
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

#[derive(Clone, Debug, Default)]
struct PendingSpawnMeta {
    prompt: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    role: Option<String>,
    roster_name: Option<String>,
    agent_path: Option<String>,
    parent_thread_id: Option<String>,
    depth: Option<u8>,
}

#[derive(Default)]
struct ReaderState {
    streamed_text_items: BTreeSet<String>,
    known_child_threads: BTreeSet<String>,
    pending_spawns: BTreeMap<String, PendingSpawnMeta>,
    committed_thread_usage: BTreeMap<String, TokenUsage>,
    latest_thread_usage: BTreeMap<String, TokenUsage>,
}

impl ReaderState {
    fn record_child_thread(&mut self, thread_id: String) {
        if self.known_child_threads.contains(&thread_id) {
            return;
        }
        if self.known_child_threads.len() >= MAX_KNOWN_CHILD_THREADS {
            let _ = self.known_child_threads.pop_first();
        }
        self.known_child_threads.insert(thread_id);
    }

    fn insert_pending_spawn(&mut self, item_id: String, meta: PendingSpawnMeta) {
        if !self.pending_spawns.contains_key(&item_id)
            && self.pending_spawns.len() >= MAX_PENDING_SPAWNS
        {
            let _ = self.pending_spawns.pop_first();
        }
        self.pending_spawns.insert(item_id, meta);
    }

    fn record_thread_token_usage(
        &mut self,
        thread_id: &str,
        total: TokenUsage,
        last: TokenUsage,
        was_resumed: bool,
    ) -> TokenUsage {
        let cap = MAX_KNOWN_CHILD_THREADS + 4;
        if !self.committed_thread_usage.contains_key(thread_id) {
            if self.committed_thread_usage.len() >= cap {
                let _ = self.committed_thread_usage.pop_first();
            }
            let baseline = if was_resumed {
                total.saturating_sub(&last)
            } else {
                TokenUsage::default()
            };
            self.committed_thread_usage
                .insert(thread_id.to_owned(), baseline);
        }
        if !self.latest_thread_usage.contains_key(thread_id)
            && self.latest_thread_usage.len() >= cap
        {
            let _ = self.latest_thread_usage.pop_first();
        }
        self.latest_thread_usage.insert(thread_id.to_owned(), total);
        let base = self
            .committed_thread_usage
            .get(thread_id)
            .copied()
            .unwrap_or_default();
        total.saturating_sub(&base)
    }

    fn commit_turn_usage(&mut self, thread_id: &str) -> Option<TokenUsage> {
        let latest = self.latest_thread_usage.get(thread_id).copied()?;
        let base = self
            .committed_thread_usage
            .get(thread_id)
            .copied()
            .unwrap_or_default();
        let delta = latest.saturating_sub(&base);
        self.committed_thread_usage
            .insert(thread_id.to_owned(), latest);
        (!delta.is_empty()).then_some(delta)
    }
}

enum NotificationOutcome {
    Updates(Vec<AcpSessionUpdateParams>),
    /// Child-thread stream notification intentionally suppressed from parent chat & event_tx.
    Suppressed,
    /// Unrecognized notification forwarded best-effort as raw `AcpEvent::Notification`.
    Unhandled,
}

async fn emit_reader_event(
    event_tx: &mpsc::Sender<AcpEvent>,
    active_turn: &Arc<Mutex<Option<ActiveTurn>>>,
    event: AcpEvent,
) {
    // Only apply backpressure when an active parent turn is draining `event_rx`.
    // When the parent is idle (e.g., a resumed child thread streaming notifications),
    // use non-blocking `try_send` so `run_reader` never deadlocks JSON-RPC responses.
    let parent_active = active_turn.lock().await.is_some();
    if parent_active {
        let _ = event_tx.send(event).await;
    } else {
        let _ = event_tx.try_send(event);
    }
}

async fn run_reader<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
    root_thread_id: Arc<Mutex<Option<String>>>,
    resumed_threads: Arc<Mutex<BTreeSet<String>>>,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<AcpEvent>,
) {
    let mut runner = CodexReaderLoop {
        pending,
        active_turn,
        root_thread_id,
        resumed_threads,
        outbound_tx,
        event_tx,
        reader_state: ReaderState::default(),
    };
    runner.run(reader).await;
}

struct CodexReaderLoop {
    pending: Arc<Mutex<PendingMap>>,
    active_turn: Arc<Mutex<Option<ActiveTurn>>>,
    root_thread_id: Arc<Mutex<Option<String>>>,
    resumed_threads: Arc<Mutex<BTreeSet<String>>>,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<AcpEvent>,
    reader_state: ReaderState,
}

impl CodexReaderLoop {
    async fn run<R: AsyncRead + Unpin + Send + 'static>(&mut self, mut reader: R) {
        let mut line_buf: Vec<u8> = Vec::with_capacity(READ_CHUNK_SIZE);
        let mut chunk = [0u8; READ_CHUNK_SIZE];

        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => {
                    if !line_buf.is_empty() {
                        let trailing = std::mem::take(&mut line_buf);
                        self.handle_raw_line(&trailing).await;
                    }
                    fail_all_pending(
                        &self.pending,
                        &self.active_turn,
                        "codex app-server stdio stream closed (EOF)".to_owned(),
                    )
                    .await;
                    let _ = self.event_tx.send(AcpEvent::Closed { reason: None }).await;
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
                        self.handle_raw_line(&raw_line).await;
                    }
                }
                Err(err) => {
                    let reason = format!("codex app-server stdio read error: {err}");
                    fail_all_pending(&self.pending, &self.active_turn, reason.clone()).await;
                    let _ = self
                        .event_tx
                        .send(AcpEvent::Closed {
                            reason: Some(reason),
                        })
                        .await;
                    return;
                }
            }
        }
    }

    async fn handle_raw_line(&mut self, raw_bytes: &[u8]) {
        let Self {
            pending,
            active_turn,
            root_thread_id,
            resumed_threads,
            outbound_tx,
            event_tx,
            reader_state,
        } = self;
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
                let root_tid = root_thread_id.lock().await.clone();
                if let Some(perm_params) = translate_codex_approval_request(
                    method,
                    &params,
                    root_tid.as_deref(),
                    &reader_state.known_child_threads,
                ) {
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
                    let completed_thread_id = params.get("threadId").and_then(Value::as_str);
                    let completed_turn_id = extract_turn_id(&params);
                    let mut guard = active_turn.lock().await;
                    let matches_active = match guard.as_ref() {
                        Some(current) => {
                            let thread_ok = completed_thread_id
                                .is_none_or(|ctid| ctid.is_empty() || ctid == current.thread_id);
                            let turn_ok =
                                match (current.turn_id.as_deref(), completed_turn_id.as_deref()) {
                                    (Some(expected), Some(cid)) => expected == cid,
                                    _ => true,
                                };
                            thread_ok && turn_ok
                        }
                        None => false,
                    };
                    if matches_active {
                        reader_state.streamed_text_items.clear();
                        reader_state.pending_spawns.clear();
                        let usage_tid = completed_thread_id
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .or_else(|| guard.as_ref().map(|c| c.thread_id.clone()))
                            .unwrap_or_default();
                        let turn_delta = if usage_tid.is_empty() {
                            None
                        } else {
                            reader_state.commit_turn_usage(&usage_tid)
                        };
                        let turn_result = build_turn_result(&params, turn_delta);
                        if let Some(current) = guard.take() {
                            let _ = current.done_tx.send(turn_result);
                        }
                    } else {
                        drop(guard);
                        let root_tid = root_thread_id.lock().await.clone();
                        if let Some(ctid) = completed_thread_id.filter(|s| !s.is_empty()) {
                            let is_child = reader_state.known_child_threads.contains(ctid)
                                || root_tid
                                    .as_deref()
                                    .is_some_and(|root| !root.is_empty() && root != ctid);
                            if is_child
                                && let Some(child_delta) = reader_state.commit_turn_usage(ctid)
                            {
                                let status = params
                                    .get("turn")
                                    .and_then(|t| t.get("status"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("completed");
                                let upd = AcpSessionUpdateParams {
                                    session_id: root_tid.unwrap_or_else(|| ctid.to_owned()),
                                    update: json!({
                                        "sessionUpdate": "usage_update",
                                        "isSubagent": true,
                                        "agentThreadId": ctid,
                                        "final": true,
                                        "status": status,
                                        "_meta": {
                                            "canban": {
                                                "turnUsage": crate::token_usage::encode_canonical_token_usage(&child_delta),
                                            }
                                        }
                                    }),
                                    meta: None,
                                };
                                emit_reader_event(
                                    event_tx,
                                    active_turn,
                                    AcpEvent::SessionUpdate(upd),
                                )
                                .await;
                            }
                        }
                    }
                    return;
                }
                if method == "thread/tokenUsage/updated" {
                    let tid = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !tid.is_empty()
                        && let Some(token_usage) = params.get("tokenUsage")
                    {
                        let total = token_usage
                            .get("total")
                            .and_then(|v| {
                                crate::token_usage::parse_wire_token_usage(
                                    v,
                                    crate::launch::AcpBackendKind::Codex,
                                )
                            })
                            .unwrap_or_default();
                        let last = token_usage
                            .get("last")
                            .and_then(|v| {
                                crate::token_usage::parse_wire_token_usage(
                                    v,
                                    crate::launch::AcpBackendKind::Codex,
                                )
                            })
                            .unwrap_or_default();
                        if !total.is_empty() || !last.is_empty() {
                            let was_resumed = resumed_threads.lock().await.remove(tid);
                            let turn_delta = reader_state.record_thread_token_usage(
                                tid,
                                total,
                                last,
                                was_resumed,
                            );
                            let root_tid = root_thread_id.lock().await.clone();
                            let is_child = reader_state.known_child_threads.contains(tid)
                                || root_tid
                                    .as_deref()
                                    .is_some_and(|root| !root.is_empty() && root != tid);
                            if !is_child {
                                let window = token_usage
                                    .get("modelContextWindow")
                                    .and_then(Value::as_u64)
                                    .filter(|&w| w > 0);
                                let mut upd = json!({
                                    "sessionUpdate": "usage_update",
                                    "used": last.total_tokens(),
                                    "_meta": {
                                        "canban": {
                                            "turnUsage": crate::token_usage::encode_canonical_token_usage(&turn_delta),
                                        }
                                    }
                                });
                                if let Some(size) = window {
                                    upd["size"] = json!(size);
                                }
                                emit_reader_event(
                                    event_tx,
                                    active_turn,
                                    AcpEvent::SessionUpdate(AcpSessionUpdateParams {
                                        session_id: tid.to_owned(),
                                        update: upd,
                                        meta: None,
                                    }),
                                )
                                .await;
                            }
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
                    emit_reader_event(
                        event_tx,
                        active_turn,
                        AcpEvent::ProtocolError {
                            message,
                            raw_line: Some(line.to_owned()),
                        },
                    )
                    .await;
                    return;
                }
                let root_tid = root_thread_id.lock().await.clone();
                match translate_codex_notification(
                    method,
                    &params,
                    root_tid.as_deref(),
                    reader_state,
                ) {
                    NotificationOutcome::Updates(updates) => {
                        for update in updates {
                            emit_reader_event(
                                event_tx,
                                active_turn,
                                AcpEvent::SessionUpdate(update),
                            )
                            .await;
                        }
                    }
                    NotificationOutcome::Suppressed => {}
                    NotificationOutcome::Unhandled => {
                        // Best-effort non-blocking forward so unhandled notifications never stall `run_reader`.
                        let _ = event_tx.try_send(AcpEvent::Notification {
                            method: method.to_owned(),
                            params,
                        });
                    }
                }
            }
            // Response to an earlier client request.
            (None, Some(id)) => {
                let pending_req = {
                    let mut map = pending.lock().await;
                    map.remove(&id)
                };
                let Some(pending_req) = pending_req else {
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
                    let _ = pending_req.tx.send(Err(rpc_err));
                } else {
                    let result = obj.get("result").cloned().unwrap_or(Value::Null);
                    if let Some((expected_thread_id, expected_turn_id)) =
                        pending_req.steer_boundary_target
                    {
                        let matches_active_turn =
                            active_turn.lock().await.as_ref().is_some_and(|current| {
                                current.thread_id == expected_thread_id
                                    && current.turn_id.as_deref() == Some(expected_turn_id.as_str())
                            });
                        if matches_active_turn {
                            let _ = event_tx.send(AcpEvent::SteerBoundary).await;
                        }
                    }
                    let _ = pending_req.tx.send(Ok(result));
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
}

fn translate_codex_approval_request(
    method: &str,
    params: &Value,
    root_thread_id: Option<&str>,
    known_child_threads: &BTreeSet<String>,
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

    let raw_thread_id = params
        .get("threadId")
        .or_else(|| params.get("conversationId"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let is_child_thread = !raw_thread_id.is_empty()
        && (known_child_threads.contains(raw_thread_id)
            || root_thread_id.is_some_and(|root| !root.is_empty() && root != raw_thread_id));
    let session_id = if is_child_thread {
        root_thread_id.unwrap_or(raw_thread_id).to_owned()
    } else {
        raw_thread_id.to_owned()
    };
    let tool_call_id = params
        .get("itemId")
        .or_else(|| params.get("callId"))
        .and_then(Value::as_str)
        .unwrap_or("codex-approval")
        .to_owned();

    let mut tool_call = json!({
        "toolCallId": tool_call_id,
        "title": default_title,
        "kind": kind,
        "rawInput": params,
    });
    if is_child_thread {
        tool_call["agentThreadId"] = Value::String(raw_thread_id.to_owned());
    }

    Some(AcpPermissionRequestParams {
        session_id,
        tool_call,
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
    root_thread_id: Option<&str>,
    reader_state: &mut ReaderState,
) -> NotificationOutcome {
    let session_id = params
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let is_child_thread = !session_id.is_empty()
        && (reader_state.known_child_threads.contains(&session_id)
            || root_thread_id.is_some_and(|root| !root.is_empty() && root != session_id));

    let updates = match method {
        "item/agentMessage/delta" => {
            if is_child_thread {
                return NotificationOutcome::Suppressed;
            }
            let Some(delta) = params
                .get("delta")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return NotificationOutcome::Unhandled;
            };
            if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                reader_state.streamed_text_items.insert(item_id.to_owned());
            }
            vec![AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": delta },
                }),
                meta: None,
            }]
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if is_child_thread {
                return NotificationOutcome::Suppressed;
            }
            let Some(delta) = params
                .get("delta")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return NotificationOutcome::Unhandled;
            };
            vec![AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": delta },
                }),
                meta: None,
            }]
        }
        "item/started" => {
            let Some(item) = params.get("item") else {
                return NotificationOutcome::Unhandled;
            };
            let Some(item_type) = item.get("type").and_then(Value::as_str) else {
                return NotificationOutcome::Unhandled;
            };
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("codex-item");
            match item_type {
                "collabAgentToolCall" => translate_collab_agent_tool_call(
                    &session_id,
                    root_thread_id,
                    item,
                    item_id,
                    true,
                    reader_state,
                ),
                "subAgentActivity" => translate_subagent_activity(
                    &session_id,
                    root_thread_id,
                    item,
                    item_id,
                    true,
                    reader_state,
                )
                .into_iter()
                .collect(),
                "commandExecution" | "fileChange" | "mcpToolCall" => {
                    if is_child_thread {
                        return NotificationOutcome::Suppressed;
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
                        _ => unreachable!(),
                    };
                    vec![AcpSessionUpdateParams {
                        session_id,
                        update: json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": item_id,
                            "title": title,
                            "status": "running",
                            "rawInput": raw_input,
                        }),
                        meta: None,
                    }]
                }
                _ if is_child_thread => return NotificationOutcome::Suppressed,
                _ => Vec::new(),
            }
        }
        "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
            if is_child_thread {
                return NotificationOutcome::Suppressed;
            }
            let item_id = params
                .get("itemId")
                .and_then(Value::as_str)
                .unwrap_or("codex-item");
            let Some(delta) = params
                .get("delta")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return NotificationOutcome::Unhandled;
            };
            vec![AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": item_id,
                    "status": "running",
                    "rawOutput": delta,
                }),
                meta: None,
            }]
        }
        "item/completed" => {
            let Some(item) = params.get("item") else {
                return NotificationOutcome::Unhandled;
            };
            let Some(item_type) = item.get("type").and_then(Value::as_str) else {
                return NotificationOutcome::Unhandled;
            };
            let item_id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("codex-item");
            match item_type {
                "agentMessage" => {
                    if is_child_thread {
                        return NotificationOutcome::Suppressed;
                    }
                    if reader_state.streamed_text_items.contains(item_id) {
                        return NotificationOutcome::Suppressed;
                    }
                    let Some(text) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        return NotificationOutcome::Suppressed;
                    };
                    vec![AcpSessionUpdateParams {
                        session_id,
                        update: json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text },
                        }),
                        meta: None,
                    }]
                }
                "commandExecution" | "fileChange" | "mcpToolCall" => {
                    if is_child_thread {
                        return NotificationOutcome::Suppressed;
                    }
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
                    vec![AcpSessionUpdateParams {
                        session_id,
                        update: upd,
                        meta: None,
                    }]
                }
                "collabAgentToolCall" => translate_collab_agent_tool_call(
                    &session_id,
                    root_thread_id,
                    item,
                    item_id,
                    false,
                    reader_state,
                ),
                "subAgentActivity" => translate_subagent_activity(
                    &session_id,
                    root_thread_id,
                    item,
                    item_id,
                    false,
                    reader_state,
                )
                .into_iter()
                .collect(),
                _ if is_child_thread => return NotificationOutcome::Suppressed,
                _ => Vec::new(),
            }
        }
        "thread/started" => translate_codex_thread_started(params, root_thread_id, reader_state)
            .into_iter()
            .collect(),
        "thread/status/changed" => {
            if !is_child_thread || !reader_state.known_child_threads.contains(&session_id) {
                return NotificationOutcome::Unhandled;
            }
            let status_type = params
                .get("status")
                .and_then(|s| s.get("type").and_then(Value::as_str).or_else(|| s.as_str()))
                .unwrap_or("");
            let mapped = match status_type {
                "active" => "running",
                "idle" => "waiting",
                "systemError" => "failed",
                "notLoaded" => "stopped",
                _ => return NotificationOutcome::Unhandled,
            };
            vec![AcpSessionUpdateParams {
                session_id: root_thread_id.unwrap_or(&session_id).to_owned(),
                update: json!({
                    "sessionUpdate": "subagent_update",
                    "agentThreadId": session_id,
                    "subagentId": session_id,
                    "status": mapped,
                }),
                meta: None,
            }]
        }
        "thread/closed" => {
            if !is_child_thread || !reader_state.known_child_threads.contains(&session_id) {
                return NotificationOutcome::Unhandled;
            }
            vec![AcpSessionUpdateParams {
                session_id: root_thread_id.unwrap_or(&session_id).to_owned(),
                update: json!({
                    "sessionUpdate": "subagent_update",
                    "agentThreadId": session_id,
                    "subagentId": session_id,
                    "status": "cancelled",
                }),
                meta: None,
            }]
        }
        "turn/plan/updated" => {
            if is_child_thread {
                return NotificationOutcome::Suppressed;
            }
            let Some(plan) = params.get("plan").and_then(Value::as_array) else {
                return NotificationOutcome::Unhandled;
            };
            let entries: Vec<Value> = plan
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
            vec![AcpSessionUpdateParams {
                session_id,
                update: json!({
                    "sessionUpdate": "plan",
                    "entries": entries,
                }),
                meta: None,
            }]
        }
        _ if is_child_thread => return NotificationOutcome::Suppressed,
        _ => Vec::new(),
    };

    if updates.is_empty() {
        NotificationOutcome::Unhandled
    } else {
        NotificationOutcome::Updates(updates)
    }
}

fn non_empty_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        val.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
}

fn role_from_agent_path(path: &str) -> Option<&str> {
    path.rsplit('/')
        .map(str::trim)
        .find(|seg| !seg.is_empty() && *seg != "root")
}

#[derive(Default)]
struct ParsedThreadSpawn {
    parent_thread_id: Option<String>,
    depth: Option<u8>,
    agent_path: Option<String>,
    agent_role: Option<String>,
    agent_nickname: Option<String>,
}

fn parse_thread_spawn_source(val: &Value) -> ParsedThreadSpawn {
    let Some(spawn) = val
        .get("source")
        .and_then(|s| s.get("subAgent").or_else(|| s.get("sub_agent")))
        .and_then(|sa| sa.get("thread_spawn").or_else(|| sa.get("threadSpawn")))
    else {
        return ParsedThreadSpawn::default();
    };
    ParsedThreadSpawn {
        parent_thread_id: non_empty_str(spawn, &["parent_thread_id", "parentThreadId"])
            .map(str::to_owned),
        depth: spawn
            .get("depth")
            .and_then(Value::as_u64)
            .and_then(|d| u8::try_from(d).ok())
            .filter(|&d| d > 0),
        agent_path: non_empty_str(spawn, &["agent_path", "agentPath"]).map(str::to_owned),
        agent_role: non_empty_str(spawn, &["agent_role", "agentRole"]).map(str::to_owned),
        agent_nickname: non_empty_str(spawn, &["agent_nickname", "agentNickname"])
            .map(str::to_owned),
    }
}

fn normalize_codex_collab_agent_status(raw: &str) -> &'static str {
    match raw.trim() {
        "pendingInit" | "pending_init" => "pending_init",
        "running" | "inProgress" | "in_progress" | "started" => "running",
        "completed" | "done" | "succeeded" => "completed",
        "errored" | "failed" | "declined" | "error" | "notFound" | "not_found" => "failed",
        "interrupted" | "shutdown" | "cancelled" | "canceled" => "cancelled",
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

fn translate_codex_thread_started(
    params: &Value,
    root_thread_id: Option<&str>,
    reader_state: &mut ReaderState,
) -> Option<AcpSessionUpdateParams> {
    let thread = params.get("thread")?;
    let child_thread_id = non_empty_str(thread, &["id"])?.to_owned();
    let spawn = parse_thread_spawn_source(thread);
    let parent_thread_id = spawn.parent_thread_id.or_else(|| {
        non_empty_str(thread, &["parentThreadId", "parent_thread_id"]).map(str::to_owned)
    });

    // Only translate subagent threads (root threads have neither parentThreadId nor thread_spawn).
    let parent_id = parent_thread_id?;
    if parent_id == child_thread_id {
        return None;
    }

    reader_state.record_child_thread(child_thread_id.clone());

    let role = spawn
        .agent_role
        .or_else(|| non_empty_str(thread, &["agentRole", "agent_role", "role"]).map(str::to_owned))
        .or_else(|| {
            spawn
                .agent_path
                .as_deref()
                .and_then(role_from_agent_path)
                .map(str::to_owned)
        });
    let roster_name = spawn
        .agent_nickname
        .or_else(|| non_empty_str(thread, &["agentNickname", "agent_nickname"]).map(str::to_owned));
    let model = non_empty_str(thread, &["model"]).map(str::to_owned);
    let reasoning_effort =
        non_empty_str(thread, &["reasoningEffort", "reasoning_effort"]).map(str::to_owned);
    let status = match thread
        .get("status")
        .and_then(|s| s.get("type").and_then(Value::as_str).or_else(|| s.as_str()))
    {
        Some("active") => "running",
        Some("idle") => "waiting",
        Some("systemError") => "failed",
        Some("notLoaded") => "pending_init",
        _ => "pending_init",
    };

    let mut update = json!({
        "sessionUpdate": "subagent_update",
        "agentThreadId": child_thread_id,
        "subagentId": child_thread_id,
        "status": status,
    });
    // Only attach `parentThreadId` when spawned by another child subagent (depth >= 2).
    // Root-spawned children attach directly to the top-level session without creating a
    // provisional parent run for the root thread.
    let is_nested = root_thread_id.is_some_and(|root| !root.is_empty() && parent_id != root)
        || spawn.depth.is_some_and(|d| d > 1);
    if is_nested {
        update["parentThreadId"] = Value::String(parent_id.clone());
    }
    if let Some(d) = spawn.depth {
        update["depth"] = json!(d);
    }
    if let Some(r) = role {
        update["role"] = Value::String(r);
    }
    if let Some(nick) = roster_name {
        update["rosterName"] = Value::String(nick);
    }
    if let Some(path) = spawn.agent_path {
        update["agentPath"] = Value::String(path);
    }
    if let Some(m) = model {
        update["model"] = Value::String(m);
    }
    if let Some(effort) = reasoning_effort {
        update["reasoningEffort"] = Value::String(effort);
    }

    Some(AcpSessionUpdateParams {
        session_id: root_thread_id.unwrap_or(&parent_id).to_owned(),
        update,
        meta: None,
    })
}

fn translate_collab_agent_tool_call(
    session_id: &str,
    root_thread_id: Option<&str>,
    item: &Value,
    item_id: &str,
    is_started: bool,
    reader_state: &mut ReaderState,
) -> Vec<AcpSessionUpdateParams> {
    let tool = non_empty_str(item, &["tool"]);
    let item_status = non_empty_str(item, &["status"]);
    let sender_thread_id = non_empty_str(item, &["senderThreadId", "sender_thread_id"]);
    let spawn = parse_thread_spawn_source(item);

    let prompt = non_empty_str(item, &["prompt", "task", "description"]).map(str::to_owned);
    let model = non_empty_str(item, &["model"]).map(str::to_owned);
    let reasoning_effort =
        non_empty_str(item, &["reasoningEffort", "reasoning_effort"]).map(str::to_owned);
    let role = spawn
        .agent_role
        .clone()
        .or_else(|| {
            non_empty_str(
                item,
                &["agentRole", "agent_role", "role", "agent", "agentType"],
            )
            .map(str::to_owned)
        })
        .or_else(|| {
            spawn
                .agent_path
                .as_deref()
                .and_then(role_from_agent_path)
                .map(str::to_owned)
        });
    let roster_name = spawn.agent_nickname.clone().or_else(|| {
        non_empty_str(item, &["agentNickname", "agent_nickname", "nickname"]).map(str::to_owned)
    });

    // Collect canonical target child thread IDs deterministically:
    // 1. `receiverThreadIds[]` in wire order
    // 2. Any additional keys present in `agentsStates` in sorted BTreeMap order
    let mut target_thread_ids: Vec<String> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(arr) = item.get("receiverThreadIds").and_then(Value::as_array) {
        for v in arr {
            if let Some(tid) = v.as_str().map(str::trim).filter(|s| !s.is_empty())
                && seen_ids.insert(tid.to_owned())
            {
                target_thread_ids.push(tid.to_owned());
            }
        }
    }
    let agents_states: BTreeMap<String, &Value> = item
        .get("agentsStates")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    let trimmed = k.trim();
                    (!trimmed.is_empty()).then(|| (trimmed.to_owned(), v))
                })
                .collect()
        })
        .unwrap_or_default();
    for tid in agents_states.keys() {
        if seen_ids.insert(tid.clone()) {
            target_thread_ids.push(tid.clone());
        }
    }

    if target_thread_ids.is_empty() {
        if tool == Some("listAgents") {
            return Vec::new();
        }
        if let Some(explicit_tid) = non_empty_str(
            item,
            &[
                "agentThreadId",
                "agent_thread_id",
                "childSessionId",
                "child_session_id",
                "subagentId",
                "subagent_id",
            ],
        ) {
            target_thread_ids.push(explicit_tid.to_owned());
        } else if is_started {
            // `spawnAgent` `item/started` may arrive before `receiverThreadIds` is assigned.
            // Stash metadata keyed by `item_id` so `item/completed` merges it into the single
            // canonical child-thread `AgentRun` instead of creating a duplicate keyed by `item_id`.
            reader_state.insert_pending_spawn(
                item_id.to_owned(),
                PendingSpawnMeta {
                    prompt,
                    model,
                    reasoning_effort,
                    role,
                    roster_name,
                    agent_path: spawn.agent_path,
                    parent_thread_id: spawn
                        .parent_thread_id
                        .or_else(|| sender_thread_id.map(str::to_owned)),
                    depth: spawn.depth,
                },
            );
            return Vec::new();
        } else if item_status == Some("failed") {
            reader_state.pending_spawns.remove(item_id);
            target_thread_ids.push(item_id.to_owned());
        } else {
            reader_state.pending_spawns.remove(item_id);
            return Vec::new();
        }
    }

    let stashed = if is_started {
        reader_state.pending_spawns.get(item_id).cloned()
    } else {
        reader_state.pending_spawns.remove(item_id)
    };

    let effective_prompt = prompt.or_else(|| stashed.as_ref().and_then(|s| s.prompt.clone()));
    let effective_model = model.or_else(|| stashed.as_ref().and_then(|s| s.model.clone()));
    let effective_effort =
        reasoning_effort.or_else(|| stashed.as_ref().and_then(|s| s.reasoning_effort.clone()));
    let effective_role = role.or_else(|| stashed.as_ref().and_then(|s| s.role.clone()));
    let effective_roster_name =
        roster_name.or_else(|| stashed.as_ref().and_then(|s| s.roster_name.clone()));
    let effective_agent_path = spawn
        .agent_path
        .or_else(|| stashed.as_ref().and_then(|s| s.agent_path.clone()));
    let effective_parent = spawn
        .parent_thread_id
        .or_else(|| sender_thread_id.map(str::to_owned))
        .or_else(|| stashed.as_ref().and_then(|s| s.parent_thread_id.clone()));
    let effective_depth = spawn
        .depth
        .or_else(|| stashed.as_ref().and_then(|s| s.depth));

    let explicit_task = non_empty_str(item, &["task"]).map(str::to_owned);
    let explicit_activity =
        non_empty_str(item, &["latestActivity", "latest_activity", "activity"]).map(str::to_owned);
    let explicit_summary = item
        .get("summary")
        .or_else(|| item.get("result"))
        .or_else(|| item.get("output"))
        .and_then(extract_codex_text_field);
    let explicit_error = item.get("error").and_then(extract_codex_text_field);

    let root_ref = root_thread_id
        .filter(|s| !s.is_empty())
        .unwrap_or(session_id);
    let mut updates = Vec::with_capacity(target_thread_ids.len());

    for tid in target_thread_ids {
        reader_state.record_child_thread(tid.clone());
        let state_obj = agents_states.get(&tid).copied();
        let agent_state_status = state_obj.and_then(|s| non_empty_str(s, &["status"]));
        let agent_state_message = state_obj.and_then(|s| non_empty_str(s, &["message"]));

        let status = if let Some(raw_agent_status) = agent_state_status {
            normalize_codex_collab_agent_status(raw_agent_status)
        } else {
            match (tool, item_status, is_started) {
                (_, Some("failed"), _) => "failed",
                (Some("spawnAgent"), _, true) => "pending_init",
                (Some("spawnAgent"), _, false) => "running",
                (
                    Some("sendInput") | Some("sendMessage") | Some("followupTask")
                    | Some("resumeAgent"),
                    _,
                    _,
                ) => "running",
                (Some("wait"), _, _) => "running",
                (Some("interruptAgent") | Some("closeAgent"), _, true) => "running",
                (Some("interruptAgent") | Some("closeAgent"), _, false) => "cancelled",
                (_, Some(st), _) => normalize_codex_collab_agent_status(st),
                (_, None, true) => "running",
                (_, None, false) => "completed",
            }
        };

        let task = if let Some(ref t) = explicit_task {
            Some(t.clone())
        } else if tool == Some("spawnAgent") || tool.is_none() {
            effective_prompt.clone()
        } else {
            None
        };

        let latest_activity = if matches!(agent_state_status, Some("running" | "pendingInit")) {
            agent_state_message
                .map(str::to_owned)
                .or_else(|| explicit_activity.clone())
        } else if matches!(tool, Some("sendInput" | "sendMessage" | "followupTask")) {
            effective_prompt
                .clone()
                .or_else(|| explicit_activity.clone())
        } else {
            explicit_activity.clone()
        };

        let summary = if agent_state_status == Some("completed") {
            agent_state_message
                .map(str::to_owned)
                .or_else(|| explicit_summary.clone())
        } else {
            explicit_summary.clone()
        };

        let error = if matches!(agent_state_status, Some("errored" | "notFound")) {
            agent_state_message
                .map(str::to_owned)
                .or_else(|| explicit_error.clone())
        } else {
            explicit_error.clone()
        };

        let mut update = json!({
            "sessionUpdate": "subagent_update",
            "agentThreadId": tid,
            "subagentId": tid,
            "status": status,
        });
        if let Some(t) = tool {
            update["collabTool"] = Value::String(t.to_owned());
        }
        if let Some(ref parent_id) = effective_parent
            && parent_id != &tid
            && parent_id != root_ref
        {
            update["parentThreadId"] = Value::String(parent_id.clone());
        }
        if let Some(d) = effective_depth {
            update["depth"] = json!(d);
        }
        if let Some(ref r) = effective_role {
            update["role"] = Value::String(r.clone());
        }
        if let Some(ref nick) = effective_roster_name {
            update["rosterName"] = Value::String(nick.clone());
        }
        if let Some(ref path) = effective_agent_path {
            update["agentPath"] = Value::String(path.clone());
        }
        if let Some(ref m) = effective_model {
            update["model"] = Value::String(m.clone());
        }
        if let Some(ref effort) = effective_effort {
            update["reasoningEffort"] = Value::String(effort.clone());
        }
        if let Some(t) = task {
            update["task"] = Value::String(t);
        }
        if let Some(act) = latest_activity {
            update["latestActivity"] = Value::String(act);
        }
        if let Some(sum) = summary {
            update["summary"] = Value::String(sum);
        }
        if let Some(err) = error {
            update["error"] = Value::String(err);
        }

        updates.push(AcpSessionUpdateParams {
            session_id: root_ref.to_owned(),
            update,
            meta: None,
        });
    }

    updates
}

fn translate_subagent_activity(
    session_id: &str,
    root_thread_id: Option<&str>,
    item: &Value,
    item_id: &str,
    is_started: bool,
    reader_state: &mut ReaderState,
) -> Option<AcpSessionUpdateParams> {
    let agent_thread_id = non_empty_str(item, &["agentThreadId", "agent_thread_id"])?;
    reader_state.record_child_thread(agent_thread_id.to_owned());

    let kind = non_empty_str(item, &["kind"]).unwrap_or("interacted");
    let agent_path = non_empty_str(item, &["agentPath", "agent_path"]);
    let role = non_empty_str(item, &["agentRole", "agent_role", "role"])
        .or_else(|| agent_path.and_then(role_from_agent_path));
    let model = non_empty_str(item, &["model"]);
    let reasoning_effort = non_empty_str(item, &["reasoningEffort", "reasoning_effort"]);
    let detail = non_empty_str(item, &["detail", "message", "summary"]).or(agent_path);
    let phase = if is_started { "started" } else { "completed" };

    let mut update = json!({
        "sessionUpdate": "subagent_activity",
        "agentThreadId": agent_thread_id,
        "itemId": item_id,
        "kind": kind,
        "phase": phase,
        "rawItem": item,
    });
    if let Some(path) = agent_path {
        update["agentPath"] = Value::String(path.to_owned());
    }
    if let Some(r) = role {
        update["role"] = Value::String(r.to_owned());
    }
    if let Some(m) = model {
        update["model"] = Value::String(m.to_owned());
    }
    if let Some(effort) = reasoning_effort {
        update["reasoningEffort"] = Value::String(effort.to_owned());
    }
    if let Some(d) = detail {
        update["detail"] = Value::String(d.to_owned());
    }

    let root_ref = root_thread_id
        .filter(|s| !s.is_empty())
        .unwrap_or(session_id);
    Some(AcpSessionUpdateParams {
        session_id: if session_id.is_empty() {
            root_ref.to_owned()
        } else {
            session_id.to_owned()
        },
        update,
        meta: None,
    })
}

fn map_codex_thread_item_entry(
    entry: &Value,
    sequence: u64,
    fallback_created_at: u64,
) -> ChildTranscriptItem {
    let item = entry.get("item").unwrap_or(entry);
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("item");
    let provider_item_id = non_empty_str(item, &["id"]).map(str::to_owned);
    let created_at = entry
        .get("startedAtMs")
        .or_else(|| entry.get("completedAtMs"))
        .and_then(Value::as_u64)
        .unwrap_or(fallback_created_at);

    let (kind, role, name, status, text, detail) = match item_type {
        "userMessage" => {
            let joined = item
                .get("content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|s| !s.trim().is_empty())
                .or_else(|| non_empty_str(item, &["text"]).map(str::to_owned));
            (
                "user_message".to_owned(),
                Some("user".to_owned()),
                None,
                Some("completed".to_owned()),
                joined,
                None,
            )
        }
        "agentMessage" => (
            "agent_message".to_owned(),
            Some("assistant".to_owned()),
            None,
            Some("completed".to_owned()),
            non_empty_str(item, &["text"]).map(str::to_owned),
            None,
        ),
        "reasoning" => {
            let joined = item
                .get("summary")
                .or_else(|| item.get("content"))
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|s| !s.trim().is_empty())
                .or_else(|| non_empty_str(item, &["text"]).map(str::to_owned));
            (
                "reasoning".to_owned(),
                Some("assistant".to_owned()),
                None,
                Some("completed".to_owned()),
                joined,
                None,
            )
        }
        "commandExecution" => {
            let cmd = non_empty_str(item, &["command"]).map(str::to_owned);
            let out = non_empty_str(item, &["aggregatedOutput"]).map(str::to_owned);
            let st = non_empty_str(item, &["status"]).map(str::to_owned);
            (
                "command_execution".to_owned(),
                None,
                cmd.clone(),
                st,
                out,
                cmd,
            )
        }
        "fileChange" => {
            let st = non_empty_str(item, &["status"]).map(str::to_owned);
            let paths = item
                .get("changes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.get("path").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty());
            (
                "file_change".to_owned(),
                None,
                Some("fileChange".to_owned()),
                st,
                None,
                paths,
            )
        }
        "mcpToolCall" => {
            let tool_name = non_empty_str(item, &["tool", "server"]).map(str::to_owned);
            let st = non_empty_str(item, &["status"]).map(str::to_owned);
            let out = item
                .get("result")
                .or_else(|| item.get("error"))
                .and_then(extract_codex_text_field);
            ("mcp_tool_call".to_owned(), None, tool_name, st, out, None)
        }
        "collabAgentToolCall" => {
            let tool_name = non_empty_str(item, &["tool"]).map(str::to_owned);
            let st = non_empty_str(item, &["status"]).map(str::to_owned);
            let prompt = non_empty_str(item, &["prompt"]).map(str::to_owned);
            (
                "collab_agent_tool_call".to_owned(),
                None,
                tool_name,
                st,
                None,
                prompt,
            )
        }
        "subAgentActivity" => {
            let act_kind = non_empty_str(item, &["kind"]).map(str::to_owned);
            let path = non_empty_str(item, &["agentPath"]).map(str::to_owned);
            (
                "subagent_activity".to_owned(),
                None,
                act_kind,
                Some("completed".to_owned()),
                None,
                path,
            )
        }
        "plan" => (
            "plan".to_owned(),
            Some("assistant".to_owned()),
            None,
            Some("completed".to_owned()),
            non_empty_str(item, &["text"]).map(str::to_owned),
            None,
        ),
        other => (
            other.to_owned(),
            None,
            non_empty_str(item, &["name", "tool"]).map(str::to_owned),
            non_empty_str(item, &["status"]).map(str::to_owned),
            extract_codex_text_field(item),
            None,
        ),
    };

    ChildTranscriptItem {
        sequence,
        provider_item_id,
        kind,
        role,
        name,
        status,
        text,
        detail,
        payload: item.clone(),
        created_at,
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
    for pending_req in drained {
        let _ = pending_req.tx.send(Err(AcpJsonRpcError {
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

fn parse_codex_model_list(val: &Value) -> Option<Value> {
    let items = val
        .get("data")
        .or_else(|| val.get("models"))
        .and_then(Value::as_array)?;
    let mut available = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut current_model_id: Option<String> = None;
    let mut current_effort: Option<String> = None;
    for item in items {
        if item.get("hidden").and_then(Value::as_bool) == Some(true)
            || item.get("visibility").and_then(Value::as_str) == Some("hide")
        {
            continue;
        }
        let Some(model_id) = item
            .get("model")
            .or_else(|| item.get("id"))
            .or_else(|| item.get("slug"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen_ids.insert(model_id.to_owned()) {
            continue;
        }
        let name = item
            .get("displayName")
            .or_else(|| item.get("display_name"))
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(model_id);
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let supported_efforts = item
            .get("supportedReasoningEfforts")
            .or_else(|| item.get("supported_reasoning_levels"))
            .or_else(|| item.get("supported_efforts"))
            .cloned();
        let default_effort = item
            .get("defaultReasoningEffort")
            .or_else(|| item.get("default_reasoning_effort"))
            .or_else(|| item.get("default_reasoning_level"))
            .or_else(|| item.get("defaultReasoningLevel"))
            .or_else(|| item.get("defaultEffort"))
            .or_else(|| item.get("default_effort"))
            .and_then(Value::as_str)
            .and_then(normalize_reasoning_effort);
        if current_model_id.is_none()
            && item.get("isDefault").and_then(Value::as_bool) == Some(true)
        {
            current_model_id = Some(model_id.to_owned());
            if current_effort.is_none() {
                current_effort = default_effort.map(str::to_owned);
            }
        }
        let mut entry = json!({
            "modelId": model_id,
            "name": name,
        });
        if let Some(desc) = description {
            entry["description"] = Value::String(desc.to_owned());
        }
        if let Some(efforts) = supported_efforts {
            entry["supportedReasoningEfforts"] = efforts;
        }
        if let Some(def_eff) = default_effort {
            entry["defaultReasoningEffort"] = Value::String(def_eff.to_owned());
        }
        available.push(entry);
    }
    if available.is_empty() {
        return None;
    }
    if current_model_id.is_none() {
        current_model_id = available
            .first()
            .and_then(|v| v.get("modelId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if current_effort.is_none()
        && let Some(cur_id) = current_model_id.as_deref()
    {
        current_effort = available
            .iter()
            .find(|v| {
                v.get("modelId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(cur_id))
            })
            .and_then(|v| v.get("defaultReasoningEffort"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    let mut out = json!({
        "currentModelId": current_model_id,
        "availableModels": available,
    });
    if let Some(eff) = current_effort {
        out["currentReasoningEffort"] = Value::String(eff);
    }
    Some(out)
}
