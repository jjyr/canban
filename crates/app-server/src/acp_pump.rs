//! Persistent per-session ACP event pump and idle async wakeup manager.
//!
//! # Module Boundary & Ownership Invariants
//!
//! - **Single-reader ownership**: Exactly one [`AcpSessionPump`] Tokio task owns reads from a
//!   live [`StructuredSession`]'s event stream (`session.next_event()` / `try_next_event()`),
//!   preventing dual-reader races across warm turn reuse, unsolicited idle wakeups, and EOF
//!   observation.
//! - **Private mode state machine (`PumpMode`)**:
//!   - `Idle { suppress_unsolicited }`: consumes idle ACP updates, records slash-command
//!     capabilities, lazily creates/updates async wakeup messages, and observes unexpected EOF.
//!     When `suppress_unsolicited` is `true` (after explicit `chat.cancel`, BUG-P3), late
//!     post-cancel trailing frames never spawn ghost async messages while unexpected EOF is
//!     still observed.
//!   - `Parked`: suspends polling `session.next_event()` across warm-reuse handoff
//!     (`flush_and_park` -> live model/mode switches -> `attach_turn`) and cancel-then-steer
//!     handoff (`IdleResumeMode::StayParked`) so zero idle updates or permissions interleave.
//!   - `Active(ActiveTurnPumpState)`: routes `SessionUpdate`, `PermissionRequest`,
//!     `ProtocolError`, and `SteerBoundary` onto the attached turn's streaming assistant message
//!     (including atomic native-steer message rotation).
//! - **Narrow control surface ([`SessionPumpHandle`])**: Callers in `acp_runtime` interact
//!   exclusively through [`SessionPumpHandle`] (`flush_and_park`, `attach_turn`, `detach_turn`,
//!   `resume_idle`, `park_without_waiting`, `disarm_steer_rotate`, `suppress_unsolicited_idle`,
//!   `evict`) and never construct raw pump command enums or manual oneshot reply channels.
//! - **Deterministic timing**: Idle async wakeup settlement deadlines are driven purely by
//!   `AppServer::now_ms()` (`IDLE_ASYNC_MSG_SETTLE_MS` / `IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS`)
//!   with zero wall-clock sleeps.

use super::*;
use crate::acp_runtime::{
    PendingPermissionEntry, TurnCancelToken, apply_session_update_to_parts_with_options,
    is_tool_call_in_progress,
};
use crate::agent_state_machine::AgentEvent;
use canban_acp::{
    AcpBackendKind, AcpEvent, AcpPermissionRequest, AcpSessionUpdateParams, PermissionResponder,
    StructuredSession,
};
use canban_bots::{
    AcpSessionState, ActionCard, ActionCardOption, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThread, PendingAction, PendingActionStatus, SourceTrust,
};
use std::collections::BTreeMap;

/// Deterministic quiet window after the last idle async ACP update before finalizing an open
/// async wakeup `ChatMessage` (when no open permission or running tool call remains).
const IDLE_ASYNC_MSG_SETTLE_MS: u64 = 2_000;

/// Safety upper bound for finalizing an idle async wakeup `ChatMessage` whose tool call
/// stayed in-progress without sending a terminal update.
const IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS: u64 = 30_000;

/// Per-session routing metadata owned by [`AcpSessionPump`] and refreshed atomically whenever
/// a new turn attaches on warm reuse.
#[derive(Clone, Debug)]
pub(crate) struct PumpSessionContext {
    pub(crate) thread: ChatThread,
    pub(crate) acp_session_id: String,
    pub(crate) backend_kind: AcpBackendKind,
    pub(crate) profile_id: String,
    pub(crate) bot_id: Option<String>,
    pub(crate) cwd: String,
    pub(crate) source_trust: SourceTrust,
}

impl PumpSessionContext {
    fn as_idle_target(&self) -> IdleSessionTarget<'_> {
        IdleSessionTarget {
            thread_id: &self.thread.id,
            acp_session_id: &self.acp_session_id,
            backend_kind: self.backend_kind,
            profile_id: &self.profile_id,
            bot_id: self.bot_id.as_deref(),
            cwd: &self.cwd,
        }
    }
}

/// Caller-supplied warm-turn attachment payload passed to [`SessionPumpHandle::attach_turn`].
/// Refreshes per-turn session routing metadata in [`PumpSessionContext`] and attaches the new
/// turn's message cell and cancellation token.
pub(crate) struct TurnAttachSpec {
    pub(crate) assistant_msg_id: Arc<Mutex<String>>,
    pub(crate) acp_session_id: String,
    pub(crate) bot_id: Option<String>,
    pub(crate) source_trust: SourceTrust,
    pub(crate) thread: ChatThread,
    pub(crate) cancel: TurnCancelToken,
}

struct TurnContextUpdate {
    thread: ChatThread,
    acp_session_id: String,
    bot_id: Option<String>,
    source_trust: SourceTrust,
}

impl TurnAttachSpec {
    fn into_parts(
        self,
        closed_tx: tokio::sync::oneshot::Sender<String>,
    ) -> (TurnContextUpdate, ActiveTurnPumpState) {
        let ctx_update = TurnContextUpdate {
            thread: self.thread,
            acp_session_id: self.acp_session_id,
            bot_id: self.bot_id,
            source_trust: self.source_trust,
        };
        let state = ActiveTurnPumpState {
            assistant_msg_id: self.assistant_msg_id,
            cancel: self.cancel,
            closed_tx: Some(closed_tx),
            pending_steer_rotate: false,
        };
        (ctx_update, state)
    }
}

/// Target mode requested when releasing a [`ParkedTurnLease`] after turn settlement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdleResumeMode {
    /// Return to `Idle { suppress_unsolicited: false }` (normal `Completed` turn).
    NormalIdle,
    /// Return to `Idle { suppress_unsolicited: true }` so unexpected EOF is still observed,
    /// while suppressing unsolicited idle message creation until the next turn attaches
    /// (after explicit `chat.cancel`, BUG-P3).
    SuppressedAfterCancel,
    /// Stay in `Parked` across a cancel-then-steer handoff (zero Idle gap).
    StayParked,
}

/// Outcome of [`SessionPumpHandle::flush_and_park`].
pub(crate) enum FlushAndParkOutcome {
    Parked {
        alive: bool,
        async_msg_id: Option<String>,
    },
    Cancelled,
}

/// Outcome of [`SessionPumpHandle::attach_turn`].
pub(crate) enum AttachTurnOutcome {
    Attached(tokio::sync::oneshot::Receiver<String>),
    PumpClosed,
    Cancelled,
}

/// Lease held after [`SessionPumpHandle::detach_turn`] has drained trailing turn events and
/// parked the persistent pump. Call [`Self::resume`] after turn finalization and state-machine
/// transitions complete. Dropping the lease without calling `resume` safely leaves the pump
/// parked (`IdleResumeMode::StayParked`).
pub(crate) struct ParkedTurnLease {
    pump_alive: bool,
    suppress_unsolicited_idle: Arc<std::sync::atomic::AtomicBool>,
    resume_tx: Option<tokio::sync::oneshot::Sender<IdleResumeMode>>,
}

impl ParkedTurnLease {
    pub(crate) fn pump_alive(&self) -> bool {
        self.pump_alive
    }

