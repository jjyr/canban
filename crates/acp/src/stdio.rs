use std::{
    collections::BTreeMap,
    future::Future,
    marker::PhantomData,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    task::Poll,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::{
    launch::AcpBackendKind,
    normalize::UnsupportedCapabilityError,
    protocol::{
        AcpEvent, AcpInitializeParams, AcpInitializeResult, AcpJsonRpcError, AcpJsonRpcId,
        AcpPermissionRequest, AcpPermissionRequestParams, AcpPermissionResponse,
        AcpSessionCancelParams, AcpSessionLoadParams, AcpSessionLoadResult, AcpSessionNewParams,
        AcpSessionNewResult, AcpSessionPromptParams, AcpSessionPromptResult,
        AcpSessionSetModeParams, AcpSessionSetModelParams, AcpSessionSteerParams,
        AcpSessionSteerResult, AcpSessionUpdateParams, PermissionResponder,
        encode_jsonrpc_error_response, encode_jsonrpc_notification, encode_jsonrpc_request,
        encode_jsonrpc_response,
    },
    transport::{BoxFuture, StructuredSession},
};

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const READ_CHUNK_SIZE: usize = 8192;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_STREAM_CLOSED: i64 = -32099;
const P1_FRAME_PREFIX_LEN: usize = 64;

type RpcResponse = std::result::Result<Value, AcpJsonRpcError>;
type PendingMap = BTreeMap<AcpJsonRpcId, oneshot::Sender<RpcResponse>>;
type BatonMessage = Option<(u64, oneshot::Receiver<RpcResponse>)>;

/// Active `session/prompt` baton-handoff coordination state for backends that support
/// non-interrupting concurrent `session/prompt` steering (`AcpBackendKind::Agy`).
struct ActivePromptSlot {
    turn_token: u64,
    session_id: String,
    /// Sequence number of the currently committed baton holder (`1` for P1, `2` for P2, ...).
    current_seq: u64,
    /// Sequence number of an in-flight candidate steer awaiting server acceptance, if any.
    pending_steer_seq: Option<u64>,
    /// JSON-RPC request ID of the in-flight candidate steer awaiting stdout boundary emission.
    /// Cleared atomically by `run_reader` when either `SteerBoundary` is emitted at wire
    /// acceptance or the steer candidate is rejected with a JSON-RPC error.
    pending_steer_id: Option<AcpJsonRpcId>,
    /// Maps in-flight `session/prompt` JSON-RPC request IDs to their baton sequence numbers
    /// so `run_reader` can emit `AcpEvent::SteerBoundary` strictly in stdout FIFO order.
    prompt_ids: BTreeMap<AcpJsonRpcId, u64>,
    /// Highest prompt `seq` whose terminal JSON-RPC response was already read by `run_reader`.
    reader_retired_seq: u64,
    /// Highest prompt `seq` retired while superseded or awaiting baton handoff.
    retired_seq: u64,
    /// True once P1 was queued to `outbound_tx` so fast `duplex` updates count as P1 activity.
    p1_sent: bool,
    /// Signature `(total_len, prefix_bytes)` of P1's serialized JSON-RPC frame, cleared once flushed.
    p1_frame_sig: Option<(usize, Vec<u8>)>,
    /// True once `run_writer` has written and flushed P1's frame to the underlying pipe.
    p1_flushed: bool,
    /// True once `run_reader` observes a turn-level `session/update` for `session_id` after P1 send.
    p1_activity: bool,
    /// True once `session_cancel` has been invoked for this session.
    cancelled: bool,
    /// True once `session_prompt` has completed or been dropped.
    closed: bool,
    baton_tx: mpsc::UnboundedSender<BatonMessage>,
    state_tx: watch::Sender<u64>,
}

fn bump_state(tx: &watch::Sender<u64>) {
    let next = tx.borrow().wrapping_add(1);
    let _ = tx.send(next);
}

fn is_turn_activity_session_update(update: &Value) -> bool {
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    !matches!(
        kind,
        "available_commands_update" | "session_loaded" | "user_message_chunk"
    )
}

fn merge_prompt_usage(acc: Option<Value>, next: Option<Value>) -> Option<Value> {
    match (acc, next) {
        (Some(Value::Object(mut a)), Some(Value::Object(b))) => {
            for (k, v) in b {
                if crate::token_usage::is_additive_usage_key(&k) {
                    match (a.get(&k), &v) {
                        (Some(Value::Number(an)), Value::Number(bn)) => {
                            if let (Some(au), Some(bu)) = (an.as_u64(), bn.as_u64()) {
                                a.insert(k, json!(au.saturating_add(bu)));
                            } else if let (Some(ai), Some(bi)) = (an.as_i64(), bn.as_i64()) {
                                a.insert(k, json!(ai.saturating_add(bi)));
                            } else if let (Some(af), Some(bf)) = (an.as_f64(), bn.as_f64()) {
                                a.insert(k, json!(af + bf));
                            } else {
                                a.insert(k, v);
                            }
                        }
                        _ => {
                            a.insert(k, v);
                        }
                    }
                } else {
                    // Non-additive fields (e.g. context window size, latest occupancy) replace.
                    a.insert(k, v);
                }
            }
            Some(Value::Object(a))
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (Some(_), Some(b)) => Some(b),
        (None, None) => None,
    }
}

async fn next_in_flight(
    in_flight: &mut Vec<(u64, oneshot::Receiver<RpcResponse>)>,
) -> (
    u64,
    std::result::Result<RpcResponse, oneshot::error::RecvError>,
) {
    std::future::poll_fn(|cx| {
        for idx in 0..in_flight.len() {
            if let Poll::Ready(res) = Pin::new(&mut in_flight[idx].1).poll(cx) {
                let (seq, _) = in_flight.remove(idx);
                return Poll::Ready((seq, res));
            }
        }
        Poll::Pending
    })
    .await
}

struct ActivePromptSlotGuard {
    active_prompt: Arc<StdMutex<Option<ActivePromptSlot>>>,
    turn_token: u64,
}

impl Drop for ActivePromptSlotGuard {
    fn drop(&mut self) {
        let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.as_mut()
            && slot.turn_token == self.turn_token
        {
            slot.closed = true;
            bump_state(&slot.state_tx);
            *guard = None;
        }
    }
}

struct PendingSteerGuard {
    active_prompt: Arc<StdMutex<Option<ActivePromptSlot>>>,
    turn_token: u64,
    steer_seq: u64,
    steer_id: AcpJsonRpcId,
    armed: bool,
}

impl PendingSteerGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingSteerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.as_mut()
            && slot.turn_token == self.turn_token
        {
            slot.prompt_ids.remove(&self.steer_id);
            if slot.pending_steer_seq == Some(self.steer_seq) {
                slot.pending_steer_seq = None;
                slot.pending_steer_id = None;
                let _ = slot.baton_tx.send(None);
                bump_state(&slot.state_tx);
            }
        }
    }
}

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
    next_turn_token: AtomicU64,
    supports_prompt_steer: bool,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    active_prompt: Arc<StdMutex<Option<ActivePromptSlot>>>,
    stream_closed: Arc<AtomicBool>,
    steer_mutex: Mutex<()>,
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
            .field("supports_prompt_steer", &self.supports_prompt_steer)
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
    /// Starts background reader and writer tasks over `(reader, writer)` with native
    /// concurrent `session/prompt` steering disabled (`false`).
    pub fn new(reader: R, writer: W) -> Self {
        Self::new_with_prompt_steer(reader, writer, false)
    }

    /// Starts background reader and writer tasks configured for `backend`.
    ///
    /// Native concurrent `session/prompt` baton-handoff steering is enabled strictly for
    /// [`AcpBackendKind::Agy`] without sniffing `initialize.agentInfo.name`.
    pub fn new_for_backend(reader: R, writer: W, backend: AcpBackendKind) -> Self {
        Self::new_with_prompt_steer(reader, writer, backend == AcpBackendKind::Agy)
    }

    fn new_with_prompt_steer(reader: R, writer: W, supports_prompt_steer: bool) -> Self {
        let (outbound_tx, outbound_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel::<AcpEvent>(EVENT_CHANNEL_CAPACITY);
        let pending = Arc::new(Mutex::new(PendingMap::new()));
        let active_prompt = Arc::new(StdMutex::new(None));
        let stream_closed = Arc::new(AtomicBool::new(false));

        let writer_pending = Arc::clone(&pending);
        let writer_active_prompt = Arc::clone(&active_prompt);
        let writer_stream_closed = Arc::clone(&stream_closed);
        let writer_task = tokio::spawn(run_writer(
            writer,
            outbound_rx,
            writer_pending,
            writer_active_prompt,
            writer_stream_closed,
        ));

        let reader_pending = Arc::clone(&pending);
        let reader_outbound = outbound_tx.clone();
        let reader_active_prompt = Arc::clone(&active_prompt);
        let reader_stream_closed = Arc::clone(&stream_closed);
        let reader_task = tokio::spawn(run_reader(
            reader,
            reader_pending,
            reader_outbound,
            event_tx,
            reader_active_prompt,
            reader_stream_closed,
        ));

        Self {
            next_id: AtomicI64::new(1),
            next_turn_token: AtomicU64::new(1),
            supports_prompt_steer,
            outbound_tx,
            pending,
            active_prompt,
            stream_closed,
            steer_mutex: Mutex::new(()),
            event_rx: Mutex::new(event_rx),
            reader_task,
            writer_task,
            _io: PhantomData,
        }
    }

    /// Whether this ACP client supports native non-interrupting prompt steering.
    pub fn supports_native_steer(&self) -> bool {
        self.supports_prompt_steer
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

    /// Starts a `session/prompt` turn. When `supports_prompt_steer` is enabled (`Agy`),
    /// synchronously registers the [`ActivePromptSlot`] before returning the future so any
    /// immediate [`Self::session_steer`] call after `PromptStarted` sees the active slot with
    /// zero pre-registration race window.
    pub fn start_session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> BoxFuture<'_, Result<AcpSessionPromptResult>> {
        if !self.supports_prompt_steer {
            return Box::pin(async move {
                let value = self
                    .request("session/prompt", serde_json::to_value(params)?)
                    .await?;
                serde_json::from_value(value).context("failed to decode ACP session/prompt result")
            });
        }

        let turn_token = self.next_turn_token.fetch_add(1, Ordering::Relaxed);
        let (baton_tx, mut baton_rx) = mpsc::unbounded_channel::<BatonMessage>();
        let (state_tx, _state_rx) = watch::channel(0u64);
        {
            let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard.as_mut() {
                prev.closed = true;
                bump_state(&prev.state_tx);
            }
            *guard = Some(ActivePromptSlot {
                turn_token,
                session_id: params.session_id.clone(),
                current_seq: 1,
                pending_steer_seq: None,
                pending_steer_id: None,
                prompt_ids: BTreeMap::new(),
                reader_retired_seq: 0,
                retired_seq: 0,
                p1_sent: false,
                p1_frame_sig: None,
                p1_flushed: false,
                p1_activity: false,
                cancelled: false,
                closed: false,
                baton_tx,
                state_tx,
            });
        }
        let slot_guard = ActivePromptSlotGuard {
            active_prompt: Arc::clone(&self.active_prompt),
            turn_token,
        };

        Box::pin(async move {
            let _slot_guard = slot_guard;
            let id1 = AcpJsonRpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
            let frame1 =
                encode_jsonrpc_request(&id1, "session/prompt", serde_json::to_value(params)?)?;
            let frame1_sig = (
                frame1.len(),
                frame1[..frame1.len().min(P1_FRAME_PREFIX_LEN)].to_vec(),
            );
            let (tx1, rx1) = oneshot::channel();
            {
                let mut map = self.pending.lock().await;
                map.insert(id1.clone(), tx1);
            }
            {
                let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(slot) = guard.as_mut()
                    && slot.turn_token == turn_token
                {
                    slot.p1_sent = true;
                    slot.p1_frame_sig = Some(frame1_sig);
                    slot.prompt_ids.insert(id1.clone(), 1);
                }
            }
            if self.outbound_tx.send(frame1).await.is_err() {
                let mut map = self.pending.lock().await;
                map.remove(&id1);
                bail!("ACP outbound writer closed before sending 'session/prompt'");
            }

            let mut accumulated_usage: Option<Value> = None;
            let mut in_flight: Vec<(u64, oneshot::Receiver<RpcResponse>)> = vec![(1, rx1)];
            let mut last_retired_outcome: Option<Result<AcpSessionPromptResult>> = None;

            loop {
                while let Ok(msg) = baton_rx.try_recv() {
                    if let Some((seq, rx)) = msg {
                        in_flight.push((seq, rx));
                        last_retired_outcome = None;
                    }
                }
                // If `in_flight` is empty after draining `baton_rx` (e.g. a `None` abort/reject
                // notification arrived ahead of the loop iteration), check atomically whether no
                // pending steer remains and finish cleanly rather than hanging in `select!`.
                if in_flight.is_empty() {
                    let should_finish = {
                        let mut guard =
                            self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
                        let done = guard.as_ref().is_none_or(|s| {
                            s.turn_token != turn_token || s.pending_steer_seq.is_none()
                        });
                        if done
                            && let Some(slot) = guard.as_mut()
                            && slot.turn_token == turn_token
                        {
                            slot.closed = true;
                            bump_state(&slot.state_tx);
                            *guard = None;
                        }
                        done
                    };
                    if should_finish {
                        return last_retired_outcome.unwrap_or_else(|| {
                            Ok(AcpSessionPromptResult {
                                stop_reason: "end_turn".to_owned(),
                                usage: accumulated_usage,
                                meta: None,
                            })
                        });
                    }
                }

                tokio::select! {
                    biased;
                    maybe_baton = baton_rx.recv() => {
                        match maybe_baton {
                            Some(Some((seq, rx))) => {
                                in_flight.push((seq, rx));
                                last_retired_outcome = None;
                            }
                            Some(None) => {
                                // A pending steer was rejected or aborted. If the previous prompt
                                // already settled cleanly while awaiting the baton, finish now.
                                if in_flight.is_empty() {
                                    let should_finish = {
                                        let mut guard = self
                                            .active_prompt
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        let done = guard.as_ref().is_none_or(|s| {
                                            s.turn_token != turn_token
                                                || s.pending_steer_seq.is_none()
                                        });
                                        if done
                                            && let Some(slot) = guard.as_mut()
                                            && slot.turn_token == turn_token
                                        {
                                            slot.closed = true;
                                            bump_state(&slot.state_tx);
                                            *guard = None;
                                        }
                                        done
                                    };
                                    if should_finish {
                                        return last_retired_outcome.unwrap_or_else(|| {
                                            Ok(AcpSessionPromptResult {
                                                stop_reason: "end_turn".to_owned(),
                                                usage: accumulated_usage,
                                                meta: None,
                                            })
                                        });
                                    }
                                }
                            }
                            None => {
                                return last_retired_outcome.unwrap_or_else(|| {
                                    bail!("ACP prompt baton channel closed unexpectedly")
                                });
                            }
                        }
                    }
                    (seq, recv_res) = next_in_flight(&mut in_flight) => {
                        // Drain any baton handoffs that raced with `recv_res` before checking seq.
                        while let Ok(msg) = baton_rx.try_recv() {
                            if let Some((next_seq, next_rx)) = msg {
                                in_flight.push((next_seq, next_rx));
                                last_retired_outcome = None;
                            }
                        }

                        match recv_res {
                            Ok(Ok(value)) => {
                                let mut decoded: AcpSessionPromptResult =
                                    serde_json::from_value(value)
                                        .context("failed to decode ACP session/prompt result")?;
                                accumulated_usage =
                                    merge_prompt_usage(accumulated_usage.take(), decoded.usage.take());
                                decoded.usage = accumulated_usage.clone();

                                let mut guard = self
                                    .active_prompt
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                let Some(slot) =
                                    guard.as_mut().filter(|s| s.turn_token == turn_token)
                                else {
                                    return Ok(decoded);
                                };
                                if slot.pending_steer_seq.is_some() {
                                    slot.retired_seq = slot.retired_seq.max(seq);
                                    bump_state(&slot.state_tx);
                                    last_retired_outcome = Some(Ok(decoded));
                                    continue;
                                }
                                if seq < slot.current_seq {
                                    slot.retired_seq = slot.retired_seq.max(seq);
                                    bump_state(&slot.state_tx);
                                    continue;
                                }
                                slot.closed = true;
                                bump_state(&slot.state_tx);
                                *guard = None;
                                return Ok(decoded);
                            }
                            Ok(Err(rpc_err)) => {
                                if rpc_err.code == ERR_STREAM_CLOSED {
                                    let mut guard = self
                                        .active_prompt
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    if let Some(slot) = guard.as_mut()
                                        && slot.turn_token == turn_token
                                    {
                                        slot.closed = true;
                                        bump_state(&slot.state_tx);
                                        *guard = None;
                                    }
                                    return Err(rpc_err.into());
                                }
                                let mut guard = self
                                    .active_prompt
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                let Some(slot) =
                                    guard.as_mut().filter(|s| s.turn_token == turn_token)
                                else {
                                    return Err(rpc_err.into());
                                };
                                if slot.pending_steer_seq.is_some() {
                                    slot.retired_seq = slot.retired_seq.max(seq);
                                    bump_state(&slot.state_tx);
                                    last_retired_outcome = Some(Err(rpc_err.into()));
                                    continue;
                                }
                                if seq < slot.current_seq {
                                    slot.retired_seq = slot.retired_seq.max(seq);
                                    bump_state(&slot.state_tx);
                                    continue;
                                }
                                slot.closed = true;
                                bump_state(&slot.state_tx);
                                *guard = None;
                                return Err(rpc_err.into());
                            }
                            Err(_) => {
                                let mut guard = self
                                    .active_prompt
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(slot) = guard.as_mut()
                                    && slot.turn_token == turn_token
                                {
                                    slot.closed = true;
                                    bump_state(&slot.state_tx);
                                    *guard = None;
                                }
                                bail!(
                                    "ACP connection closed while awaiting response for 'session/prompt'"
                                );
                            }
                        }
                    }
                }
            }
        })
    }

    pub async fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> Result<AcpSessionPromptResult> {
        self.start_session_prompt(params).await
    }

    /// Injects a non-interrupting follow-up `session/prompt` baton handoff into an active
    /// `AcpBackendKind::Agy` turn without sending `session/cancel`.
    pub async fn session_steer(
        &self,
        params: AcpSessionSteerParams,
    ) -> Result<AcpSessionSteerResult> {
        if !self.supports_prompt_steer {
            return Err(UnsupportedCapabilityError::new("native session steer").into());
        }

        let _steer_lock = self.steer_mutex.lock().await;

        // Startup ordering barrier: wait until P1 is flushed on the wire AND has emitted
        // initial turn-level `session/update` activity (never deadlocking on silent completion,
        // explicit cancel, slot teardown, or stream close).
        let turn_token = loop {
            if self.stream_closed.load(Ordering::SeqCst) {
                bail!("ACP stream closed before native prompt steer");
            }
            let mut wait_rx = {
                let guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
                let Some(slot) = guard.as_ref() else {
                    bail!("no active ACP prompt slot for native prompt steer");
                };
                if slot.session_id != params.session_id {
                    bail!(
                        "active ACP prompt session '{}' does not match steer session '{}'",
                        slot.session_id,
                        params.session_id
                    );
                }
                if slot.closed || slot.reader_retired_seq >= slot.current_seq {
                    bail!("active ACP prompt already settled before native prompt steer");
                }
                if slot.cancelled {
                    bail!("active ACP prompt cancelled before native prompt steer");
                }
                if slot.p1_flushed && slot.p1_activity {
                    break slot.turn_token;
                }
                slot.state_tx.subscribe()
            };
            if wait_rx.changed().await.is_err() {
                bail!("active ACP prompt closed while awaiting startup ordering barrier");
            }
        };

        let prompt_params = AcpSessionPromptParams {
            session_id: params.session_id.clone(),
            prompt: params.prompt,
            meta: params.meta,
        };
        let id2 = AcpJsonRpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let frame2 =
            encode_jsonrpc_request(&id2, "session/prompt", serde_json::to_value(prompt_params)?)?;
        let (tx2, mut rx2) = oneshot::channel();

        // Reserve outbound capacity BEFORE taking `active_prompt` lock so sending `frame2`
        // cannot fail or block after `pending_steer_seq` is published. `AcpEvent::SteerBoundary`
        // is emitted strictly from `run_reader` at the stdout wire acceptance boundary.
        let permit = self.outbound_tx.reserve().await.map_err(|_| {
            anyhow::anyhow!("ACP outbound writer closed before sending steer prompt")
        })?;

        {
            let mut map = self.pending.lock().await;
            map.insert(id2.clone(), tx2);
        }

        let dispatched = {
            let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
            let valid = !self.stream_closed.load(Ordering::SeqCst)
                && guard.as_ref().is_some_and(|slot| {
                    slot.turn_token == turn_token
                        && slot.session_id == params.session_id
                        && !slot.closed
                        && !slot.cancelled
                        && slot.reader_retired_seq < slot.current_seq
                });
            if valid {
                let slot = guard.as_mut().expect("verified active prompt slot");
                let prev_seq = slot.current_seq;
                let new_seq = prev_seq + 1;
                slot.pending_steer_seq = Some(new_seq);
                slot.pending_steer_id = Some(id2.clone());
                slot.prompt_ids.insert(id2.clone(), new_seq);
                let state_rx = slot.state_tx.subscribe();
                permit.send(frame2);
                Some((prev_seq, new_seq, state_rx))
            } else {
                None
            }
        };
        let Some((prev_seq, new_seq, mut state_rx)) = dispatched else {
            let mut map = self.pending.lock().await;
            map.remove(&id2);
            bail!("active ACP prompt closed or cancelled before dispatching steer prompt");
        };

        let mut pending_guard = PendingSteerGuard {
            active_prompt: Arc::clone(&self.active_prompt),
            turn_token,
            steer_seq: new_seq,
            steer_id: id2.clone(),
            armed: true,
        };

        // Race steer acceptance (previous prompt retiring cleanly) against immediate rejection
        // (e.g. JSON-RPC `-32603` while P1 remains running), fast P2 completion, or cancel/EOF.
        loop {
            tokio::select! {
                biased;
                res = &mut rx2 => {
                    match res {
                        Ok(Ok(val)) => {
                            let (ready_tx, ready_rx) = oneshot::channel();
                            let _ = ready_tx.send(Ok(val));
                            let mut guard = self
                                .active_prompt
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if let Some(slot) = guard.as_mut()
                                && slot.turn_token == turn_token
                            {
                                slot.current_seq = new_seq;
                                slot.pending_steer_seq = None;
                                slot.pending_steer_id = None;
                                let _ = slot.baton_tx.send(Some((new_seq, ready_rx)));
                                bump_state(&slot.state_tx);
                            }
                            pending_guard.disarm();
                            return Ok(AcpSessionSteerResult { turn_id: None });
                        }
                        Ok(Err(rpc_err)) => {
                            let mut guard = self
                                .active_prompt
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if let Some(slot) = guard.as_mut()
                                && slot.turn_token == turn_token
                            {
                                if slot.cancelled {
                                    // Explicit cancel fired after P2 was sent on wire and P2
                                    // resolved with a JSON-RPC error (e.g. `-32800`): forward the
                                    // error to `session_prompt` so it settles as cancelled rather
                                    // than returning a stale retired `Ok(end_turn)`.
                                    let (ready_tx, ready_rx) = oneshot::channel();
                                    let _ = ready_tx.send(Err(rpc_err.clone()));
                                    slot.current_seq = new_seq;
                                    slot.pending_steer_seq = None;
                                    slot.pending_steer_id = None;
                                    let _ = slot.baton_tx.send(Some((new_seq, ready_rx)));
                                } else {
                                    if slot.pending_steer_seq == Some(new_seq) {
                                        slot.pending_steer_seq = None;
                                        slot.pending_steer_id = None;
                                    }
                                    let _ = slot.baton_tx.send(None);
                                }
                                bump_state(&slot.state_tx);
                            }
                            pending_guard.disarm();
                            return Err(rpc_err.into());
                        }
                        Err(_) => {
                            let mut guard = self
                                .active_prompt
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if let Some(slot) = guard.as_mut()
                                && slot.turn_token == turn_token
                            {
                                slot.prompt_ids.remove(&id2);
                                if slot.pending_steer_seq == Some(new_seq) {
                                    slot.pending_steer_seq = None;
                                    slot.pending_steer_id = None;
                                }
                                let _ = slot.baton_tx.send(None);
                                bump_state(&slot.state_tx);
                            }
                            pending_guard.disarm();
                            bail!("ACP connection closed while awaiting steer prompt acceptance");
                        }
                    }
                }
                changed = state_rx.changed() => {
                    let mut guard = self
                        .active_prompt
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let stream_dead = self.stream_closed.load(Ordering::SeqCst);
                    let Some(slot) = guard.as_mut().filter(|s| s.turn_token == turn_token) else {
                        pending_guard.disarm();
                        bail!("active ACP prompt closed during native prompt steer");
                    };
                    if slot.cancelled {
                        // P2 is already on the wire and `session/cancel` was sent after it:
                        // hand P2 to `session_prompt` so it awaits cancel settlement cleanly,
                        // and return Err so native steer is not reported as succeeded.
                        slot.current_seq = new_seq;
                        slot.pending_steer_seq = None;
                        slot.pending_steer_id = None;
                        let _ = slot.baton_tx.send(Some((new_seq, rx2)));
                        bump_state(&slot.state_tx);
                        pending_guard.disarm();
                        bail!("ACP prompt cancelled during native prompt steer");
                    }
                    if slot.retired_seq >= prev_seq {
                        slot.current_seq = new_seq;
                        slot.pending_steer_seq = None;
                        slot.pending_steer_id = None;
                        let _ = slot.baton_tx.send(Some((new_seq, rx2)));
                        bump_state(&slot.state_tx);
                        pending_guard.disarm();
                        return Ok(AcpSessionSteerResult { turn_id: None });
                    }
                    if slot.closed || stream_dead || changed.is_err() {
                        slot.prompt_ids.remove(&id2);
                        if slot.pending_steer_seq == Some(new_seq) {
                            slot.pending_steer_seq = None;
                            slot.pending_steer_id = None;
                        }
                        let _ = slot.baton_tx.send(None);
                        pending_guard.disarm();
                        bail!("ACP prompt stream closed before native prompt steer acceptance");
                    }
                }
            }
        }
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
        {
            let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = guard.as_mut()
                && slot.session_id == params.session_id
            {
                slot.cancelled = true;
                bump_state(&slot.state_tx);
            }
        }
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
        AcpStdioClient::start_session_prompt(self, params)
    }

    fn session_cancel(&self, params: AcpSessionCancelParams) -> BoxFuture<'_, Result<()>> {
        Box::pin(AcpStdioClient::session_cancel(self, params))
    }

    fn supports_native_steer(&self) -> bool {
        AcpStdioClient::supports_native_steer(self)
    }

    fn session_steer(
        &self,
        params: AcpSessionSteerParams,
    ) -> BoxFuture<'_, Result<AcpSessionSteerResult>> {
        Box::pin(AcpStdioClient::session_steer(self, params))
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

