//! Top-level ACP session runtime coordinator for Bots and structured agent threads.
//!
//! Decouples session orchestration from OS process spawning via [`canban_acp::AgentTransport`]
//! so production (`AcpProcessTransport` backed by `canban-exec`) and DST (`SimAcpTransport`
//! over `tokio::io::duplex`) exercise the exact same lifecycle, delta persistence, permission
//! gating, cancellation, steering, and startup crash reconciliation logic.
//!
//! # Private Information Ownership Boundaries
//!
//! - [`crate::acp_discovery::AcpDiscoveryCache`]: Per-`AppServer` capability, slash-command/skill,
//!   and probe-throttle cache plus atomic disk cache persistence.
//! - [`crate::acp_pump::AcpSessionPump`] / [`crate::acp_pump::SessionPumpHandle`]: Single-reader
//!   persistent event pump owning `StructuredSession::next_event()` reads and private turn/idle
//!   mode transitions (`Idle`, `Parked`, `Active`).
//! - [`sessions::AcpSessionPool`] (`acp_runtime/sessions.rs`): Privately owns live sessions
//!   (`LiveAcpSession`), pending permission responders, live session token-usage state, warm reuse
//!   vs. cold spawn, eviction, and unified [`crate::agent_state_machine::AgentEffect`] execution.
//! - [`turns::AcpTurnRegistry`] (`acp_runtime/turns.rs`): Privately owns active turn slots,
//!   per-thread serialization locks, completion hooks (delegation, workflow, merge-batch), folded
//!   Agy swarm tool-call maps, turn execution, steering, cancellation, and finalization.
//! - `prompt` (`acp_runtime/prompt.rs`): Owns backend/model/mode/effort/orchestrator resolution,
//!   launch/system-prompt assembly, and pure ACP `session/update` wire-to-chat projection.
//!
//! # Global Lock Ordering
//!
//! `thread_lock` -> `store` -> `active_turns` (`AcpTurnRegistry`) -> `live_sessions`
//! (`AcpSessionPool`) -> `pending_permissions` (`AcpSessionPool`) -> leaf locks (`msg_id_cell`,
//! hooks, `folded_swarm_tool_calls`, `token_usage_state`).

mod prompt;
mod sessions;
mod turns;

use super::*;
use crate::agent_state_machine::AgentSessionPhase;
use canban_acp::{AcpAgentCapabilities, AcpContentBlock, AgentTransport, StructuredSession};
use canban_bots::SourceTrust;
use std::collections::BTreeMap;

pub(crate) use prompt::{
    apply_session_update_to_parts_with_options, is_tool_call_in_progress, map_profile_backend,
    normalize_backend_kind,
};
pub(crate) use sessions::{IdleFlushSnapshot, PendingPermissionEntry};
pub(crate) use turns::{
    AutopilotTurnHook, CancelMode, DelegationWriteback, InheritedTurnHooks, MergeBatchTurnHook,
    TurnCancelToken, TurnSlotScope, WorkflowTurnHook,
};

/// Maximum nested cross-bot delegation depth allowed before rejecting potential loops.
pub(crate) const MAX_DELEGATION_DEPTH: usize = 4;

/// Summary of startup crash reconciliation performed on ACP/Chat/Action state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReconcileReport {
    pub interrupted_messages: usize,
    pub interrupted_sessions: usize,
    pub superseded_permissions: usize,
}

/// Parameters describing a session prompt turn to execute on a `ChatThread`.
#[derive(Clone, Debug)]
pub struct SessionTurnRequest {
    pub thread_id: String,
    pub prompt_text: String,
    pub prompt_blocks: Vec<AcpContentBlock>,
    pub bot_id: Option<String>,
    pub profile_id: Option<String>,
    pub cwd: Option<String>,
    pub source_trust: SourceTrust,
    pub force_new_context: bool,
    pub extra_system_prompt: Option<String>,
    pub workflow_run_id: Option<String>,
    pub workflow_step_key: Option<String>,
    pub workflow_visit: Option<u32>,
    pub card_id: Option<String>,
    pub merge_batch_id: Option<String>,
    pub trigger_message_id: Option<String>,
    pub client_request_key: Option<String>,
}

