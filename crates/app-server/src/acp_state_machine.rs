//! Pure, I/O-free abstract state machine governing the ACP live session & turn lifecycle.
//!
//! This module is strictly decoupled from Tokio I/O, child processes, SQLite, and `AppServer`.
//! Every lifecycle transition — warm reuse, native steer (`turn/steer`), cancel-then-prompt
//! warm reuse, pre-prompt cancellation, rapid consecutive steers, cancel-settle timeout,
//! normal eviction, graceful server stop, and unexpected process exit — is modeled as a pure
//! `(AcpSessionPhase, AcpMachineEvent) -> (AcpSessionPhase, Vec<AcpMachineEffect>)` transition
//! so all runtime cleanup paths execute a single source of truth.

use canban_bots::{AcpSessionState, ChatMessageStatus};

/// Why a live ACP child process transitioned to [`AcpSessionPhase::Dead`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpExitKind {
    /// Explicit eviction, context reset, model/mode rotation, or invalidation cleanup.
    NormalClose,
    /// Graceful `AppServer` shutdown (preserves `MergeBatch` `running` for startup resume).
    ServerStop,
    /// Unexpected child process crash, wire EOF, transport error, or cancel settle timeout.
    UnexpectedExit { reason: String },
}

/// Explicit lifecycle phase of a single live ACP child process (`live_process_id`).
///
/// `live_process_id` is minted uniquely per spawned process and NEVER reused across respawns,
/// binding MCP token lifetime strictly to the owning process instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpSessionPhase {
    /// Cold-spawning a new child process (`connect` / `initialize` / `session/load` / `session/new`).
    Connecting {
        live_process_id: String,
        acp_session_id: String,
        active_msg_id: String,
        invalidated: bool,
    },
    /// Warm process is alive and preparing a turn (`FlushAndPark`, `set_model`, `set_mode`,
    /// `set_reasoning_effort`, `AttachTurn`). Cancelling here keeps the warm process alive.
    PreparingTurn {
        live_process_id: String,
        acp_session_id: String,
        active_msg_id: String,
        invalidated: bool,
    },
    /// Warm process is actively running `session/prompt` (or Codex `turn/start`).
    RunningPrompt {
        live_process_id: String,
        acp_session_id: String,
        active_msg_id: String,
        supports_native_steer: bool,
        invalidated: bool,
    },
    /// Native steer (`turn/steer`) RPC is in-flight against a `RunningPrompt` turn.
    /// The same `active_msg_id` and all turn hooks stay attached.
    SteeringNative {
        live_process_id: String,
        acp_session_id: String,
        active_msg_id: String,
        invalidated: bool,
    },
    /// Cancellation has been requested on an active turn (`PreparingTurn`, `RunningPrompt`, or
    /// `SteeringNative`). While `steer_pending == true`, settling keeps the pump parked rather
    /// than entering `PumpMode::Idle` so zero ghost `async_msg_id` can be created between steers.
    CancellingPrompt {
        live_process_id: String,
        acp_session_id: String,
        active_msg_id: String,
        /// Whether `session/cancel` must be dispatched on the wire (true when prompt was running).
        prompt_in_flight: bool,
        steer_pending: bool,
        invalidated: bool,
    },
    /// Warm process is alive and idle between turns; may be streaming an unsolicited `async_msg_id`.
    Idle {
        live_process_id: String,
        acp_session_id: String,
        async_msg_id: Option<String>,
        invalidated: bool,
    },
    /// Terminal state: process is dead or evicted and its MCP token has been revoked.
    Dead {
        live_process_id: String,
        acp_session_id: String,
        exit_kind: AcpExitKind,
    },
}