    pub(crate) fn resume(mut self, mode: IdleResumeMode) {
        match mode {
            IdleResumeMode::NormalIdle => {
                self.suppress_unsolicited_idle
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
            IdleResumeMode::SuppressedAfterCancel => {
                self.suppress_unsolicited_idle
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            IdleResumeMode::StayParked => {}
        }
        if let Some(tx) = self.resume_tx.take() {
            let _ = tx.send(mode);
        }
    }
}

/// Parameters for finalizing an idle async wakeup `ChatMessage`.
pub(crate) struct AsyncMessageFinalize<'a> {
    pub(crate) msg_id: &'a str,
    pub(crate) thread_id: &'a str,
    pub(crate) acp_session_id: &'a str,
    pub(crate) backend_kind: AcpBackendKind,
    pub(crate) msg_status: ChatMessageStatus,
    pub(crate) target_sess_state: Option<AcpSessionState>,
    pub(crate) error: Option<String>,
}

/// Narrow control handle for a live session's persistent [`AcpSessionPump`] task.
///
/// Encapsulates the internal command channel, oneshot handshakes, eviction signal, and
/// synchronous unsolicited-idle suppression visibility flag.
#[derive(Clone)]
pub(crate) struct SessionPumpHandle {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<AcpPumpCmd>,
    session_cancel: TurnCancelToken,
    suppress_unsolicited_idle: Arc<std::sync::atomic::AtomicBool>,
}

impl SessionPumpHandle {
    /// Drains all currently buffered ACP events under the pump's current mode, transitions
    /// the pump into `Parked` so no idle events interleave during warm-reuse setup, and
    /// returns `(alive, async_msg_id)`.
    pub(crate) async fn flush_and_park(
        &self,
        existing_async_msg: Option<String>,
        cancel: &TurnCancelToken,
    ) -> FlushAndParkOutcome {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        if self
            .cmd_tx
            .send(AcpPumpCmd::FlushAndPark {
                existing_async_msg: existing_async_msg.clone(),
                ack_tx,
            })
            .is_err()
        {
            return FlushAndParkOutcome::Parked {
                alive: false,
                async_msg_id: existing_async_msg,
            };
        }
        let res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return FlushAndParkOutcome::Cancelled;
            }
            r = ack_rx => r,
        };
        match res {
            Ok((alive, async_msg_id)) => FlushAndParkOutcome::Parked {
                alive,
                async_msg_id,
            },
            Err(_) => FlushAndParkOutcome::Parked {
                alive: false,
                async_msg_id: existing_async_msg,
            },
        }
    }

    /// Fire-and-forget park used on `PrepareCancelled` when a steer is pending so no idle
    /// async message can slip in before the steered turn attaches.
    pub(crate) fn park_without_waiting(&self) {
        let (ack_tx, _ack_rx) = tokio::sync::oneshot::channel();
        let _ = self.cmd_tx.send(AcpPumpCmd::FlushAndPark {
            existing_async_msg: None,
            ack_tx,
        });
    }

    /// Attaches a new turn to a parked/idle persistent pump, clears unsolicited-idle
    /// suppression once acknowledged, and returns the turn's close-notification channel.
    pub(crate) async fn attach_turn(
        &self,
        spec: TurnAttachSpec,
        cancel: &TurnCancelToken,
    ) -> AttachTurnOutcome {
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        let (ctx_update, state) = spec.into_parts(closed_tx);
        if self
            .cmd_tx
            .send(AcpPumpCmd::AttachTurn {
                ctx_update: Box::new(ctx_update),
                state: Box::new(state),
                ack_tx,
            })
            .is_err()
        {
            return AttachTurnOutcome::PumpClosed;
        }
        let ack_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return AttachTurnOutcome::Cancelled;
            }
            r = ack_rx => r,
        };
        if ack_res.is_ok() {
            self.suppress_unsolicited_idle
                .store(false, std::sync::atomic::Ordering::SeqCst);
            AttachTurnOutcome::Attached(closed_rx)
        } else {
            AttachTurnOutcome::PumpClosed
        }
    }

    /// Drains all trailing buffered events belonging to the active turn, parks the pump,
    /// and returns a [`ParkedTurnLease`] that holds the pump parked until turn finalization
    /// and state-machine transitions complete.
    pub(crate) async fn detach_turn(&self) -> ParkedTurnLease {
        let (flushed_tx, flushed_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let pump_alive = if self
            .cmd_tx
            .send(AcpPumpCmd::EndTurnAndPark {
                flushed_tx,
                resume_rx,
            })
            .is_ok()
        {
            matches!(flushed_rx.await, Ok(true))
        } else {
            false
        };
        ParkedTurnLease {
            pump_alive,
            suppress_unsolicited_idle: Arc::clone(&self.suppress_unsolicited_idle),
            resume_tx: Some(resume_tx),
        }
    }

    /// Returns a parked or pre-prompt cancelled pump to `Idle` so unsolicited updates (when
    /// unsuppressed) and unexpected idle EOFs continue to be observed.
    pub(crate) fn resume_idle(&self, suppress_unsolicited: bool) {
        if suppress_unsolicited {
            self.suppress_unsolicited_idle
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let _ = self.cmd_tx.send(AcpPumpCmd::ResumeIdle {
            suppress_unsolicited,
        });
    }

    /// Pre-synchronizes the unsolicited-idle suppression flag while holding `live_sessions`
    /// across `PrepareCancelled` / `PromptSettled` phase transitions, closing the window
    /// before the async pump command (`resume_idle` / `ParkedTurnLease::resume`) is processed
    /// so synchronous `flush_buffered_idle_events_before_turn` sees the updated state immediately.
    pub(crate) fn suppress_unsolicited_idle(&self, suppressed: bool) {
        self.suppress_unsolicited_idle
            .store(suppressed, std::sync::atomic::Ordering::SeqCst);
    }

    /// Returns whether unsolicited idle output is currently suppressed (e.g. after cancel).
    fn is_unsolicited_idle_suppressed(&self) -> bool {
        self.suppress_unsolicited_idle
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Clears any unconsumed `pending_steer_rotate` on the active turn when a rejected native
    /// steer falls back to cancel-then-prompt so trailing pre-steer chunks never spuriously
    /// rotate ahead of the fallback turn.
    pub(crate) fn disarm_steer_rotate(&self) {
        let _ = self.cmd_tx.send(AcpPumpCmd::DisarmSteerRotate);
    }

    /// Permanently terminates the persistent pump task on session eviction.
    pub(crate) fn evict(&self) {
        self.session_cancel.cancel();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionUpdateOutcome {
    Applied,
    NoOp,
    NotStreaming,
}

/// Turn-only runtime state attached to [`AcpSessionPump`] while `PumpMode::Active`.
/// Session routing metadata (`thread`, `acp_session_id`, `bot_id`, `source_trust`, `cwd`,
/// `backend_kind`, `profile_id`) lives exclusively on [`AcpSessionPump::ctx`].
struct ActiveTurnPumpState {
    assistant_msg_id: Arc<Mutex<String>>,
    cancel: TurnCancelToken,
    closed_tx: Option<tokio::sync::oneshot::Sender<String>>,
    /// Armed when an in-band `AcpEvent::SteerBoundary` arrives; rotates the active streaming
    /// assistant message onto a fresh `ChatMessage` (`sequence > steer_user.sequence`) upon
    /// the next post-steer output, permission request, or protocol error.
    pending_steer_rotate: bool,
}

enum AcpPumpCmd {
    FlushAndPark {
        existing_async_msg: Option<String>,
        ack_tx: tokio::sync::oneshot::Sender<(bool, Option<String>)>,
    },
    AttachTurn {
        ctx_update: Box<TurnContextUpdate>,
        state: Box<ActiveTurnPumpState>,
        ack_tx: tokio::sync::oneshot::Sender<()>,
    },
    EndTurnAndPark {
        flushed_tx: tokio::sync::oneshot::Sender<bool>,
        resume_rx: tokio::sync::oneshot::Receiver<IdleResumeMode>,
    },
    ResumeIdle {
        suppress_unsolicited: bool,
    },
    DisarmSteerRotate,
}

enum PumpMode {
    Idle { suppress_unsolicited: bool },
    Parked,
    Active(Box<ActiveTurnPumpState>),
}

struct IdleSessionTarget<'a> {
    thread_id: &'a str,
    acp_session_id: &'a str,
    backend_kind: AcpBackendKind,
    profile_id: &'a str,
    bot_id: Option<&'a str>,
    cwd: &'a str,
}

/// Destination for an incoming `session/update`: either an active turn (which supports turn
/// cancellation and atomic native-steer message rotation) or an idle async wakeup message.
enum UpdateDestination<'a> {
    ActiveTurn {
        msg_id_cell: &'a Arc<Mutex<String>>,
        pending_steer_rotate: &'a mut bool,
        cancel: &'a TurnCancelToken,
    },
    IdleAsync {
        msg_id: &'a str,
    },
}

/// Origin of a permission request, carrying the target message ID and cancellation token
/// while session routing metadata is read directly from [`PumpSessionContext`].
enum PermissionOrigin<'a> {
    ActiveTurn {
        msg_id: &'a str,
        cancel: &'a TurnCancelToken,
    },
    IdleAsync {
        msg_id: &'a str,
        cancel: &'a TurnCancelToken,
    },
}

/// Persistent per-session ACP event loop owning all stream reads and turn-attachment state.
pub(crate) struct AcpSessionPump {
    server: Arc<AppServer>,
    ctx: PumpSessionContext,
    session: Arc<dyn StructuredSession>,
    session_cancel: TurnCancelToken,
    suppress_unsolicited_idle: Arc<std::sync::atomic::AtomicBool>,
    cmd_rx: tokio::sync::mpsc::UnboundedReceiver<AcpPumpCmd>,
    mode: PumpMode,
    attached_completed_msg_id: Option<String>,
}

impl AcpSessionPump {
    /// Constructs a new [`AcpSessionPump`] together with its [`SessionPumpHandle`] and initial
    /// turn close-notification receiver without spawning yet, allowing callers to insert
    /// `LiveAcpSession` into `live_sessions` before calling [`Self::spawn`].
    pub(crate) fn new(
        server: Arc<AppServer>,
        ctx: PumpSessionContext,
        session: Arc<dyn StructuredSession>,
        assistant_msg_id: Arc<Mutex<String>>,
        cancel: TurnCancelToken,
    ) -> (
        Self,
        SessionPumpHandle,
        tokio::sync::oneshot::Receiver<String>,
    ) {
        let session_cancel = TurnCancelToken::new();
        let suppress_unsolicited_idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let handle = SessionPumpHandle {
            cmd_tx,
            session_cancel: session_cancel.clone(),
            suppress_unsolicited_idle: Arc::clone(&suppress_unsolicited_idle),
        };
        let pump = Self {
            server,
            ctx,
            session,
            session_cancel,
            suppress_unsolicited_idle,
            cmd_rx,
            mode: PumpMode::Active(Box::new(ActiveTurnPumpState {
                assistant_msg_id,
                cancel,
                closed_tx: Some(closed_tx),
                pending_steer_rotate: false,
            })),
            attached_completed_msg_id: None,
        };
        (pump, handle, closed_rx)
    }

    /// Spawns this pump onto the current Tokio runtime.
    pub(crate) fn spawn(self) {
        tokio::spawn(self.run());
    }

    async fn run(mut self) {
        let mut stop_rx = self.server.stop_receiver();

        loop {
            if self.session_cancel.is_cancelled() {
                break;
            }
            if *stop_rx.borrow() {
                if !self.server.sim_abrupt_crash.load(Ordering::SeqCst) {
                    self.handle_pump_server_stop();
                }
                break;
            }
            tokio::select! {
                biased;
                _ = self.session_cancel.cancelled() => {
                    break;
                }
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        if !self.server.sim_abrupt_crash.load(Ordering::SeqCst) {
                            self.handle_pump_server_stop();
                        }
                        break;
                    }
                }
                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    match cmd {
                        AcpPumpCmd::FlushAndPark {
                            mut existing_async_msg,
                            ack_tx,
                        } => {
                            let mut closed_err: Option<String> = None;
                            while let Some(ev) = self.session.try_next_event() {
                                if let Some(reason) =
                                    self.process_pump_event(Some(&mut existing_async_msg), ev)
                                {
                                    closed_err = Some(reason);
                                    break;
                                }
                            }
                            if let Some(reason) = closed_err {
                                self.handle_pump_closed(reason);
                                let _ = ack_tx.send((false, existing_async_msg));
                                break;
                            }
                            self.mode = PumpMode::Parked;
                            let _ = ack_tx.send((true, existing_async_msg));
                        }
                        AcpPumpCmd::AttachTurn {
                            ctx_update,
                            state,
                            ack_tx,
                        } => {
                            self.ctx.thread = ctx_update.thread;
                            self.ctx.acp_session_id = ctx_update.acp_session_id;
                            self.ctx.bot_id = ctx_update.bot_id;
                            self.ctx.source_trust = ctx_update.source_trust;
                            self.suppress_unsolicited_idle
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                            self.attached_completed_msg_id = None;
                            self.mode = PumpMode::Active(state);
                            let _ = ack_tx.send(());
                        }
                        AcpPumpCmd::EndTurnAndPark {
                            flushed_tx,
                            resume_rx,
                        } => {
                            let mut closed_err: Option<String> = None;
                            while let Some(ev) = self.session.try_next_event() {
                                match ev {
                                    AcpEvent::Closed { reason } => {
                                        closed_err = Some(reason.unwrap_or_else(|| {
                                            "Agent session closed after turn".to_owned()
                                        }));
                                        break;
                                    }
                                    other => {
                                        let _ = self.process_pump_event(None, other);
                                    }
                                }
                            }
                            if let Some(ref reason) = closed_err {
                                let mut live_map =
                                    self.server.acp_runtime.live_sessions.lock().unwrap();
                                if let Some(live) = live_map.get_mut(&self.ctx.thread.id)
                                    && live.acp_session_id == self.ctx.acp_session_id
                                {
                                    live.closed_reason = Some(reason.clone());
                                }
                            }
                            self.attached_completed_msg_id = None;
                            self.mode = PumpMode::Parked;
                            let _ = flushed_tx.send(closed_err.is_none());
                            let resume_mode = tokio::select! {
                                biased;
                                _ = self.session_cancel.cancelled() => {
                                    break;
                                }
                                res = stop_rx.changed() => {
                                    if res.is_err() || *stop_rx.borrow() {
                                        if !self.server.sim_abrupt_crash.load(Ordering::SeqCst) {
                                            self.handle_pump_server_stop();
                                        }
                                        break;
                                    }
                                    IdleResumeMode::StayParked
                                }
                                r = resume_rx => r.unwrap_or(IdleResumeMode::StayParked),
                            };
                            if let Some(reason) = closed_err {
                                self.handle_pump_closed(reason);
                                break;
                            }
                            match resume_mode {
                                IdleResumeMode::NormalIdle => {
                                    self.suppress_unsolicited_idle
                                        .store(false, std::sync::atomic::Ordering::SeqCst);
                                    self.mode = PumpMode::Idle {
                                        suppress_unsolicited: false,
                                    };
                                }
                                IdleResumeMode::SuppressedAfterCancel => {
                                    self.suppress_unsolicited_idle
                                        .store(true, std::sync::atomic::Ordering::SeqCst);
                                    self.mode = PumpMode::Idle {
                                        suppress_unsolicited: true,
                                    };
                                }
                                IdleResumeMode::StayParked => {}
                            }
                        }
                        AcpPumpCmd::ResumeIdle {
                            suppress_unsolicited,
                        } => {
                            let effective_suppress = suppress_unsolicited
                                || self
                                    .suppress_unsolicited_idle
                                    .load(std::sync::atomic::Ordering::SeqCst)
                                || matches!(
                                    self.mode,
                                    PumpMode::Idle {
                                        suppress_unsolicited: true
                                    }
                                );
                            if effective_suppress {
                                self.suppress_unsolicited_idle
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            self.attached_completed_msg_id = None;
                            self.mode = PumpMode::Idle {
                                suppress_unsolicited: effective_suppress,
                            };
                        }
                        AcpPumpCmd::DisarmSteerRotate => {
                            if let PumpMode::Active(ref mut state) = self.mode {
                                state.pending_steer_rotate = false;
                            }
                        }
                    }
                }
                ev = self.session.next_event(), if !matches!(self.mode, PumpMode::Parked) => {
                    match ev {
                        Some(event) => {
                            if let Some(reason) = self.process_pump_event(None, event) {
                                self.handle_pump_closed(reason);
                                break;
                            }
                        }
                        None => {
                            self.handle_pump_closed(
                                "Agent event stream closed mid-turn".to_owned(),
                            );
                            break;
                        }
                    }
                }
            }
        }
    }

    fn process_pump_event(
        &mut self,
        flush_async_msg: Option<&mut Option<String>>,
        ev: AcpEvent,
    ) -> Option<String> {
        match &mut self.mode {
            PumpMode::Parked => match ev {
                AcpEvent::Closed { reason } => {
                    Some(reason.unwrap_or_else(|| "Agent session closed".to_owned()))
                }
                _ => None,
            },
            PumpMode::Active(state) => {
                let ActiveTurnPumpState {
                    assistant_msg_id,
                    cancel,
                    pending_steer_rotate,
                    ..
                } = state.as_mut();
                match ev {
                    AcpEvent::SteerBoundary => {
                        if !cancel.is_cancelled() {
                            *pending_steer_rotate = true;
                        }
                        None
                    }
                    AcpEvent::SessionUpdate(update) => {
                        if !self.server.maybe_record_available_commands(
                            self.ctx.bot_id.as_deref(),
                            self.ctx.backend_kind,
                            Some(&self.ctx.cwd),
                            &update.update,
                        ) {
                            let _ = self.ctx.as_idle_target().apply_session_update(
                                &self.server,
                                UpdateDestination::ActiveTurn {
                                    msg_id_cell: assistant_msg_id,
                                    pending_steer_rotate,
                                    cancel,
                                },
                                &update,
                            );
                        }
                        None
                    }
                    AcpEvent::PermissionRequest(perm_req) => {
                        if !cancel.is_cancelled() {
                            maybe_rotate_active_turn_message(
                                &self.server,
                                assistant_msg_id,
                                pending_steer_rotate,
                                cancel,
                                &self.ctx.thread.id,
                            );
                            let cur_msg_id = assistant_msg_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            self.ctx.handle_permission_request(
                                &self.server,
                                PermissionOrigin::ActiveTurn {
                                    msg_id: &cur_msg_id,
                                    cancel,
                                },
                                perm_req,
                            );
                        }
                        None
                    }
                    AcpEvent::ProtocolError { message, .. } => {
                        if !cancel.is_cancelled() {
                            maybe_rotate_active_turn_message(
                                &self.server,
                                assistant_msg_id,
                                pending_steer_rotate,
                                cancel,
                                &self.ctx.thread.id,
                            );
                            let cur_msg_id = assistant_msg_id
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            self.server.append_system_note_to_message(
                                &cur_msg_id,
                                &self.ctx.thread.id,
                                &message,
                            );
                        }
                        None
                    }
                    AcpEvent::Closed { reason } => {
                        Some(reason.unwrap_or_else(|| "Agent session closed mid-turn".to_owned()))
                    }
                    AcpEvent::Notification { .. } => None,
                }
            }
            PumpMode::Idle {
                suppress_unsolicited,
            } => {
                let suppress_unsolicited = *suppress_unsolicited;
                let idle_target = self.ctx.as_idle_target();
                match ev {
                    AcpEvent::SessionUpdate(update) => {
                        if !self.session_cancel.is_cancelled() {
                            if suppress_unsolicited {
                                // Still record slash-command capability updates, but suppress late
                                // post-cancel trailing frames from creating ghost async messages.
                                let _ = self.server.maybe_record_available_commands(
                                    self.ctx.bot_id.as_deref(),
                                    self.ctx.backend_kind,
                                    Some(&self.ctx.cwd),
                                    &update.update,
                                );
                            } else {
                                idle_target.handle_session_update(
                                    &self.server,
                                    flush_async_msg,
                                    Some(&mut self.attached_completed_msg_id),
                                    &update,
                                );
                            }
                        }
                        None
                    }
                    AcpEvent::PermissionRequest(perm_req) => {
                        if self.session_cancel.is_cancelled() {
                            return None;
                        }
                        if suppress_unsolicited {
                            self.server
                                .cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                            return None;
                        }
                        // If a new user turn is already Starting on this thread/session (including
                        // during `FlushAndPark` handoff), never clobber `AcpSessionState::Starting`
                        // or spawn a ghost async message; cancel the stale idle permission responder.
                        let turn_starting = flush_async_msg.is_some()
                            || self.server.acp_runtime.has_active_turn(&self.ctx.thread.id)
                            || self
                                .server
                                .store
                                .lock()
                                .unwrap()
                                .db()
                                .get_acp_session(&self.ctx.acp_session_id)
                                .ok()
                                .flatten()
                                .is_some_and(|s| s.state == AcpSessionState::Starting);
                        if turn_starting {
                            self.server
                                .cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                            return None;
                        }
                        if let Some(async_msg_id) =
                            idle_target.ensure_async_message(&self.server, None)
                        {
                            self.ctx.handle_permission_request(
                                &self.server,
                                PermissionOrigin::IdleAsync {
                                    msg_id: &async_msg_id,
                                    cancel: &self.session_cancel,
                                },
                                perm_req,
                            );
                            let now_ms = self.server.now_ms();
                            let mut live_map =
                                self.server.acp_runtime.live_sessions.lock().unwrap();
                            if let Some(live) = live_map.get_mut(&self.ctx.thread.id)
                                && live.acp_session_id == self.ctx.acp_session_id
                                && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                            {
                                live.last_async_activity_ms = now_ms;
                            }
                        } else {
                            self.server
                                .cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                        }
                        None
                    }
                    AcpEvent::ProtocolError { message, .. } => {
                        if !self.session_cancel.is_cancelled()
                            && !suppress_unsolicited
                            && !message.trim().is_empty()
                            && let Some(async_msg_id) =
                                idle_target.ensure_async_message(&self.server, flush_async_msg)
                        {
                            self.server.append_system_note_to_message(
                                &async_msg_id,
                                &self.ctx.thread.id,
                                &message,
                            );
                            let now_ms = self.server.now_ms();
                            let mut live_map =
                                self.server.acp_runtime.live_sessions.lock().unwrap();
                            if let Some(live) = live_map.get_mut(&self.ctx.thread.id)
                                && live.acp_session_id == self.ctx.acp_session_id
                                && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                            {
                                live.last_async_activity_ms = now_ms;
                            }
                            self.server.wake_runtime();
                        }
                        None
                    }
                    AcpEvent::Closed { reason } => {
                        Some(reason.unwrap_or_else(|| "Agent session closed".to_owned()))
                    }
                    AcpEvent::Notification { .. } | AcpEvent::SteerBoundary => None,
                }
            }
        }
    }

    fn handle_pump_closed(&mut self, reason: String) {
        match &mut self.mode {
            PumpMode::Active(state) => {
                {
                    let mut live_map = self.server.acp_runtime.live_sessions.lock().unwrap();
                    if let Some(live) = live_map.get_mut(&self.ctx.thread.id)
                        && live.acp_session_id == self.ctx.acp_session_id
                    {
                        live.closed_reason = Some(reason.clone());
                    }
                }
                if let Some(tx) = state.closed_tx.take() {
                    let _ = tx.send(reason);
                }
            }
            PumpMode::Idle { .. } | PumpMode::Parked => {
                handle_idle_or_parked_close(
                    &self.server,
                    &self.ctx.thread.id,
                    &self.ctx.acp_session_id,
                    reason,
                );
            }
        }
    }

    fn handle_pump_server_stop(&self) {
        let removed = {
            let mut live_map = self.server.acp_runtime.live_sessions.lock().unwrap();
            if live_map.get(&self.ctx.thread.id).is_some_and(|e| {
                e.acp_session_id == self.ctx.acp_session_id && !e.phase.has_active_turn()
            }) {
                live_map.remove(&self.ctx.thread.id)
            } else {
                None
            }
        };
        if let Some(mut old) = removed {
            let effects = old.phase.transition(AgentEvent::ServerStop);
            self.server.execute_agent_effects(
                &self.ctx.thread.id,
                old.backend_kind,
                Some(&mut old),
                effects,
            );
        }
    }
}