/// Per-`AppServer` ACP runtime coordinator (zero process-global mutable statics).
///
/// Composes transport injection with the three private domain owners (`discovery`, `sessions`,
/// `turns`) without exposing raw mutex-guarded maps.
pub struct AcpRuntime {
    transport: RwLock<Arc<dyn AgentTransport>>,
    custom_transport: std::sync::atomic::AtomicBool,
    pub(crate) discovery: crate::acp_discovery::AcpDiscoveryCache,
    pub(crate) sessions: sessions::AcpSessionPool,
    pub(crate) turns: turns::AcpTurnRegistry,
}

impl AcpRuntime {
    pub fn new(transport: Arc<dyn AgentTransport>) -> Self {
        Self {
            transport: RwLock::new(transport),
            custom_transport: std::sync::atomic::AtomicBool::new(false),
            discovery: crate::acp_discovery::AcpDiscoveryCache::new(),
            sessions: sessions::AcpSessionPool::new(),
            turns: turns::AcpTurnRegistry::new(),
        }
    }

    pub(crate) fn thread_lock(&self, thread_id: &str) -> Arc<Mutex<()>> {
        self.turns.thread_lock(thread_id)
    }

    pub(crate) fn has_active_turn(&self, thread_id: &str) -> bool {
        let canonical = bots::canonical_thread_id(thread_id);
        self.turns.has_active_turn(canonical) || self.sessions.is_busy_uninterrupted(canonical)
    }

    pub(crate) fn active_thread_ids(&self) -> std::collections::BTreeSet<String> {
        self.turns.active_thread_ids()
    }

    pub(crate) fn has_active_workflow_turn(&self, workflow_run_id: &str, step_key: &str) -> bool {
        self.turns
            .has_active_workflow_turn(workflow_run_id, step_key)
    }

    pub(crate) fn active_threads_for_workflow_run(&self, workflow_run_id: &str) -> Vec<String> {
        self.turns.active_threads_for_workflow_run(workflow_run_id)
    }

    pub(crate) fn active_threads_for_card_workflows(&self, card_id: &str) -> Vec<String> {
        self.turns.active_threads_for_card_workflows(card_id)
    }

    pub(crate) fn try_acquire_active_turn(
        &self,
        thread_id: &str,
        scope: TurnSlotScope,
    ) -> Result<TurnCancelToken> {
        self.turns.try_acquire_active_turn(thread_id, scope, || {
            self.sessions.is_busy_uninterrupted(thread_id)
        })
    }

    pub(crate) fn bind_active_turn_message(
        &self,
        thread_id: &str,
        assistant_msg_id: &str,
        trigger_message_id: Option<String>,
        bot_id: Option<String>,
    ) {
        self.turns.bind_active_turn_message(
            thread_id,
            assistant_msg_id,
            trigger_message_id,
            bot_id,
        );
    }

    pub(crate) fn release_active_turn(&self, thread_id: &str, assistant_msg_id: &str) {
        self.turns.release_active_turn(thread_id, assistant_msg_id);
    }

    pub(crate) fn active_delegation_chain_for_bot(&self, bot_id: &str) -> Vec<String> {
        self.turns.active_delegation_chain_for_bot(bot_id)
    }

    pub(crate) fn register_delegation_writeback(
        &self,
        target_assistant_msg_id: String,
        hook: DelegationWriteback,
    ) {
        self.turns
            .register_delegation_writeback(target_assistant_msg_id, hook);
    }

    pub(crate) fn take_delegation_writeback(
        &self,
        target_assistant_msg_id: &str,
    ) -> Option<DelegationWriteback> {
        self.turns
            .take_delegation_writeback(target_assistant_msg_id)
    }

    pub(crate) fn register_workflow_hook(&self, assistant_msg_id: String, hook: WorkflowTurnHook) {
        self.turns.register_workflow_hook(assistant_msg_id, hook);
    }