/// Inputs that drive [`AcpSessionPhase::transition`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpMachineEvent {
    /// Warm reuse begins preparing a new turn on an `Idle` session.
    BeginPrepareTurn {
        acp_session_id: String,
        active_msg_id: String,
    },
    /// Preparation / cold handshake finished and `session/prompt` is about to run.
    PromptStarted { supports_native_steer: bool },
    /// `chat.steer` requested native steer on an active `RunningPrompt`.
    RequestNativeSteer,
    /// Native `turn/steer` RPC succeeded; prompt continues under the same turn.
    NativeSteerSucceeded,
    /// Native `turn/steer` RPC failed; returns to `RunningPrompt` so caller can fall back.
    NativeSteerFailed,
    /// `chat.cancel` (`for_steer = false`) or cancel-reuse `chat.steer` (`for_steer = true`).
    RequestCancel { for_steer: bool },
    /// Pre-prompt `PreparingTurn` noticed cancellation and exited cleanly without killing process.
    PrepareCancelled,
    /// `session/prompt` settled cleanly (`Ok(stop_reason)` or `Err` with `is_acp_cancel_error`).
    PromptSettled {
        cancelled: bool,
        pump_alive: bool,
        close_reason: Option<String>,
    },
    /// `session/prompt` failed with a non-cancel error (or transport/EOF error).
    PromptFailed { reason: String },
    /// Bounded cancel-settle timeout expired while waiting in `CancellingPrompt`.
    CancelSettleTimeout,
    /// Persistent event pump observed `AcpEvent::Closed` / EOF.
    StreamClosed { reason: String },
    /// Idle session opened an unsolicited async wakeup message.
    AsyncMessageOpened { msg_id: String },
    /// Idle session settled its unsolicited async wakeup message.
    AsyncMessageSettled,
    /// Session invalidated (bot config/model/orchestrator changed while active).
    Invalidate,
    /// Explicit eviction, context reset, or model/mode rotation.
    EvictNormal { mark_session_closed: bool },
    /// Graceful `AppServer` shutdown.
    ServerStop,
    /// `ActiveTurnGuard::drop` fired while this turn still owned the live session (panic/abort).
    TurnGuardDropped { graceful_stop: bool, reason: String },
}

/// Side effects emitted by [`AcpSessionPhase::transition`] for the runtime executor to perform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpMachineEffect {
    /// Send `session/cancel` (or Codex `turn/interrupt`) on the wire.
    SendSessionCancel,
    /// Create/arm the cancel-settlement broadcast signal so a waiting steer/send serializes.
    ArmCancelSettleSignal,
    /// Notify any waiting steer/send that cancellation settled (or process was evicted).
    NotifyCancelSettled,
    /// Keep the persistent event pump in `PumpMode::Parked` across steer handoff (no Idle gap).
    KeepPumpParkedForSteer,
    /// Resume the persistent event pump in `PumpMode::Idle`.
    ResumePumpIdle,
    /// Signal `session_cancel` + `abort_turn` so the pump and any hung prompt terminate.
    SignalProcessEvicted,
    /// Revoke the MCP token bound strictly to `live_process_id`.
    RevokeMcpToken { live_process_id: String },
    /// Cancel in-memory permission responders and supersede open permission actions.
    CancelPendingPermissions { acp_session_id: String },
    /// Finalize the active turn's `ChatMessage`, `AcpSessionRecord`, orchestration, and hooks.
    FinalizeActiveTurn {
        msg_id: String,
        acp_session_id: String,
        msg_status: ChatMessageStatus,
        session_state: AcpSessionState,
        error: Option<String>,
        unexpected_exit: bool,
        preserve_merge_batch_running: bool,
    },
    /// Finalize an idle unsolicited `async_msg_id`.
    FinalizeAsyncMessage {
        msg_id: String,
        acp_session_id: String,
        msg_status: ChatMessageStatus,
        session_state: Option<AcpSessionState>,
        error: Option<String>,
    },
    /// Update `AcpSessionRecord` state without finalizing a message (e.g., idle close/crash).
    UpdateSessionState {
        acp_session_id: String,
        state: AcpSessionState,
        error: Option<String>,
        clear_provider_session_id: bool,
    },
}

impl AcpSessionPhase {
    pub fn live_process_id(&self) -> &str {
        match self {
            Self::Connecting {
                live_process_id, ..
            }
            | Self::PreparingTurn {
                live_process_id, ..
            }
            | Self::RunningPrompt {
                live_process_id, ..
            }
            | Self::SteeringNative {
                live_process_id, ..
            }
            | Self::CancellingPrompt {
                live_process_id, ..
            }
            | Self::Idle {
                live_process_id, ..
            }
            | Self::Dead {
                live_process_id, ..
            } => live_process_id,
        }
    }

    pub fn acp_session_id(&self) -> &str {
        match self {
            Self::Connecting { acp_session_id, .. }
            | Self::PreparingTurn { acp_session_id, .. }
            | Self::RunningPrompt { acp_session_id, .. }
            | Self::SteeringNative { acp_session_id, .. }
            | Self::CancellingPrompt { acp_session_id, .. }
            | Self::Idle { acp_session_id, .. }
            | Self::Dead { acp_session_id, .. } => acp_session_id,
        }
    }

