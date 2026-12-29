use std::{
    collections::BTreeMap,
    future::Future,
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
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, mpsc, oneshot, watch},
};

use crate::{
    jsonl_transport::{
        JsonlReaderHandler, JsonlStdioTransport, JsonlWriterHandler, ReadClose, WriteOp,
    },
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

const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_STREAM_CLOSED: i64 = -32099;
const P1_FRAME_PREFIX_LEN: usize = 64;

type RpcResponse = std::result::Result<Value, AcpJsonRpcError>;
type PendingMap = BTreeMap<AcpJsonRpcId, oneshot::Sender<RpcResponse>>;
type BatonMessage = Option<(u64, oneshot::Receiver<RpcResponse>)>;

/// Startup ordering barrier state for the initial `session/prompt` (P1).
///
/// Tracks P1's wire flush and initial turn-level `session/update` activity (which may arrive
/// in either order on fast `tokio::io::duplex` streams) while scoping `frame_sig` strictly to
/// the pre-flush states.
enum P1Startup {
    /// Slot registered before P1's frame is queued to `outbound_tx`.
    Registered,
    /// P1 queued; awaiting both wire flush and initial turn activity.
    Sent { frame_sig: (usize, Vec<u8>) },
    /// P1 queued and initial turn activity observed; awaiting wire flush.
    SentWithActivity { frame_sig: (usize, Vec<u8>) },
    /// P1 flushed on wire; awaiting initial turn activity.
    Flushed,
    /// Both P1 wire flush and initial turn activity observed; startup barrier satisfied.
    Ready,
}

impl P1Startup {
    fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Wire-level acceptance boundary tracking for an in-flight steer candidate.
enum SteerBoundaryState {
    /// `AcpEvent::SteerBoundary` has not been emitted yet; `AcpJsonRpcId` is the steer request ID.
    AwaitingWireAcceptance(AcpJsonRpcId),
    /// Boundary already emitted at stdout wire acceptance (or suppressed on steer rejection).
    Settled,
}

/// Teardown context preserved when [`BatonPhase::Closed`] is entered (e.g. on stream EOF)
/// while a `session/cancel` or in-flight steer handoff is still unwinding between tasks.
#[derive(Clone, Copy)]
enum CloseDisposition {
    /// Closed normally without cancellation or an in-flight steer handoff.
    Idle,
    /// Closed after `session/cancel`, with no in-flight steer handoff.
    Cancelled,
    /// Closed while steer `steer_seq` was in flight (un-cancelled); cleared once
    /// `session_steer` aborts or commits.
    SteerInFlight { steer_seq: u64 },
    /// Closed after `session/cancel` while steer `steer_seq` was in flight; cleared once
    /// `session_steer` hands P2's settlement to `session_prompt` or aborts.
    CancelledSteerInFlight { steer_seq: u64 },
}

/// Turn-level baton-handoff lifecycle phase.
///
/// Makes illegal flag combinations (such as a wire `SteerBoundary` firing after cancellation
/// or close, or a stray `pending_steer_id` without a pending steer) unrepresentable at compile
/// time, while preserving cancel/steer unwinding state across stream EOF.
enum BatonPhase {
    /// Active prompt `current_seq`, no steer in flight.
    Active,
    /// Active prompt `current_seq`, with steer candidate `steer_seq` in flight.
    SteerPending {
        steer_seq: u64,
        boundary: SteerBoundaryState,
    },
    /// `session/cancel` fired while steer `steer_seq` was already on the wire; `session_steer`
    /// will hand `rx2` off to `session_prompt` and transition to [`Self::Cancelled`].
    /// Carries no boundary ID so `SteerBoundary` emission is unrepresentable once cancelled.
    SteerCancelling { steer_seq: u64 },
    /// Turn cancelled via `session/cancel`; no steer can be started or accepted.
    Cancelled,
    /// Turn completed, dropped, or stream closed; carries no boundary ID so `SteerBoundary`
    /// cannot fire, and rejects new steers while preserving unwinding cancel/steer context.
    Closed(CloseDisposition),
}

enum SteerBarrierStatus {
    Ready(u64),
    Wait(watch::Receiver<u64>),
    SessionMismatch(String),
    Rejected(&'static str),
}

enum PromptSettlement {
    HoldForPendingSteer,
    Superseded,
    Final,
}

/// Active `session/prompt` baton-handoff state machine for backends that support
/// non-interrupting concurrent `session/prompt` steering (`AcpBackendKind::Agy`).
///
/// All state mutations go through transition methods that enforce legal phase transitions
/// and automatically notify `state_tx` watchers on state change.
struct PromptBatonMachine {
    turn_token: u64,
    session_id: String,
    /// Sequence number of the currently committed baton holder (`1` for P1, `2` for P2, ...).
    current_seq: u64,
    /// Maps in-flight `session/prompt` JSON-RPC request IDs to their baton sequence numbers
    /// so the reader can emit `AcpEvent::SteerBoundary` strictly in stdout FIFO order.
    prompt_ids: BTreeMap<AcpJsonRpcId, u64>,
    /// Highest prompt `seq` whose terminal JSON-RPC response was already read on stdout.
    reader_retired_seq: u64,
    /// Highest prompt `seq` retired while superseded or awaiting baton handoff.
    retired_seq: u64,
    startup: P1Startup,
    phase: BatonPhase,
    baton_tx: mpsc::UnboundedSender<BatonMessage>,
    state_tx: watch::Sender<u64>,
}

impl PromptBatonMachine {
    fn new(
        turn_token: u64,
        session_id: String,
        baton_tx: mpsc::UnboundedSender<BatonMessage>,
        state_tx: watch::Sender<u64>,
    ) -> Self {
        Self {
            turn_token,
            session_id,
            current_seq: 1,
            prompt_ids: BTreeMap::new(),
            reader_retired_seq: 0,
            retired_seq: 0,
            startup: P1Startup::Registered,
            phase: BatonPhase::Active,
            baton_tx,
            state_tx,
        }
    }

    fn notify_state_changed(&self) {
        let next = self.state_tx.borrow().wrapping_add(1);
        let _ = self.state_tx.send(next);
    }

    fn pending_steer_seq(&self) -> Option<u64> {
        match self.phase {
            BatonPhase::SteerPending { steer_seq, .. }
            | BatonPhase::SteerCancelling { steer_seq }
            | BatonPhase::Closed(
                CloseDisposition::SteerInFlight { steer_seq }
                | CloseDisposition::CancelledSteerInFlight { steer_seq },
            ) => Some(steer_seq),
            BatonPhase::Active
            | BatonPhase::Cancelled
            | BatonPhase::Closed(CloseDisposition::Idle | CloseDisposition::Cancelled) => None,
        }
    }

    fn has_pending_steer(&self) -> bool {
        self.pending_steer_seq().is_some()
    }

    fn is_cancelled(&self) -> bool {
        matches!(
            self.phase,
            BatonPhase::Cancelled
                | BatonPhase::SteerCancelling { .. }
                | BatonPhase::Closed(
                    CloseDisposition::Cancelled | CloseDisposition::CancelledSteerInFlight { .. }
                )
        )
    }

    fn is_closed(&self) -> bool {
        matches!(self.phase, BatonPhase::Closed(_))
    }

    fn record_p1_sent(&mut self, id: AcpJsonRpcId, frame_sig: (usize, Vec<u8>)) {
        if matches!(self.startup, P1Startup::Registered) {
            self.startup = P1Startup::Sent { frame_sig };
        }
        self.prompt_ids.insert(id, 1);
    }

    fn record_frame_flushed(&mut self, frame: &[u8]) {
        let next = match &self.startup {
            P1Startup::Sent { frame_sig }
                if frame.len() == frame_sig.0 && frame.starts_with(&frame_sig.1) =>
            {
                Some(P1Startup::Flushed)
            }
            P1Startup::SentWithActivity { frame_sig }
                if frame.len() == frame_sig.0 && frame.starts_with(&frame_sig.1) =>
            {
                Some(P1Startup::Ready)
            }
            _ => None,
        };
        if let Some(next_startup) = next {
            self.startup = next_startup;
            self.notify_state_changed();
        }
    }

    fn record_turn_activity(&mut self, session_id: &str) {
        if self.session_id != session_id {
            return;
        }
        let changed = match std::mem::replace(&mut self.startup, P1Startup::Registered) {
            P1Startup::Sent { frame_sig } => {
                self.startup = P1Startup::SentWithActivity { frame_sig };
                true
            }
            P1Startup::Flushed => {
                self.startup = P1Startup::Ready;
                true
            }
            other => {
                self.startup = other;
                false
            }
        };
        if changed {
            self.notify_state_changed();
        }
    }

    fn check_steer_barrier(&self, session_id: &str) -> SteerBarrierStatus {
        if self.session_id != session_id {
            return SteerBarrierStatus::SessionMismatch(self.session_id.clone());
        }
        if self.is_closed() || self.reader_retired_seq >= self.current_seq {
            return SteerBarrierStatus::Rejected(
                "active ACP prompt already settled before native prompt steer",
            );
        }
        if self.is_cancelled() {
            return SteerBarrierStatus::Rejected(
                "active ACP prompt cancelled before native prompt steer",
            );
        }
        if self.startup.is_ready() {
            SteerBarrierStatus::Ready(self.turn_token)
        } else {
            SteerBarrierStatus::Wait(self.state_tx.subscribe())
        }
    }

    fn begin_steer(
        &mut self,
        turn_token: u64,
        session_id: &str,
        steer_id: AcpJsonRpcId,
    ) -> Option<(u64, u64, watch::Receiver<u64>)> {
        if self.turn_token != turn_token
            || self.session_id != session_id
            || !matches!(self.phase, BatonPhase::Active)
            || self.reader_retired_seq >= self.current_seq
        {
            return None;
        }
        let prev_seq = self.current_seq;
        let new_seq = prev_seq + 1;
        self.phase = BatonPhase::SteerPending {
            steer_seq: new_seq,
            boundary: SteerBoundaryState::AwaitingWireAcceptance(steer_id.clone()),
        };
        self.prompt_ids.insert(steer_id, new_seq);
        Some((prev_seq, new_seq, self.state_tx.subscribe()))
    }

    /// Commits a steer handoff to `session_prompt` (used on fast P2 `Ok` completion or
    /// when `prev_seq` retires cleanly).
    fn commit_steer(&mut self, new_seq: u64, rx: oneshot::Receiver<RpcResponse>) {
        self.current_seq = new_seq;
        self.phase = match self.phase {
            BatonPhase::SteerCancelling { .. } | BatonPhase::Cancelled => BatonPhase::Cancelled,
            BatonPhase::Closed(
                CloseDisposition::Cancelled | CloseDisposition::CancelledSteerInFlight { .. },
            ) => BatonPhase::Closed(CloseDisposition::Cancelled),
            BatonPhase::Closed(CloseDisposition::Idle | CloseDisposition::SteerInFlight { .. }) => {
                BatonPhase::Closed(CloseDisposition::Idle)
            }
            BatonPhase::Active | BatonPhase::SteerPending { .. } => BatonPhase::Active,
        };
        let _ = self.baton_tx.send(Some((new_seq, rx)));
        self.notify_state_changed();
    }

    /// Hands an already-dispatched steer off to `session_prompt` after `session/cancel`
    /// fired so `session_prompt` settles as cancelled instead of returning stale P1 output.
    fn handoff_cancelled_steer(&mut self, new_seq: u64, rx: oneshot::Receiver<RpcResponse>) {
        self.current_seq = new_seq;
        self.phase = match self.phase {
            BatonPhase::Closed(_) => BatonPhase::Closed(CloseDisposition::Cancelled),
            _ => BatonPhase::Cancelled,
        };
        let _ = self.baton_tx.send(Some((new_seq, rx)));
        self.notify_state_changed();
    }

    /// Handles a JSON-RPC error response for an in-flight steer candidate.
    fn fail_steer_rpc(&mut self, new_seq: u64, rpc_err: AcpJsonRpcError) {
        if self.is_cancelled() {
            let (ready_tx, ready_rx) = oneshot::channel();
            let _ = ready_tx.send(Err(rpc_err));
            self.handoff_cancelled_steer(new_seq, ready_rx);
            return;
        }
        if self.pending_steer_seq() == Some(new_seq) {
            self.phase = match self.phase {
                BatonPhase::Closed(_) => BatonPhase::Closed(CloseDisposition::Idle),
                _ => BatonPhase::Active,
            };
        }
        let _ = self.baton_tx.send(None);
        self.notify_state_changed();
    }

    /// Aborts a pending steer on stream close, oneshot drop, or `PendingSteerGuard` drop.
    fn abort_steer(&mut self, steer_id: &AcpJsonRpcId, steer_seq: u64, notify_watch: bool) {
        self.prompt_ids.remove(steer_id);
        let was_matching = self.pending_steer_seq() == Some(steer_seq);
        if was_matching {
            self.phase = match self.phase {
                BatonPhase::SteerCancelling { .. } => BatonPhase::Cancelled,
                BatonPhase::SteerPending { .. } => BatonPhase::Active,
                BatonPhase::Closed(CloseDisposition::CancelledSteerInFlight { .. }) => {
                    BatonPhase::Closed(CloseDisposition::Cancelled)
                }
                BatonPhase::Closed(CloseDisposition::SteerInFlight { .. }) => {
                    BatonPhase::Closed(CloseDisposition::Idle)
                }
                BatonPhase::Active => BatonPhase::Active,
                BatonPhase::Cancelled => BatonPhase::Cancelled,
                BatonPhase::Closed(disposition) => BatonPhase::Closed(disposition),
            };
        }
        let _ = self.baton_tx.send(None);
        if notify_watch {
            self.notify_state_changed();
        }
    }

    /// Records a prompt response arriving in `session_prompt` and determines whether the
    /// turn should continue waiting or close and return.
    fn on_prompt_settled(&mut self, seq: u64) -> PromptSettlement {
        if self.has_pending_steer() {
            self.retired_seq = self.retired_seq.max(seq);
            self.notify_state_changed();
            return PromptSettlement::HoldForPendingSteer;
        }
        if seq < self.current_seq {
            self.retired_seq = self.retired_seq.max(seq);
            self.notify_state_changed();
            return PromptSettlement::Superseded;
        }
        self.close();
        PromptSettlement::Final
    }

    /// Updates stdout-ordered retirement tracking and returns `true` iff the reader should
    /// emit `AcpEvent::SteerBoundary` before forwarding the response.
    fn on_wire_response(&mut self, id: &AcpJsonRpcId, is_err: bool) -> bool {
        let Some(resp_seq) = self.prompt_ids.remove(id) else {
            return false;
        };
        let matches_pending_steer_id = matches!(
            &self.phase,
            BatonPhase::SteerPending {
                boundary: SteerBoundaryState::AwaitingWireAcceptance(steer_id),
                ..
            } if steer_id == id
        );
        if matches_pending_steer_id && is_err {
            if let BatonPhase::SteerPending { boundary, .. } = &mut self.phase {
                *boundary = SteerBoundaryState::Settled;
            }
            return false;
        }
        if resp_seq <= self.current_seq || !is_err {
            self.reader_retired_seq = self.reader_retired_seq.max(resp_seq);
        }
        if let BatonPhase::SteerPending {
            steer_seq,
            boundary,
        } = &mut self.phase
            && matches!(boundary, SteerBoundaryState::AwaitingWireAcceptance(_))
            && (resp_seq < *steer_seq || (!is_err && matches_pending_steer_id))
        {
            *boundary = SteerBoundaryState::Settled;
            true
        } else {
            false
        }
    }

    fn cancel(&mut self, session_id: &str) {
        if self.session_id != session_id {
            return;
        }
        let next = match self.phase {
            BatonPhase::Active => BatonPhase::Cancelled,
            BatonPhase::SteerPending { steer_seq, .. } => BatonPhase::SteerCancelling { steer_seq },
            BatonPhase::Closed(CloseDisposition::Idle) => {
                BatonPhase::Closed(CloseDisposition::Cancelled)
            }
            BatonPhase::Closed(CloseDisposition::SteerInFlight { steer_seq }) => {
                BatonPhase::Closed(CloseDisposition::CancelledSteerInFlight { steer_seq })
            }
            BatonPhase::SteerCancelling { .. }
            | BatonPhase::Cancelled
            | BatonPhase::Closed(
                CloseDisposition::Cancelled | CloseDisposition::CancelledSteerInFlight { .. },
            ) => return,
        };
        self.phase = next;
        self.notify_state_changed();
    }

    fn close(&mut self) {
        let next = match self.phase {
            BatonPhase::Active => BatonPhase::Closed(CloseDisposition::Idle),
            BatonPhase::Cancelled => BatonPhase::Closed(CloseDisposition::Cancelled),
            BatonPhase::SteerPending { steer_seq, .. } => {
                BatonPhase::Closed(CloseDisposition::SteerInFlight { steer_seq })
            }
            BatonPhase::SteerCancelling { steer_seq } => {
                BatonPhase::Closed(CloseDisposition::CancelledSteerInFlight { steer_seq })
            }
            BatonPhase::Closed(_) => return,
        };
        self.phase = next;
        self.notify_state_changed();
    }
}

fn try_finish_if_idle(
    active_prompt: &Arc<StdMutex<Option<PromptBatonMachine>>>,
    turn_token: u64,
) -> bool {
    let mut guard = active_prompt.lock().unwrap_or_else(|e| e.into_inner());
    let done = guard
        .as_ref()
        .is_none_or(|s| s.turn_token != turn_token || !s.has_pending_steer());
    if done
        && let Some(slot) = guard.as_mut()
        && slot.turn_token == turn_token
    {
        slot.close();
        *guard = None;
    }
    done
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
    active_prompt: Arc<StdMutex<Option<PromptBatonMachine>>>,
    turn_token: u64,
}

impl Drop for ActivePromptSlotGuard {
    fn drop(&mut self) {
        let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.as_mut()
            && slot.turn_token == self.turn_token
        {
            slot.close();
            *guard = None;
        }
    }
}

struct PendingSteerGuard {
    active_prompt: Arc<StdMutex<Option<PromptBatonMachine>>>,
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
            if slot.pending_steer_seq() == Some(self.steer_seq) {
                slot.abort_steer(&self.steer_id, self.steer_seq, true);
            } else {
                slot.prompt_ids.remove(&self.steer_id);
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
    transport: JsonlStdioTransport<R, W>,
    pending: Arc<Mutex<PendingMap>>,
    active_prompt: Arc<StdMutex<Option<PromptBatonMachine>>>,
    stream_closed: Arc<AtomicBool>,
    steer_mutex: Mutex<()>,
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
        let pending = Arc::new(Mutex::new(PendingMap::new()));
        let active_prompt = Arc::new(StdMutex::new(None));
        let stream_closed = Arc::new(AtomicBool::new(false));

        let transport = JsonlStdioTransport::spawn(
            reader,
            writer,
            AcpReaderHandler {
                pending: Arc::clone(&pending),
                active_prompt: Arc::clone(&active_prompt),
                stream_closed: Arc::clone(&stream_closed),
            },
            AcpWriterHandler {
                pending: Arc::clone(&pending),
                active_prompt: Arc::clone(&active_prompt),
                stream_closed: Arc::clone(&stream_closed),
            },
        );

        Self {
            next_id: AtomicI64::new(1),
            next_turn_token: AtomicU64::new(1),
            supports_prompt_steer,
            transport,
            pending,
            active_prompt,
            stream_closed,
            steer_mutex: Mutex::new(()),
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
        if self.transport.outbound_tx().send(frame).await.is_err() {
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
        self.transport
            .outbound_tx()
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
    /// synchronously registers the [`PromptBatonMachine`] before returning the future so any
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
                prev.close();
            }
            *guard = Some(PromptBatonMachine::new(
                turn_token,
                params.session_id.clone(),
                baton_tx,
                state_tx,
            ));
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
                    slot.record_p1_sent(id1.clone(), frame1_sig);
                }
            }
            if self.transport.outbound_tx().send(frame1).await.is_err() {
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
                if in_flight.is_empty() && try_finish_if_idle(&self.active_prompt, turn_token) {
                    return last_retired_outcome.unwrap_or_else(|| {
                        Ok(AcpSessionPromptResult {
                            stop_reason: "end_turn".to_owned(),
                            usage: accumulated_usage,
                            meta: None,
                        })
                    });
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
                                if in_flight.is_empty()
                                    && try_finish_if_idle(&self.active_prompt, turn_token)
                                {
                                    return last_retired_outcome.unwrap_or_else(|| {
                                        Ok(AcpSessionPromptResult {
                                            stop_reason: "end_turn".to_owned(),
                                            usage: accumulated_usage,
                                            meta: None,
                                        })
                                    });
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

                        let outcome: Result<AcpSessionPromptResult> = match recv_res {
                            Ok(Ok(value)) => {
                                let mut decoded: AcpSessionPromptResult =
                                    serde_json::from_value(value)
                                        .context("failed to decode ACP session/prompt result")?;
                                accumulated_usage = merge_prompt_usage(
                                    accumulated_usage.take(),
                                    decoded.usage.take(),
                                );
                                decoded.usage = accumulated_usage.clone();
                                Ok(decoded)
                            }
                            Ok(Err(rpc_err)) if rpc_err.code == ERR_STREAM_CLOSED => {
                                let mut guard = self
                                    .active_prompt
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(slot) = guard.as_mut()
                                    && slot.turn_token == turn_token
                                {
                                    slot.close();
                                    *guard = None;
                                }
                                return Err(rpc_err.into());
                            }
                            Ok(Err(rpc_err)) => Err(rpc_err.into()),
                            Err(_) => {
                                let mut guard = self
                                    .active_prompt
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(slot) = guard.as_mut()
                                    && slot.turn_token == turn_token
                                {
                                    slot.close();
                                    *guard = None;
                                }
                                bail!(
                                    "ACP connection closed while awaiting response for 'session/prompt'"
                                );
                            }
                        };

                        let settlement = {
                            let mut guard = self
                                .active_prompt
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            let Some(slot) =
                                guard.as_mut().filter(|s| s.turn_token == turn_token)
                            else {
                                return outcome;
                            };
                            let s = slot.on_prompt_settled(seq);
                            if matches!(s, PromptSettlement::Final) {
                                *guard = None;
                            }
                            s
                        };
                        match settlement {
                            PromptSettlement::HoldForPendingSteer => {
                                last_retired_outcome = Some(outcome);
                            }
                            PromptSettlement::Superseded => {}
                            PromptSettlement::Final => return outcome,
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
            let status = {
                let guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
                let Some(slot) = guard.as_ref() else {
                    bail!("no active ACP prompt slot for native prompt steer");
                };
                slot.check_steer_barrier(&params.session_id)
            };
            let mut wait_rx = match status {
                SteerBarrierStatus::Ready(token) => break token,
                SteerBarrierStatus::Wait(rx) => rx,
                SteerBarrierStatus::SessionMismatch(active_id) => {
                    bail!(
                        "active ACP prompt session '{}' does not match steer session '{}'",
                        active_id,
                        params.session_id
                    );
                }
                SteerBarrierStatus::Rejected(msg) => bail!("{msg}"),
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
        // cannot fail or block after steer registration. `AcpEvent::SteerBoundary` is emitted
        // strictly from the reader task at the stdout wire acceptance boundary.
        let permit = self.transport.outbound_tx().reserve().await.map_err(|_| {
            anyhow::anyhow!("ACP outbound writer closed before sending steer prompt")
        })?;

        {
            let mut map = self.pending.lock().await;
            map.insert(id2.clone(), tx2);
        }

        let dispatched = {
            let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
            if self.stream_closed.load(Ordering::SeqCst) {
                None
            } else if let Some(slot) = guard.as_mut()
                && let Some(started) = slot.begin_steer(turn_token, &params.session_id, id2.clone())
            {
                permit.send(frame2);
                Some(started)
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
                                slot.commit_steer(new_seq, ready_rx);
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
                                slot.fail_steer_rpc(new_seq, rpc_err.clone());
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
                                slot.abort_steer(&id2, new_seq, true);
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
                    if slot.is_cancelled() {
                        // P2 is already on the wire and `session/cancel` was sent after it:
                        // hand P2 to `session_prompt` so it awaits cancel settlement cleanly,
                        // and return Err so native steer is not reported as succeeded.
                        slot.handoff_cancelled_steer(new_seq, rx2);
                        pending_guard.disarm();
                        bail!("ACP prompt cancelled during native prompt steer");
                    }
                    if slot.retired_seq >= prev_seq {
                        slot.commit_steer(new_seq, rx2);
                        pending_guard.disarm();
                        return Ok(AcpSessionSteerResult { turn_id: None });
                    }
                    if slot.is_closed() || stream_dead || changed.is_err() {
                        slot.abort_steer(&id2, new_seq, false);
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
            if let Some(slot) = guard.as_mut() {
                slot.cancel(&params.session_id);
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
        self.transport
            .outbound_tx()
            .send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("ACP outbound writer is closed"))
    }

    /// Receives the next interleaved ACP event (`session/update`, `session/request_permission`,
    /// protocol error, or stream close).
    pub async fn next_event(&self) -> Option<AcpEvent> {
        self.transport.next_event().await
    }

    /// Non-blocking drain of an already-buffered ACP event without awaiting.
    pub fn try_next_event(&self) -> Option<AcpEvent> {
        self.transport.try_next_event()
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
    active_prompt: &Arc<StdMutex<Option<PromptBatonMachine>>>,
) {
    stream_closed.store(true, Ordering::SeqCst);
    let mut guard = active_prompt.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = guard.as_mut() {
        slot.close();
    }
}

struct AcpWriterHandler {
    pending: Arc<Mutex<PendingMap>>,
    active_prompt: Arc<StdMutex<Option<PromptBatonMachine>>>,
    stream_closed: Arc<AtomicBool>,
}

impl JsonlWriterHandler for AcpWriterHandler {
    async fn on_write_error(&mut self, op: WriteOp, err: std::io::Error) {
        mark_stream_closed(&self.stream_closed, &self.active_prompt);
        let msg = match op {
            WriteOp::Write => format!("ACP write failed: {err}"),
            WriteOp::Flush => format!("ACP flush failed: {err}"),
        };
        fail_all_pending(&self.pending, msg).await;
    }

    fn on_flushed(&mut self, frame: &[u8]) {
        let mut guard = self.active_prompt.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.as_mut() {
            slot.record_frame_flushed(frame);
        }
    }

    fn on_shutdown(&mut self) {
        mark_stream_closed(&self.stream_closed, &self.active_prompt);
    }
}

struct AcpReaderHandler {
    pending: Arc<Mutex<PendingMap>>,
    active_prompt: Arc<StdMutex<Option<PromptBatonMachine>>>,
    stream_closed: Arc<AtomicBool>,
}

impl JsonlReaderHandler for AcpReaderHandler {
    async fn on_line(
        &mut self,
        line: &[u8],
        outbound_tx: &mpsc::Sender<Vec<u8>>,
        event_tx: &mpsc::Sender<AcpEvent>,
    ) {
        handle_raw_line(
            line,
            &self.pending,
            outbound_tx,
            event_tx,
            &self.active_prompt,
        )
        .await;
    }

    async fn on_close(&mut self, close: ReadClose) -> Option<String> {
        mark_stream_closed(&self.stream_closed, &self.active_prompt);
        match close {
            ReadClose::Eof => {
                fail_all_pending(&self.pending, "ACP stdio stream closed (EOF)".to_owned()).await;
                None
            }
            ReadClose::Error(err) => {
                let reason = format!("ACP stdio read error: {err}");
                fail_all_pending(&self.pending, reason.clone()).await;
                Some(reason)
            }
        }
    }
}

async fn handle_raw_line(
    raw_bytes: &[u8],
    pending: &Arc<Mutex<PendingMap>>,
    outbound_tx: &mpsc::Sender<Vec<u8>>,
    event_tx: &mpsc::Sender<AcpEvent>,
    active_prompt: &Arc<StdMutex<Option<PromptBatonMachine>>>,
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
                            if let Some(slot) = guard.as_mut() {
                                slot.record_turn_activity(&upd_session_id);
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
                guard
                    .as_mut()
                    .is_some_and(|slot| slot.on_wire_response(&id, is_err))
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
