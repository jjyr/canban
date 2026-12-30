//! Private owner for live ACP sessions, warm reuse vs. cold spawn, eviction, permission
//! responder tracking, state-machine effect execution, and live session token usage.
//!
//! # Module Boundary & Ownership Invariants
//!
//! - **Private state ([`AcpSessionPool`])**: Exclusively owns the three per-`AppServer` live
//!   maps (`live_sessions`, `pending_permissions`, `token_usage_state`) plus the private
//!   [`LiveAcpSession`] and [`LiveTokenUsageState`] representations. Neither `acp_runtime`,
//!   `acp_runtime::turns`, nor `acp_pump` ever locks raw session or permission maps directly.
//! - **Process-scoped auth & eviction**: Every spawned ACP child receives a unique
//!   `live_process_id` whose MCP bearer token is revoked strictly via `AgentEffect::RevokeSessionAuth`
//!   (or `UninsertedProcTokenGuard` if cold spawn aborts before insertion), ensuring an evicted or
//!   failed turn can never revoke a warm successor process's token.
//! - **Unified state-machine effect execution (`execute_agent_effects`)**: Every
//!   [`AgentSessionPhase::transition`] (`acquire_turn_session`, `settle_turn_session_outcome`,
//!   `fail_turn_session_on_error`, `handle_turn_guard_drop_eviction`, `cleanup_evicted_live_session`,
//!   `cancel_live_session_for_turn`, `handle_pump_server_stop_for_session`,
//!   `handle_idle_or_parked_session_close`) executes side effects through one private executor.
//! - **Strict lock ordering**:
//!   `thread_lock` -> `store` -> `active_turns` (`AcpTurnRegistry`) -> `live_sessions` ->
//!   `pending_permissions` -> leaf locks (`msg_id_cell`, hooks, `folded_swarm_tool_calls`,
//!   `token_usage_state`). Never acquire `store` or `active_turns` while holding `live_sessions`
//!   or `pending_permissions`.

use super::SessionTurnRequest;
use super::prompt::{
    build_agy_orchestrator_pre_args, clamp_desired_effort, resolve_effective_mode,
    resolve_effective_wire_model_id,
};
use super::turns::{
    LiveTurnHandle, PreparedAcpTurn, TurnCancelToken, TurnFinalOutcome, TurnIdentity,
};
use crate::acp_pump::{
    AcpSessionPump, AsyncMessageFinalize, AttachTurnOutcome, FlushAndParkOutcome, IdleResumeMode,
    ParkedTurnLease, PumpSessionContext, SessionPumpHandle, TurnAttachSpec,
};
use crate::agent_state_machine::{AgentEffect, AgentEvent, AgentSessionPhase};
use crate::{AppServer, bots};
use anyhow::Result;
use canban_acp::{
    AcpAgentCapabilities, AcpBackendKind, AcpEvent, AcpInitializeParams, AcpPermissionOption,
    AcpPermissionResponse, AcpSessionCancelParams, AcpSessionSetModeParams,
    AcpSessionSetModelParams, PermissionResponder, StructuredSession, is_acp_invalid_params,
    is_acp_method_not_found,
};
use canban_bots::{
    AcpSessionRecord, AcpSessionState, ChatMessageStatus, ChatThread, PendingAction, SourceTrust,
};
use canban_mcp::{McpActorKind, McpTokenClaims};
use canban_types::{Card, ThreadOwner, is_global_project_id};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

const WARM_CANCEL_SETTLE_TIMEOUT_MS: u64 = 30_000;

struct LiveAcpSession {
    thread_id: String,
    /// Unique per-spawned-process identifier used to scope MCP token lifetime strictly to this
    /// live child process (never reused across respawns).
    live_process_id: String,
    acp_session_id: String,
    provider_session_id: String,
    backend_kind: AcpBackendKind,
    profile_id: String,
    bot_id: Option<String>,
    cwd: String,
    source_trust: SourceTrust,
    active_model: Option<String>,
    active_mode: Option<String>,
    active_reasoning_effort: Option<String>,
    active_orchestrator: Option<canban_bots::OrchestratorConfig>,
    session: Arc<dyn StructuredSession>,
    /// Single-source-of-truth abstract lifecycle phase for this live session.
    phase: AgentSessionPhase,
    /// Deterministic timestamp (`self.now_ms()`) of the last meaningful idle async activity.
    last_async_activity_ms: u64,
    /// Narrow control handle to the single persistent per-session event pump task.
    pump: SessionPumpHandle,
    /// Recorded close reason if the persistent event pump observed `AcpEvent::Closed` / `None`.
    closed_reason: Option<String>,
    /// Broadcast settlement signal created when cancellation starts on this warm session.
    /// Signalled (`true`) when the cancelling turn settles cleanly or when evicted/aborted.
    cancelling: Option<tokio::sync::watch::Sender<bool>>,
    /// Force-abort signal used when an evicted or cancel-timed-out warm session must tear down
    /// its in-flight `session_prompt` loop immediately so `kill_on_drop` reaps the hung child.
    abort_turn: Arc<tokio::sync::Notify>,
    aborted: Arc<AtomicBool>,
    /// FIFO tail receiver chaining rapid pipelined native steers (`P2 -> P3 -> ...`) in strict
    /// arrival order without falling back to `session/cancel`.
    native_steer_tail: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Shared active assistant message ID cell for the currently running turn, updated atomically
    /// when a native steer rotates to a fresh post-steer assistant message. Also serves as a
    /// unique per-turn identity (`Arc::ptr_eq`) across rotations.
    active_msg_id_cell: Option<Arc<Mutex<String>>>,
}

impl LiveAcpSession {
    fn signal_evicted(&self) {
        self.pump.evict();
        self.aborted.store(true, Ordering::SeqCst);
        self.abort_turn.notify_waiters();
        if let Some(ref tx) = self.cancelling {
            let _ = tx.send(true);
        }
    }

    fn arm_cancel_settle_signal(&mut self) {
        if self.cancelling.is_none() {
            let (tx, _rx) = tokio::sync::watch::channel(false);
            self.cancelling = Some(tx);
        }
    }

    fn notify_cancel_settled(&mut self) {
        if let Some(tx) = self.cancelling.take() {
            let _ = tx.send(true);
        }
    }

    fn owns_turn_cell_or_msg(&self, cell: &Arc<Mutex<String>>, msg_id: &str) -> bool {
        self.active_msg_id_cell
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, cell))
            || self.phase.active_msg_id() == Some(msg_id)
    }

    fn owns_turn_cell(&self, cell: &Arc<Mutex<String>>) -> bool {
        self.active_msg_id_cell
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, cell))
    }
}

/// Claim ticket returned by [`AppServer::try_claim_native_steer`] carrying the target live
/// session, the claimed turn's cancellation token, shared turn message cell, and FIFO ordering
/// channel for rapid steers.
pub(crate) struct NativeSteerClaim {
    pub(crate) session: Arc<dyn StructuredSession>,
    pub(crate) provider_session_id: String,
    pub(crate) turn_msg_cell: Arc<Mutex<String>>,
    pub(crate) turn_cancel: Option<TurnCancelToken>,
    pub(crate) prev_steer_done: Option<tokio::sync::oneshot::Receiver<()>>,
    pub(crate) done_tx: tokio::sync::oneshot::Sender<()>,
}

/// In-memory permission responder entry awaiting `action.resolve`.
pub(crate) struct PendingPermissionEntry {
    pub(crate) acp_session_id: String,
    pub(crate) thread_id: String,
    pub(crate) message_id: String,
    pub(crate) responder: Arc<PermissionResponder>,
    pub(crate) options: Vec<AcpPermissionOption>,
}

/// Snapshot of an idle warm session used by `acp_pump` to synchronously flush already-buffered
/// wire events before a new turn is persisted.
pub(crate) struct IdleFlushSnapshot {
    pub(crate) session: Arc<dyn StructuredSession>,
    pub(crate) acp_session_id: String,
    pub(crate) backend_kind: AcpBackendKind,
    pub(crate) profile_id: String,
    pub(crate) bot_id: Option<String>,
    pub(crate) cwd: String,
    pub(crate) suppress_unsolicited: bool,
}

#[derive(Clone, Debug, Default)]
struct LiveTokenUsageState {
    latest_context: Option<canban_types::ContextUsage>,
    latest_turn_hint: Option<canban_types::TokenUsage>,
}

/// Per-turn token usage measurement persisted when an ACP turn finishes or errors.
struct TurnTokenUsage<'a> {
    acp_session_id: &'a str,
    message_id: Option<&'a str>,
    backend_kind: AcpBackendKind,
    active_model: Option<&'a str>,
    prompt_usage: Option<canban_types::TokenUsage>,
    status: &'a str,
}

/// Live session handles returned by [`AppServer::acquire_turn_session`] to drive `session/prompt`.
pub(super) struct AcquiredTurnSession {
    pub(super) session: Arc<dyn StructuredSession>,
    pub(super) provider_session_id: String,
    pub(super) started_fresh: bool,
    pub(super) abort_turn: Arc<tokio::sync::Notify>,
    pub(super) aborted: Arc<AtomicBool>,
    pub(super) pump: SessionPumpHandle,
    pub(super) turn_closed_rx: tokio::sync::oneshot::Receiver<String>,
}

struct WarmReuseTarget<'a> {
    backend_kind: AcpBackendKind,
    profile_id: &'a str,
    turn_bot_id: &'a Option<String>,
    cwd: &'a str,
    source_trust: SourceTrust,
    effective_orchestrator: &'a Option<canban_bots::OrchestratorConfig>,
}

impl WarmReuseTarget<'_> {
    fn matches(&self, existing: &LiveAcpSession) -> bool {
        existing.closed_reason.is_none()
            && existing.backend_kind == self.backend_kind
            && existing.profile_id == self.profile_id
            && existing.bot_id == *self.turn_bot_id
            && existing.cwd == self.cwd
            && existing.source_trust == self.source_trust
            && (self.backend_kind != AcpBackendKind::Agy
                || existing.active_orchestrator == *self.effective_orchestrator)
    }
}

struct ClaimedWarmSession {
    session: Arc<dyn StructuredSession>,
    provider_session_id: String,
    existing_acp_session_id: String,
    active_model: Option<String>,
    active_mode: Option<String>,
    active_reasoning_effort: Option<String>,
    abort_turn: Arc<tokio::sync::Notify>,
    aborted: Arc<AtomicBool>,
    pump: SessionPumpHandle,
    prev_async_msg: Option<String>,
}

/// Private per-`AppServer` live session pool, pending permission responder registry, and live
/// session token-usage cache owned by [`crate::acp_runtime::AcpRuntime`].
pub(crate) struct AcpSessionPool {
    live_sessions: Mutex<BTreeMap<String, LiveAcpSession>>,
    pending_permissions: Mutex<BTreeMap<String, Arc<PendingPermissionEntry>>>,
    token_usage_state: Mutex<BTreeMap<String, LiveTokenUsageState>>,
    /// Completion barriers for background `StructuredSession::kill()` calls spawned when an
    /// evicted live session is torn down (`SignalProcessEvicted`), keyed by canonical `thread_id`.
    /// Awaited by `acquire_turn_session` before spawning a replacement child process so an evicted
    /// or cancel-timed-out process can never overlap with a new turn's `session/prompt`.
    pending_eviction_kills: Mutex<BTreeMap<String, Vec<tokio::sync::watch::Receiver<bool>>>>,
}

impl Default for AcpSessionPool {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpSessionPool {
    pub(crate) fn new() -> Self {
        Self {
            live_sessions: Mutex::new(BTreeMap::new()),
            pending_permissions: Mutex::new(BTreeMap::new()),
            token_usage_state: Mutex::new(BTreeMap::new()),
            pending_eviction_kills: Mutex::new(BTreeMap::new()),
        }
    }

    fn register_pending_eviction_kill(
        &self,
        thread_id: &str,
        rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut map = self.pending_eviction_kills.lock().unwrap();
        let entries = map.entry(thread_id.to_owned()).or_default();
        entries.retain(|existing| !*existing.borrow());
        entries.push(rx);
    }

    fn take_pending_eviction_kills(
        &self,
        thread_id: &str,
    ) -> Vec<tokio::sync::watch::Receiver<bool>> {
        let mut map = self.pending_eviction_kills.lock().unwrap();
        map.remove(thread_id).unwrap_or_default()
    }

    pub(crate) fn has_live_session(&self, thread_id: &str) -> bool {
        self.live_sessions.lock().unwrap().contains_key(thread_id)
    }

    pub(crate) fn live_session_handle(
        &self,
        thread_id: &str,
    ) -> Option<Arc<dyn StructuredSession>> {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .map(|entry| Arc::clone(&entry.session))
    }

    pub(super) fn is_busy_uninterrupted(&self, thread_id: &str) -> bool {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .is_some_and(|s| s.phase.is_busy_uninterrupted())
    }