fn mark_stream_closed(
    stream_closed: &Arc<AtomicBool>,
    active_prompt: &Arc<StdMutex<Option<ActivePromptSlot>>>,
) {
    stream_closed.store(true, Ordering::SeqCst);
    let mut guard = active_prompt.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = guard.as_mut() {
        slot.closed = true;
        bump_state(&slot.state_tx);
    }
}

async fn run_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut writer: W,
    mut outbound_rx: mpsc::Receiver<Vec<u8>>,
    pending: Arc<Mutex<PendingMap>>,
    active_prompt: Arc<StdMutex<Option<ActivePromptSlot>>>,
    stream_closed: Arc<AtomicBool>,
) {
    while let Some(frame) = outbound_rx.recv().await {
        if let Err(err) = writer.write_all(&frame).await {
            mark_stream_closed(&stream_closed, &active_prompt);
            fail_all_pending(&pending, format!("ACP write failed: {err}")).await;
            return;
        }
        if let Err(err) = writer.flush().await {
            mark_stream_closed(&stream_closed, &active_prompt);
            fail_all_pending(&pending, format!("ACP flush failed: {err}")).await;
            return;
        }
        let mut guard = active_prompt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.as_mut()
            && !slot.p1_flushed
            && let Some((expected_len, ref prefix)) = slot.p1_frame_sig
            && frame.len() == expected_len
            && frame.starts_with(prefix)
        {
            slot.p1_frame_sig = None;
            slot.p1_flushed = true;
            bump_state(&slot.state_tx);
        }
    }
    mark_stream_closed(&stream_closed, &active_prompt);
}