    pub(crate) fn take_workflow_hook(&self, assistant_msg_id: &str) -> Option<WorkflowTurnHook> {
        self.turns.take_workflow_hook(assistant_msg_id)
    }

    pub(crate) fn register_merge_batch_hook(
        &self,
        assistant_msg_id: String,
        hook: MergeBatchTurnHook,
    ) {
        self.turns.register_merge_batch_hook(assistant_msg_id, hook);
    }

    pub(crate) fn take_merge_batch_hook(
        &self,
        assistant_msg_id: &str,
    ) -> Option<MergeBatchTurnHook> {
        self.turns.take_merge_batch_hook(assistant_msg_id)
    }

    pub(crate) fn register_autopilot_hook(
        &self,
        assistant_msg_id: String,
        hook: AutopilotTurnHook,
    ) {
        self.turns.register_autopilot_hook(assistant_msg_id, hook);
    }

    pub(crate) fn take_autopilot_hook(&self, assistant_msg_id: &str) -> Option<AutopilotTurnHook> {
        self.turns.take_autopilot_hook(assistant_msg_id)
    }

    /// Atomically rotates in-memory turn ownership, state-machine active message ID, shared
    /// turn message cell, hooks, and folded swarm tool calls from `old_msg_id` to `new_msg_id`.
    ///
    /// Strict lock order: caller may hold `store.lock()`; this method acquires
    /// `active_turns` -> `live_sessions` -> `pending_permissions` -> leaf locks (`msg_id_cell`,
    /// hooks, folded map).
    pub(crate) fn commit_turn_message_rotation(
        &self,
        thread_id: &str,
        msg_id_cell: &Arc<Mutex<String>>,
        old_msg_id: &str,
        new_msg_id: &str,
    ) {
        self.turns
            .rotate_turn_message(thread_id, old_msg_id, new_msg_id, || {
                self.sessions
                    .rotate_active_message(thread_id, msg_id_cell, old_msg_id, new_msg_id);
            });
    }

    pub fn cached_capabilities(&self, backend: &str) -> Option<AcpAgentCapabilities> {
        self.discovery.cached_capabilities(backend)
    }

    pub fn all_cached_capabilities(&self) -> BTreeMap<String, AcpAgentCapabilities> {
        self.discovery.all_cached_capabilities()
    }

    pub fn update_capabilities(&self, backend: &str, caps: AcpAgentCapabilities) -> bool {
        self.discovery.update_capabilities(backend, caps)
    }