    pub(super) fn has_active_turn(&self, thread_id: &str) -> bool {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .is_some_and(|e| e.phase.has_active_turn())
    }

    pub(super) fn is_superseded(&self, thread_id: &str, assistant_msg_id: &str) -> bool {
        self.live_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(thread_id)
            .and_then(|l| l.phase.active_msg_id())
            .is_some_and(|mid| mid != assistant_msg_id)
    }

    pub(super) fn has_pending_permission(&self, action_id: &str) -> bool {
        self.pending_permissions
            .lock()
            .unwrap()
            .contains_key(action_id)
    }

    pub(super) fn has_warm_session_for_prev(
        &self,
        thread_id: &str,
        prev_session_id: &str,
    ) -> (bool, bool) {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .map_or((false, false), |live| {
                let same_live = live.acp_session_id == prev_session_id
                    && !live.phase.is_invalidated()
                    && !live.phase.is_dead()
                    && live.closed_reason.is_none();
                (same_live, same_live && !live.phase.has_active_turn())
            })
    }

    pub(super) fn active_message_for_thread(&self, thread_id: &str) -> Option<(String, String)> {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .and_then(|sess| {
                if sess.phase.is_busy_uninterrupted()
                    && let Some(msg_id) = sess.phase.active_msg_id()
                {
                    Some((thread_id.to_owned(), msg_id.to_owned()))
                } else {
                    None
                }
            })
    }

    pub(super) fn active_message_for_bot(&self, bot_id: &str) -> Option<(String, String)> {
        self.live_sessions
            .lock()
            .unwrap()
            .iter()
            .find_map(|(thread_id, sess)| {
                if sess.phase.is_busy_uninterrupted()
                    && sess.bot_id.as_deref() == Some(bot_id)
                    && let Some(msg_id) = sess.phase.active_msg_id()
                {
                    Some((thread_id.clone(), msg_id.to_owned()))
                } else {
                    None
                }
            })
    }

    pub(super) fn live_session_phase(&self, thread_id: &str) -> Option<AgentSessionPhase> {
        let canonical = bots::canonical_thread_id(thread_id);
        self.live_sessions
            .lock()
            .unwrap()
            .get(canonical)
            .map(|s| s.phase.clone())
    }

    pub(super) fn live_session_snapshots(
        &self,
    ) -> Vec<(String, String, String, AgentSessionPhase)> {
        self.live_sessions
            .lock()
            .unwrap()
            .values()
            .map(|s| {
                (
                    s.thread_id.clone(),
                    s.live_process_id.clone(),
                    s.acp_session_id.clone(),
                    s.phase.clone(),
                )
            })
            .collect()
    }

    pub(super) fn clear_all(&self) {
        let evicted: Vec<LiveAcpSession> = {
            let mut live = self.live_sessions.lock().unwrap();
            std::mem::take(&mut *live).into_values().collect()
        };
        for old in evicted {
            old.signal_evicted();
        }
        self.pending_permissions.lock().unwrap().clear();
        self.token_usage_state.lock().unwrap().clear();
        self.pending_eviction_kills.lock().unwrap().clear();
    }

    /// Rotates active session message ID and rebinds open pending permissions under the caller's
    /// held `active_turns` lock.
    ///
    /// Strict lock order: `store` (optional) -> `active_turns` (held by caller) -> `live_sessions`
    /// -> `pending_permissions` -> `msg_id_cell`.
    pub(super) fn rotate_active_message(
        &self,
        thread_id: &str,
        msg_id_cell: &Arc<Mutex<String>>,
        old_msg_id: &str,
        new_msg_id: &str,
    ) {
        let mut live_map = self.live_sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(live) = live_map.get_mut(thread_id)
            && live.owns_turn_cell(msg_id_cell)
        {
            let _ = live.phase.transition(AgentEvent::RotateActiveMessage {
                new_msg_id: new_msg_id.to_owned(),
            });
        }
        // Rebind any permission responder opened on `old_msg_id` between claim and rotation so
        // `finalize_acp_turn` and `ActiveTurnGuard::drop` still own and cancel it cleanly.
        let mut perms = self
            .pending_permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in perms.values_mut() {
            if entry.message_id == old_msg_id {
                *entry = Arc::new(PendingPermissionEntry {
                    acp_session_id: entry.acp_session_id.clone(),
                    thread_id: entry.thread_id.clone(),
                    message_id: new_msg_id.to_owned(),
                    responder: Arc::clone(&entry.responder),
                    options: entry.options.clone(),
                });
            }
        }
        drop(perms);
        *msg_id_cell.lock().unwrap_or_else(|e| e.into_inner()) = new_msg_id.to_owned();
    }

    pub(crate) fn insert_pending_permission(
        &self,
        action_id: String,
        entry: PendingPermissionEntry,
    ) {
        self.pending_permissions
            .lock()
            .unwrap()
            .insert(action_id, Arc::new(entry));
    }

    pub(super) fn take_permissions_for_message(
        &self,
        msg_id: &str,
    ) -> Vec<Arc<PermissionResponder>> {
        let mut perms = self
            .pending_permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        perms.retain(|_, v| {
            if v.message_id == msg_id {
                out.push(Arc::clone(&v.responder));
                false
            } else {
                true
            }
        });
        out
    }

    /// Poison-tolerant permission removal used during `ActiveTurnGuard::drop`.
    pub(super) fn try_take_permissions_for_message(
        &self,
        msg_id: &str,
    ) -> Vec<Arc<PermissionResponder>> {
        let Ok(mut perms) = self.pending_permissions.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        perms.retain(|_, v| {
            if v.message_id == msg_id {
                out.push(Arc::clone(&v.responder));
                false
            } else {
                true
            }
        });
        out
    }

    fn take_permissions_for_thread(&self, thread_id: &str) -> Vec<Arc<PermissionResponder>> {
        let mut perms = self.pending_permissions.lock().unwrap();
        let mut out = Vec::new();
        perms.retain(|_, v| {
            if v.thread_id == thread_id {
                out.push(Arc::clone(&v.responder));
                false
            } else {
                true
            }
        });
        out
    }

    /// Removes pending permissions scoped to an `AgentEffect::CancelPendingPermissions` while
    /// caller holds `active_turns` lock (`active_turns -> pending_permissions`).
    fn take_permissions_for_effect(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        scoped_msg_id: Option<&str>,
        active_owner_msg_id: Option<&str>,
        live_absent: bool,
    ) -> Vec<Arc<PermissionResponder>> {
        let mut perms = self
            .pending_permissions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        perms.retain(|_, v| {
            let owned_by_this = scoped_msg_id == Some(v.message_id.as_str());
            let owned_by_newer =
                active_owner_msg_id.is_some_and(|mid| v.message_id == mid) && !owned_by_this;
            if owned_by_newer {
                return true;
            }
            let matches_target = owned_by_this
                || v.acp_session_id == acp_session_id
                || (live_absent && v.thread_id == thread_id);
            if matches_target {
                out.push(Arc::clone(&v.responder));
                false
            } else {
                true
            }
        });
        out
    }

    /// Removes pending permissions scoped to an idle async message finalization while caller
    /// holds `active_turns` lock (`active_turns -> pending_permissions`).
    pub(crate) fn take_permissions_for_async_finalize(
        &self,
        msg_id: &str,
        acp_session_id: &str,
        target_sess_state: Option<AcpSessionState>,
        active_turn_present: bool,
    ) -> Vec<Arc<PermissionResponder>> {
        let mut perms = self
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
    }

    pub(crate) fn open_permission_session_ids(&self) -> BTreeSet<String> {
        self.pending_permissions
            .lock()
            .unwrap()
            .values()
            .map(|p| p.acp_session_id.clone())
            .collect()
    }

    pub(crate) fn has_open_permission_for_session_or_msg(
        &self,
        acp_session_id: &str,
        msg_id: &str,
    ) -> bool {
        self.pending_permissions
            .lock()
            .unwrap()
            .values()
            .any(|p| p.acp_session_id == acp_session_id || p.message_id == msg_id)
    }

    pub(super) fn transition_prompt_started(
        &self,
        thread_id: &str,
        assistant_msg_id: &str,
        supports_native_steer: bool,
    ) {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && live.phase.active_msg_id() == Some(assistant_msg_id)
        {
            let _ = live.phase.transition(AgentEvent::PromptStarted {
                supports_native_steer,
            });
        }
    }

    pub(super) fn is_cell_cancelling(
        &self,
        thread_id: &str,
        msg_id_cell: &Arc<Mutex<String>>,
    ) -> bool {
        self.live_sessions
            .lock()
            .unwrap()
            .get(thread_id)
            .is_some_and(|e| e.owns_turn_cell(msg_id_cell) && e.phase.is_cancelling())
    }

    pub(super) fn mark_native_steer_succeeded(
        &self,
        thread_id: &str,
        turn_msg_cell: &Arc<Mutex<String>>,
    ) {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && live.owns_turn_cell(turn_msg_cell)
        {
            let _ = live.phase.transition(AgentEvent::NativeSteerSucceeded);
        }
    }

    /// Transitions a rejected native steer back to `RunningPrompt` and disarms pending steer
    /// rotation unless the claimed turn is already cancelling (in which case returns `true`).
    pub(super) fn handle_native_steer_failed(
        &self,
        thread_id: &str,
        turn_msg_cell: &Arc<Mutex<String>>,
    ) -> bool {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && live.owns_turn_cell(turn_msg_cell)
        {
            if live.phase.is_cancelling() {
                true
            } else {
                let _ = live.phase.transition(AgentEvent::NativeSteerFailed);
                if matches!(live.phase, AgentSessionPhase::RunningPrompt { .. }) {
                    live.pump.disarm_steer_rotate();
                }
                false
            }
        } else {
            false
        }
    }

    // ---- Persistent pump (`acp_pump`) coordination methods ----

    pub(crate) fn record_closed_reason(&self, thread_id: &str, acp_session_id: &str, reason: &str) {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && live.acp_session_id == acp_session_id
        {
            live.closed_reason = Some(reason.to_owned());
        }
    }

    pub(crate) fn touch_async_activity(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        async_msg_id: &str,
        now_ms: u64,
    ) {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && live.acp_session_id == acp_session_id
            && live.phase.async_msg_id() == Some(async_msg_id)
        {
            live.last_async_activity_ms = now_ms;
        }
    }

    /// Returns `Some(async_msg_id_opt)` if `thread_id` holds an idle live session matching
    /// `acp_session_id`, or `None` if absent, mismatched, or currently running an active turn.
    pub(crate) fn idle_async_msg_for_session(
        &self,
        thread_id: &str,
        acp_session_id: &str,
    ) -> Option<Option<String>> {
        let live_map = self.live_sessions.lock().unwrap();
        let live = live_map.get(thread_id)?;
        if live.acp_session_id != acp_session_id || live.phase.has_active_turn() {
            return None;
        }
        Some(live.phase.async_msg_id().map(str::to_owned))
    }

    pub(crate) fn open_async_message(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        msg_id: &str,
        now_ms: u64,
    ) -> bool {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && live.acp_session_id == acp_session_id
            && !live.phase.has_active_turn()
        {
            let _ = live.phase.transition(AgentEvent::AsyncMessageOpened {
                msg_id: msg_id.to_owned(),
            });
            live.last_async_activity_ms = now_ms;
            true
        } else {
            false
        }
    }

    pub(crate) fn settle_async_message_if_matching(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        msg_id: &str,
    ) {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && live.acp_session_id == acp_session_id
            && live.phase.async_msg_id() == Some(msg_id)
        {
            let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
        }
    }

    pub(crate) fn idle_session_flush_snapshot(&self, thread_id: &str) -> Option<IdleFlushSnapshot> {
        let live_map = self.live_sessions.lock().unwrap();
        live_map.get(thread_id).and_then(|live| {
            if !live.phase.has_active_turn()
                && !live.phase.is_dead()
                && live.closed_reason.is_none()
            {
                Some(IdleFlushSnapshot {
                    session: Arc::clone(&live.session),
                    acp_session_id: live.acp_session_id.clone(),
                    backend_kind: live.backend_kind,
                    profile_id: live.profile_id.clone(),
                    bot_id: live.bot_id.clone(),
                    cwd: live.cwd.clone(),
                    suppress_unsolicited: live.pump.is_unsolicited_idle_suppressed(),
                })
            } else {
                None
            }
        })
    }

    pub(crate) fn idle_async_deadline_candidates(&self) -> Vec<(String, String, u64)> {
        let live_map = self.live_sessions.lock().unwrap();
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
    }

    pub(crate) fn idle_async_settle_candidates(
        &self,
    ) -> Vec<(String, String, AcpBackendKind, String, u64)> {
        let live_map = self.live_sessions.lock().unwrap();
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
    }