    pub fn active_msg_id(&self) -> Option<&str> {
        match self {
            Self::Connecting { active_msg_id, .. }
            | Self::PreparingTurn { active_msg_id, .. }
            | Self::RunningPrompt { active_msg_id, .. }
            | Self::SteeringNative { active_msg_id, .. }
            | Self::CancellingPrompt { active_msg_id, .. } => Some(active_msg_id.as_str()),
            Self::Idle { .. } | Self::Dead { .. } => None,
        }
    }

    pub fn async_msg_id(&self) -> Option<&str> {
        match self {
            Self::Idle { async_msg_id, .. } => async_msg_id.as_deref(),
            _ => None,
        }
    }

    pub fn has_active_turn(&self) -> bool {
        matches!(
            self,
            Self::Connecting { .. }
                | Self::PreparingTurn { .. }
                | Self::RunningPrompt { .. }
                | Self::SteeringNative { .. }
                | Self::CancellingPrompt { .. }
        )
    }

    /// True when the session is actively running a turn and NOT currently cancelling.
    pub fn is_busy_uninterrupted(&self) -> bool {
        matches!(
            self,
            Self::Connecting { .. }
                | Self::PreparingTurn { .. }
                | Self::RunningPrompt { .. }
                | Self::SteeringNative { .. }
        )
    }

    pub fn is_cancelling(&self) -> bool {
        matches!(self, Self::CancellingPrompt { .. })
    }

    pub fn is_steer_pending(&self) -> bool {
        matches!(
            self,
            Self::CancellingPrompt {
                steer_pending: true,
                ..
            }
        )
    }

    pub fn is_invalidated(&self) -> bool {
        match self {
            Self::Connecting { invalidated, .. }
            | Self::PreparingTurn { invalidated, .. }
            | Self::RunningPrompt { invalidated, .. }
            | Self::SteeringNative { invalidated, .. }
            | Self::CancellingPrompt { invalidated, .. }
            | Self::Idle { invalidated, .. } => *invalidated,
            Self::Dead { .. } => true,
        }
    }

    pub fn is_dead(&self) -> bool {
        matches!(self, Self::Dead { .. })
    }

    pub fn can_reuse_warm(&self) -> bool {
        matches!(
            self,
            Self::Idle {
                invalidated: false,
                ..
            }
        )
    }

    pub fn can_native_steer(&self) -> bool {
        matches!(
            self,
            Self::RunningPrompt {
                supports_native_steer: true,
                invalidated: false,
                ..
            }
        )
    }

    /// Pure state transition function: `(self, event) -> (new_self, Vec<AcpMachineEffect>)`.
    ///
    /// Mutates `self` in place to the next phase and returns the exact ordered list of effects
    /// the runtime must execute.
    pub fn transition(&mut self, event: AcpMachineEvent) -> Vec<AcpMachineEffect> {
        let current = std::mem::replace(
            self,
            Self::Dead {
                live_process_id: String::new(),
                acp_session_id: String::new(),
                exit_kind: AcpExitKind::NormalClose,
            },
        );
        let (next, effects) = Self::step(current, event);
        *self = next;
        effects
    }