async fn run_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    pending: Arc<Mutex<PendingMap>>,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<AcpEvent>,
    active_prompt: Arc<StdMutex<Option<ActivePromptSlot>>>,
    stream_closed: Arc<AtomicBool>,
) {
    let mut line_buf: Vec<u8> = Vec::with_capacity(READ_CHUNK_SIZE);
    let mut chunk = [0u8; READ_CHUNK_SIZE];

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                // Handle any trailing unterminated bytes before closing.
                if !line_buf.is_empty() {
                    let trailing = std::mem::take(&mut line_buf);
                    handle_raw_line(&trailing, &pending, &outbound_tx, &event_tx, &active_prompt)
                        .await;
                }
                mark_stream_closed(&stream_closed, &active_prompt);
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
                    handle_raw_line(&raw_line, &pending, &outbound_tx, &event_tx, &active_prompt)
                        .await;
                }
            }
            Err(err) => {
                let reason = format!("ACP stdio read error: {err}");
                mark_stream_closed(&stream_closed, &active_prompt);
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
    active_prompt: &Arc<StdMutex<Option<ActivePromptSlot>>>,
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
                        let is_activity = is_turn_activity_session_update(&update.update);
                        let upd_session_id = update.session_id.clone();
                        // Push the pre-steer activity frame onto `event_tx` BEFORE waking any
                        // `session_steer` awaiting the startup ordering barrier so `SteerBoundary`
                        // is strictly ordered AFTER P1's initial activity frame.
                        let _ = event_tx.send(AcpEvent::SessionUpdate(update)).await;
                        if is_activity {
                            let mut guard = active_prompt.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(slot) = guard.as_mut()
                                && slot.session_id == upd_session_id
                                && slot.p1_sent
                                && !slot.p1_activity
                            {
                                slot.p1_activity = true;
                                bump_state(&slot.state_tx);
                            }
                        }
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
            let err_val = obj.get("error").filter(|v| !v.is_null());
            let is_err = err_val.is_some();
            // Emit `AcpEvent::SteerBoundary` strictly from `run_reader` in stdout FIFO order
            // when an in-flight steer candidate is accepted (either the retired pre-steer prompt
            // settles ahead of P2's updates, or P2 itself completes `Ok` first). Never emit on
            // candidate steer rejection (e.g. `-32603`), and drop `active_prompt` lock before
            // awaiting `event_tx.send(...)`.
            let should_emit_boundary = {
                let mut guard = active_prompt.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(slot) = guard.as_mut()
                    && let Some(resp_seq) = slot.prompt_ids.remove(&id)
                {
                    let matches_pending_steer_id = slot.pending_steer_id.as_ref() == Some(&id);
                    if matches_pending_steer_id && is_err {
                        slot.pending_steer_id = None;
                        false
                    } else {
                        if resp_seq <= slot.current_seq || !is_err {
                            slot.reader_retired_seq = slot.reader_retired_seq.max(resp_seq);
                        }
                        if let Some(steer_seq) = slot.pending_steer_seq
                            && slot.pending_steer_id.is_some()
                            && !slot.cancelled
                            && !slot.closed
                            && (resp_seq < steer_seq || (!is_err && matches_pending_steer_id))
                        {
                            slot.pending_steer_id = None;
                            true
                        } else {
                            false
                        }
                    }
                } else {
                    false
                }
            };
            if should_emit_boundary {
                let _ = event_tx.send(AcpEvent::SteerBoundary).await;
            }
            if let Some(err_val) = err_val {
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