    pub(crate) fn claim_idle_async_settlement(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        async_msg_id: &str,
        now_ms: u64,
        required_settle_ms: u64,
    ) -> bool {
        let mut live_map = self.live_sessions.lock().unwrap();
        if let Some(live) = live_map.get_mut(thread_id)
            && !live.phase.has_active_turn()
            && live.acp_session_id == acp_session_id
            && live.phase.async_msg_id() == Some(async_msg_id)
            && now_ms.saturating_sub(live.last_async_activity_ms) >= required_settle_ms
        {
            let _ = live.phase.transition(AgentEvent::AsyncMessageSettled);
            true
        } else {
            false
        }
    }
}

impl AppServer {
    /// Cancels all active ACP turns for `bot_id` across all threads and invalidates its sessions.
    pub fn cancel_bot_turns(&self, bot_id: &str) {
        let canonical = bots::canonical_bot_id(bot_id);
        let primary_thread = canban_bots::bot_thread_id(canonical);
        let mut thread_ids: BTreeSet<String> = {
            let live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            live.iter()
                .filter(|(tid, sess)| {
                    sess.bot_id.as_deref() == Some(canonical) || tid.as_str() == primary_thread
                })
                .map(|(tid, _)| tid.clone())
                .collect()
        };
        thread_ids.insert(primary_thread);
        for tid in thread_ids {
            let _ = self.cancel_acp_turn(&tid);
            self.evict_live_session(&tid);
        }
        self.invalidate_bot_sessions(canonical);
    }

    /// Invalidates all warm ACP sessions for `bot_id`, revokes their MCP tokens, and marks
    /// persisted idle sessions closed so the next turn rotates cleanly with updated config/memory.
    /// Any currently active turn is flagged `invalidated = true` and evicted on completion.
    pub fn invalidate_bot_sessions(&self, bot_id: &str) {
        let canonical = bots::canonical_bot_id(bot_id);
        let removed_cmds = self
            .acp_runtime
            .discovery
            .invalidate_bot_commands(canonical);
        if removed_cmds {
            self.emit("bot_commands", Some(canonical.to_owned()));
        }
        let primary_thread = canban_bots::bot_thread_id(canonical);
        let mut invalidated_threads = BTreeSet::from([primary_thread.clone()]);
        let removed_sessions: Vec<LiveAcpSession> = {
            let mut live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            let mut keys_to_remove = Vec::new();
            for (tid, sess) in live.iter_mut() {
                if sess.bot_id.as_deref() == Some(canonical) || tid.as_str() == primary_thread {
                    if sess.phase.has_active_turn() {
                        let _ = sess.phase.transition(AgentEvent::Invalidate);
                    } else {
                        invalidated_threads.insert(tid.clone());
                        keys_to_remove.push(tid.clone());
                    }
                }
            }
            keys_to_remove
                .into_iter()
                .filter_map(|k| live.remove(&k))
                .collect()
        };
        for old in removed_sessions {
            self.cleanup_evicted_live_session(old, true);
        }
        let now_ms = self.now_ms();
        let orch_updates: Vec<(String, usize, Vec<canban_types::ChatMessage>)> = self
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| {
                if let Ok(all_threads) = db.list_chat_threads(true) {
                    for th in all_threads {
                        if th.bot_id.as_deref() == Some(canonical) {
                            invalidated_threads.insert(th.id);
                        }
                    }
                }
                let mut updates = Vec::new();
                for tid in &invalidated_threads {
                    if let Some(mut sess) = db.latest_acp_session_for_thread(tid)?
                        && !sess.state.is_active()
                        && sess.provider_session_id.is_some()
                    {
                        sess.provider_session_id = None;
                        sess.state = AcpSessionState::Closed;
                        sess.generation = sess.generation.saturating_add(1);
                        sess.updated_at = now_ms;
                        db.save_acp_session(&sess)?;
                        let (orch_count, orch_msgs) = db.reconcile_orchestration_for_thread(
                            tid,
                            Some(&sess.id),
                            now_ms,
                            "Bot configuration updated",
                        )?;
                        if orch_count > 0 || !orch_msgs.is_empty() {
                            updates.push((tid.clone(), orch_count, orch_msgs));
                        }
                    }
                }
                Ok(updates)
            })
            .unwrap_or_default();
        for (tid, orch_count, orch_msgs) in orch_updates {
            for msg in &orch_msgs {
                self.emit_chat_delta(&tid, msg);
            }
            if orch_count > 0 || !orch_msgs.is_empty() {
                self.emit_orchestration_delta(&tid, None, None, None);
            }
        }
    }

    /// Attempts to claim a live `RunningPrompt` (or pipelined `SteeringNative`) session for native
    /// in-turn steering (Codex `turn/steer` or `Agy` concurrent `session/prompt` baton-handoff)
    /// without cancelling or respawning the process.
    ///
    /// Returns `Some(NativeSteerClaim)` when the live session supports native steer, is not
    /// invalidated, has no open `pending_permissions` for this thread/session/turn, and matches
    /// the thread's current configured engine/profile/orchestrator and any caller overrides.
    pub(crate) fn try_claim_native_steer(
        &self,
        thread_id: &str,
        bot_override: Option<&str>,
        profile_override: Option<&str>,
        cwd_override: Option<&str>,
    ) -> Option<NativeSteerClaim> {
        let thread_id = bots::canonical_thread_id(thread_id);
        {
            let live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            let entry = live_map.get(thread_id)?;
            if !entry.phase.can_native_steer() || entry.closed_reason.is_some() {
                return None;
            }
        }
        let (desired_backend, desired_profile, desired_orchestrator) =
            self.resolve_thread_live_session_target(thread_id, bot_override, profile_override)?;

        // Strict lock order: `thread_lock` (caller) -> `active_turns` -> `live_sessions` ->
        // `pending_permissions`. Capture the claimed turn's cancellation token so an explicit
        // `chat.cancel` settling quickly before `spawn_native_steer_or_fallback` runs can never
        // resurrect the cancelled turn.
        self.acp_runtime.turns.with_active_turn_for_steer(
            thread_id,
            |turn_cancel, expected_active_msg_id| {
                if turn_cancel
                    .as_ref()
                    .is_some_and(TurnCancelToken::is_cancelled)
                {
                    return None;
                }
                let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
                let entry = live_map.get_mut(thread_id)?;
                if !entry.phase.can_native_steer() || entry.closed_reason.is_some() {
                    return None;
                }
                if entry.backend_kind != desired_backend || entry.profile_id != desired_profile {
                    return None;
                }
                if desired_backend == AcpBackendKind::Agy
                    && entry.active_orchestrator != desired_orchestrator
                {
                    return None;
                }
                if let Some(bid) = bot_override
                    && entry.bot_id.as_deref() != Some(bots::canonical_bot_id(bid))
                {
                    return None;
                }
                if let Some(pid) = profile_override
                    && entry.profile_id != pid
                {
                    return None;
                }
                if let Some(cwd) = cwd_override
                    && entry.cwd != cwd
                {
                    return None;
                }
                let active_msg_id = entry.phase.active_msg_id()?.to_owned();
                let turn_msg_cell = Arc::clone(entry.active_msg_id_cell.as_ref()?);
                if let Some(expected_mid) = expected_active_msg_id
                    && expected_mid != active_msg_id
                {
                    return None;
                }
                // Do NOT send native steer (especially concurrent `session/prompt` on `Agy`) into an
                // unanswered `session/request_permission`.
                {
                    let perms = self
                        .acp_runtime
                        .sessions
                        .pending_permissions
                        .lock()
                        .unwrap();
                    let has_open_permission = perms.values().any(|p| {
                        p.thread_id == thread_id
                            || p.acp_session_id == entry.acp_session_id
                            || p.message_id == active_msg_id
                    });
                    if has_open_permission {
                        return None;
                    }
                }
                let _ = entry.phase.transition(AgentEvent::RequestNativeSteer);
                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                let prev_steer_done = entry.native_steer_tail.replace(done_rx);
                Some(NativeSteerClaim {
                    session: Arc::clone(&entry.session),
                    provider_session_id: entry.provider_session_id.clone(),
                    turn_msg_cell,
                    turn_cancel,
                    prev_steer_done,
                    done_tx,
                })
            },
        )
    }

    /// Releases a claimed native steer transition back to `RunningPrompt` when DB persistence
    /// failed or resolved idempotently without dispatching a steer RPC.
    pub(crate) fn release_native_steer_claim(&self, thread_id: &str) {
        let thread_id = bots::canonical_thread_id(thread_id);
        let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
        if let Some(entry) = live_map.get_mut(thread_id) {
            let _ = entry.phase.transition(AgentEvent::NativeSteerFailed);
        }
    }

    /// Acquires a live ACP session for a turn via warm reuse (with cancel-settle wait, idle flush,
    /// and live model/mode/effort switching) or cold spawn (`MCP` token + transport connect +
    /// `session/load` / `session/new` + persistent pump launch).
    ///
    /// Returns `Ok(None)` when the turn was cleanly cancelled before acquiring a session.
    pub(super) async fn acquire_turn_session(
        self: &Arc<Self>,
        turn: &LiveTurnHandle<'_>,
        req: &SessionTurnRequest,
        prepared: &PreparedAcpTurn,
        assistant_msg_id: &str,
    ) -> Result<Option<AcquiredTurnSession>> {
        let active_msg_id_cell = Arc::clone(turn.active_msg_id_cell);
        let acp_session_id = turn.acp_session_id;
        let backend_kind = turn.backend_kind;
        let profile_id = prepared.profile_id.as_str();
        let cwd = prepared.cwd.as_str();
        let bot_opt = prepared.bot_opt.as_ref();
        let thread = turn.thread;
        let prev_session = prepared.prev_session.as_ref();
        let compacted_ctx = prepared.compacted_ctx.as_str();
        let cancel = turn.cancel;

        let now_ms = self.now_ms();
        let turn_bot_id = bot_opt.map(|b| b.id.clone());
        let cfg = self.config();
        let default_agent = self.default_acp_agent();
        let profile_for_defaults = self.resolve_acp_runtime(&cfg, profile_id).ok();
        let resolved_session = self.resolve_session_target(
            &cfg,
            thread,
            bot_opt,
            backend_kind,
            profile_for_defaults.as_ref(),
            &default_agent,
        );
        let raw_desired_model = resolved_session.configured_model;
        let raw_desired_effort = resolved_session.configured_effort;
        let effective_orchestrator = resolved_session.effective_orchestrator;
        let cached_caps = self.acp_runtime.cached_capabilities(backend_kind.as_str());
        let cached_available_models = cached_caps
            .as_ref()
            .map(|c| c.models.clone())
            .unwrap_or_default();
        let cached_available_modes = cached_caps.map(|c| c.modes).unwrap_or_default();
        let desired_effort = clamp_desired_effort(
            backend_kind,
            raw_desired_model.as_deref(),
            raw_desired_effort.clone(),
            &cached_available_models,
        );
        let desired_model = resolve_effective_wire_model_id(
            backend_kind,
            raw_desired_model.as_deref(),
            desired_effort.as_deref(),
            &cached_available_models,
        );
        let desired_mode_res = resolve_effective_mode(
            backend_kind,
            bot_opt,
            req.source_trust,
            &cached_available_modes,
        );
        if let Some(ref warn) = desired_mode_res.warning {
            eprintln!(
                "Canban agent mode warning (thread={}, backend={}): {warn}",
                thread.id,
                backend_kind.as_str()
            );
        }
        let desired_mode = desired_mode_res.mode_id;

        // 1. Warm reuse -> 2. session/load -> 3. fallback session/new
        // Warm reuse requires an exact match on `source_trust` and `bot_id` (in addition to
        // backend, profile, cwd, and Agy orchestrator config) so a `TrustedOwner` MCP token or
        // another Bot's memory/instructions/policy can never leak across turns. If only `model`,
        // `mode`, or `reasoning_effort` changed on a warm session, attempt live switching via
        // `session/set_model` / `session/set_mode` / `set_reasoning_effort`; if unsupported,
        // evict and rotate cleanly on this turn.
        let target = WarmReuseTarget {
            backend_kind,
            profile_id,
            turn_bot_id: &turn_bot_id,
            cwd,
            source_trust: req.source_trust,
            effective_orchestrator: &effective_orchestrator,
        };
        let warm_candidate = if !req.force_new_context {
            // If the warm session for this thread is currently settling a `session/cancel`
            // from `chat.cancel` or `chat.steer` AND still matches this turn's engine/orchestrator
            // config, await its settlement with a bounded deterministic timeout so the next turn
            // serializes cleanly onto the exact same warm ACP process without a cold respawn or
            // dual-process race. When the cancelling session no longer matches (e.g. engine or
            // Agy orchestrator switched), skip waiting and evict it lazily below.
            let pending_cancel_rx = {
                let live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
                live.get(&thread.id).and_then(|existing| {
                    if existing.phase.is_cancelling()
                        && !existing.phase.is_invalidated()
                        && target.matches(existing)
                    {
                        existing.cancelling.as_ref().map(|tx| {
                            (
                                tx.subscribe(),
                                existing.phase.active_msg_id().map(str::to_owned),
                            )
                        })
                    } else {
                        None
                    }
                })
            };
            if let Some((mut cancel_rx, cancelling_msg_id)) = pending_cancel_rx {
                let settle_wait = async {
                    let _ = cancel_rx.wait_for(|&settled| settled).await;
                };
                let settled_in_time = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(None);
                    }
                    res = tokio::time::timeout(
                        std::time::Duration::from_millis(WARM_CANCEL_SETTLE_TIMEOUT_MS),
                        settle_wait,
                    ) => res.is_ok(),
                };
                if !settled_in_time {
                    // Hung cancel: transition via `CancelSettleTimeout`, evict the unresponsive
                    // warm session, reap its child process, revoke its process-scoped MCP token,
                    // and fall back to cold-spawn + `session/load`.
                    let evicted = {
                        let mut live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
                        if live.get(&thread.id).is_some_and(|e| {
                            e.phase.is_cancelling()
                                && e.phase.active_msg_id().map(str::to_owned) == cancelling_msg_id
                        }) {
                            live.remove(&thread.id)
                        } else {
                            None
                        }
                    };
                    if let Some(mut old) = evicted {
                        let effects = old.phase.transition(AgentEvent::CancelSettleTimeout);
                        self.execute_agent_effects(
                            &thread.id,
                            old.backend_kind,
                            Some(&mut old),
                            effects,
                        );
                    }
                }
            }