fn handle_idle_or_parked_close(
    server: &AppServer,
    thread_id: &str,
    acp_session_id: &str,
    reason: String,
) {
    let removed = {
        let mut live_map = server.acp_runtime.live_sessions.lock().unwrap();
        if live_map
            .get(thread_id)
            .is_some_and(|e| e.acp_session_id == acp_session_id)
        {
            if let Some(live) = live_map.get_mut(thread_id) {
                live.closed_reason = Some(reason.clone());
            }
            live_map.remove(thread_id)
        } else {
            None
        }
    };
    if let Some(mut old) = removed {
        // Route idle/parked unexpected EOF through the abstract state machine so
        // any streaming `async_msg_id` is marked `Failed` (NEVER `Completed`) and
        // `AcpSessionRecord` converges to `Failed` with `last_error`.
        let effects = old.phase.transition(AgentEvent::StreamClosed { reason });
        server.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
    }
}

impl IdleSessionTarget<'_> {
    fn handle_session_update(
        &self,
        server: &AppServer,
        mut flush_async_msg: Option<&mut Option<String>>,
        attached_completed_msg_id: Option<&mut Option<String>>,
        update_params: &AcpSessionUpdateParams,
    ) {
        if server.maybe_record_available_commands(
            self.bot_id,
            self.backend_kind,
            Some(self.cwd),
            &update_params.update,
        ) {
            return;
        }
        if server.maybe_handle_usage_update_frame(
            self.thread_id,
            self.acp_session_id,
            self.backend_kind,
            update_params,
        ) {
            return;
        }

        let is_flushing_for_turn = flush_async_msg.is_some();
        let existing_async_msg = if let Some(slot) = flush_async_msg.as_deref() {
            let live_map = server.acp_runtime.live_sessions.lock().unwrap();
            if !live_map.contains_key(self.thread_id) {
                return;
            }
            slot.clone()
        } else {
            let live_map = server.acp_runtime.live_sessions.lock().unwrap();
            let Some(live) = live_map.get(self.thread_id) else {
                return;
            };
            if live.acp_session_id != self.acp_session_id || live.phase.has_active_turn() {
                return;
            }
            live.phase.async_msg_id().map(str::to_owned)
        };

        if let Some(ref existing_mid) = existing_async_msg {
            match self.apply_session_update(
                server,
                UpdateDestination::IdleAsync {
                    msg_id: existing_mid,
                },
                update_params,
            ) {
                SessionUpdateOutcome::Applied => {
                    if !is_flushing_for_turn {
                        let now_ms = server.now_ms();
                        let mut live_map = server.acp_runtime.live_sessions.lock().unwrap();
                        if let Some(live) = live_map.get_mut(self.thread_id)
                            && live.acp_session_id == self.acp_session_id
                            && live.phase.async_msg_id() == Some(existing_mid.as_str())
                        {
                            live.last_async_activity_ms = now_ms;
                        }
                        server.wake_runtime();
                    }
                    return;
                }
                SessionUpdateOutcome::NoOp => return,
                SessionUpdateOutcome::NotStreaming => {
                    if let Some(slot) = flush_async_msg.as_deref_mut() {
                        if slot.as_deref() == Some(existing_mid.as_str()) {
                            *slot = None;
                        }
                    } else {
                        let mut live_map = server.acp_runtime.live_sessions.lock().unwrap();
                        if let Some(live) = live_map.get_mut(self.thread_id)
                            && live.acp_session_id == self.acp_session_id
                            && live.phase.async_msg_id() == Some(existing_mid.as_str())
                        {
                            let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
                        }
                    }
                }
            }
        }

        // Lazily create an async wakeup `ChatMessage` ONLY if `update_params` actually produces
        // meaningful parts on a new message. Updates that target an existing active `SwarmGroup`
        // (anchored on an earlier turn) are applied directly onto that swarm's owner message so
        // we NEVER create an empty ghost assistant message.
        let now_ms = server.now_ms();
        let agy_folded_entry = if self.backend_kind == AcpBackendKind::Agy {
            update_params
                .update
                .get("toolCallId")
                .or_else(|| update_params.update.get("tool_call_id"))
                .or_else(|| update_params.update.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|call_id| {
                    let raw_name = update_params
                        .update
                        .get("title")
                        .or_else(|| update_params.update.get("name"))
                        .and_then(Value::as_str)?;
                    let canon = canban_acp::canonical_agy_swarm_tool_name(raw_name)?;
                    Some((call_id.to_owned(), canon.to_owned()))
                })
        } else {
            None
        };
        let session_folded_key = format!("__idle_session__:{}", self.acp_session_id);
        let mut folded_map = if self.backend_kind == AcpBackendKind::Agy {
            let mut guard = server.acp_runtime.folded_swarm_tool_calls.lock().unwrap();
            if let Some((ref call_id, ref canon)) = agy_folded_entry {
                guard
                    .entry(session_folded_key.clone())
                    .or_default()
                    .insert(call_id.clone(), canon.clone());
            }
            guard.get(&session_folded_key).cloned().unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        if let Some((ref call_id, ref canon)) = agy_folded_entry {
            folded_map.insert(call_id.clone(), canon.clone());
        }

        enum IdleUpdateDbResult {
            NoOp,
            ExistingOwnerUpdated {
                owner_msg: Option<ChatMessage>,
                orch_res: super::orchestration::OrchestrationApplyResult,
            },
            AttachedToPriorCompleted {
                msg: ChatMessage,
                orch_res: Option<super::orchestration::OrchestrationApplyResult>,
            },
            CreatedNewAsync {
                msg: ChatMessage,
                orch_res: Option<super::orchestration::OrchestrationApplyResult>,
            },
        }

        let canonical_tid = bots::canonical_thread_id(self.thread_id);
        let prev_attached_id = attached_completed_msg_id
            .as_deref()
            .and_then(|opt| opt.clone());
        let mut next_id = || server.next_id();
        let db_res = {
            let mut store = server.store.lock().unwrap();
            store
                .write_silent(|db| {
                    if db.get_chat_thread(self.thread_id)?.is_none() {
                        return Ok(IdleUpdateDbResult::NoOp);
                    }
                    let parent_provider_sid = db
                        .get_acp_session(self.acp_session_id)?
                        .and_then(|s| s.provider_session_id);
                    let thread_swarms = db.list_swarm_groups_for_thread(self.thread_id)?;
                    let active_swarm_ref = thread_swarms
                        .iter()
                        .rev()
                        .find(|s| s.status.is_active())
                        .or_else(|| thread_swarms.last())
                        .map(|s| s.provider_swarm_ref.clone());
                    let norm_ctx = canban_acp::NormalizeContext::for_backend(self.backend_kind)
                        .with_folded_tool_names(folded_map.clone())
                        .with_active_swarm_ref(active_swarm_ref)
                        .with_parent_session_id(parent_provider_sid.clone());
                    let thread_runs = db.list_agent_runs(self.thread_id, None, None, true)?;
                    let known_keys =
                        collect_child_run_keys(thread_runs, parent_provider_sid.as_deref());
                    let normalized = canban_acp::normalize_session_update(
                        &norm_ctx,
                        update_params,
                        &known_keys,
                        now_ms,
                    );
                    if !normalized.is_empty() {
                        // If all normalized events target an existing `SwarmGroup` on this thread
                        // (active OR already terminal, e.g. trailing `swarm(kill)`/`read_board`
                        // after workers completed), apply directly onto that swarm's owner message
                        // so we NEVER spawn an empty ghost assistant message.
                        let target_swarm = thread_swarms.iter().rev().find(|sw| {
                            normalized.iter().all(|ev| match ev {
                                canban_acp::AcpNormalizedEvent::SwarmUpsert {
                                    swarm_ref, ..
                                }
                                | canban_acp::AcpNormalizedEvent::SwarmBoardPost {
                                    swarm_ref,
                                    ..
                                } => swarm_ref == &sw.provider_swarm_ref,
                                canban_acp::AcpNormalizedEvent::AgentRunUpsert {
                                    swarm_ref,
                                    ..
                                } => swarm_ref.as_deref() == Some(sw.provider_swarm_ref.as_str()),
                                canban_acp::AcpNormalizedEvent::AgentRunStep {
                                    run_key, ..
                                } => known_keys.contains(run_key),
                            })
                        });
                        if let Some(sw) = target_swarm
                            && let Some(mut owner_msg) = db.get_chat_message(&sw.message_id)?
                        {
                            let apply_res = super::orchestration::apply_normalized_events_in_tx(
                                db,
                                self.thread_id,
                                &mut owner_msg,
                                Some(self.acp_session_id),
                                normalized,
                                now_ms,
                                &mut next_id,
                            )?;
                            let updated_owner = if apply_res.msg_changed {
                                owner_msg.updated_at = now_ms;
                                db.update_chat_message(&owner_msg)?;
                                Some(owner_msg)
                            } else {
                                None
                            };
                            return Ok(IdleUpdateDbResult::ExistingOwnerUpdated {
                                owner_msg: updated_owner,
                                orch_res: apply_res,
                            });
                        }
                    } else {
                        let mut probe_parts = Vec::new();
                        let Some(_) = apply_session_update_to_parts_with_options(
                            "__probe__",
                            &mut probe_parts,
                            &update_params.update,
                            now_ms,
                            false,
                        ) else {
                            return Ok(IdleUpdateDbResult::NoOp);
                        };
                        if probe_parts.is_empty()
                            || probe_parts.iter().all(|p| {
                                matches!(p, ChatContentPart::Plan { steps } if steps.is_empty())
                            })
                        {
                            return Ok(IdleUpdateDbResult::NoOp);
                        }
                    }

                    // Bug #2 (immutable sequences): if a newly queued turn `(U2?, A2)` has already
                    // been persisted on `thread_id` while this pre-turn unsolicited idle frame was
                    // still in flight on stdout, NEVER append a new `async_msg` at `seq > U2.seq`
                    // and NEVER retroactively shift `U2`/`A2`'s persisted sequences. Instead, attach
                    // the pre-turn unsolicited update onto the immediately preceding `Completed`
                    // assistant message (`seq < U2.seq`) in place with immutable sequences.
                    // Strict lock order: `store` (held) -> `active_turns`.
                    let queued_turn = {
                        let active = server.acp_runtime.active_turns.lock().unwrap();
                        active
                            .get(canonical_tid)
                            .filter(|ctx| !ctx.assistant_msg_id.is_empty())
                            .map(|ctx| {
                                (ctx.assistant_msg_id.clone(), ctx.trigger_message_id.clone())
                            })
                    };
                    if let Some((queued_asst_id, queued_trigger_id)) = queued_turn
                        && let Some(queued_asst) = db.get_chat_message(&queued_asst_id)?
                        && queued_asst.thread_id == self.thread_id
                        && queued_asst.status == ChatMessageStatus::Streaming
                        && queued_asst.parts.is_empty()
                        && queued_asst.sequence > 0
                    {
                        let mut before_seq = queued_asst.sequence;
                        if let Some(ref trig_id) = queued_trigger_id
                            && let Some(trig_msg) = db.get_chat_message(trig_id)?
                            && trig_msg.thread_id == self.thread_id
                            && trig_msg.sequence > 0
                            && trig_msg.sequence < before_seq
                        {
                            before_seq = trig_msg.sequence;
                        }
                        let prior_id: Option<String> = db
                            .conn
                            .query_row(
                                "SELECT id FROM chat_messages \
                                 WHERE thread_id = ?1 AND sequence < ?2 \
                                   AND sender_kind != 'user' AND status = 'completed' \
                                 ORDER BY sequence DESC LIMIT 1",
                                rusqlite::params![self.thread_id, before_seq as i64],
                                |r| r.get(0),
                            )
                            .ok();
                        if let Some(pid) = prior_id
                            && let Some(mut prior_msg) = db.get_chat_message(&pid)?
                        {
                            let (changed, orch_res) = if !normalized.is_empty() {
                                let apply_res =
                                    super::orchestration::apply_normalized_events_in_tx(
                                        db,
                                        self.thread_id,
                                        &mut prior_msg,
                                        Some(self.acp_session_id),
                                        normalized,
                                        now_ms,
                                        &mut next_id,
                                    )?;
                                (apply_res.msg_changed, Some(apply_res))
                            } else {
                                let is_first_attach =
                                    prev_attached_id.as_deref() != Some(prior_msg.id.as_str());
                                let update_kind = update_params
                                    .update
                                    .get("sessionUpdate")
                                    .or_else(|| update_params.update.get("session_update"))
                                    .or_else(|| update_params.update.get("type"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let is_text_update = matches!(
                                    update_kind,
                                    "agent_message_chunk" | "text_delta" | "text" | ""
                                );
                                let added_sep = if is_first_attach
                                    && is_text_update
                                    && let Some(ChatContentPart::Text { text }) =
                                        prior_msg.parts.last_mut()
                                    && !text.is_empty()
                                    && !text.ends_with('\n')
                                {
                                    text.push_str("\n\n");
                                    true
                                } else {
                                    false
                                };
                                let patch = apply_session_update_to_parts_with_options(
                                    &prior_msg.id,
                                    &mut prior_msg.parts,
                                    &update_params.update,
                                    now_ms,
                                    false,
                                );
                                if patch.is_none()
                                    && added_sep
                                    && let Some(ChatContentPart::Text { text }) =
                                        prior_msg.parts.last_mut()
                                    && text.ends_with("\n\n")
                                {
                                    let new_len = text.len().saturating_sub(2);
                                    text.truncate(new_len);
                                }
                                (patch.is_some(), None)
                            };
                            if !changed {
                                return Ok(IdleUpdateDbResult::NoOp);
                            }
                            prior_msg.updated_at =
                                prior_msg.updated_at.saturating_add(1).max(now_ms);
                            db.update_chat_message(&prior_msg)?;
                            return Ok(IdleUpdateDbResult::AttachedToPriorCompleted {
                                msg: prior_msg,
                                orch_res,
                            });
                        }
                    }

                    let sender_kind = if self.bot_id.is_some() {
                        ChatSenderKind::Bot
                    } else {
                        ChatSenderKind::Agent
                    };
                    let sender_id = self.bot_id.unwrap_or(self.profile_id).to_owned();
                    let msg_id = format!("msg-{}", next_id());
                    let new_msg = ChatMessage {
                        id: msg_id.clone(),
                        thread_id: self.thread_id.to_owned(),
                        sequence: 0,
                        client_request_key: None,
                        sender_kind,
                        sender_id,
                        profile_id: Some(self.profile_id.to_owned()),
                        external_sender: None,
                        parts: Vec::new(),
                        status: ChatMessageStatus::Streaming,
                        created_at: now_ms,
                        updated_at: now_ms,
                    };
                    let (mut msg, _) = db.append_chat_message(&new_msg)?;
                    let orch_res = if !normalized.is_empty() {
                        let apply_res = super::orchestration::apply_normalized_events_in_tx(
                            db,
                            self.thread_id,
                            &mut msg,
                            Some(self.acp_session_id),
                            normalized,
                            now_ms,
                            &mut next_id,
                        )?;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        Some(apply_res)
                    } else {
                        let _ = apply_session_update_to_parts_with_options(
                            &msg.id,
                            &mut msg.parts,
                            &update_params.update,
                            now_ms,
                            false,
                        );
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        None
                    };
                    Ok(IdleUpdateDbResult::CreatedNewAsync { msg, orch_res })
                })
                .unwrap_or(IdleUpdateDbResult::NoOp)
        };

        match db_res {
            IdleUpdateDbResult::NoOp => {}
            IdleUpdateDbResult::ExistingOwnerUpdated {
                owner_msg,
                orch_res,
            } => {
                if let Some(ref owner) = owner_msg {
                    server.emit_chat_delta(self.thread_id, owner);
                }
                for extra_msg in &orch_res.extra_updated_messages {
                    server.emit_chat_delta(self.thread_id, extra_msg);
                }
                if orch_res.touched_swarm_id.is_some() || orch_res.touched_run_id.is_some() {
                    let touched_swarm = orch_res.touched_swarm_id.is_some();
                    server.emit_orchestration_delta(
                        self.thread_id,
                        orch_res.touched_swarm_id,
                        orch_res.touched_run_id,
                        orch_res.board_head_seq,
                    );
                    server.emit("chat", None);
                    if touched_swarm {
                        let _ = server.poll_swarm_observations(self.thread_id);
                    }
                }
            }
            IdleUpdateDbResult::AttachedToPriorCompleted { msg, orch_res } => {
                if let Some(slot) = attached_completed_msg_id {
                    *slot = Some(msg.id.clone());
                }
                server.emit_chat_delta(self.thread_id, &msg);
                server.emit("chat", None);
                if let Some(res) = orch_res {
                    for extra_msg in &res.extra_updated_messages {
                        server.emit_chat_delta(self.thread_id, extra_msg);
                    }
                    if res.touched_swarm_id.is_some() || res.touched_run_id.is_some() {
                        let touched_swarm = res.touched_swarm_id.is_some();
                        server.emit_orchestration_delta(
                            self.thread_id,
                            res.touched_swarm_id,
                            res.touched_run_id,
                            res.board_head_seq,
                        );
                        if touched_swarm {
                            let _ = server.poll_swarm_observations(self.thread_id);
                        }
                    }
                }
            }
            IdleUpdateDbResult::CreatedNewAsync { msg, orch_res } => {
                if let Some((call_id, canon)) = agy_folded_entry {
                    server
                        .acp_runtime
                        .folded_swarm_tool_calls
                        .lock()
                        .unwrap()
                        .entry(msg.id.clone())
                        .or_default()
                        .insert(call_id, canon);
                }

                let still_live = if let Some(slot) = flush_async_msg {
                    *slot = Some(msg.id.clone());
                    true
                } else {
                    let mut live_map = server.acp_runtime.live_sessions.lock().unwrap();
                    if let Some(live) = live_map.get_mut(self.thread_id)
                        && live.acp_session_id == self.acp_session_id
                        && !live.phase.has_active_turn()
                    {
                        let _ = live.phase.transition(AgentEvent::AsyncMessageOpened {
                            msg_id: msg.id.clone(),
                        });
                        live.last_async_activity_ms = now_ms;
                        true
                    } else {
                        false
                    }
                };

                server.emit_chat_delta(self.thread_id, &msg);
                server.emit("chat", None);
                if let Some(res) = orch_res {
                    for extra_msg in &res.extra_updated_messages {
                        server.emit_chat_delta(self.thread_id, extra_msg);
                    }
                    if res.touched_swarm_id.is_some() || res.touched_run_id.is_some() {
                        let touched_swarm = res.touched_swarm_id.is_some();
                        server.emit_orchestration_delta(
                            self.thread_id,
                            res.touched_swarm_id,
                            res.touched_run_id,
                            res.board_head_seq,
                        );
                        if touched_swarm {
                            let _ = server.poll_swarm_observations(self.thread_id);
                        }
                    }
                }
                if !still_live {
                    server.finalize_async_acp_message(AsyncMessageFinalize {
                        msg_id: &msg.id,
                        thread_id: self.thread_id,
                        acp_session_id: self.acp_session_id,
                        backend_kind: self.backend_kind,
                        msg_status: ChatMessageStatus::Completed,
                        target_sess_state: None,
                        error: None,
                    });
                } else {
                    server.wake_runtime();
                }
            }
        }
    }

    fn ensure_async_message(
        &self,
        server: &AppServer,
        flush_async_msg: Option<&mut Option<String>>,
    ) -> Option<String> {
        let is_flushing = flush_async_msg.is_some();
        let existing = if let Some(slot) = flush_async_msg.as_deref() {
            let live_map = server.acp_runtime.live_sessions.lock().unwrap();
            if !live_map.contains_key(self.thread_id) {
                return None;
            }
            slot.clone()
        } else {
            let live_map = server.acp_runtime.live_sessions.lock().unwrap();
            let live = live_map.get(self.thread_id)?;
            if live.acp_session_id != self.acp_session_id || live.phase.has_active_turn() {
                return None;
            }
            live.phase.async_msg_id().map(str::to_owned)
        };
        if let Some(mid) = existing {
            let still_streaming = server
                .store
                .lock()
                .unwrap()
                .db()
                .get_chat_message(&mid)
                .ok()
                .flatten()
                .is_some_and(|m| m.status == ChatMessageStatus::Streaming);
            if still_streaming {
                return Some(mid);
            }
        }
        // Never allocate a new idle async message at `seq > U2.sequence` once a new turn has
        // already been queued on `thread_id` (Bug #2 immutable sequence order).
        if is_flushing || server.acp_runtime.has_active_turn(self.thread_id) {
            return None;
        }

        let now_ms = server.now_ms();
        let sender_kind = if self.bot_id.is_some() {
            ChatSenderKind::Bot
        } else {
            ChatSenderKind::Agent
        };
        let sender_id = self.bot_id.unwrap_or(self.profile_id).to_owned();
        let new_msg = ChatMessage {
            id: format!("msg-{}", server.next_id()),
            thread_id: self.thread_id.to_owned(),
            sequence: 0,
            client_request_key: None,
            sender_kind,
            sender_id,
            profile_id: Some(self.profile_id.to_owned()),
            external_sender: None,
            parts: Vec::new(),
            status: ChatMessageStatus::Streaming,
            created_at: now_ms,
            updated_at: now_ms,
        };
        let inserted = server
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| {
                if db.get_chat_thread(self.thread_id)?.is_none() {
                    return Ok(None);
                }
                let (msg, _) = db.append_chat_message(&new_msg)?;
                Ok(Some(msg))
            })
            .ok()
            .flatten()?;

        let still_live = if let Some(slot) = flush_async_msg {
            *slot = Some(inserted.id.clone());
            true
        } else {
            let mut live_map = server.acp_runtime.live_sessions.lock().unwrap();
            if let Some(live) = live_map.get_mut(self.thread_id)
                && live.acp_session_id == self.acp_session_id
                && !live.phase.has_active_turn()
            {
                let _ = live.phase.transition(AgentEvent::AsyncMessageOpened {
                    msg_id: inserted.id.clone(),
                });
                live.last_async_activity_ms = now_ms;
                true
            } else {
                false
            }
        };
        server.emit_chat_delta(self.thread_id, &inserted);
        if !still_live {
            server.finalize_async_acp_message(AsyncMessageFinalize {
                msg_id: &inserted.id,
                thread_id: self.thread_id,
                acp_session_id: self.acp_session_id,
                backend_kind: self.backend_kind,
                msg_status: ChatMessageStatus::Completed,
                target_sess_state: None,
                error: None,
            });
            return None;
        }
        server.wake_runtime();
        Some(inserted.id)
    }
}

/// Finalizes `old_msg` (`Completed` if non-empty, `Interrupted` if empty so zero empty
/// `Completed` ghost row is ever persisted) and appends a fresh `Streaming` assistant
/// message at the next thread sequence (`strictly > steer_user.sequence`).
fn rotate_streaming_message_in_tx(
    db: canban_storage::Db<'_>,
    old_msg: &mut ChatMessage,
    now_ms: u64,
    next_id: &mut impl FnMut() -> String,
) -> Result<(ChatMessage, ChatMessage)> {
    old_msg.status = if !old_msg.parts.is_empty() {
        ChatMessageStatus::Completed
    } else {
        ChatMessageStatus::Interrupted
    };
    old_msg.updated_at = now_ms;
    db.update_chat_message(old_msg)?;
    let finalized_old = old_msg.clone();
    let new_msg = ChatMessage {
        id: format!("msg-{}", next_id()),
        thread_id: old_msg.thread_id.clone(),
        sequence: 0,
        client_request_key: None,
        sender_kind: old_msg.sender_kind,
        sender_id: old_msg.sender_id.clone(),
        profile_id: old_msg.profile_id.clone(),
        external_sender: None,
        parts: Vec::new(),
        status: ChatMessageStatus::Streaming,
        created_at: now_ms,
        updated_at: now_ms,
    };
    let (saved_new, _) = db.append_chat_message(&new_msg)?;
    Ok((finalized_old, saved_new))
}

/// Returns `true` when `update` is a `tool_call_update` targeting an existing
/// `ChatContentPart::ToolCall` already present on `parts`, so a post-boundary completion
/// update for a pre-steer tool updates that tool in-place instead of splitting/duplicating
/// it onto a rotated message.
fn updates_existing_tool_call_on_msg(update: &Value, parts: &[ChatContentPart]) -> bool {
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("kind"))
        .or_else(|| update.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind != "tool_call_update" {
        return false;
    }
    let Some(call_id) = update
        .get("toolCallId")
        .or_else(|| update.get("tool_call_id"))
        .or_else(|| update.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    parts
        .iter()
        .any(|p| matches!(p, ChatContentPart::ToolCall { id, .. } if id == call_id))
}

/// Rotates the active streaming assistant message if `pending_steer_rotate` is armed before
/// attaching a post-steer `PermissionRequest` or `ProtocolError` system note.
fn maybe_rotate_active_turn_message(
    server: &AppServer,
    msg_id_cell: &Arc<Mutex<String>>,
    pending_steer_rotate: &mut bool,
    cancel: &TurnCancelToken,
    thread_id: &str,
) {
    if !*pending_steer_rotate {
        return;
    }
    if cancel.is_cancelled() {
        *pending_steer_rotate = false;
        return;
    }
    let now_ms = server.now_ms();
    let mut next_id = || server.next_id();
    let rotated = {
        let mut store = server.store.lock().unwrap();
        if cancel.is_cancelled() {
            *pending_steer_rotate = false;
            None
        } else {
            let old_msg_id = msg_id_cell
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let res = store.write_silent(|db| {
                let Some(mut old_msg) = db.get_chat_message(&old_msg_id)? else {
                    return Ok(None);
                };
                if old_msg.status != ChatMessageStatus::Streaming {
                    return Ok(None);
                }
                rotate_streaming_message_in_tx(db, &mut old_msg, now_ms, &mut next_id).map(Some)
            });
            match res {
                Ok(Some((old_msg, new_msg))) => {
                    server.acp_runtime.commit_turn_message_rotation(
                        thread_id,
                        msg_id_cell,
                        &old_msg.id,
                        &new_msg.id,
                    );
                    *pending_steer_rotate = false;
                    Some((old_msg, new_msg))
                }
                _ => None,
            }
        }
    };
    if let Some((old_msg, new_msg)) = rotated {
        server.migrate_channel_reply_target_on_rotate(thread_id, &old_msg, &new_msg.id);
        // Emit the new `Streaming` message before the finalized old message so UI streaming
        // indicators and queue auto-drain never flicker across native steer rotation.
        if !cancel.is_cancelled() {
            server.emit_chat_delta(thread_id, &new_msg);
        }
        server.emit_chat_delta(thread_id, &old_msg);
        server.emit("chat", None);
    }
}

impl IdleSessionTarget<'_> {
    fn apply_session_update(
        &self,
        server: &AppServer,
        mut dest: UpdateDestination<'_>,
        update_params: &AcpSessionUpdateParams,
    ) -> SessionUpdateOutcome {
        let thread_id = self.thread_id;
        let acp_session_id = self.acp_session_id;
        let backend_kind = self.backend_kind;

        if server.maybe_handle_usage_update_frame(
            thread_id,
            acp_session_id,
            backend_kind,
            update_params,
        ) {
            return SessionUpdateOutcome::NoOp;
        }
        let now_ms = server.now_ms();
        let agy_folded_entry = if backend_kind == AcpBackendKind::Agy {
            update_params
                .update
                .get("toolCallId")
                .or_else(|| update_params.update.get("tool_call_id"))
                .or_else(|| update_params.update.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|call_id| {
                    let raw_name = update_params
                        .update
                        .get("title")
                        .or_else(|| update_params.update.get("name"))
                        .and_then(Value::as_str)?;
                    let canon = canban_acp::canonical_agy_swarm_tool_name(raw_name)?;
                    Some((call_id.to_owned(), canon.to_owned()))
                })
        } else {
            None
        };
        let mut next_id = || server.next_id();

        let (outcome, patch_opt, full_msg_opt, orch_res, rotated) = {
            let mut store = server.store.lock().unwrap();
            let (cur_msg_id, should_rotate) = match &mut dest {
                UpdateDestination::ActiveTurn {
                    msg_id_cell,
                    pending_steer_rotate,
                    cancel,
                } => {
                    if cancel.is_cancelled() {
                        **pending_steer_rotate = false;
                    }
                    let id = msg_id_cell
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    (id, **pending_steer_rotate && !cancel.is_cancelled())
                }
                UpdateDestination::IdleAsync { msg_id } => ((*msg_id).to_owned(), false),
            };
            let folded_map = if backend_kind == AcpBackendKind::Agy {
                let mut guard = server.acp_runtime.folded_swarm_tool_calls.lock().unwrap();
                if let Some((ref call_id, ref canon)) = agy_folded_entry {
                    guard
                        .entry(cur_msg_id.clone())
                        .or_default()
                        .insert(call_id.clone(), canon.clone());
                }
                guard.get(&cur_msg_id).cloned().unwrap_or_default()
            } else {
                BTreeMap::new()
            };
            let tx_res = store.write_silent(|db| {
                let Some(mut msg) = db.get_chat_message(&cur_msg_id)? else {
                    return Ok((SessionUpdateOutcome::NotStreaming, None, None, None, None));
                };
                if msg.status != ChatMessageStatus::Streaming {
                    return Ok((SessionUpdateOutcome::NotStreaming, None, None, None, None));
                }

                let parent_provider_sid = db
                    .get_acp_session(acp_session_id)?
                    .and_then(|s| s.provider_session_id);
                let thread_swarms = db.list_swarm_groups_for_thread(thread_id)?;
                let active_swarm_ref = thread_swarms
                    .iter()
                    .rev()
                    .find(|s| s.status.is_active())
                    .map(|s| s.provider_swarm_ref.clone());
                let norm_ctx = canban_acp::NormalizeContext::for_backend(backend_kind)
                    .with_folded_tool_names(folded_map.clone())
                    .with_active_swarm_ref(active_swarm_ref)
                    .with_parent_session_id(parent_provider_sid.clone());

                let thread_runs = db.list_agent_runs(thread_id, None, None, true)?;
                let known_keys =
                    collect_child_run_keys(thread_runs, parent_provider_sid.as_deref());
                let normalized = canban_acp::normalize_session_update(
                    &norm_ctx,
                    update_params,
                    &known_keys,
                    now_ms,
                );
                if !normalized.is_empty() {
                    if should_rotate {
                        // Do not rotate onto an empty assistant message when every normalized
                        // event only updates an already-known pre-steer swarm or standalone
                        // subagent run; keep `pending_steer_rotate` armed for actual post-steer
                        // content or newly spawned orchestration.
                        let targets_existing_orchestration_only =
                            normalized.iter().all(|ev| match ev {
                                canban_acp::AcpNormalizedEvent::SwarmUpsert {
                                    swarm_ref, ..
                                }
                                | canban_acp::AcpNormalizedEvent::SwarmBoardPost {
                                    swarm_ref,
                                    ..
                                } => thread_swarms
                                    .iter()
                                    .any(|sw| sw.provider_swarm_ref == *swarm_ref),
                                canban_acp::AcpNormalizedEvent::AgentRunUpsert {
                                    key,
                                    swarm_ref,
                                    child_session_id,
                                    ..
                                } => {
                                    known_keys.contains(key)
                                        || child_session_id
                                            .as_deref()
                                            .is_some_and(|cs| known_keys.contains(cs))
                                        || swarm_ref.as_deref().is_some_and(|sr| {
                                            thread_swarms
                                                .iter()
                                                .any(|sw| sw.provider_swarm_ref == sr)
                                        })
                                }
                                canban_acp::AcpNormalizedEvent::AgentRunStep {
                                    run_key, ..
                                } => known_keys.contains(run_key),
                            });
                        if !targets_existing_orchestration_only {
                            let (finalized_old, mut new_msg) =
                                rotate_streaming_message_in_tx(db, &mut msg, now_ms, &mut next_id)?;
                            let apply_res = super::orchestration::apply_normalized_events_in_tx(
                                db,
                                thread_id,
                                &mut new_msg,
                                Some(acp_session_id),
                                normalized,
                                now_ms,
                                &mut next_id,
                            )?;
                            if apply_res.msg_changed {
                                new_msg.updated_at = now_ms;
                                db.update_chat_message(&new_msg)?;
                            }
                            return Ok((
                                SessionUpdateOutcome::Applied,
                                None,
                                Some(new_msg.clone()),
                                Some(apply_res),
                                Some((finalized_old, new_msg)),
                            ));
                        }
                    }
                    let apply_res = super::orchestration::apply_normalized_events_in_tx(
                        db,
                        thread_id,
                        &mut msg,
                        Some(acp_session_id),
                        normalized,
                        now_ms,
                        &mut next_id,
                    )?;
                    let updated_msg = if apply_res.msg_changed {
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        Some(msg)
                    } else {
                        None
                    };
                    return Ok((
                        SessionUpdateOutcome::Applied,
                        None,
                        updated_msg,
                        Some(apply_res),
                        None,
                    ));
                }

                if should_rotate
                    && !updates_existing_tool_call_on_msg(&update_params.update, &msg.parts)
                {
                    // Only rotate onto a fresh post-steer assistant message when the update
                    // produces actual visible/structured parts (ignoring `usage_update` or
                    // no-op frames so zero empty ghost message is ever created, and updating
                    // pre-steer `ToolCall`s in-place on `msg` without splitting them).
                    let mut probe_parts = Vec::new();
                    if apply_session_update_to_parts_with_options(
                        "__probe__",
                        &mut probe_parts,
                        &update_params.update,
                        now_ms,
                        false,
                    )
                    .is_none()
                    {
                        return Ok((SessionUpdateOutcome::NoOp, None, None, None, None));
                    }
                    let (finalized_old, mut new_msg) =
                        rotate_streaming_message_in_tx(db, &mut msg, now_ms, &mut next_id)?;
                    let _ = apply_session_update_to_parts_with_options(
                        &new_msg.id,
                        &mut new_msg.parts,
                        &update_params.update,
                        now_ms,
                        false,
                    );
                    new_msg.updated_at = now_ms;
                    db.update_chat_message(&new_msg)?;
                    return Ok((
                        SessionUpdateOutcome::Applied,
                        None,
                        Some(new_msg.clone()),
                        None,
                        Some((finalized_old, new_msg)),
                    ));
                }

                // `normalize_session_update` above is authoritative for subagent/swarm
                // classification (including `pi` capability gating), so disable legacy
                // subagent heuristics on fallback.
                if let Some(patch) = apply_session_update_to_parts_with_options(
                    &cur_msg_id,
                    &mut msg.parts,
                    &update_params.update,
                    now_ms,
                    false,
                ) {
                    msg.updated_at = now_ms;
                    db.update_chat_message(&msg)?;
                    Ok((SessionUpdateOutcome::Applied, Some(patch), None, None, None))
                } else {
                    Ok((SessionUpdateOutcome::NoOp, None, None, None, None))
                }
            });
            match tx_res {
                Ok((outcome, patch_opt, full_msg_opt, orch_res, rotated)) => {
                    if let Some((ref old_msg, ref new_msg)) = rotated
                        && let UpdateDestination::ActiveTurn {
                            msg_id_cell,
                            pending_steer_rotate,
                            ..
                        } = &mut dest
                    {
                        // Commit in-memory rotation STILL HOLDING `store.lock()` so no
                        // concurrent turn settlement, guard drop, or fallback can observe
                        // a half-rotated state.
                        server.acp_runtime.commit_turn_message_rotation(
                            thread_id,
                            msg_id_cell,
                            &old_msg.id,
                            &new_msg.id,
                        );
                        **pending_steer_rotate = false;
                    }
                    (outcome, patch_opt, full_msg_opt, orch_res, rotated)
                }
                Err(_) => (SessionUpdateOutcome::NoOp, None, None, None, None),
            }
        };

        if let Some((ref old_msg, ref new_msg)) = rotated {
            server.migrate_channel_reply_target_on_rotate(thread_id, old_msg, &new_msg.id);
            // Emit the newly created `Streaming` message (with first post-steer content already
            // populated) BEFORE the finalized superseded message so Desktop/Mobile UI streaming
            // state and queue auto-drain never flicker across native steer rotation.
            let is_cancelled = matches!(
                dest,
                UpdateDestination::ActiveTurn { cancel, .. } if cancel.is_cancelled()
            );
            if !is_cancelled {
                server.emit_chat_delta(thread_id, new_msg);
            }
            server.emit_chat_delta(thread_id, old_msg);
            server.emit("chat", None);
        } else if let Some(patch) = patch_opt {
            server.emit_chat_delta_patch(thread_id, &patch);
        } else if let Some(msg) = full_msg_opt {
            server.emit_chat_delta(thread_id, &msg);
        }
        if let Some(res) = orch_res {
            for extra_msg in &res.extra_updated_messages {
                if rotated.as_ref().is_none_or(|(old_m, new_m)| {
                    extra_msg.id != old_m.id && extra_msg.id != new_m.id
                }) {
                    server.emit_chat_delta(thread_id, extra_msg);
                }
            }
            if res.touched_swarm_id.is_some() || res.touched_run_id.is_some() {
                let touched_swarm = res.touched_swarm_id.is_some();
                server.emit_orchestration_delta(
                    thread_id,
                    res.touched_swarm_id,
                    res.touched_run_id,
                    res.board_head_seq,
                );
                server.emit("chat", None);
                if touched_swarm {
                    let _ = server.poll_swarm_observations(thread_id);
                }
            }
        }
        outcome
    }
}

impl PumpSessionContext {
    fn handle_permission_request(
        &self,
        server: &AppServer,
        origin: PermissionOrigin<'_>,
        perm_req: AcpPermissionRequest,
    ) {
        let (msg_id, cancel, is_idle_async) = match origin {
            PermissionOrigin::ActiveTurn { msg_id, cancel } => (msg_id, cancel, false),
            PermissionOrigin::IdleAsync { msg_id, cancel } => (msg_id, cancel, true),
        };
        let acp_session_id = self.acp_session_id.as_str();
        let thread = &self.thread;
        let bot_id = self.bot_id.as_deref();
        let source_trust = self.source_trust;

        if cancel.is_cancelled() {
            return;
        }
        let now_ms = server.now_ms();
        let action_id = format!("act-{}", server.next_id());
        let title = perm_req
            .params
            .tool_call
            .get("title")
            .or_else(|| perm_req.params.tool_call.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Permission required".to_owned());
        let body = extract_permission_body(&perm_req.params.tool_call, &title);

        let options_card: Vec<ActionCardOption> = perm_req
            .params
            .options
            .iter()
            .map(|o| {
                let style = match o.kind.as_str() {
                    "allow_once" => "primary",
                    "allow_always" => "secondary",
                    "reject_once" | "reject_always" => "danger",
                    _ => "secondary",
                };
                ActionCardOption {
                    id: o.option_id.clone(),
                    label: o.name.clone(),
                    style: Some(style.to_owned()),
                }
            })
            .collect();

        let resource_ref = match &thread.owner {
            canban_bots::ThreadOwner::Bot { .. } => None,
            canban_bots::ThreadOwner::Resource(r) => Some(r.clone()),
        };

        let payload = json!({
            "acp_request_id": perm_req.id,
            "session_id": perm_req.params.session_id,
            "tool_call": perm_req.params.tool_call,
            "options": perm_req.params.options,
        });

        let pending = PendingAction {
            id: action_id.clone(),
            host_id: "local".to_owned(),
            kind: "permission".to_owned(),
            status: PendingActionStatus::Open,
            thread_id: thread.id.clone(),
            message_id: Some(msg_id.to_owned()),
            bot_id: bot_id.map(str::to_owned),
            scope_id: thread.scope_id.clone(),
            resource_ref: resource_ref.clone(),
            acp_session_id: Some(acp_session_id.to_owned()),
            source_trust,
            title: title.clone(),
            payload: payload.clone(),
            expires_at: None,
            created_at: now_ms,
            resolved_at: None,
            resolved_by: None,
            resolution_request_key: None,
            resolution: None,
            host_offline: false,
        };

        // Persist PendingAction BEFORE pausing/registering the responder so crash recovery
        // always observes durable state.
        let perm_correlation = canban_acp::extract_permission_parent_correlation(&perm_req.params);
        let (updated_msg, correlated_run_delta) = {
            let mut store = server.store.lock().unwrap();
            store
                .write_topic("chat", |db| {
                    if cancel.is_cancelled() {
                        return Ok((None, None));
                    }
                    let Some(mut msg) = db.get_chat_message(msg_id)? else {
                        return Ok((None, None));
                    };
                    if msg.status != ChatMessageStatus::Streaming {
                        return Ok((None, None));
                    }
                    if let Some(mut sess) = db.get_acp_session(acp_session_id)? {
                        if is_idle_async && sess.state == AcpSessionState::Starting {
                            return Ok((None, None));
                        }
                        sess.state = AcpSessionState::WaitingPermission;
                        sess.updated_at = now_ms;
                        db.save_acp_session(&sess)?;
                    }
                    db.save_pending_action(&pending)?;
                    msg.parts.push(ChatContentPart::ActionCard(ActionCard {
                        action_id: action_id.clone(),
                        kind: "permission".to_owned(),
                        title,
                        body,
                        status: "open".to_owned(),
                        options: options_card,
                        resource_ref,
                        payload,
                    }));
                    let correlated = if let Some(ref corr) = perm_correlation {
                        super::orchestration::correlate_permission_to_agent_run_in_tx(
                            db, &thread.id, &mut msg, corr, &action_id, now_ms,
                        )?
                    } else {
                        None
                    };
                    msg.updated_at = now_ms;
                    db.update_chat_message(&msg)?;
                    Ok((Some(msg), correlated))
                })
                .unwrap_or((None, None))
        };

        let Some(msg) = updated_msg else {
            if is_idle_async {
                server.cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
            }
            return;
        };

        server
            .acp_runtime
            .pending_permissions
            .lock()
            .unwrap()
            .insert(
                action_id,
                Arc::new(PendingPermissionEntry {
                    acp_session_id: acp_session_id.to_owned(),
                    thread_id: thread.id.clone(),
                    message_id: msg_id.to_owned(),
                    responder: Arc::new(perm_req.responder),
                    options: perm_req.params.options,
                }),
            );

        server.emit_chat_delta(&thread.id, &msg);
        if let Some((swarm_id, run_id)) = correlated_run_delta {
            server.emit_orchestration_delta(&thread.id, swarm_id, Some(run_id), None);
        }
        server.dispatch_web_push(WebPushMessage {
            title: "Action required".to_owned(),
            body: pending.title.clone(),
            url: crate::web_push::build_deep_link(&[
                ("thread", &thread.id),
                ("action", &pending.id),
            ]),
            tag: Some(format!("action:{}", pending.id)),
        });
    }
}

impl AppServer {
    /// Synchronously drains any already-buffered idle ACP events for `thread_id` before
    /// persisting a new user/assistant turn (`U2`/`A2`), without blocking or `.await`ing
    /// (safe on single-threaded Tokio runtimes).
    pub(crate) fn flush_buffered_idle_events_before_turn(&self, thread_id: &str) {
        let canonical_tid = bots::canonical_thread_id(thread_id);
        let idle_snapshot = {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            live_map.get(canonical_tid).and_then(|live| {
                if !live.phase.has_active_turn()
                    && !live.phase.is_dead()
                    && live.closed_reason.is_none()
                {
                    Some((
                        Arc::clone(&live.session),
                        live.acp_session_id.clone(),
                        live.backend_kind,
                        live.profile_id.clone(),
                        live.bot_id.clone(),
                        live.cwd.clone(),
                        live.pump.is_unsolicited_idle_suppressed(),
                    ))
                } else {
                    None
                }
            })
        };
        let Some((
            session,
            acp_session_id,
            backend_kind,
            profile_id,
            bot_id,
            cwd,
            suppress_unsolicited,
        )) = idle_snapshot
        else {
            return;
        };
        let idle_target = IdleSessionTarget {
            thread_id: canonical_tid,
            acp_session_id: &acp_session_id,
            backend_kind,
            profile_id: &profile_id,
            bot_id: bot_id.as_deref(),
            cwd: &cwd,
        };
        while let Some(ev) = session.try_next_event() {
            match ev {
                AcpEvent::SessionUpdate(update) => {
                    if suppress_unsolicited {
                        let _ = self.maybe_record_available_commands(
                            bot_id.as_deref(),
                            backend_kind,
                            Some(&cwd),
                            &update.update,
                        );
                    } else {
                        idle_target.handle_session_update(self, None, None, &update);
                    }
                }
                AcpEvent::Closed { reason } => {
                    let reason = reason.unwrap_or_else(|| "Agent session closed".to_owned());
                    handle_idle_or_parked_close(self, canonical_tid, &acp_session_id, reason);
                    break;
                }
                AcpEvent::PermissionRequest(perm_req) => {
                    self.cancel_permission_responders(vec![Arc::new(perm_req.responder)]);
                }
                AcpEvent::ProtocolError { .. }
                | AcpEvent::Notification { .. }
                | AcpEvent::SteerBoundary => {}
            }
        }
    }

    pub(crate) fn finalize_async_acp_message(&self, spec: AsyncMessageFinalize<'_>) {
        let AsyncMessageFinalize {
            msg_id,
            thread_id,
            acp_session_id,
            backend_kind,
            msg_status,
            target_sess_state,
            error,
        } = spec;

        if msg_status == ChatMessageStatus::Completed && backend_kind == AcpBackendKind::Agy {
            let _ = self.poll_swarm_observations(thread_id);
        }
        self.acp_runtime
            .folded_swarm_tool_calls
            .lock()
            .unwrap()
            .remove(msg_id);
        let cancelled_responders: Vec<Arc<PermissionResponder>> = {
            // Strict lock order: `active_turns -> pending_permissions`.
            let active_turn_present = self
                .acp_runtime
                .active_turns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(thread_id);
            let mut perms = self
                .acp_runtime
                .pending_permissions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            perms.retain(|_, v| {
                if v.message_id == msg_id
                    || (!active_turn_present
                        && matches!(
                            target_sess_state,
                            Some(AcpSessionState::Closed | AcpSessionState::Failed)
                        )
                        && v.acp_session_id == acp_session_id)
                {
                    out.push(Arc::clone(&v.responder));
                    false
                } else {
                    true
                }
            });
            out
        };
        let now_ms = self.now_ms();
        let (final_msg, orch_reconciled, orch_updated_msgs) = {
            let mut store = self.store.lock().unwrap();
            store
                .write_topic("chat", |db| {
                    let mut finalized = None;
                    if let Some(mut msg) = db.get_chat_message(msg_id)?
                        && msg.status == ChatMessageStatus::Streaming
                    {
                        // Supersede any still-open permission actions specifically bound to this
                        // async wakeup message and sync their inline ActionCard statuses.
                        let _ = db.conn.execute(
                            "UPDATE pending_actions SET status = 'superseded', resolved_at = ?1 \
                             WHERE status = 'open' AND kind = 'permission' AND message_id = ?2",
                            rusqlite::params![now_ms as i64, msg_id],
                        )?;
                        for part in &mut msg.parts {
                            if let ChatContentPart::ActionCard(card) = part
                                && card.status == "open"
                            {
                                card.status = "superseded".to_owned();
                            }
                        }
                        if msg_status == ChatMessageStatus::Failed
                            && msg.parts.is_empty()
                            && let Some(ref err_text) = error
                            && !err_text.trim().is_empty()
                        {
                            msg.parts.push(ChatContentPart::Text {
                                text: err_text.trim().to_owned(),
                            });
                        }
                        msg.status = msg_status;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        finalized = Some(msg);
                    }
                    if let Some(new_state) = target_sess_state
                        && let Some(mut sess) = db.get_acp_session(acp_session_id)?
                    {
                        let should_update = match new_state {
                            AcpSessionState::Idle => {
                                sess.state != AcpSessionState::Starting
                                    && sess.state != AcpSessionState::Closed
                            }
                            AcpSessionState::Closed => {
                                sess.state != AcpSessionState::Starting
                                    && sess.state != AcpSessionState::Closed
                            }
                            AcpSessionState::Failed => {
                                sess.state != AcpSessionState::Starting
                                    && sess.state != AcpSessionState::Closed
                            }
                            AcpSessionState::Interrupted => {
                                sess.state != AcpSessionState::Starting && sess.state.is_active()
                            }
                            _ => false,
                        };
                        if should_update {
                            sess.state = new_state;
                            if new_state == AcpSessionState::Failed {
                                sess.last_error = error.clone();
                            }
                            sess.updated_at = now_ms;
                            db.save_acp_session(&sess)?;
                        }
                    }
                    let (orch_count, orch_msgs) = if finalized.is_some() {
                        if msg_status == ChatMessageStatus::Completed {
                            db.settle_completed_turn_orchestration(
                                thread_id,
                                msg_id,
                                acp_session_id,
                                now_ms,
                            )?
                        } else if target_sess_state.is_some() {
                            let reason =
                                error.as_deref().unwrap_or("Async agent wakeup interrupted");
                            db.reconcile_orchestration_for_thread(
                                thread_id,
                                Some(acp_session_id),
                                now_ms,
                                reason,
                            )?
                        } else {
                            (0, Vec::new())
                        }
                    } else {
                        (0, Vec::new())
                    };
                    let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                    let refreshed = if let Some(msg) = finalized {
                        Some(db.get_chat_message(msg_id)?.unwrap_or(msg))
                    } else {
                        None
                    };
                    Ok((refreshed, orch_count, orch_msgs))
                })
                .unwrap_or((None, 0, Vec::new()))
        };
        self.cancel_permission_responders(cancelled_responders);
        if let Some(ref msg) = final_msg {
            self.emit_chat_delta(thread_id, msg);
            for extra in &orch_updated_msgs {
                if extra.id != msg.id {
                    self.emit_chat_delta(thread_id, extra);
                }
            }
            if orch_reconciled > 0 || !orch_updated_msgs.is_empty() {
                self.emit_orchestration_delta(thread_id, None, None, None);
            }
            if msg_status == ChatMessageStatus::Completed {
                self.deliver_channel_outbound_reply(thread_id, msg);
                let preview = msg
                    .preview_text(160)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Bot update completed".to_owned());
                self.dispatch_web_push(WebPushMessage {
                    title: "Bot reply".to_owned(),
                    body: preview,
                    url: crate::web_push::build_deep_link(&[("thread", thread_id)]),
                    tag: Some(format!("thread:{thread_id}")),
                });
            } else {
                self.clear_pending_channel_reply_target(&msg.id);
            }
        }
        self.wake_runtime();
    }

    /// Computes the earliest deterministic virtual-clock deadline (`ms`) at which an open idle
    /// async wakeup `ChatMessage` will become eligible for settlement in `AppServer::tick()`.
    pub(crate) fn idle_async_acp_settle_deadline(&self) -> Option<u64> {
        let candidates: Vec<(String, String, u64)> = {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            live_map
                .values()
                .filter_map(|live| {
                    if !live.phase.has_active_turn()
                        && let Some(mid) = live.phase.async_msg_id()
                    {
                        Some((
                            live.acp_session_id.clone(),
                            mid.to_owned(),
                            live.last_async_activity_ms,
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        };
        if candidates.is_empty() {
            return None;
        }
        let open_perm_sessions: std::collections::BTreeSet<String> = self
            .acp_runtime
            .pending_permissions
            .lock()
            .unwrap()
            .values()
            .map(|p| p.acp_session_id.clone())
            .collect();
        let store = self.store.lock().unwrap();
        let db = store.db();
        let mut earliest: Option<u64> = None;
        for (acp_session_id, msg_id, last_activity_ms) in candidates {
            if open_perm_sessions.contains(&acp_session_id) {
                continue;
            }
            let Ok(Some(msg)) = db.get_chat_message(&msg_id) else {
                continue;
            };
            if msg.status != ChatMessageStatus::Streaming || message_has_open_action_card(&msg) {
                continue;
            }
            let settle_ms = if message_has_running_tool_call(&msg) {
                IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS
            } else {
                IDLE_ASYNC_MSG_SETTLE_MS
            };
            let deadline = last_activity_ms.saturating_add(settle_ms);
            earliest = Some(earliest.map_or(deadline, |e| e.min(deadline)));
        }
        earliest
    }

    /// Deterministically settles open idle async wakeup `ChatMessage` rows whose warm ACP
    /// sessions have been quiescent for `IDLE_ASYNC_MSG_SETTLE_MS` (with no open permission
    /// actions and no still-running tool calls, or after `IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS`).
    /// Driven purely by `self.now_ms()` from `AppServer::tick()`.
    pub(crate) fn settle_idle_async_acp_messages(&self) -> Result<usize> {
        let now_ms = self.now_ms();
        let candidates: Vec<(String, String, AcpBackendKind, String, u64)> = {
            let live_map = self.acp_runtime.live_sessions.lock().unwrap();
            live_map
                .values()
                .filter_map(|live| {
                    if !live.phase.has_active_turn()
                        && let Some(mid) = live.phase.async_msg_id()
                    {
                        Some((
                            live.thread_id.clone(),
                            live.acp_session_id.clone(),
                            live.backend_kind,
                            mid.to_owned(),
                            live.last_async_activity_ms,
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        };
        if candidates.is_empty() {
            return Ok(0);
        }

        let mut settled = 0usize;
        for (thread_id, acp_session_id, backend_kind, async_msg_id, last_activity_ms) in candidates
        {
            if now_ms.saturating_sub(last_activity_ms) < IDLE_ASYNC_MSG_SETTLE_MS {
                continue;
            }
            let has_live_perm = self
                .acp_runtime
                .pending_permissions
                .lock()
                .unwrap()
                .values()
                .any(|p| p.acp_session_id == acp_session_id || p.message_id == async_msg_id);
            if has_live_perm {
                continue;
            }

            enum SettleInspect {
                ClearStale,
                Wait,
                Ready(u64),
            }

            let inspect = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                match db.get_chat_message(&async_msg_id)? {
                    None => SettleInspect::ClearStale,
                    Some(msg) if msg.status != ChatMessageStatus::Streaming => {
                        SettleInspect::ClearStale
                    }
                    Some(msg) if message_has_open_action_card(&msg) => SettleInspect::Wait,
                    Some(msg) => {
                        let has_db_open_perm = db
                            .list_pending_actions(Some(PendingActionStatus::Open), 200)?
                            .iter()
                            .any(|a| {
                                a.kind == "permission"
                                    && (a.message_id.as_deref() == Some(async_msg_id.as_str())
                                        || a.acp_session_id.as_deref()
                                            == Some(acp_session_id.as_str()))
                            });
                        if has_db_open_perm {
                            SettleInspect::Wait
                        } else if message_has_running_tool_call(&msg) {
                            SettleInspect::Ready(IDLE_ASYNC_MSG_RUNNING_TOOL_SETTLE_MS)
                        } else {
                            SettleInspect::Ready(IDLE_ASYNC_MSG_SETTLE_MS)
                        }
                    }
                }
            };

            let required_settle_ms = match inspect {
                SettleInspect::ClearStale => {
                    let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                    if let Some(live) = live_map.get_mut(&thread_id)
                        && live.acp_session_id == acp_session_id
                        && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                    {
                        let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
                    }
                    continue;
                }
                SettleInspect::Wait => continue,
                SettleInspect::Ready(ms) => ms,
            };

            if now_ms.saturating_sub(last_activity_ms) < required_settle_ms {
                continue;
            }

            let claimed = {
                let mut live_map = self.acp_runtime.live_sessions.lock().unwrap();
                if let Some(live) = live_map.get_mut(&thread_id)
                    && !live.phase.has_active_turn()
                    && live.acp_session_id == acp_session_id
                    && live.phase.async_msg_id() == Some(async_msg_id.as_str())
                    && now_ms.saturating_sub(live.last_async_activity_ms) >= required_settle_ms
                {
                    let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
                    true
                } else {
                    false
                }
            };
            if !claimed {
                continue;
            }

            self.finalize_async_acp_message(AsyncMessageFinalize {
                msg_id: &async_msg_id,
                thread_id: &thread_id,
                acp_session_id: &acp_session_id,
                backend_kind,
                msg_status: ChatMessageStatus::Completed,
                target_sess_state: Some(AcpSessionState::Idle),
                error: None,
            });
            settled += 1;
        }
        Ok(settled)
    }

    fn append_system_note_to_message(&self, msg_id: &str, thread_id: &str, note: &str) {
        let now_ms = self.now_ms();
        let updated = {
            let mut store = self.store.lock().unwrap();
            store
                .write_silent(|db| {
                    let Some(mut msg) = db.get_chat_message(msg_id)? else {
                        return Ok(None);
                    };
                    if msg.status != ChatMessageStatus::Streaming {
                        return Ok(None);
                    }
                    msg.parts.push(ChatContentPart::Text {
                        text: format!("\n[{note}]"),
                    });
                    msg.updated_at = now_ms;
                    db.update_chat_message(&msg)?;
                    Ok(Some(msg))
                })
                .ok()
                .flatten()
        };
        if let Some(msg) = updated {
            self.emit_chat_delta(thread_id, &msg);
        }
    }
}

fn message_has_running_tool_call(msg: &ChatMessage) -> bool {
    msg.parts.iter().any(|p| match p {
        ChatContentPart::ToolCall { status, .. } => is_tool_call_in_progress(status),
        _ => false,
    })
}

fn message_has_open_action_card(msg: &ChatMessage) -> bool {
    msg.parts
        .iter()
        .any(|p| matches!(p, ChatContentPart::ActionCard(card) if card.status == "open"))
}

/// Collects logical child subagent run keys for ACP wire normalization while strictly excluding
/// the parent/coordinator's own `provider_session_id` so coordinator `agent_message_chunk` and
/// `agent_thought_chunk` frames are never hijacked as child `AgentRunStep`s when an `agy` swarm
/// roster includes `coordinator` with `conversation_id == parent_provider_session_id`.
fn collect_child_run_keys(
    runs: Vec<canban_bots::AgentRunRecord>,
    parent_provider_session_id: Option<&str>,
) -> std::collections::BTreeSet<String> {
    let parent_sid = parent_provider_session_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut known_keys = std::collections::BTreeSet::new();
    for run in runs {
        let is_self_coordinator = run
            .provider_session_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|psid| Some(psid) == parent_sid)
            || (run.swarm_id.is_some()
                && (run.roster_name.as_deref() == Some("coordinator")
                    || run.role.eq_ignore_ascii_case("coordinator")));
        known_keys.insert(run.provider_run_key);
        if !is_self_coordinator && let Some(psid) = run.provider_session_id {
            known_keys.insert(psid);
        }
    }
    known_keys
}

/// Extracts a concise, single-line context preview from an ACP permission `tool_call`
/// payload (e.g. shell command, target file path, URL, or compact argument summary).
fn extract_permission_body(tool_call: &Value, title: &str) -> String {
    let inputs: [&Value; 4] = [
        tool_call.get("rawInput").unwrap_or(&Value::Null),
        tool_call.get("input").unwrap_or(&Value::Null),
        tool_call.get("arguments").unwrap_or(&Value::Null),
        tool_call,
    ];

    let extract_cmd = |v: &Value| -> Option<String> {
        let field = v.get("command").or_else(|| v.get("cmd"))?;
        if let Some(s) = field.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(512).collect());
            }
        } else if let Some(arr) = field.as_array() {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !parts.is_empty() {
                return Some(parts.join(" ").chars().take(512).collect());
            }
        }
        None
    };

    let extract_str = |v: &Value, keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(s) = v.get(*key).and_then(Value::as_str) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.chars().take(512).collect());
                }
            }
        }
        None
    };

    let is_sensitive_key = |k: &str| {
        let lower = k.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "token"
                | "secret"
                | "password"
                | "passwd"
                | "api_key"
                | "apikey"
                | "authorization"
                | "cookie"
                | "credential"
                | "private_key"
        ) || lower.contains("token")
            || lower.contains("secret")
            || lower.contains("password")
            || lower.contains("api_key")
            || lower.contains("private_key")
    };

    let candidate = inputs
        .iter()
        .find_map(|v| extract_cmd(v))
        .or_else(|| {
            inputs
                .iter()
                .find_map(|v| extract_str(v, &["path", "file_path", "filePath", "target_file"]))
        })
        .or_else(|| inputs.iter().find_map(|v| extract_str(v, &["url"])))
        .or_else(|| {
            tool_call
                .get("locations")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|loc| loc.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(512).collect())
        })
        .or_else(|| inputs.iter().find_map(|v| extract_str(v, &["cwd"])))
        .or_else(|| {
            inputs
                .iter()
                .find_map(|v| extract_str(v, &["description"]))
                .filter(|s| s != title)
        })
        .or_else(|| {
            inputs.iter().take(3).find_map(|v| {
                let obj = v.as_object()?;
                let mut pairs = Vec::new();
                for (k, val) in obj {
                    if is_sensitive_key(k) {
                        continue;
                    }
                    let rendered = match val {
                        Value::String(s) if !s.trim().is_empty() => {
                            s.trim().chars().take(128).collect::<String>()
                        }
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        _ => continue,
                    };
                    pairs.push(format!("{k}={rendered}"));
                    if pairs.len() >= 3 {
                        break;
                    }
                }
                (!pairs.is_empty()).then(|| pairs.join(" · "))
            })
        });

    let Some(raw) = candidate else {
        return String::new();
    };
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() || compact == title {
        return String::new();
    }
    const MAX_CHARS: usize = 160;
    if compact.chars().count() > MAX_CHARS {
        let truncated: String = compact.chars().take(MAX_CHARS - 1).collect();
        format!("{truncated}…")
    } else {
        compact
    }
}