    /// Pure functional step `(state, event) -> (next_state, effects)`.
    pub fn step(state: Self, event: AcpMachineEvent) -> (Self, Vec<AcpMachineEffect>) {
        // Dead is strictly absorbing: no further effects or transitions.
        if let Self::Dead { .. } = &state {
            return (state, Vec::new());
        }

        match event {
            AcpMachineEvent::BeginPrepareTurn {
                acp_session_id,
                active_msg_id,
            } => match state {
                Self::Idle {
                    live_process_id,
                    invalidated: false,
                    ..
                } => (
                    Self::PreparingTurn {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        invalidated: false,
                    },
                    Vec::new(),
                ),
                other => (other, Vec::new()),
            },

            AcpMachineEvent::PromptStarted {
                supports_native_steer,
            } => match state {
                Self::Connecting {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    invalidated,
                }
                | Self::PreparingTurn {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    invalidated,
                } => (
                    Self::RunningPrompt {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        supports_native_steer,
                        invalidated,
                    },
                    Vec::new(),
                ),
                other => (other, Vec::new()),
            },

            AcpMachineEvent::RequestNativeSteer => match state {
                Self::RunningPrompt {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    supports_native_steer: true,
                    invalidated: false,
                } => (
                    Self::SteeringNative {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        invalidated: false,
                    },
                    Vec::new(),
                ),
                other => (other, Vec::new()),
            },

            AcpMachineEvent::NativeSteerSucceeded | AcpMachineEvent::NativeSteerFailed => {
                match state {
                    Self::SteeringNative {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        invalidated,
                    } => (
                        Self::RunningPrompt {
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            supports_native_steer: true,
                            invalidated,
                        },
                        Vec::new(),
                    ),
                    other => (other, Vec::new()),
                }
            }

            AcpMachineEvent::RequestCancel { for_steer } => match state {
                Self::Connecting {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    invalidated,
                }
                | Self::PreparingTurn {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    invalidated,
                } => {
                    // Pre-prompt cancel: do NOT send `session/cancel` on wire and do NOT kill the
                    // warm process. Arm settle signal so a replacement steer awaits clean exit.
                    (
                        Self::CancellingPrompt {
                            live_process_id,
                            acp_session_id: acp_session_id.clone(),
                            active_msg_id,
                            prompt_in_flight: false,
                            steer_pending: for_steer,
                            invalidated,
                        },
                        vec![
                            AcpMachineEffect::ArmCancelSettleSignal,
                            AcpMachineEffect::CancelPendingPermissions { acp_session_id },
                        ],
                    )
                }
                Self::RunningPrompt {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    invalidated,
                    ..
                }
                | Self::SteeringNative {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    invalidated,
                } => (
                    Self::CancellingPrompt {
                        live_process_id,
                        acp_session_id: acp_session_id.clone(),
                        active_msg_id,
                        prompt_in_flight: true,
                        steer_pending: for_steer,
                        invalidated,
                    },
                    vec![
                        AcpMachineEffect::ArmCancelSettleSignal,
                        AcpMachineEffect::SendSessionCancel,
                        AcpMachineEffect::CancelPendingPermissions { acp_session_id },
                    ],
                ),
                Self::CancellingPrompt {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    prompt_in_flight,
                    steer_pending,
                    invalidated,
                } => {
                    // Rapid consecutive steer while previous cancel is still settling: upgrade
                    // `steer_pending` to true without re-killing the warm process.
                    (
                        Self::CancellingPrompt {
                            live_process_id,
                            acp_session_id: acp_session_id.clone(),
                            active_msg_id,
                            prompt_in_flight,
                            steer_pending: steer_pending || for_steer,
                            invalidated,
                        },
                        vec![AcpMachineEffect::CancelPendingPermissions { acp_session_id }],
                    )
                }
                Self::Idle {
                    live_process_id,
                    acp_session_id,
                    async_msg_id,
                    invalidated,
                } => {
                    let mut effects = Vec::new();
                    if let Some(mid) = async_msg_id {
                        effects.push(AcpMachineEffect::SendSessionCancel);
                        effects.push(AcpMachineEffect::CancelPendingPermissions {
                            acp_session_id: acp_session_id.clone(),
                        });
                        effects.push(AcpMachineEffect::FinalizeAsyncMessage {
                            msg_id: mid,
                            acp_session_id: acp_session_id.clone(),
                            msg_status: ChatMessageStatus::Interrupted,
                            session_state: Some(AcpSessionState::Interrupted),
                            error: None,
                        });
                    }
                    (
                        Self::Idle {
                            live_process_id,
                            acp_session_id,
                            async_msg_id: None,
                            invalidated,
                        },
                        effects,
                    )
                }
                Self::Dead { .. } => unreachable!(),
            },

            AcpMachineEvent::PrepareCancelled => {
                let (live_process_id, acp_session_id, active_msg_id, steer_pending, invalidated) =
                    match state {
                        Self::PreparingTurn {
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            invalidated,
                        } => (
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            false,
                            invalidated,
                        ),
                        Self::CancellingPrompt {
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            steer_pending,
                            invalidated,
                            ..
                        } => (
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            steer_pending,
                            invalidated,
                        ),
                        Self::Connecting {
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            ..
                        } => {
                            return (
                                Self::Dead {
                                    live_process_id: live_process_id.clone(),
                                    acp_session_id: acp_session_id.clone(),
                                    exit_kind: AcpExitKind::NormalClose,
                                },
                                vec![
                                    AcpMachineEffect::SignalProcessEvicted,
                                    AcpMachineEffect::RevokeMcpToken { live_process_id },
                                    AcpMachineEffect::CancelPendingPermissions {
                                        acp_session_id: acp_session_id.clone(),
                                    },
                                    AcpMachineEffect::FinalizeActiveTurn {
                                        msg_id: active_msg_id,
                                        acp_session_id,
                                        msg_status: ChatMessageStatus::Interrupted,
                                        session_state: AcpSessionState::Interrupted,
                                        error: None,
                                        unexpected_exit: false,
                                        preserve_merge_batch_running: false,
                                    },
                                    AcpMachineEffect::NotifyCancelSettled,
                                ],
                            );
                        }
                        other => return (other, Vec::new()),
                    };

                if invalidated {
                    (
                        Self::Dead {
                            live_process_id: live_process_id.clone(),
                            acp_session_id: acp_session_id.clone(),
                            exit_kind: AcpExitKind::NormalClose,
                        },
                        vec![
                            AcpMachineEffect::FinalizeActiveTurn {
                                msg_id: active_msg_id,
                                acp_session_id: acp_session_id.clone(),
                                msg_status: ChatMessageStatus::Interrupted,
                                session_state: AcpSessionState::Interrupted,
                                error: None,
                                unexpected_exit: false,
                                preserve_merge_batch_running: false,
                            },
                            AcpMachineEffect::SignalProcessEvicted,
                            AcpMachineEffect::RevokeMcpToken { live_process_id },
                            AcpMachineEffect::CancelPendingPermissions {
                                acp_session_id: acp_session_id.clone(),
                            },
                            AcpMachineEffect::UpdateSessionState {
                                acp_session_id,
                                state: AcpSessionState::Closed,
                                error: None,
                                clear_provider_session_id: true,
                            },
                            AcpMachineEffect::NotifyCancelSettled,
                        ],
                    )
                } else {
                    // Keep warm process alive! Park pump only when a steer is pending;
                    // on plain `chat.cancel` resume `PumpMode::Idle` so idle EOFs are detected.
                    let pump_effect = if steer_pending {
                        AcpMachineEffect::KeepPumpParkedForSteer
                    } else {
                        AcpMachineEffect::ResumePumpIdle
                    };
                    (
                        Self::Idle {
                            live_process_id,
                            acp_session_id: acp_session_id.clone(),
                            async_msg_id: None,
                            invalidated: false,
                        },
                        vec![
                            AcpMachineEffect::FinalizeActiveTurn {
                                msg_id: active_msg_id,
                                acp_session_id,
                                msg_status: ChatMessageStatus::Interrupted,
                                session_state: AcpSessionState::Interrupted,
                                error: None,
                                unexpected_exit: false,
                                preserve_merge_batch_running: false,
                            },
                            pump_effect,
                            AcpMachineEffect::NotifyCancelSettled,
                        ],
                    )
                }
            }

            AcpMachineEvent::PromptSettled {
                cancelled,
                pump_alive,
                close_reason,
            } => {
                let (live_process_id, acp_session_id, active_msg_id, steer_pending, invalidated) =
                    match state {
                        Self::RunningPrompt {
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            invalidated,
                            ..
                        }
                        | Self::SteeringNative {
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            invalidated,
                        } => (
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            false,
                            invalidated,
                        ),
                        Self::CancellingPrompt {
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            steer_pending,
                            invalidated,
                            ..
                        } => (
                            live_process_id,
                            acp_session_id,
                            active_msg_id,
                            steer_pending,
                            invalidated,
                        ),
                        other => return (other, Vec::new()),
                    };

                let (msg_status, sess_state) = if cancelled {
                    (ChatMessageStatus::Interrupted, AcpSessionState::Interrupted)
                } else {
                    (ChatMessageStatus::Completed, AcpSessionState::Idle)
                };

                let mut effects = vec![AcpMachineEffect::FinalizeActiveTurn {
                    msg_id: active_msg_id,
                    acp_session_id: acp_session_id.clone(),
                    msg_status,
                    session_state: sess_state,
                    error: None,
                    unexpected_exit: false,
                    preserve_merge_batch_running: false,
                }];

                if invalidated {
                    effects.push(AcpMachineEffect::SignalProcessEvicted);
                    effects.push(AcpMachineEffect::RevokeMcpToken {
                        live_process_id: live_process_id.clone(),
                    });
                    effects.push(AcpMachineEffect::CancelPendingPermissions {
                        acp_session_id: acp_session_id.clone(),
                    });
                    effects.push(AcpMachineEffect::UpdateSessionState {
                        acp_session_id: acp_session_id.clone(),
                        state: AcpSessionState::Closed,
                        error: None,
                        clear_provider_session_id: true,
                    });
                    effects.push(AcpMachineEffect::NotifyCancelSettled);
                    (
                        Self::Dead {
                            live_process_id,
                            acp_session_id,
                            exit_kind: AcpExitKind::NormalClose,
                        },
                        effects,
                    )
                } else if !pump_alive || close_reason.is_some() {
                    let reason =
                        close_reason.unwrap_or_else(|| "ACP session closed after turn".to_owned());
                    effects.push(AcpMachineEffect::SignalProcessEvicted);
                    effects.push(AcpMachineEffect::RevokeMcpToken {
                        live_process_id: live_process_id.clone(),
                    });
                    effects.push(AcpMachineEffect::CancelPendingPermissions {
                        acp_session_id: acp_session_id.clone(),
                    });
                    effects.push(AcpMachineEffect::UpdateSessionState {
                        acp_session_id: acp_session_id.clone(),
                        state: AcpSessionState::Closed,
                        error: None,
                        clear_provider_session_id: false,
                    });
                    effects.push(AcpMachineEffect::NotifyCancelSettled);
                    (
                        Self::Dead {
                            live_process_id,
                            acp_session_id,
                            exit_kind: AcpExitKind::UnexpectedExit { reason },
                        },
                        effects,
                    )
                } else {
                    if steer_pending {
                        effects.push(AcpMachineEffect::KeepPumpParkedForSteer);
                    } else {
                        effects.push(AcpMachineEffect::ResumePumpIdle);
                    }
                    effects.push(AcpMachineEffect::NotifyCancelSettled);
                    (
                        Self::Idle {
                            live_process_id,
                            acp_session_id,
                            async_msg_id: None,
                            invalidated: false,
                        },
                        effects,
                    )
                }
            }

            AcpMachineEvent::PromptFailed { reason } => {
                let (live_process_id, acp_session_id, active_msg_id) = match state {
                    Self::Connecting {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        ..
                    }
                    | Self::PreparingTurn {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        ..
                    }
                    | Self::RunningPrompt {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        ..
                    }
                    | Self::SteeringNative {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        ..
                    }
                    | Self::CancellingPrompt {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        ..
                    } => (live_process_id, acp_session_id, active_msg_id),
                    other => return (other, Vec::new()),
                };
                let effects = vec![
                    AcpMachineEffect::SignalProcessEvicted,
                    AcpMachineEffect::RevokeMcpToken {
                        live_process_id: live_process_id.clone(),
                    },
                    AcpMachineEffect::CancelPendingPermissions {
                        acp_session_id: acp_session_id.clone(),
                    },
                    AcpMachineEffect::FinalizeActiveTurn {
                        msg_id: active_msg_id,
                        acp_session_id: acp_session_id.clone(),
                        msg_status: ChatMessageStatus::Failed,
                        session_state: AcpSessionState::Failed,
                        error: Some(reason.clone()),
                        unexpected_exit: true,
                        preserve_merge_batch_running: false,
                    },
                    AcpMachineEffect::NotifyCancelSettled,
                ];
                (
                    Self::Dead {
                        live_process_id,
                        acp_session_id,
                        exit_kind: AcpExitKind::UnexpectedExit { reason },
                    },
                    effects,
                )
            }

            AcpMachineEvent::CancelSettleTimeout => match state {
                Self::CancellingPrompt {
                    live_process_id,
                    acp_session_id,
                    ..
                } => {
                    let reason = "ACP turn aborted after cancel settle timeout".to_owned();
                    let effects = vec![
                        AcpMachineEffect::SignalProcessEvicted,
                        AcpMachineEffect::RevokeMcpToken {
                            live_process_id: live_process_id.clone(),
                        },
                        AcpMachineEffect::CancelPendingPermissions {
                            acp_session_id: acp_session_id.clone(),
                        },
                        AcpMachineEffect::NotifyCancelSettled,
                    ];
                    (
                        Self::Dead {
                            live_process_id,
                            acp_session_id,
                            exit_kind: AcpExitKind::UnexpectedExit { reason },
                        },
                        effects,
                    )
                }
                other => (other, Vec::new()),
            },

            AcpMachineEvent::StreamClosed { reason } => match state {
                Self::Connecting {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                }
                | Self::PreparingTurn {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                }
                | Self::RunningPrompt {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                }
                | Self::SteeringNative {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                }
                | Self::CancellingPrompt {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                } => {
                    let effects = vec![
                        AcpMachineEffect::SignalProcessEvicted,
                        AcpMachineEffect::RevokeMcpToken {
                            live_process_id: live_process_id.clone(),
                        },
                        AcpMachineEffect::CancelPendingPermissions {
                            acp_session_id: acp_session_id.clone(),
                        },
                        AcpMachineEffect::FinalizeActiveTurn {
                            msg_id: active_msg_id,
                            acp_session_id: acp_session_id.clone(),
                            msg_status: ChatMessageStatus::Failed,
                            session_state: AcpSessionState::Failed,
                            error: Some(reason.clone()),
                            unexpected_exit: true,
                            preserve_merge_batch_running: false,
                        },
                        AcpMachineEffect::NotifyCancelSettled,
                    ];
                    (
                        Self::Dead {
                            live_process_id,
                            acp_session_id,
                            exit_kind: AcpExitKind::UnexpectedExit { reason },
                        },
                        effects,
                    )
                }
                Self::Idle {
                    live_process_id,
                    acp_session_id,
                    async_msg_id,
                    ..
                } => {
                    let mut effects = vec![
                        AcpMachineEffect::SignalProcessEvicted,
                        AcpMachineEffect::RevokeMcpToken {
                            live_process_id: live_process_id.clone(),
                        },
                        AcpMachineEffect::CancelPendingPermissions {
                            acp_session_id: acp_session_id.clone(),
                        },
                    ];
                    if let Some(mid) = async_msg_id {
                        // Unexpected exit while streaming an async wakeup message MUST mark
                        // the message `Failed` (NEVER `Completed`) and the session `Failed`
                        // with `last_error` preserved.
                        effects.push(AcpMachineEffect::FinalizeAsyncMessage {
                            msg_id: mid,
                            acp_session_id: acp_session_id.clone(),
                            msg_status: ChatMessageStatus::Failed,
                            session_state: Some(AcpSessionState::Failed),
                            error: Some(reason.clone()),
                        });
                    } else {
                        effects.push(AcpMachineEffect::UpdateSessionState {
                            acp_session_id: acp_session_id.clone(),
                            state: AcpSessionState::Failed,
                            error: Some(reason.clone()),
                            clear_provider_session_id: false,
                        });
                    }
                    (
                        Self::Dead {
                            live_process_id,
                            acp_session_id,
                            exit_kind: AcpExitKind::UnexpectedExit { reason },
                        },
                        effects,
                    )
                }
                Self::Dead { .. } => unreachable!(),
            },

            AcpMachineEvent::AsyncMessageOpened { msg_id } => match state {
                Self::Idle {
                    live_process_id,
                    acp_session_id,
                    invalidated,
                    ..
                } => (
                    Self::Idle {
                        live_process_id,
                        acp_session_id,
                        async_msg_id: Some(msg_id),
                        invalidated,
                    },
                    Vec::new(),
                ),
                other => (other, Vec::new()),
            },

            AcpMachineEvent::AsyncMessageSettled => match state {
                Self::Idle {
                    live_process_id,
                    acp_session_id,
                    invalidated,
                    ..
                } => (
                    Self::Idle {
                        live_process_id,
                        acp_session_id,
                        async_msg_id: None,
                        invalidated,
                    },
                    Vec::new(),
                ),
                other => (other, Vec::new()),
            },

            AcpMachineEvent::Invalidate => match state {
                Self::Connecting {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                } => (
                    Self::Connecting {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        invalidated: true,
                    },
                    Vec::new(),
                ),
                Self::PreparingTurn {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                } => (
                    Self::PreparingTurn {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        invalidated: true,
                    },
                    Vec::new(),
                ),
                Self::RunningPrompt {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    supports_native_steer,
                    ..
                } => (
                    Self::RunningPrompt {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        supports_native_steer,
                        invalidated: true,
                    },
                    Vec::new(),
                ),
                Self::SteeringNative {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    ..
                } => (
                    Self::SteeringNative {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        invalidated: true,
                    },
                    Vec::new(),
                ),
                Self::CancellingPrompt {
                    live_process_id,
                    acp_session_id,
                    active_msg_id,
                    prompt_in_flight,
                    steer_pending,
                    ..
                } => (
                    Self::CancellingPrompt {
                        live_process_id,
                        acp_session_id,
                        active_msg_id,
                        prompt_in_flight,
                        steer_pending,
                        invalidated: true,
                    },
                    Vec::new(),
                ),
                Self::Idle {
                    live_process_id,
                    acp_session_id,
                    async_msg_id,
                    ..
                } => (
                    Self::Idle {
                        live_process_id,
                        acp_session_id,
                        async_msg_id,
                        invalidated: true,
                    },
                    Vec::new(),
                ),
                Self::Dead { .. } => unreachable!(),
            },

            AcpMachineEvent::EvictNormal {
                mark_session_closed,
            } => {
                let live_process_id = state.live_process_id().to_owned();
                let acp_session_id = state.acp_session_id().to_owned();
                let async_msg_id = state.async_msg_id().map(str::to_owned);
                let mut effects = vec![
                    AcpMachineEffect::SignalProcessEvicted,
                    AcpMachineEffect::RevokeMcpToken {
                        live_process_id: live_process_id.clone(),
                    },
                    AcpMachineEffect::CancelPendingPermissions {
                        acp_session_id: acp_session_id.clone(),
                    },
                ];
                let target_state = mark_session_closed.then_some(AcpSessionState::Closed);
                if let Some(mid) = async_msg_id {
                    effects.push(AcpMachineEffect::FinalizeAsyncMessage {
                        msg_id: mid,
                        acp_session_id: acp_session_id.clone(),
                        msg_status: ChatMessageStatus::Completed,
                        session_state: target_state,
                        error: None,
                    });
                } else if let Some(st) = target_state {
                    effects.push(AcpMachineEffect::UpdateSessionState {
                        acp_session_id: acp_session_id.clone(),
                        state: st,
                        error: None,
                        clear_provider_session_id: false,
                    });
                }
                effects.push(AcpMachineEffect::NotifyCancelSettled);
                (
                    Self::Dead {
                        live_process_id,
                        acp_session_id,
                        exit_kind: AcpExitKind::NormalClose,
                    },
                    effects,
                )
            }

            AcpMachineEvent::ServerStop => {
                let live_process_id = state.live_process_id().to_owned();
                let acp_session_id = state.acp_session_id().to_owned();
                let active_msg_id = state.active_msg_id().map(str::to_owned);
                let async_msg_id = state.async_msg_id().map(str::to_owned);
                let mut effects = vec![
                    AcpMachineEffect::SignalProcessEvicted,
                    AcpMachineEffect::RevokeMcpToken {
                        live_process_id: live_process_id.clone(),
                    },
                    AcpMachineEffect::CancelPendingPermissions {
                        acp_session_id: acp_session_id.clone(),
                    },
                ];
                if let Some(mid) = active_msg_id {
                    effects.push(AcpMachineEffect::FinalizeActiveTurn {
                        msg_id: mid,
                        acp_session_id: acp_session_id.clone(),
                        msg_status: ChatMessageStatus::Interrupted,
                        session_state: AcpSessionState::Interrupted,
                        error: Some("ACP turn interrupted by server shutdown".to_owned()),
                        unexpected_exit: false,
                        preserve_merge_batch_running: true,
                    });
                } else if let Some(mid) = async_msg_id {
                    effects.push(AcpMachineEffect::FinalizeAsyncMessage {
                        msg_id: mid,
                        acp_session_id: acp_session_id.clone(),
                        msg_status: ChatMessageStatus::Interrupted,
                        session_state: Some(AcpSessionState::Interrupted),
                        error: None,
                    });
                } else {
                    effects.push(AcpMachineEffect::UpdateSessionState {
                        acp_session_id: acp_session_id.clone(),
                        state: AcpSessionState::Interrupted,
                        error: None,
                        clear_provider_session_id: false,
                    });
                }
                effects.push(AcpMachineEffect::NotifyCancelSettled);
                (
                    Self::Dead {
                        live_process_id,
                        acp_session_id,
                        exit_kind: AcpExitKind::ServerStop,
                    },
                    effects,
                )
            }

            AcpMachineEvent::TurnGuardDropped {
                graceful_stop,
                reason,
            } => {
                let live_process_id = state.live_process_id().to_owned();
                let acp_session_id = state.acp_session_id().to_owned();
                let active_msg_id = state.active_msg_id().map(str::to_owned);
                let mut effects = vec![
                    AcpMachineEffect::SignalProcessEvicted,
                    AcpMachineEffect::RevokeMcpToken {
                        live_process_id: live_process_id.clone(),
                    },
                    AcpMachineEffect::CancelPendingPermissions {
                        acp_session_id: acp_session_id.clone(),
                    },
                ];
                let (msg_status, session_state, exit_kind) = if graceful_stop {
                    (
                        ChatMessageStatus::Interrupted,
                        AcpSessionState::Interrupted,
                        AcpExitKind::ServerStop,
                    )
                } else {
                    (
                        ChatMessageStatus::Failed,
                        AcpSessionState::Failed,
                        AcpExitKind::UnexpectedExit {
                            reason: reason.clone(),
                        },
                    )
                };
                if let Some(mid) = active_msg_id {
                    effects.push(AcpMachineEffect::FinalizeActiveTurn {
                        msg_id: mid,
                        acp_session_id: acp_session_id.clone(),
                        msg_status,
                        session_state,
                        error: Some(reason),
                        unexpected_exit: !graceful_stop,
                        preserve_merge_batch_running: graceful_stop,
                    });
                }
                effects.push(AcpMachineEffect::NotifyCancelSettled);
                (
                    Self::Dead {
                        live_process_id,
                        acp_session_id,
                        exit_kind,
                    },
                    effects,
                )
            }
        }
    }
}