            let mut live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let can_reuse = live.get(&thread.id).is_some_and(|existing| {
                existing.phase.can_reuse_warm() && target.matches(existing)
            });
            if can_reuse {
                let existing = live.get_mut(&thread.id).unwrap();
                let prev_async_msg = existing.phase.async_msg_id().map(str::to_owned);
                let _ = existing.phase.transition(AgentEvent::BeginPrepareTurn {
                    session_id: acp_session_id.to_owned(),
                    active_msg_id: assistant_msg_id.to_owned(),
                });
                existing.acp_session_id = acp_session_id.to_owned();
                existing.cancelling = None;
                existing.aborted.store(false, Ordering::SeqCst);
                existing.native_steer_tail = None;
                existing.active_msg_id_cell = Some(Arc::clone(&active_msg_id_cell));
                Some(ClaimedWarmSession {
                    session: existing.session.clone(),
                    provider_session_id: existing.provider_session_id.clone(),
                    existing_acp_session_id: existing.acp_session_id.clone(),
                    active_model: existing.active_model.clone(),
                    active_mode: existing.active_mode.clone(),
                    active_reasoning_effort: existing.active_reasoning_effort.clone(),
                    abort_turn: Arc::clone(&existing.abort_turn),
                    aborted: Arc::clone(&existing.aborted),
                    pump: existing.pump.clone(),
                    prev_async_msg,
                })
            } else {
                let displaced = if live.get(&thread.id).is_some_and(|e| {
                    !e.phase.has_active_turn()
                        || (e.phase.is_cancelling()
                            && (e.phase.is_invalidated() || !target.matches(e)))
                }) {
                    live.remove(&thread.id)
                } else {
                    None
                };
                drop(live);
                if let Some(old) = displaced {
                    let mark_closed = old.acp_session_id != acp_session_id;
                    self.cleanup_evicted_live_session(old, mark_closed);
                }
                None
            }
        } else {
            // Drop any stale warm session on explicit New Context.
            self.evict_live_session(&thread.id);
            None
        };

        let mut force_fresh_session = req.force_new_context;
        if let Some(claimed) = warm_candidate {
            // Flush buffered Idle events into any open async wakeup message AND park the pump
            // so zero Idle updates or permissions can interleave while we finalize
            // `async_msg_id`, perform live model/mode switches, and `attach_turn`.
            let (mut warm_alive, flushed_async_msg) = match claimed
                .pump
                .flush_and_park(claimed.prev_async_msg.clone(), cancel)
                .await
            {
                FlushAndParkOutcome::Cancelled => {
                    self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                    return Ok(None);
                }
                FlushAndParkOutcome::Parked {
                    alive,
                    async_msg_id,
                } => (alive, async_msg_id),
            };
            if cancel.is_cancelled() {
                self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                return Ok(None);
            }

            // Finalize any open (or freshly flushed) async wakeup message BEFORE switching into
            // the new turn.
            if let Some(async_mid) = flushed_async_msg {
                let (msg_status, err_opt) = if warm_alive {
                    (ChatMessageStatus::Completed, None)
                } else {
                    (
                        ChatMessageStatus::Failed,
                        Some("Agent session closed before next turn".to_owned()),
                    )
                };
                self.finalize_async_acp_message(AsyncMessageFinalize {
                    msg_id: &async_mid,
                    thread_id: &thread.id,
                    acp_session_id: &claimed.existing_acp_session_id,
                    backend_kind,
                    msg_status,
                    target_sess_state: None,
                    error: err_opt,
                });
            }

            if !warm_alive {
                let removed = {
                    let mut live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
                    if live
                        .get(&thread.id)
                        .is_some_and(|e| e.acp_session_id == claimed.existing_acp_session_id)
                    {
                        live.remove(&thread.id)
                    } else {
                        None
                    }
                };
                if let Some(old) = removed {
                    let mark_closed = old.acp_session_id != acp_session_id;
                    self.cleanup_evicted_live_session(old, mark_closed);
                }
            } else {
                let mut live_switch_ok = true;
                if desired_model != claimed.active_model {
                    match desired_model {
                        Some(ref model_id) => {
                            let res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                                    return Ok(None);
                                }
                                r = claimed.session.session_set_model(AcpSessionSetModelParams {
                                    session_id: claimed.provider_session_id.clone(),
                                    model_id: model_id.clone(),
                                }) => r,
                            };
                            if cancel.is_cancelled() {
                                self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                                return Ok(None);
                            }
                            if res.is_err() {
                                live_switch_ok = false;
                            }
                        }
                        None => {
                            // Clearing model back to provider default requires session rotation.
                            live_switch_ok = false;
                        }
                    }
                }
                if live_switch_ok && desired_mode != claimed.active_mode {
                    match desired_mode {
                        Some(ref mode_id) => {
                            let res = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                                    return Ok(None);
                                }
                                r = claimed.session.session_set_mode(AcpSessionSetModeParams {
                                    session_id: claimed.provider_session_id.clone(),
                                    mode_id: mode_id.clone(),
                                }) => r,
                            };
                            if cancel.is_cancelled() {
                                self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                                return Ok(None);
                            }
                            if let Err(err) = res {
                                if !is_acp_method_not_found(&err) {
                                    eprintln!(
                                        "Canban agent session/set_mode warning (thread={}, backend={}, mode_id={mode_id}): {err:#}; rotating session",
                                        thread.id,
                                        backend_kind.as_str()
                                    );
                                }
                                live_switch_ok = false;
                            }
                        }
                        None => {
                            // Clearing mode back to provider default requires session rotation.
                            live_switch_ok = false;
                        }
                    }
                }
                if live_switch_ok && desired_effort != claimed.active_reasoning_effort {
                    let res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                            return Ok(None);
                        }
                        r = claimed.session.set_reasoning_effort(desired_effort.clone()) => r,
                    };
                    if cancel.is_cancelled() {
                        self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
                        return Ok(None);
                    }
                    if res.is_err() {
                        live_switch_ok = false;
                    }
                }
                let mut turn_closed_rx = None;
                if live_switch_ok {
                    match claimed
                        .pump
                        .attach_turn(
                            TurnAttachSpec {
                                assistant_msg_id: Arc::clone(&active_msg_id_cell),
                                acp_session_id: acp_session_id.to_owned(),
                                bot_id: turn_bot_id.clone(),
                                source_trust: req.source_trust,
                                thread: thread.clone(),
                                cancel: cancel.clone(),
                            },
                            cancel,
                        )
                        .await
                    {
                        AttachTurnOutcome::Attached(closed_rx) => {
                            turn_closed_rx = Some(closed_rx);
                        }
                        AttachTurnOutcome::Cancelled => {
                            self.handle_prepare_turn_cancel(
                                turn,
                                assistant_msg_id,
                                Some(&claimed.pump),
                            );
                            return Ok(None);
                        }
                        AttachTurnOutcome::PumpClosed => {
                            warm_alive = false;
                        }
                    }
                }
                if live_switch_ok
                    && warm_alive
                    && let Some(closed_rx) = turn_closed_rx
                {
                    let mut live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
                    if cancel.is_cancelled() {
                        drop(live);
                        self.handle_prepare_turn_cancel(
                            turn,
                            assistant_msg_id,
                            Some(&claimed.pump),
                        );
                        return Ok(None);
                    }
                    if let Some(existing) = live.get_mut(&thread.id) {
                        existing.active_model = desired_model.clone();
                        existing.active_mode = desired_mode.clone();
                        existing.active_reasoning_effort = desired_effort.clone();
                    }
                    return Ok(Some(AcquiredTurnSession {
                        session: claimed.session,
                        provider_session_id: claimed.provider_session_id,
                        started_fresh: false,
                        abort_turn: claimed.abort_turn,
                        aborted: claimed.aborted,
                        pump: claimed.pump,
                        turn_closed_rx: closed_rx,
                    }));
                } else {
                    let removed = {
                        let mut live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
                        if live
                            .get(&thread.id)
                            .is_some_and(|e| e.acp_session_id == claimed.existing_acp_session_id)
                        {
                            live.remove(&thread.id)
                        } else {
                            None
                        }
                    };
                    if let Some(old) = removed {
                        let mark_closed = old.acp_session_id != acp_session_id;
                        self.cleanup_evicted_live_session(old, mark_closed);
                    }
                    if !live_switch_ok {
                        force_fresh_session = true;
                    }
                }
            }
        }

        // Ensure any evicted or cancel-timed-out child process for this thread has been killed
        // and reaped before launching a replacement process, preventing overlapping concurrent
        // `session/prompt` execution on the same thread.
        if !self.await_pending_eviction_kills(&thread.id, cancel).await {
            self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
            return Ok(None);
        }

        // Cold spawn path: issue process-scoped MCP token, connect transport, handshake
        // `session/load` or `session/new`, reconcile initial model/mode/effort, insert into
        // `live_sessions`, and start the persistent `AcpSessionPump`.
        let enabled_toolsets = bot_opt
            .map(|b| b.enabled_toolsets.clone())
            .unwrap_or_else(|| {
                let defaults = if thread.owner.is_conversation() {
                    canban_bots::DEFAULT_CONVERSATION_TOOLSETS
                } else {
                    canban_bots::DEFAULT_PROJECT_TOOLSETS
                };
                defaults.iter().map(|s| (*s).to_owned()).collect()
            });
        let actor_kind = match &thread.owner {
            canban_bots::ThreadOwner::Bot { .. } => McpActorKind::Bot,
            canban_bots::ThreadOwner::Resource(r)
                if r.kind == "conversation" || r.kind == "autopilot" =>
            {
                McpActorKind::Bot
            }
            canban_bots::ThreadOwner::Resource(r) if r.kind == "card" => McpActorKind::CardAgent,
            canban_bots::ThreadOwner::Resource(_) => McpActorKind::WorkflowAgent,
        };
        let resource_ref = match &thread.owner {
            canban_bots::ThreadOwner::Bot { .. } => None,
            canban_bots::ThreadOwner::Resource(r) => Some(r.clone()),
        };
        let claims = McpTokenClaims {
            actor_kind,
            bot_id: bot_opt.map(|b| b.id.clone()),
            scope_id: thread.scope_id.clone(),
            resource_ref,
            source_trust: req.source_trust,
            enabled_toolsets,
            issued_at: now_ms as i64,
            expires_at: None,
        };
        if cancel.is_cancelled() {
            self.handle_prepare_turn_cancel(turn, assistant_msg_id, None);
            return Ok(None);
        }
        // Bind MCP token lifetime strictly to this unique spawned process instance so an old
        // turn's cleanup or failed cold-spawn can NEVER revoke a warm process's MCP token.
        let live_process_id = format!("proc-{}", self.next_id());
        let raw_token = self.mcp_registry.issue_token(&live_process_id, claims)?;
        struct UninsertedProcTokenGuard<'a> {
            server: &'a AppServer,
            proc_id: Option<String>,
        }
        impl Drop for UninsertedProcTokenGuard<'_> {
            fn drop(&mut self) {
                if let Some(pid) = self.proc_id.take() {
                    self.server.mcp_registry.revoke_session(&pid);
                }
            }
        }
        let mut proc_token_guard = UninsertedProcTokenGuard {
            server: self,
            proc_id: Some(live_process_id.clone()),
        };
        let mcp_bridge = canban_acp::McpBridgeConfig::new(
            self.cli.to_string_lossy().into_owned(),
            raw_token,
            self.mcp_endpoint().to_string_lossy().into_owned(),
        );

        let config = self.config();
        let profile = self.resolve_acp_runtime(&config, profile_id)?;
        let (_, mut launch_cfg) = self.build_acp_launch_config(
            &profile,
            cwd,
            mcp_bridge,
            (!compacted_ctx.is_empty()).then_some(compacted_ctx.to_owned()),
        )?;
        launch_cfg.model = desired_model.clone();
        launch_cfg.mode = desired_mode.clone();
        launch_cfg.reasoning_effort = desired_effort.clone();
        if backend_kind == AcpBackendKind::Agy
            && raw_desired_model
                .as_deref()
                .is_some_and(canban_bots::is_orchestrator_model_id)
        {
            let probed_agy = self.probed_agy_models();
            let orch_args = build_agy_orchestrator_pre_args(
                effective_orchestrator.as_ref(),
                &cached_available_models,
                &probed_agy,
            );
            launch_cfg.pre_args.extend(orch_args);
        }

        let transport = self.acp_runtime.transport();
        let sess = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Ok(None);
            }
            r = transport.connect(&launch_cfg) => r?,
        };
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let init = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Ok(None);
            }
            r = sess.initialize(AcpInitializeParams::default()) => r?,
        };
        if cancel.is_cancelled() {
            return Ok(None);
        }

        let prior_provider_id = if force_fresh_session {
            None
        } else {
            prev_session.and_then(|s| s.provider_session_id.clone())
        };

        let (provider_id, fresh) = if let Some(prev_pid) = prior_provider_id {
            let mut load_fut = sess.session_load(launch_cfg.session_load_params(&prev_pid));
            let load_res = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Ok(None);
                    }
                    res = &mut load_fut => break res,
                    ev = sess.next_event() => {
                        if matches!(ev, Some(AcpEvent::Closed { .. }) | None) {
                            break Err(anyhow::anyhow!(
                                "Agent session closed during session/load"
                            ));
                        }
                        // Capture `available_commands_update` if advertised during load;
                        // discard historical chat replay notifications so they neither
                        // fill the bounded event channel nor leak into the upcoming turn.
                        if let Some(AcpEvent::SessionUpdate(update)) = ev {
                            self.maybe_record_available_commands(
                                turn_bot_id.as_deref(),
                                backend_kind,
                                Some(cwd),
                                &update.update,
                            );
                        }
                    }
                }
            };
            if cancel.is_cancelled() {
                return Ok(None);
            }
            match load_res {
                Ok(loaded) => {
                    // Drain any replay notifications already buffered ahead of the
                    // `session/load` response before starting the new turn.
                    while let Some(ev) = sess.try_next_event() {
                        match ev {
                            AcpEvent::Closed { reason } => {
                                anyhow::bail!(
                                    "{}",
                                    reason.unwrap_or_else(|| {
                                        "Agent session closed after session/load".to_owned()
                                    })
                                );
                            }
                            AcpEvent::SessionUpdate(update) => {
                                self.maybe_record_available_commands(
                                    turn_bot_id.as_deref(),
                                    backend_kind,
                                    Some(cwd),
                                    &update.update,
                                );
                            }
                            _ => {}
                        }
                    }
                    if self
                        .acp_runtime
                        .cached_capabilities(backend_kind.as_str())
                        .is_none()
                    {
                        let caps = AcpAgentCapabilities::from_handshake(&init, None);
                        self.record_acp_capabilities(backend_kind.as_str(), caps);
                    }
                    let resolved = if loaded.session_id.trim().is_empty() {
                        prev_pid
                    } else {
                        loaded.session_id
                    };
                    (resolved, false)
                }
                Err(load_err) => {
                    // If the transport closed / EOF'd during `session/load`, fail cleanly
                    // rather than attempting `session/new` on a dead pipe.
                    let msg_lower = load_err.to_string().to_ascii_lowercase();
                    if msg_lower.contains("closed") || msg_lower.contains("eof") {
                        return Err(load_err);
                    }
                    let created = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Ok(None);
                        }
                        r = sess.session_new(launch_cfg.session_new_params()) => r?,
                    };
                    if cancel.is_cancelled() {
                        return Ok(None);
                    }
                    let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
                    self.record_acp_capabilities(backend_kind.as_str(), caps);
                    (created.session_id, true)
                }
            }
        } else {
            let created = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Ok(None);
                }
                r = sess.session_new(launch_cfg.session_new_params()) => r?,
            };
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let caps = AcpAgentCapabilities::from_handshake(&init, Some(&created));
            self.record_acp_capabilities(backend_kind.as_str(), caps);
            (created.session_id, true)
        };

        let fresh_caps = self.acp_runtime.cached_capabilities(backend_kind.as_str());
        let available_models = fresh_caps
            .as_ref()
            .map(|c| c.models.clone())
            .unwrap_or_default();
        let available_modes = fresh_caps.map(|c| c.modes).unwrap_or_default();
        let resolved_effort = clamp_desired_effort(
            backend_kind,
            raw_desired_model.as_deref(),
            raw_desired_effort,
            &available_models,
        );
        let resolved_model_id = resolve_effective_wire_model_id(
            backend_kind,
            raw_desired_model.as_deref(),
            resolved_effort.as_deref(),
            &available_models,
        );
        if let Some(ref model_id) = resolved_model_id {
            let set_model_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Ok(None);
                }
                r = sess.session_set_model(AcpSessionSetModelParams {
                    session_id: provider_id.clone(),
                    model_id: model_id.clone(),
                }) => r,
            };
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if let Err(err) = set_model_res
                && !is_acp_method_not_found(&err)
            {
                return Err(err);
            }
        }
        let resolved_mode =
            resolve_effective_mode(backend_kind, bot_opt, req.source_trust, &available_modes);
        if let Some(ref warn) = resolved_mode.warning {
            eprintln!(
                "Canban agent mode warning (thread={}, backend={}): {warn}",
                thread.id,
                backend_kind.as_str()
            );
        }
        let mut resolved_mode_id = resolved_mode.mode_id;
        if let Some(ref mode_id) = resolved_mode_id {
            let set_mode_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Ok(None);
                }
                r = sess.session_set_mode(AcpSessionSetModeParams {
                    session_id: provider_id.clone(),
                    mode_id: mode_id.clone(),
                }) => r,
            };
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if let Err(err) = set_mode_res {
                if is_acp_method_not_found(&err) {
                    // Backend does not implement `session/set_mode`; continue silently.
                } else if is_acp_invalid_params(&err) {
                    eprintln!(
                        "Canban agent session/set_mode rejected (thread={}, backend={}, mode_id={mode_id}): {err:#}; continuing with backend default mode",
                        thread.id,
                        backend_kind.as_str()
                    );
                    resolved_mode_id = None;
                } else {
                    return Err(err);
                }
            }
        }
        if resolved_effort.is_some() {
            let set_effort_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Ok(None);
                }
                r = sess.set_reasoning_effort(resolved_effort.clone()) => r,
            };
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if let Err(err) = set_effort_res
                && !is_acp_method_not_found(&err)
            {
                return Err(err);
            }
        }

        let abort_turn = Arc::new(tokio::sync::Notify::new());
        let aborted = Arc::new(AtomicBool::new(false));
        let (pump_runner, pump, closed_rx) = AcpSessionPump::new(
            Arc::clone(self),
            PumpSessionContext {
                thread: thread.clone(),
                acp_session_id: acp_session_id.to_owned(),
                backend_kind,
                profile_id: profile_id.to_owned(),
                bot_id: turn_bot_id.clone(),
                cwd: cwd.to_owned(),
                source_trust: req.source_trust,
            },
            Arc::clone(&sess),
            Arc::clone(&active_msg_id_cell),
            cancel.clone(),
        );
        let displaced = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if cancel.is_cancelled() {
                return Ok(None);
            }
            // Ownership of `live_process_id`'s MCP token transfers to `LiveAcpSession`.
            proc_token_guard.proc_id = None;
            live_map.insert(
                thread.id.clone(),
                LiveAcpSession {
                    thread_id: thread.id.clone(),
                    live_process_id: live_process_id.clone(),
                    acp_session_id: acp_session_id.to_owned(),
                    provider_session_id: provider_id.clone(),
                    backend_kind,
                    profile_id: profile_id.to_owned(),
                    bot_id: turn_bot_id,
                    cwd: cwd.to_owned(),
                    source_trust: req.source_trust,
                    active_model: resolved_model_id,
                    active_mode: resolved_mode_id,
                    active_reasoning_effort: resolved_effort,
                    active_orchestrator: effective_orchestrator,
                    session: Arc::clone(&sess),
                    phase: AgentSessionPhase::Connecting {
                        live_process_id,
                        session_id: acp_session_id.to_owned(),
                        active_msg_id: assistant_msg_id.to_owned(),
                        invalidated: false,
                    },
                    last_async_activity_ms: 0,
                    pump: pump.clone(),
                    closed_reason: None,
                    cancelling: None,
                    abort_turn: Arc::clone(&abort_turn),
                    aborted: Arc::clone(&aborted),
                    native_steer_tail: None,
                    active_msg_id_cell: Some(Arc::clone(&active_msg_id_cell)),
                },
            )
        };
        if let Some(old) = displaced {
            let mark_closed = old.acp_session_id != acp_session_id;
            self.cleanup_evicted_live_session(old, mark_closed);
        }
        pump_runner.spawn();
        Ok(Some(AcquiredTurnSession {
            session: sess,
            provider_session_id: provider_id,
            started_fresh: fresh,
            abort_turn,
            aborted,
            pump,
            turn_closed_rx: closed_rx,
        }))
    }

    /// Cleans up a turn cancelled before reaching `session_prompt`.
    /// - During warm reuse (`PreparingTurn`), transitions via `PrepareCancelled` so the warm
    ///   child process stays alive and parked for immediate steer reuse (zero respawn).
    pub(super) fn handle_prepare_turn_cancel(
        &self,
        turn: &LiveTurnHandle<'_>,
        assistant_msg_id: &str,
        pump_attached_to_this_turn: Option<&SessionPumpHandle>,
    ) {
        let thread_id = turn.thread_id();
        let (effects, dead_session, maybe_backend, cancel_settle_tx, live_pump) = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if let Some(live) = live_map.get_mut(thread_id)
                && live.owns_turn_cell_or_msg(turn.active_msg_id_cell, assistant_msg_id)
            {
                let bk = live.backend_kind;
                let pump = live.pump.clone();
                let effs = live.phase.transition(AgentEvent::PrepareCancelled);
                live.pump.suppress_unsolicited_idle(true);
                live.active_msg_id_cell = None;
                let settle_tx = live.cancelling.take();
                if live.phase.is_dead() {
                    let old = live_map.remove(thread_id);
                    (effs, old, Some(bk), settle_tx, None)
                } else {
                    (effs, None, Some(bk), settle_tx, Some(pump))
                }
            } else {
                (Vec::new(), None, None, None, None)
            }
        };
        let resume_idle = effects
            .iter()
            .any(|e| matches!(e, AgentEffect::ResumeIdleOutput));
        let keep_parked = effects
            .iter()
            .any(|e| matches!(e, AgentEffect::PauseIdleOutputForSteer));
        if dead_session.is_none() {
            if resume_idle {
                if let Some(pump) = live_pump.as_ref().or(pump_attached_to_this_turn) {
                    pump.resume_idle(true);
                }
            } else if keep_parked && let Some(pump) = pump_attached_to_this_turn {
                // Return pump to `Parked` so no idle async message can slip in.
                pump.park_without_waiting();
            }
        }
        if let Some(mut old) = dead_session {
            self.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
        } else if let Some(bk) = maybe_backend {
            self.execute_agent_effects(thread_id, bk, None, effects);
        }
        if let Some(tx) = cancel_settle_tx {
            let _ = tx.send(true);
        }
    }

    pub(super) fn fail_live_session_before_prompt(
        &self,
        turn: &LiveTurnHandle<'_>,
        assistant_msg_id: &str,
        reason: String,
    ) {
        let thread_id = turn.thread_id();
        let removed = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if live_map
                .get(thread_id)
                .is_some_and(|e| e.phase.active_msg_id() == Some(assistant_msg_id))
            {
                live_map.remove(thread_id)
            } else {
                None
            }
        };
        if let Some(mut old) = removed {
            let effects = old.phase.transition(AgentEvent::PromptFailed { reason });
            self.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
        } else {
            self.mark_acp_turn_failed(assistant_msg_id, turn.acp_session_id, &reason);
        }
    }

    pub(super) fn handle_pre_prompt_stream_closed(
        &self,
        turn: &LiveTurnHandle<'_>,
        assistant_msg_id: &str,
        reason: String,
    ) {
        let thread_id = turn.thread_id();
        let removed = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if live_map
                .get(thread_id)
                .is_some_and(|e| e.phase.active_msg_id() == Some(assistant_msg_id))
            {
                live_map.remove(thread_id)
            } else {
                None
            }
        };
        if let Some(mut old) = removed {
            let effects = old.phase.transition(AgentEvent::StreamClosed { reason });
            self.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
        }
    }

    /// Transitions the live session on clean prompt settlement, persists turn token usage before
    /// emitting terminal deltas, executes state-machine effects, finalizes the turn if needed, and
    /// releases the parked persistent pump. Returns the final active assistant message ID.
    pub(super) fn settle_turn_session_outcome(
        &self,
        turn: &LiveTurnHandle<'_>,
        was_cancelled: bool,
        prompt_token_usage: Option<canban_types::TokenUsage>,
        parked_turn: ParkedTurnLease,
    ) -> String {
        let thread = turn.thread;
        let acp_session_id = turn.acp_session_id;
        let backend_kind = turn.backend_kind;
        let pump_alive = parked_turn.pump_alive();
        let (effects, dead_session, cancel_settle_tx, current_msg_id, active_model_snapshot) = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            let cur_mid = turn.current_msg_id();
            if let Some(live) = live_map.get_mut(&thread.id)
                && live.owns_turn_cell(turn.active_msg_id_cell)
            {
                let active_model = live.active_model.clone();
                let close_reason = live.closed_reason.clone();
                let effs = live.phase.transition(AgentEvent::PromptSettled {
                    cancelled: was_cancelled,
                    pump_alive,
                    close_reason,
                });
                live.pump.suppress_unsolicited_idle(was_cancelled);
                live.active_msg_id_cell = None;
                live.native_steer_tail = None;
                let settle_tx = live.cancelling.take();
                if live.phase.is_dead() {
                    (
                        effs,
                        live_map.remove(&thread.id),
                        settle_tx,
                        cur_mid,
                        active_model,
                    )
                } else {
                    (effs, None, settle_tx, cur_mid, active_model)
                }
            } else {
                (Vec::new(), None, None, cur_mid, None)
            }
        };

        let turn_usage_status = if was_cancelled {
            "interrupted"
        } else {
            "completed"
        };
        // Persist token usage BEFORE emitting terminal `FullMessage(Completed)` so no
        // SQLite write sits between terminal delta delivery and `ActiveTurnGuard::drop`
        // (preventing instant client auto-drain from racing `active_turns` release).
        self.record_turn_token_usage(
            thread,
            TurnTokenUsage {
                acp_session_id,
                message_id: Some(&current_msg_id),
                backend_kind,
                active_model: active_model_snapshot.as_deref(),
                prompt_usage: prompt_token_usage,
                status: turn_usage_status,
            },
        );

        let keep_parked = effects
            .iter()
            .any(|e| matches!(e, AgentEffect::PauseIdleOutputForSteer));
        let has_finalize_effect = effects
            .iter()
            .any(|e| matches!(e, AgentEffect::FinalizeActiveTurn { .. }));

        if let Some(mut old) = dead_session {
            self.execute_agent_effects(&thread.id, old.backend_kind, Some(&mut old), effects);
        } else {
            self.execute_agent_effects(&thread.id, backend_kind, None, effects);
        }

        if !has_finalize_effect {
            self.finalize_acp_turn(
                turn.turn_identity(&current_msg_id),
                TurnFinalOutcome::completed_or_interrupted(was_cancelled),
            );
        }

        // Resume pump in `Idle` (suppressing post-cancel trailing frames when
        // `was_cancelled == true` so late abort chunks never spawn ghost async messages,
        // BUG-P3) OR keep `Parked` when a steer is pending.
        let resume_mode = if keep_parked {
            IdleResumeMode::StayParked
        } else if was_cancelled {
            IdleResumeMode::SuppressedAfterCancel
        } else {
            IdleResumeMode::NormalIdle
        };
        parked_turn.resume(resume_mode);
        if let Some(tx) = cancel_settle_tx {
            let _ = tx.send(true);
        }
        current_msg_id
    }

    pub(super) fn fail_turn_session_on_error(
        &self,
        turn: &LiveTurnHandle<'_>,
        err: anyhow::Error,
    ) -> Result<()> {
        let thread = turn.thread;
        let acp_session_id = turn.acp_session_id;
        let backend_kind = turn.backend_kind;
        let (removed, cur_mid_err, err_model_snapshot) = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            let cur_mid = turn.current_msg_id();
            if live_map
                .get(&thread.id)
                .is_some_and(|e| e.owns_turn_cell(turn.active_msg_id_cell))
            {
                let removed = live_map.remove(&thread.id);
                let model = removed.as_ref().and_then(|s| s.active_model.clone());
                (removed, cur_mid, model)
            } else {
                (None, cur_mid, None)
            }
        };
        self.record_turn_token_usage(
            thread,
            TurnTokenUsage {
                acp_session_id,
                message_id: Some(&cur_mid_err),
                backend_kind,
                active_model: err_model_snapshot.as_deref(),
                prompt_usage: None,
                status: if turn.is_cancelled() {
                    "interrupted"
                } else {
                    "failed"
                },
            },
        );
        if let Some(mut old) = removed {
            let reason = err.to_string();
            let effects = old.phase.transition(AgentEvent::PromptFailed { reason });
            self.execute_agent_effects(&thread.id, old.backend_kind, Some(&mut old), effects);
            // If this was a cancelled turn whose transport died, we already finalized cleanly
            // via the state machine (no double-call to `mark_acp_turn_failed`).
            return Ok(());
        }
        if turn.is_cancelled() {
            return Ok(());
        }
        Err(err)
    }

    /// Evicts and reconciles a live session still owned by an abnormally dropped `ActiveTurnGuard`.
    pub(super) fn handle_turn_guard_drop_eviction(
        &self,
        thread_id: &str,
        assistant_msg_id: &Arc<Mutex<String>>,
        active_msg_id: &str,
        graceful_stop: bool,
        can_lock_store: bool,
    ) {
        let evicted_live = if let Ok(mut live_map) = self.acp_runtime.sessions.live_sessions.lock()
            && live_map
                .get(thread_id)
                .is_some_and(|e| e.owns_turn_cell_or_msg(assistant_msg_id, active_msg_id))
        {
            live_map.remove(thread_id)
        } else {
            None
        };
        if let Some(mut old) = evicted_live {
            let reason = if graceful_stop {
                "Agent turn interrupted by server shutdown".to_owned()
            } else {
                "Agent turn terminated unexpectedly".to_owned()
            };
            let effects = old.phase.transition(AgentEvent::TurnGuardDropped {
                graceful_stop,
                reason,
            });
            if can_lock_store {
                self.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
            } else {
                old.signal_evicted();
                self.mcp_registry.revoke_session(&old.live_process_id);
            }
        }
    }

    /// Transitions an active or idle-async live session into cancelling mode, dispatches the
    /// `session/cancel` wire notification, executes remaining state-machine effects, and cancels
    /// pending permissions bound to `thread_id`.
    pub(super) fn cancel_live_session_for_turn(
        &self,
        thread_id: &str,
        for_steer: bool,
        explicit_msg_ids: &mut Vec<String>,
    ) -> (bool, Option<String>) {
        let (
            had_active_live,
            cancel_effects,
            cancel_backend,
            cancel_session_info,
            live_active_msg_id,
        ) = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if let Some(entry) = live_map.get_mut(thread_id)
                && (entry.phase.has_active_turn() || entry.phase.async_msg_id().is_some())
            {
                let active_mid = entry.phase.active_msg_id().map(str::to_owned);
                if let Some(ref mid) = active_mid {
                    if !explicit_msg_ids.iter().any(|m| m == mid) {
                        explicit_msg_ids.push(mid.clone());
                    }
                    self.acp_runtime.turns.remove_folded_swarm_tool_calls(mid);
                }
                if let Some(async_mid) = entry.phase.async_msg_id() {
                    if !explicit_msg_ids.iter().any(|m| m == async_mid) {
                        explicit_msg_ids.push(async_mid.to_owned());
                    }
                    self.acp_runtime
                        .turns
                        .remove_folded_swarm_tool_calls(async_mid);
                }
                let effs = entry
                    .phase
                    .transition(AgentEvent::RequestCancel { for_steer });
                for eff in &effs {
                    if matches!(eff, AgentEffect::ArmCancelSettleSignal) {
                        entry.arm_cancel_settle_signal();
                    }
                }
                let info = (
                    Arc::clone(&entry.session),
                    entry.provider_session_id.clone(),
                );
                (true, effs, Some(entry.backend_kind), Some(info), active_mid)
            } else {
                (false, Vec::new(), None, None, None)
            }
        };

        // Execute non-mutating effects (`SendCancel`, `CancelPendingPermissions`,
        // `FinalizeAsyncMessage`) outside the `live_sessions` lock.
        if let Some((session, provider_id)) = cancel_session_info {
            for eff in &cancel_effects {
                if matches!(eff, AgentEffect::SendCancel) {
                    // Injectable DST fault seam: simulate an unresponsive ACP child that ignores
                    // `session/cancel`, exercising the bounded settle timeout + cold respawn fallback.
                    let drop_cancel_wire = self
                        .check_failpoint("acp.cancel.drop_wire_notification")
                        .is_err();
                    if !drop_cancel_wire {
                        let session_bg = Arc::clone(&session);
                        let provider_bg = provider_id.clone();
                        let spawned = self.spawn_bg(async move {
                            let _ = session_bg
                                .session_cancel(AcpSessionCancelParams {
                                    session_id: provider_bg,
                                })
                                .await;
                        });
                        if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
                            let session = Arc::clone(&session);
                            let provider_id = provider_id.clone();
                            handle.spawn(async move {
                                let _ = session
                                    .session_cancel(AcpSessionCancelParams {
                                        session_id: provider_id,
                                    })
                                    .await;
                            });
                        }
                    }
                }
            }
        }
        if let Some(bk) = cancel_backend {
            let remaining: Vec<AgentEffect> = cancel_effects
                .into_iter()
                .filter(|e| {
                    !matches!(
                        e,
                        AgentEffect::SendCancel | AgentEffect::ArmCancelSettleSignal
                    )
                })
                .collect();
            self.execute_agent_effects(thread_id, bk, None, remaining);
        }

        // Remove any in-memory permission responders bound to this thread and respond cancelled
        // so an idle or active ACP child never hangs waiting for a superseded permission reply.
        let cancelled_responders = self
            .acp_runtime
            .sessions
            .take_permissions_for_thread(thread_id);
        self.cancel_permission_responders(cancelled_responders);
        (had_active_live, live_active_msg_id)
    }

    pub(crate) fn handle_pump_server_stop_for_session(
        &self,
        thread_id: &str,
        acp_session_id: &str,
    ) {
        let removed = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if live_map
                .get(thread_id)
                .is_some_and(|e| e.acp_session_id == acp_session_id && !e.phase.has_active_turn())
            {
                live_map.remove(thread_id)
            } else {
                None
            }
        };
        if let Some(mut old) = removed {
            let effects = old.phase.transition(AgentEvent::ServerStop);
            self.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
        }
    }

    pub(crate) fn handle_idle_or_parked_session_close(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        reason: String,
    ) {
        let removed = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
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
            self.execute_agent_effects(thread_id, old.backend_kind, Some(&mut old), effects);
        }
    }

    pub(crate) fn cancel_permission_responders(&self, responders: Vec<Arc<PermissionResponder>>) {
        for responder in responders {
            let bg_resp = AcpPermissionResponse::cancelled();
            let responder_bg = Arc::clone(&responder);
            let spawned = self.spawn_bg(async move {
                let _ = responder_bg.respond(bg_resp).await;
            });
            if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = responder.respond(AcpPermissionResponse::cancelled()).await;
                });
            }
        }
    }

    /// Unified side-effect executor for [`AgentSessionPhase::transition`].
    ///
    /// All lifecycle transitions route through this single private executor so process eviction,
    /// process-scoped MCP token revocation, permission cancellation, and DB/hook convergence never
    /// diverge.
    fn execute_agent_effects(
        &self,
        thread_id: &str,
        backend_kind: AcpBackendKind,
        mut live_opt: Option<&mut LiveAcpSession>,
        effects: Vec<AgentEffect>,
    ) {
        // Identify the specific message owned by this transition (if any) so stale/evicted
        // turn teardown never cancels pending permissions belonging to a newer active turn.
        let scoped_msg_id = effects.iter().find_map(|eff| match eff {
            AgentEffect::FinalizeActiveTurn { msg_id, .. }
            | AgentEffect::FinalizeAsyncMessage { msg_id, .. } => Some(msg_id.clone()),
            _ => None,
        });
        for effect in effects {
            match effect {
                AgentEffect::SendCancel => {
                    if let Some(live) = live_opt.as_deref() {
                        let drop_cancel_wire = self
                            .check_failpoint("acp.cancel.drop_wire_notification")
                            .is_err();
                        if !drop_cancel_wire {
                            let session_bg = Arc::clone(&live.session);
                            let provider_bg = live.provider_session_id.clone();
                            let spawned = self.spawn_bg(async move {
                                let _ = session_bg
                                    .session_cancel(AcpSessionCancelParams {
                                        session_id: provider_bg,
                                    })
                                    .await;
                            });
                            if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
                                let session = Arc::clone(&live.session);
                                let provider_id = live.provider_session_id.clone();
                                handle.spawn(async move {
                                    let _ = session
                                        .session_cancel(AcpSessionCancelParams {
                                            session_id: provider_id,
                                        })
                                        .await;
                                });
                            }
                        }
                    }
                }
                AgentEffect::ArmCancelSettleSignal => {
                    if let Some(live) = live_opt.as_deref_mut() {
                        live.arm_cancel_settle_signal();
                    }
                }
                AgentEffect::NotifyCancelSettled => {
                    if let Some(live) = live_opt.as_deref_mut() {
                        live.notify_cancel_settled();
                    }
                }
                AgentEffect::PauseIdleOutputForSteer | AgentEffect::ResumeIdleOutput => {
                    // Handled by `settle_turn_session_outcome`'s `ParkedTurnLease` resume channel.
                }
                AgentEffect::SignalProcessEvicted => {
                    if let Some(live) = live_opt.as_deref() {
                        live.signal_evicted();
                        self.acp_runtime
                            .turns
                            .try_remove_folded_swarm_tool_calls(&format!(
                                "__idle_session__:{}",
                                live.acp_session_id
                            ));
                        self.schedule_evicted_session_kill(thread_id, Arc::clone(&live.session));
                    }
                }
                AgentEffect::RevokeSessionAuth { live_process_id } => {
                    self.mcp_registry.revoke_session(&live_process_id);
                }
                AgentEffect::CancelPendingPermissions {
                    session_id: acp_session_id,
                } => {
                    // Strict lock order: `active_turns -> pending_permissions`.
                    let cancelled_responders = self.acp_runtime.turns.with_active_owner_msg_id(
                        thread_id,
                        |active_owner_msg_id| {
                            self.acp_runtime.sessions.take_permissions_for_effect(
                                thread_id,
                                &acp_session_id,
                                scoped_msg_id.as_deref(),
                                active_owner_msg_id,
                                live_opt.is_none(),
                            )
                        },
                    );
                    self.cancel_permission_responders(cancelled_responders);
                }
                AgentEffect::FinalizeActiveTurn {
                    msg_id,
                    session_id: acp_session_id,
                    msg_status,
                    session_state,
                    error,
                    unexpected_exit,
                    preserve_merge_batch_running,
                } => {
                    self.finalize_acp_turn(
                        TurnIdentity {
                            msg_id: &msg_id,
                            thread_id,
                            acp_session_id: &acp_session_id,
                        },
                        TurnFinalOutcome {
                            msg_status,
                            sess_state: session_state,
                            last_error: error,
                            unexpected_exit,
                            preserve_merge_batch_running,
                        },
                    );
                }
                AgentEffect::FinalizeAsyncMessage {
                    msg_id,
                    session_id: acp_session_id,
                    msg_status,
                    session_state,
                    error,
                } => {
                    self.finalize_async_acp_message(AsyncMessageFinalize {
                        msg_id: &msg_id,
                        thread_id,
                        acp_session_id: &acp_session_id,
                        backend_kind,
                        msg_status,
                        target_sess_state: session_state,
                        error,
                    });
                }
                AgentEffect::UpdateSessionState {
                    session_id: acp_session_id,
                    state,
                    error,
                    clear_provider_session_id,
                } => {
                    let now_ms = self.now_ms();
                    let (orch_reconciled, orch_updated_msgs) = self
                        .store
                        .lock()
                        .unwrap()
                        .write_topic("chat", |db| {
                            let mut session_dead = false;
                            if let Some(mut sess) = db.get_acp_session(&acp_session_id)? {
                                let should_update = match state {
                                    AcpSessionState::Closed => {
                                        sess.state != AcpSessionState::Starting
                                            && (clear_provider_session_id
                                                || sess.state != AcpSessionState::Closed)
                                    }
                                    AcpSessionState::Interrupted => {
                                        sess.state != AcpSessionState::Starting
                                            && sess.state.is_active()
                                    }
                                    AcpSessionState::Failed => {
                                        sess.state != AcpSessionState::Starting
                                            && sess.state != AcpSessionState::Closed
                                    }
                                    AcpSessionState::Idle => {
                                        sess.state != AcpSessionState::Starting
                                            && sess.state != AcpSessionState::Closed
                                    }
                                    _ => false,
                                };
                                if should_update {
                                    sess.state = state;
                                    if let Some(ref err) = error {
                                        sess.last_error = Some(err.clone());
                                    }
                                    if clear_provider_session_id {
                                        sess.provider_session_id = None;
                                        sess.generation = sess.generation.saturating_add(1);
                                    }
                                    sess.updated_at = now_ms;
                                    db.save_acp_session(&sess)?;
                                }
                                session_dead = matches!(
                                    sess.state,
                                    AcpSessionState::Closed
                                        | AcpSessionState::Failed
                                        | AcpSessionState::Interrupted
                                );
                            }
                            let (orch_count, orch_msgs) = if session_dead {
                                let reason = error.as_deref().unwrap_or(match state {
                                    AcpSessionState::Failed => "Agent session failed",
                                    AcpSessionState::Interrupted => "Agent session interrupted",
                                    _ => "Agent session closed",
                                });
                                db.reconcile_orchestration_for_thread(
                                    thread_id,
                                    Some(&acp_session_id),
                                    now_ms,
                                    reason,
                                )?
                            } else {
                                (0, Vec::new())
                            };
                            let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                            Ok((orch_count, orch_msgs))
                        })
                        .unwrap_or((0, Vec::new()));
                    for msg in &orch_updated_msgs {
                        self.emit_chat_delta(thread_id, msg);
                    }
                    if orch_reconciled > 0 || !orch_updated_msgs.is_empty() {
                        self.emit_orchestration_delta(thread_id, None, None, None);
                    }
                    self.wake_runtime();
                }
            }
        }
    }

    fn schedule_evicted_session_kill(&self, thread_id: &str, session: Arc<dyn StructuredSession>) {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let session_bg = Arc::clone(&session);
        let tx_bg = tx.clone();
        let spawned = self.spawn_bg(async move {
            let _ = session_bg.kill().await;
            let _ = tx_bg.send(true);
        });
        if spawned {
            self.acp_runtime
                .sessions
                .register_pending_eviction_kill(thread_id, rx);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = session.kill().await;
                let _ = tx.send(true);
            });
            self.acp_runtime
                .sessions
                .register_pending_eviction_kill(thread_id, rx);
        }
    }

    async fn await_pending_eviction_kills(
        &self,
        thread_id: &str,
        cancel: &TurnCancelToken,
    ) -> bool {
        let mut pending = self
            .acp_runtime
            .sessions
            .take_pending_eviction_kills(thread_id);
        while let Some(mut rx) = pending.pop() {
            if *rx.borrow() {
                continue;
            }
            let wait_ok = tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                _ = rx.wait_for(|&done| done) => true,
            };
            if !wait_ok {
                if !*rx.borrow() {
                    pending.push(rx);
                }
                for rem in pending {
                    if !*rem.borrow() {
                        self.acp_runtime
                            .sessions
                            .register_pending_eviction_kill(thread_id, rem);
                    }
                }
                return false;
            }
        }
        true
    }

    fn cleanup_evicted_live_session(&self, mut old: LiveAcpSession, mark_session_closed: bool) {
        let thread_id = old.thread_id.clone();
        let backend_kind = old.backend_kind;
        let effects = old.phase.transition(AgentEvent::EvictNormal {
            mark_session_closed,
        });
        self.execute_agent_effects(&thread_id, backend_kind, Some(&mut old), effects);
    }

    /// Responds to a live ACP `session/request_permission` after `action.resolve` CAS wins.
    pub(crate) fn resolve_acp_permission(
        &self,
        action: &PendingAction,
        resolution: &Value,
    ) -> Result<bool> {
        let entry = self
            .acp_runtime
            .sessions
            .pending_permissions
            .lock()
            .unwrap()
            .remove(&action.id);
        let Some(entry) = entry else {
            return Ok(false);
        };

        let response = if let Some(option_id) = resolution
            .get("option_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            AcpPermissionResponse::selected(option_id)
        } else if resolution.get("approved").and_then(Value::as_bool) == Some(true)
            || resolution.get("decision").and_then(Value::as_str) == Some("approve")
        {
            let chosen = entry
                .options
                .iter()
                .find(|o| o.kind.contains("allow") || o.option_id.contains("allow"))
                .or_else(|| entry.options.first())
                .map(|o| o.option_id.clone())
                .unwrap_or_else(|| "allow_once".to_owned());
            AcpPermissionResponse::selected(chosen)
        } else {
            AcpPermissionResponse::cancelled()
        };

        let now_ms = self.now_ms();
        let _ = self.store.lock().unwrap().write_topic("chat", |db| {
            if let Some(mut sess) = db.get_acp_session(&entry.acp_session_id)?
                && sess.state == AcpSessionState::WaitingPermission
            {
                sess.state = AcpSessionState::Running;
                sess.updated_at = now_ms;
                db.save_acp_session(&sess)?;
            }
            Ok(())
        });

        let touched_idle_async = {
            let mut live_map = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            if let Some(live) = live_map.get_mut(&entry.thread_id)
                && live.acp_session_id == entry.acp_session_id
                && !live.phase.has_active_turn()
                && live.phase.async_msg_id().is_some()
            {
                live.last_async_activity_ms = now_ms;
                true
            } else {
                false
            }
        };
        if touched_idle_async {
            self.wake_runtime();
        }

        let responder = Arc::clone(&entry.responder);
        let bg_response = response.clone();
        let spawned = self.spawn_bg(async move {
            let _ = responder.respond(bg_response).await;
        });
        if !spawned && let Ok(handle) = tokio::runtime::Handle::try_current() {
            let responder = Arc::clone(&entry.responder);
            handle.spawn(async move {
                let _ = responder.respond(response).await;
            });
        }
        Ok(true)
    }

    /// Returns whether `thread_id` currently holds a warm in-memory ACP session.
    pub fn has_live_acp_session(&self, thread_id: &str) -> bool {
        let thread_id = bots::canonical_thread_id(thread_id);
        self.acp_runtime.has_live_session(thread_id)
    }

    /// Read-only inspection of `thread_id`'s current live ACP session phase (for DST/oracle).
    pub fn live_acp_session_phase(
        &self,
        thread_id: &str,
    ) -> Option<crate::agent_state_machine::AgentSessionPhase> {
        self.acp_runtime.live_session_phase(thread_id)
    }

    /// Read-only snapshot of all live ACP sessions for DST/oracle live-DB parity checks.
    pub fn live_acp_session_snapshots(
        &self,
    ) -> Vec<(
        String,
        String,
        String,
        crate::agent_state_machine::AgentSessionPhase,
    )> {
        self.acp_runtime.live_session_snapshots()
    }

    /// Returns the number of active MCP bearer tokens in the server's token registry.
    pub fn active_mcp_token_count(&self) -> usize {
        self.mcp_registry.active_token_count()
    }

    /// Returns `true` if `raw_token` is currently valid in the server's MCP token registry.
    pub fn verify_mcp_token(&self, raw_token: &str) -> bool {
        self.mcp_registry.verify(raw_token).is_ok()
    }

    /// Evicts any warm ACP session for `thread_id`, signals forced abort to any in-flight
    /// prompt loop, and revokes its MCP token. Used by `chat.new_context`, explicit rotation,
    /// and shutdown/error cleanup (NOT by normal `chat.cancel` / `chat.steer`).
    pub fn evict_live_session(&self, thread_id: &str) {
        let thread_id = bots::canonical_thread_id(thread_id);
        let removed = self
            .acp_runtime
            .sessions
            .live_sessions
            .lock()
            .unwrap()
            .remove(thread_id);
        if let Some(old) = removed {
            canban_types::dst_mark!("acp.live_session_evicted");
            self.cleanup_evicted_live_session(old, true);
        }
    }

    /// Evicts any warm ACP sessions whose persisted `acp_sessions` row has been removed from DB
    /// (for example after `project.archive` or `project.delete` cascades project bot/card rows).
    pub(crate) fn evict_orphaned_live_sessions(&self) {
        let candidates: Vec<(String, String)> = {
            let live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            live.iter()
                .map(|(tid, sess)| (tid.clone(), sess.acp_session_id.clone()))
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let orphaned: Vec<String> = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            candidates
                .into_iter()
                .filter(|(_, sid)| db.get_acp_session(sid).ok().flatten().is_none())
                .map(|(tid, _)| tid)
                .collect()
        };
        for tid in orphaned {
            self.evict_live_session(&tid);
        }
    }

    /// Cancels any active turns and evicts all warm live ACP sessions bound to `card_id`
    /// (including `thread:card:{card_id}`, workflow-bound threads for the card, and any live
    /// session whose persisted `ChatThread` owner is this card).
    pub fn evict_live_sessions_for_card(&self, card_id: &str) {
        let mut thread_ids = vec![format!("thread:card:{card_id}")];
        for tid in self.acp_runtime.active_threads_for_card_workflows(card_id) {
            if !thread_ids.contains(&tid) {
                thread_ids.push(tid);
            }
        }
        let live_tids: Vec<String> = {
            let live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            live.keys().cloned().collect()
        };
        if !live_tids.is_empty() {
            let store = self.store.lock().unwrap();
            let db = store.db();
            for tid in live_tids {
                if thread_ids.contains(&tid) {
                    continue;
                }
                if let Ok(Some(thread)) = db.get_chat_thread(&tid)
                    && matches!(
                        &thread.owner,
                        canban_bots::ThreadOwner::Resource(r)
                            if r.kind == "card" && r.id == card_id
                    )
                {
                    thread_ids.push(tid);
                }
            }
        }
        for tid in thread_ids {
            let _ = self.cancel_acp_turn(&tid);
            self.evict_live_session(&tid);
        }
    }

    /// Cancels any active turns and evicts all warm live ACP sessions whose `cwd` resides
    /// under `dir` (for example when a worktree is removed or garbage-collected).
    pub fn evict_live_sessions_under_dir(&self, dir: &Path) {
        if dir.as_os_str().is_empty() {
            return;
        }
        let canonical_dir = dir.canonicalize().ok();
        let matching: Vec<String> = {
            let live = self.acp_runtime.sessions.live_sessions.lock().unwrap();
            live.iter()
                .filter_map(|(tid, sess)| {
                    if sess.cwd.is_empty() {
                        return None;
                    }
                    let cwd_path = Path::new(&sess.cwd);
                    let under = cwd_path.starts_with(dir)
                        || canonical_dir.as_ref().is_some_and(|cdir| {
                            cwd_path.starts_with(cdir)
                                || cwd_path
                                    .canonicalize()
                                    .ok()
                                    .is_some_and(|ccwd| ccwd.starts_with(cdir))
                        });
                    under.then(|| tid.clone())
                })
                .collect()
        };
        for tid in matching {
            let _ = self.cancel_acp_turn(&tid);
            self.evict_live_session(&tid);
        }
    }

    /// Drops the warm session for `thread_id` and marks `provider_session_id` cleared so the
    /// next turn starts a fresh `session/new` with `ContextCompactionBuilder`.
    pub fn reset_thread_context(&self, thread_id: &str) -> Result<u64> {
        let thread_id = bots::canonical_thread_id(thread_id);
        let thread_lock = self.acp_runtime.thread_lock(thread_id);
        let _thread_guard = thread_lock.lock().unwrap();
        let _ = self.cancel_acp_turn_inner(thread_id)?;
        self.evict_live_session(thread_id);
        let now_ms = self.now_ms();
        let next_gen = self.store.lock().unwrap().write_topic("chat", |db| {
            let thread = match db.get_chat_thread(thread_id)? {
                Some(th) => th,
                None => {
                    if let Some(card_id) = thread_id.strip_prefix("thread:card:")
                        && let Ok(card) = db.get::<Card>(card_id)
                    {
                        let created =
                            crate::chat::build_default_card_thread(thread_id, &card, now_ms);
                        db.save_chat_thread(&created)?;
                        created
                    } else {
                        anyhow::bail!("Chat thread not found: {thread_id}");
                    }
                }
            };
            let prev = db.latest_acp_session_for_thread(&thread.id)?;
            let prev_id_to_clear = prev.as_ref().map(|s| s.id.clone());
            let next_generation = prev.as_ref().map_or(2, |s| s.generation.saturating_add(1));
            if let Some(mut sess) = prev {
                sess.provider_session_id = None;
                sess.state = AcpSessionState::Closed;
                sess.generation = next_generation;
                sess.updated_at = now_ms;
                db.save_acp_session(&sess)?;
            } else {
                let sentinel = AcpSessionRecord {
                    id: format!("acp-{}", self.next_id()),
                    thread_id: thread.id.clone(),
                    profile_id: String::new(),
                    backend_kind: String::new(),
                    provider_session_id: None,
                    cwd: String::new(),
                    state: AcpSessionState::Closed,
                    owner: thread.owner.clone(),
                    generation: next_generation,
                    last_error: None,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                db.save_acp_session(&sentinel)?;
            }
            let (orch_count, orch_msgs) = db.reconcile_orchestration_for_thread(
                &thread.id,
                prev_id_to_clear.as_deref(),
                now_ms,
                "Thread context reset",
            )?;
            Ok((next_generation, prev_id_to_clear, orch_count, orch_msgs))
        })?;
        let (next_gen, prev_id_to_clear, orch_count, orch_msgs) = next_gen;
        for msg in &orch_msgs {
            self.emit_chat_delta(thread_id, msg);
        }
        if orch_count > 0 || !orch_msgs.is_empty() {
            self.emit_orchestration_delta(thread_id, None, None, None);
        }
        if let Some(prev_sid) = prev_id_to_clear {
            self.acp_runtime
                .sessions
                .token_usage_state
                .lock()
                .unwrap()
                .remove(&prev_sid);
        }
        self.emit_chat_delta_patch(
            thread_id,
            &canban_bots::ChatDeltaPatch::SessionTokenUsage {
                session_usage: None,
            },
        );
        Ok(next_gen)
    }

    pub(crate) fn active_session_token_usage_for_thread(
        &self,
        db: &canban_storage::Db<'_>,
        thread_id: &str,
    ) -> Result<Option<canban_types::SessionTokenUsage>> {
        let Some(latest_sess) = db.latest_acp_session_for_thread(thread_id)? else {
            return Ok(None);
        };
        if latest_sess.state == AcpSessionState::Closed {
            return Ok(None);
        }
        let mut summary = db.session_token_usage(&latest_sess.id)?;
        let live_ctx = self
            .acp_runtime
            .sessions
            .token_usage_state
            .lock()
            .unwrap()
            .get(&latest_sess.id)
            .and_then(|s| s.latest_context);
        if live_ctx.is_some() {
            summary.context = live_ctx;
        }
        Ok((!summary.is_empty() || summary.turns > 0).then_some(summary))
    }

    fn resolve_token_usage_scope(
        db: &canban_storage::Db<'_>,
        thread: &ChatThread,
        backend_kind: AcpBackendKind,
        active_model: Option<&str>,
    ) -> (
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
    ) {
        let mut project_id = thread
            .scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_global_project_id(s))
            .map(str::to_owned);
        let card_id = match &thread.owner {
            ThreadOwner::Resource(r) if r.kind == "card" && !r.id.trim().is_empty() => {
                if project_id.is_none()
                    && let Ok(card) = db.get::<Card>(&r.id)
                {
                    project_id = Some(card.project_id);
                }
                Some(r.id.clone())
            }
            _ => None,
        };
        let bot_id = thread.bot_id.clone();
        let runtime = backend_kind.as_str().to_owned();
        let model = active_model
            .or(thread.acp_model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&runtime)
            .to_owned();
        (project_id, card_id, bot_id, runtime, model)
    }

    pub(crate) fn maybe_handle_usage_update_frame(
        &self,
        thread_id: &str,
        acp_session_id: &str,
        backend_kind: AcpBackendKind,
        update_params: &canban_acp::AcpSessionUpdateParams,
    ) -> bool {
        let kind = update_params
            .update
            .get("sessionUpdate")
            .or_else(|| update_params.update.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind != "usage_update" {
            return false;
        }

        let is_subagent = update_params
            .update
            .get("isSubagent")
            .and_then(Value::as_bool)
            == Some(true);
        let is_final = update_params.update.get("final").and_then(Value::as_bool) == Some(true);

        if is_subagent {
            if is_final
                && let Some(usage) = canban_acp::parse_usage_update_turn_usage(
                    &update_params.update,
                    update_params.meta.as_ref(),
                    backend_kind,
                )
            {
                let status = update_params
                    .update
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("completed")
                    .to_owned();
                let now_ms = self.now_ms();
                let active_model = self
                    .acp_runtime
                    .sessions
                    .live_sessions
                    .lock()
                    .unwrap()
                    .get(thread_id)
                    .and_then(|s| s.active_model.clone());
                let mut store = self.store.lock().unwrap();
                let _ = store.write_silent(|db| {
                    let Some(thread) = db.get_chat_thread(thread_id)? else {
                        return Ok(());
                    };
                    let (project_id, card_id, bot_id, runtime, model) =
                        Self::resolve_token_usage_scope(
                            &db,
                            &thread,
                            backend_kind,
                            active_model.as_deref(),
                        );
                    let sample = canban_types::TokenUsageSample {
                        id: None,
                        thread_id: thread.id,
                        session_id: acp_session_id.to_owned(),
                        message_id: None,
                        project_id,
                        card_id,
                        bot_id,
                        runtime,
                        model,
                        turn_index: 0,
                        is_subagent: true,
                        status,
                        usage,
                        context: None,
                        created_at: now_ms,
                    };
                    let _ = db.insert_token_usage(&sample)?;
                    Ok(())
                });
            }
            return true;
        }

        let ctx_opt = canban_acp::parse_wire_context_usage(&update_params.update);
        let hint_opt = canban_acp::parse_usage_update_turn_usage(
            &update_params.update,
            update_params.meta.as_ref(),
            backend_kind,
        );
        let live_ctx = {
            let mut map = self.acp_runtime.sessions.token_usage_state.lock().unwrap();
            let entry = map.entry(acp_session_id.to_owned()).or_default();
            if let Some(ctx) = ctx_opt {
                entry.latest_context = Some(ctx);
            }
            if let Some(hint) = hint_opt {
                entry.latest_turn_hint = Some(hint);
            }
            entry.latest_context
        };

        if let Some(ctx) = live_ctx {
            let summary_opt = {
                let store = self.store.lock().unwrap();
                store
                    .db()
                    .session_token_usage(acp_session_id)
                    .ok()
                    .map(|mut s| {
                        s.context = Some(ctx);
                        s
                    })
            };
            if let Some(summary) = summary_opt.filter(|s| !s.is_empty() || s.turns > 0) {
                self.emit_chat_delta_patch(
                    thread_id,
                    &canban_bots::ChatDeltaPatch::SessionTokenUsage {
                        session_usage: Some(summary),
                    },
                );
            }
        }

        true
    }

    fn record_turn_token_usage(&self, thread: &ChatThread, record: TurnTokenUsage<'_>) {
        let TurnTokenUsage {
            acp_session_id,
            message_id,
            backend_kind,
            active_model,
            prompt_usage,
            status,
        } = record;
        let (latest_context, latest_hint) = {
            let mut map = self.acp_runtime.sessions.token_usage_state.lock().unwrap();
            let entry = map.entry(acp_session_id.to_owned()).or_default();
            (entry.latest_context, entry.latest_turn_hint.take())
        };
        let effective_usage = prompt_usage.or(latest_hint);
        let Some(usage) = effective_usage.filter(|u| !u.is_empty()) else {
            return;
        };
        let now_ms = self.now_ms();
        let summary_opt = {
            let mut store = self.store.lock().unwrap();
            store
                .write_silent(|db| {
                    let prev_summary = db.session_token_usage(acp_session_id)?;
                    let (project_id, card_id, bot_id, runtime, model) =
                        Self::resolve_token_usage_scope(&db, thread, backend_kind, active_model);
                    let sample = canban_types::TokenUsageSample {
                        id: None,
                        thread_id: thread.id.clone(),
                        session_id: acp_session_id.to_owned(),
                        message_id: message_id.map(str::to_owned),
                        project_id,
                        card_id,
                        bot_id,
                        runtime,
                        model,
                        turn_index: prev_summary.turns,
                        is_subagent: false,
                        status: status.to_owned(),
                        usage,
                        context: latest_context,
                        created_at: now_ms,
                    };
                    let _ = db.insert_token_usage(&sample)?;
                    let mut next_summary = db.session_token_usage(acp_session_id)?;
                    if next_summary.context.is_none() {
                        next_summary.context = latest_context;
                    }
                    Ok(next_summary)
                })
                .ok()
        };
        if let Some(summary) = summary_opt {
            self.emit_chat_delta_patch(
                &thread.id,
                &canban_bots::ChatDeltaPatch::SessionTokenUsage {
                    session_usage: Some(summary),
                },
            );
        }
    }
}