    pub(crate) fn is_custom_transport(&self) -> bool {
        self.custom_transport
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn transport(&self) -> Arc<dyn AgentTransport> {
        self.transport.read().unwrap().clone()
    }

    pub fn set_transport(&self, transport: Arc<dyn AgentTransport>) {
        *self.transport.write().unwrap() = transport;
        self.custom_transport
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn has_live_session(&self, thread_id: &str) -> bool {
        self.sessions.has_live_session(thread_id)
    }

    pub(crate) fn live_session_handle(
        &self,
        thread_id: &str,
    ) -> Option<Arc<dyn StructuredSession>> {
        self.sessions.live_session_handle(thread_id)
    }

    pub fn has_pending_permission(&self, action_id: &str) -> bool {
        self.sessions.has_pending_permission(action_id)
    }

    pub fn clear_in_memory(&self) {
        self.sessions.clear_all();
        self.discovery.clear_session_commands();
        self.turns.clear_all();
    }

    pub fn active_message_for_thread(&self, thread_id: &str) -> Option<(String, String)> {
        self.sessions.active_message_for_thread(thread_id)
    }

    pub fn active_message_for_bot(&self, bot_id: &str) -> Option<(String, String)> {
        self.sessions.active_message_for_bot(bot_id)
    }

    /// Read-only inspection of a thread's current live session phase (for DST/oracle assertions).
    pub fn live_session_phase(&self, thread_id: &str) -> Option<AgentSessionPhase> {
        self.sessions.live_session_phase(thread_id)
    }

    /// Read-only snapshot of all live sessions' `(thread_id, live_process_id, acp_session_id, phase)`
    /// for DST oracle live-DB parity checks.
    pub fn live_session_snapshots(&self) -> Vec<(String, String, String, AgentSessionPhase)> {
        self.sessions.live_session_snapshots()
    }
}

/// Pure SQLite startup crash reconciliation helper invoked during `AppServer::open_with_env`
/// and [`AppServer::reconcile_startup_state`].
pub(crate) fn reconcile_startup_db(db: Db<'_>, now_ms: u64) -> Result<ReconcileReport> {
    let interrupted_messages = db.mark_streaming_messages_interrupted(now_ms)?;
    let _ = db.mark_inflight_delegations_interrupted(now_ms)?;
    let _ = db.reconcile_inflight_orchestration(now_ms)?;
    let interrupted_sessions = db.mark_active_acp_sessions_interrupted(now_ms)?;
    let superseded_permissions = db.supersede_orphaned_permission_actions(now_ms)?;
    // Reconcile any in-flight Bot-dispatched `waiting_agent` workflow runs so they never
    // remain permanently wedged after an abrupt crash/restart.
    for mut run in db.list::<WorkflowRun>()? {
        if !run.active() || run.state != "waiting_agent" || run.inputs.get("bot_dispatch").is_none()
        {
            continue;
        }
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("bot_dispatch");
        }
        let reason = "Interrupted by server restart";
        if let Some(card_id) = run.card_id.clone() {
            run.state = "failed".into();
            run.error = Some(reason.to_owned());
            run.history.push(json!({
                "step": run.step,
                "visit": run.visit,
                "event": "interrupted",
                "error": reason,
                "at": now_ms,
            }));
            run.updated_at = now_ms;
            db.save(&run)?;
            if let Ok(mut card) = db.get::<Card>(&card_id) {
                attention(db, &mut card, reason, now_ms)?;
                card.revision += 1;
                db.save(&card)?;
                crate::workflow::record_card_workflow_failed(db, &card, &run, reason, now_ms)?;
            }
        } else {
            let _ = canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms)
                .complete_cardless_agent(
                    &mut run,
                    json!({
                        "error": reason,
                        "message": reason,
                    }),
                    "failed",
                );
        }
    }
    // Re-queue any in-flight ACP-backed `MergeBatch` (`state == "running"`, `thread_id.is_some()`)
    // whose in-memory `MergeBatchTurnHook` and ACP process were lost across a restart so
    // `pump_merge_batches` automatically resumes the Merge Agent on the preserved `_merge_queue`
    // worktree with a fresh live hook (and zero leaked `max_agents` slots while queued).
    for mut batch in db.list::<canban_types::MergeBatch>()? {
        if batch.state == "running" && batch.thread_id.is_some() {
            batch.state = "queued".into();
            batch.started_at = None;
            batch.updated_at = now_ms;
            db.save(&batch)?;
        }
    }
    let _ = crate::autopilot::reconcile_startup_autopilots(db, now_ms)?;
    Ok(ReconcileReport {
        interrupted_messages,
        interrupted_sessions,
        superseded_permissions,
    })
}

impl AppServer {
    /// Reconciles crashed/in-flight ACP sessions, streaming chat messages, and orphaned
    /// permission actions on startup.
    pub fn reconcile_startup_state(&self) -> Result<ReconcileReport> {
        self.acp_runtime.clear_in_memory();
        let now_ms = self.now_ms();
        let report = self
            .store
            .lock()
            .unwrap()
            .write_topic("chat", |db| reconcile_startup_db(db, now_ms))?;
        let _ = self.reconcile_interrupted_parallel_branches();
        Ok(report)
    }

    /// Swaps the ACP [`AgentTransport`] seam (used by DST to inject `SimAcpTransport`).
    pub fn set_acp_transport(&self, transport: Arc<dyn AgentTransport>) {
        self.acp_runtime.set_transport(transport);
    }
}
