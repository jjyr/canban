//! Private owner for active ACP turn slots, per-thread turn serialization locks, turn
//! preparation, streaming prompt execution, native steer / cancel-then-steer coordination,
//! turn finalization, and completion hook writebacks (delegation, workflow, merge-batch).
//!
//! # Module Boundary & Ownership Invariants
//!
//! - **Private state ([`AcpTurnRegistry`])**: Exclusively owns `active_turns`, `thread_locks`,
//!   `delegation_writebacks`, `workflow_hooks`, `merge_batch_hooks`, and
//!   `folded_swarm_tool_calls`, plus private [`ActiveTurnContext`] and [`ActiveTurnGuard`].
//! - **Atomic turn reservation & drop safety**: Every spawned or inline turn reserves its
//!   per-thread slot under `thread_lock` (`try_acquire_active_turn` /
//!   `cancel_acp_turn_and_reserve_steer`), binds `(assistant_msg_id, trigger_message_id)` inside
//!   the SQLite `store` write transaction, and holds an armed [`ActiveTurnGuard`] so panics,
//!   aborts, and graceful shutdowns always reconcile DB state, hooks, permissions, and live
//!   session ownership before releasing `active_turns[thread_id]`.
//! - **Strict lock ordering**:
//!   `thread_lock` -> `store` -> `active_turns` -> `live_sessions` (`AcpSessionPool`) ->
//!   `pending_permissions` (`AcpSessionPool`) -> leaf locks (`msg_id_cell`, hooks,
//!   `folded_swarm_tool_calls`). Cross-owner atomic operations (`try_acquire_active_turn`,
//!   `rotate_turn_message`, `try_claim_native_steer`, permission cancellation) acquire
//!   `active_turns` here and invoke [`super::sessions::AcpSessionPool`] inside the critical
//!   section without exposing raw mutex fields.

use super::SessionTurnRequest;
use super::prompt::{
    build_compacted_turn_context, build_session_prompt_params, map_profile_backend,
};
use super::sessions::{AcquiredTurnSession, NativeSteerClaim};
use crate::{AppServer, attention, bots, log};
use anyhow::{Context, Result};
use canban_acp::{AcpBackendKind, AcpSessionSteerParams, AcpStopReason, is_acp_cancel_error};
use canban_bots::{
    AcpSessionRecord, AcpSessionState, Bot, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatSenderKind, ChatThread,
};
use canban_storage::Db;
use canban_types::{Card, Config, Report, WebPushMessage, WorkflowRun, is_global_project_id};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

/// Hooks extracted from an interrupted turn during `chat.steer` so the replacement steered turn
/// inherits workflow, delegation, and merge-batch continuity seamlessly.
#[derive(Clone, Debug, Default)]
pub(crate) struct InheritedTurnHooks {
    pub delegation: Option<DelegationWriteback>,
    pub workflow: Option<WorkflowTurnHook>,
    pub merge_batch: Option<MergeBatchTurnHook>,
    pub autopilot: Option<AutopilotTurnHook>,
    pub delegation_chain: Vec<String>,
}

impl InheritedTurnHooks {
    pub(crate) fn is_empty(&self) -> bool {
        self.delegation.is_none()
            && self.workflow.is_none()
            && self.merge_batch.is_none()
            && self.autopilot.is_none()
            && self.delegation_chain.is_empty()
    }
}

/// Controls whether cancelling an active turn terminates its attached hooks (`Cancel`) or
/// extracts them for inheritance by an immediately following steered turn (`Steer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancelMode {
    Cancel,
    Steer,
}

/// Callback metadata for writing a delegated target Bot's turn outcome back onto the
/// caller Bot's `ChatContentPart::Subagent` card.
#[derive(Clone, Debug)]
pub(crate) struct DelegationWriteback {
    pub caller_thread_id: String,
    pub caller_message_id: String,
    pub subagent_id: String,
}

/// Callback metadata for advancing or failing a `WorkflowRun` `Agent` step when its
/// Bot ACP turn finishes.
#[derive(Clone, Debug)]
pub(crate) struct WorkflowTurnHook {
    pub workflow_run_id: String,
    pub workflow_step_key: String,
    pub visit: Option<u32>,
    pub card_id: Option<String>,
    pub bot_id: Option<String>,
    pub thread_id: String,
}

/// Callback metadata for failing an active `MergeBatch` if its Merge Agent ACP turn
/// finishes or fails while `batch.state == "running"` without calling `batch.report`.
#[derive(Clone, Debug)]
pub(crate) struct MergeBatchTurnHook {
    pub batch_id: String,
}

/// Callback metadata for updating a `ProjectAutopilot` state machine and enforcing
/// post-turn circuit breakers when an Autopilot Bot turn completes or fails.
#[derive(Clone, Debug)]
pub(crate) struct AutopilotTurnHook {
    pub project_id: String,
    pub active_cards_before: Vec<String>,
}

/// Cancellation signal shared between an active ACP turn and its persistent pump.
#[derive(Clone, Debug)]
pub(crate) struct TurnCancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl TurnCancelToken {
    pub(crate) fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
}

/// Ownership metadata captured when reserving a thread's active ACP turn slot.
#[derive(Default)]
pub(crate) struct TurnSlotScope {
    pub bot_id: Option<String>,
    pub delegation_chain: Vec<String>,
    pub workflow_run_id: Option<String>,
    pub workflow_step_key: Option<String>,
    pub card_id: Option<String>,
}

/// Prepared DB state and resolved session metadata for an ACP turn ready to spawn/drive.
pub(crate) struct PreparedAcpTurn {
    pub(crate) assistant_msg: ChatMessage,
    pub(crate) acp_session_id: String,
    pub(crate) backend_kind: AcpBackendKind,
    pub(crate) profile_id: String,
    pub(crate) cwd: String,
    pub(crate) bot_opt: Option<Bot>,
    pub(crate) thread: ChatThread,
    pub(crate) prev_session: Option<AcpSessionRecord>,
    pub(crate) compacted_ctx: String,
}

/// Immutable coordinates identifying an active ACP turn being finalized.
#[derive(Clone, Copy)]
pub(super) struct TurnIdentity<'a> {
    pub(super) msg_id: &'a str,
    pub(super) thread_id: &'a str,
    pub(super) acp_session_id: &'a str,
}

/// Cohesive handle representing an in-flight ACP turn across acquire, pre-prompt failure/cancel,
/// settlement, and error teardown in [`super::sessions`].
#[derive(Clone, Copy)]
pub(super) struct LiveTurnHandle<'a> {
    pub(super) thread: &'a ChatThread,
    pub(super) acp_session_id: &'a str,
    pub(super) backend_kind: AcpBackendKind,
    pub(super) active_msg_id_cell: &'a Arc<Mutex<String>>,
    pub(super) cancel: &'a TurnCancelToken,
}

impl<'a> LiveTurnHandle<'a> {
    pub(super) fn thread_id(&self) -> &'a str {
        &self.thread.id
    }

    pub(super) fn current_msg_id(&self) -> String {
        self.active_msg_id_cell
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(super) fn turn_identity<'b>(&'b self, msg_id: &'b str) -> TurnIdentity<'b> {
        TurnIdentity {
            msg_id,
            thread_id: &self.thread.id,
            acp_session_id: self.acp_session_id,
        }
    }
}

/// Terminal transition state applied to an ACP turn by [`AppServer::finalize_acp_turn`].
pub(super) struct TurnFinalOutcome {
    pub(super) msg_status: ChatMessageStatus,
    pub(super) sess_state: AcpSessionState,
    pub(super) last_error: Option<String>,
    pub(super) unexpected_exit: bool,
    pub(super) preserve_merge_batch_running: bool,
}

impl TurnFinalOutcome {
    pub(super) fn interrupted() -> Self {
        Self {
            msg_status: ChatMessageStatus::Interrupted,
            sess_state: AcpSessionState::Interrupted,
            last_error: None,
            unexpected_exit: false,
            preserve_merge_batch_running: false,
        }
    }

    pub(super) fn completed_or_interrupted(was_cancelled: bool) -> Self {
        if was_cancelled {
            Self::interrupted()
        } else {
            Self {
                msg_status: ChatMessageStatus::Completed,
                sess_state: AcpSessionState::Idle,
                last_error: None,
                unexpected_exit: false,
                preserve_merge_batch_running: false,
            }
        }
    }

    pub(super) fn unexpected_failure(err: String) -> Self {
        Self {
            msg_status: ChatMessageStatus::Failed,
            sess_state: AcpSessionState::Failed,
            last_error: Some(err),
            unexpected_exit: true,
            preserve_merge_batch_running: false,
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveTurnContext {
    assistant_msg_id: String,
    trigger_message_id: Option<String>,
    bot_id: Option<String>,
    project_id: Option<String>,
    saw_concurrent_project_turn: bool,
    start_project_turn_epoch: u64,
    delegation_chain: Vec<String>,
    workflow_run_id: Option<String>,
    workflow_step_key: Option<String>,
    card_id: Option<String>,
    cancel: TurnCancelToken,
}

/// Private per-`AppServer` active turn slot table, thread lock registry, completion hook maps,
/// and folded Agy swarm tool-call map owned by [`crate::acp_runtime::AcpRuntime`].
pub(crate) struct AcpTurnRegistry {
    active_turns: Mutex<BTreeMap<String, ActiveTurnContext>>,
    project_turn_epoch: Mutex<BTreeMap<String, u64>>,
    thread_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    delegation_writebacks: Mutex<BTreeMap<String, DelegationWriteback>>,
    workflow_hooks: Mutex<BTreeMap<String, WorkflowTurnHook>>,
    merge_batch_hooks: Mutex<BTreeMap<String, MergeBatchTurnHook>>,
    autopilot_hooks: Mutex<BTreeMap<String, AutopilotTurnHook>>,
    folded_swarm_tool_calls: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
}

impl Default for AcpTurnRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpTurnRegistry {
    pub(crate) fn new() -> Self {
        Self {
            active_turns: Mutex::new(BTreeMap::new()),
            project_turn_epoch: Mutex::new(BTreeMap::new()),
            thread_locks: Mutex::new(BTreeMap::new()),
            delegation_writebacks: Mutex::new(BTreeMap::new()),
            workflow_hooks: Mutex::new(BTreeMap::new()),
            merge_batch_hooks: Mutex::new(BTreeMap::new()),
            autopilot_hooks: Mutex::new(BTreeMap::new()),
            folded_swarm_tool_calls: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn active_thread_ids(&self) -> std::collections::BTreeSet<String> {
        self.active_turns.lock().unwrap().keys().cloned().collect()
    }

    pub(super) fn thread_lock(&self, thread_id: &str) -> Arc<Mutex<()>> {
        let canonical = bots::canonical_thread_id(thread_id);
        let mut locks = self.thread_locks.lock().unwrap();
        Arc::clone(
            locks
                .entry(canonical.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    pub(super) fn has_active_turn(&self, canonical_thread_id: &str) -> bool {
        self.active_turns
            .lock()
            .unwrap()
            .contains_key(canonical_thread_id)
    }

    pub(super) fn is_superseded(&self, thread_id: &str, assistant_msg_id: &str) -> bool {
        self.active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(thread_id)
            .is_some_and(|c| c.assistant_msg_id != assistant_msg_id)
    }

    pub(super) fn has_active_workflow_turn(&self, workflow_run_id: &str, step_key: &str) -> bool {
        self.active_turns.lock().unwrap().values().any(|ctx| {
            ctx.workflow_run_id.as_deref() == Some(workflow_run_id)
                && ctx.workflow_step_key.as_deref() == Some(step_key)
        }) || self
            .workflow_hooks
            .lock()
            .unwrap()
            .values()
            .any(|h| h.workflow_run_id == workflow_run_id && h.workflow_step_key == step_key)
    }

    pub(super) fn active_threads_for_workflow_run(&self, workflow_run_id: &str) -> Vec<String> {
        let mut threads: Vec<String> = self
            .active_turns
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ctx)| ctx.workflow_run_id.as_deref() == Some(workflow_run_id))
            .map(|(tid, _)| tid.clone())
            .collect();
        for hook in self.workflow_hooks.lock().unwrap().values() {
            if hook.workflow_run_id == workflow_run_id && !threads.contains(&hook.thread_id) {
                threads.push(hook.thread_id.clone());
            }
        }
        threads
    }

    pub(super) fn active_threads_for_card_workflows(&self, card_id: &str) -> Vec<String> {
        let mut threads: Vec<String> = self
            .active_turns
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, ctx)| {
                ctx.workflow_run_id.is_some() && ctx.card_id.as_deref() == Some(card_id)
            })
            .map(|(tid, _)| tid.clone())
            .collect();
        for hook in self.workflow_hooks.lock().unwrap().values() {
            if hook.card_id.as_deref() == Some(card_id) && !threads.contains(&hook.thread_id) {
                threads.push(hook.thread_id.clone());
            }
        }
        threads
    }

    /// Reserves `active_turns[thread_id]` while atomically checking `live_busy()` under the
    /// `active_turns` lock (strict lock order: `active_turns -> live_sessions`).
    pub(super) fn try_acquire_active_turn(
        &self,
        thread_id: &str,
        scope: TurnSlotScope,
        live_busy: impl FnOnce() -> bool,
    ) -> Result<TurnCancelToken> {
        let mut active = self.active_turns.lock().unwrap();
        if active.contains_key(thread_id) || live_busy() {
            anyhow::bail!("Thread '{thread_id}' is busy (already has an active agent turn)");
        }
        let cancel = TurnCancelToken::new();
        active.insert(
            thread_id.to_owned(),
            ActiveTurnContext {
                assistant_msg_id: String::new(),
                trigger_message_id: None,
                bot_id: scope.bot_id,
                project_id: None,
                saw_concurrent_project_turn: false,
                start_project_turn_epoch: 0,
                delegation_chain: scope.delegation_chain,
                workflow_run_id: scope.workflow_run_id,
                workflow_step_key: scope.workflow_step_key,
                card_id: scope.card_id,
                cancel: cancel.clone(),
            },
        );
        Ok(cancel)
    }

    pub(super) fn bind_active_turn_project(&self, thread_id: &str, project_id: &str) {
        let pid = project_id.trim();
        if pid.is_empty() || is_global_project_id(pid) {
            return;
        }
        let mut active = self.active_turns.lock().unwrap();
        let epoch = {
            let mut epochs = self.project_turn_epoch.lock().unwrap();
            let entry = epochs.entry(pid.to_owned()).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        let mut had_other = false;
        for (other_tid, other_ctx) in active.iter_mut() {
            if other_tid != thread_id && other_ctx.project_id.as_deref() == Some(pid) {
                other_ctx.saw_concurrent_project_turn = true;
                had_other = true;
            }
        }
        if let Some(ctx) = active.get_mut(thread_id) {
            ctx.project_id = Some(pid.to_owned());
            ctx.start_project_turn_epoch = epoch;
            if had_other {
                ctx.saw_concurrent_project_turn = true;
            }
        }
    }

    pub(crate) fn snapshot_project_concurrency(&self, thread_id: &str) -> (bool, u64) {
        let active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        active
            .get(thread_id)
            .map(|ctx| {
                (
                    ctx.saw_concurrent_project_turn,
                    ctx.start_project_turn_epoch,
                )
            })
            .unwrap_or((false, 0))
    }

    pub(crate) fn has_other_active_turn_for_project(
        &self,
        project_id: &str,
        exclude_thread_id: &str,
    ) -> bool {
        let active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        active.iter().any(|(tid, ctx)| {
            tid != exclude_thread_id && ctx.project_id.as_deref() == Some(project_id)
        })
    }

    pub(crate) fn project_turn_epoch(&self, project_id: &str) -> u64 {
        self.project_turn_epoch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(project_id)
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn bind_active_turn_message(
        &self,
        thread_id: &str,
        assistant_msg_id: &str,
        trigger_message_id: Option<String>,
        bot_id: Option<String>,
    ) {
        if let Some(ctx) = self.active_turns.lock().unwrap().get_mut(thread_id) {
            ctx.assistant_msg_id = assistant_msg_id.to_owned();
            if trigger_message_id.is_some() {
                ctx.trigger_message_id = trigger_message_id;
            }
            if bot_id.is_some() {
                ctx.bot_id = bot_id;
            }
        }
    }

    pub(super) fn release_active_turn(&self, thread_id: &str, assistant_msg_id: &str) {
        let mut active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        if active
            .get(thread_id)
            .is_some_and(|c| c.assistant_msg_id == assistant_msg_id)
        {
            active.remove(thread_id);
        }
    }

    pub(super) fn active_delegation_chain_for_bot(&self, bot_id: &str) -> Vec<String> {
        self.active_turns
            .lock()
            .unwrap()
            .values()
            .find(|ctx| ctx.bot_id.as_deref() == Some(bot_id))
            .map(|ctx| ctx.delegation_chain.clone())
            .unwrap_or_default()
    }

    /// Returns `(assistant_msg_id, trigger_message_id)` for a queued active turn on
    /// `canonical_thread_id` (safe to call while holding `store.lock()`).
    pub(crate) fn queued_turn_ids(
        &self,
        canonical_thread_id: &str,
    ) -> Option<(String, Option<String>)> {
        let active = self.active_turns.lock().unwrap();
        active
            .get(canonical_thread_id)
            .filter(|ctx| !ctx.assistant_msg_id.is_empty())
            .map(|ctx| (ctx.assistant_msg_id.clone(), ctx.trigger_message_id.clone()))
    }

    /// Executes `f` while holding `active_turns` lock, passing the active owner message ID for
    /// `thread_id` (if non-empty). Enforces strict `active_turns -> pending_permissions` ordering.
    pub(super) fn with_active_owner_msg_id<R>(
        &self,
        thread_id: &str,
        f: impl FnOnce(Option<&str>) -> R,
    ) -> R {
        let active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        let owner_mid = active
            .get(thread_id)
            .map(|c| c.assistant_msg_id.as_str())
            .filter(|mid| !mid.is_empty());
        f(owner_mid)
    }

    /// Executes `f` while holding `active_turns` lock, passing the active turn's cancellation
    /// token and non-empty assistant message ID for native-steer validation (`active_turns ->
    /// live_sessions -> pending_permissions`).
    pub(super) fn with_active_turn_for_steer<R>(
        &self,
        thread_id: &str,
        f: impl FnOnce(Option<TurnCancelToken>, Option<&str>) -> R,
    ) -> R {
        let active_turns = self.active_turns.lock().unwrap();
        let turn_cancel = active_turns.get(thread_id).map(|c| c.cancel.clone());
        let expected_active_msg_id = active_turns
            .get(thread_id)
            .map(|ctx| ctx.assistant_msg_id.as_str())
            .filter(|mid| !mid.is_empty());
        f(turn_cancel, expected_active_msg_id)
    }

    /// Executes `f` while holding `active_turns` lock, passing whether `thread_id` currently
    /// holds an active turn slot. Enforces strict `active_turns -> pending_permissions` ordering.
    pub(crate) fn with_active_turn_present<R>(
        &self,
        thread_id: &str,
        f: impl FnOnce(bool) -> R,
    ) -> R {
        let active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        let present = active.contains_key(thread_id);
        f(present)
    }

    pub(super) fn register_delegation_writeback(
        &self,
        target_assistant_msg_id: String,
        hook: DelegationWriteback,
    ) {
        self.delegation_writebacks
            .lock()
            .unwrap()
            .insert(target_assistant_msg_id, hook);
    }

    pub(super) fn take_delegation_writeback(
        &self,
        target_assistant_msg_id: &str,
    ) -> Option<DelegationWriteback> {
        self.delegation_writebacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(target_assistant_msg_id)
    }

    pub(super) fn register_workflow_hook(&self, assistant_msg_id: String, hook: WorkflowTurnHook) {
        self.workflow_hooks
            .lock()
            .unwrap()
            .insert(assistant_msg_id, hook);
    }

    pub(super) fn take_workflow_hook(&self, assistant_msg_id: &str) -> Option<WorkflowTurnHook> {
        self.workflow_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(assistant_msg_id)
    }

    pub(super) fn register_merge_batch_hook(
        &self,
        assistant_msg_id: String,
        hook: MergeBatchTurnHook,
    ) {
        self.merge_batch_hooks
            .lock()
            .unwrap()
            .insert(assistant_msg_id, hook);
    }

    pub(super) fn take_merge_batch_hook(
        &self,
        assistant_msg_id: &str,
    ) -> Option<MergeBatchTurnHook> {
        self.merge_batch_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(assistant_msg_id)
    }

    pub(super) fn register_autopilot_hook(
        &self,
        assistant_msg_id: String,
        hook: AutopilotTurnHook,
    ) {
        self.autopilot_hooks
            .lock()
            .unwrap()
            .insert(assistant_msg_id, hook);
    }

    pub(super) fn take_autopilot_hook(&self, assistant_msg_id: &str) -> Option<AutopilotTurnHook> {
        self.autopilot_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(assistant_msg_id)
    }

    pub(crate) fn record_folded_swarm_tool_call(
        &self,
        key: &str,
        call_id: String,
        canonical_name: String,
    ) {
        self.folded_swarm_tool_calls
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .insert(call_id, canonical_name);
    }

    pub(crate) fn record_and_snapshot_folded_swarm_tool_calls(
        &self,
        key: &str,
        entry: Option<&(String, String)>,
    ) -> BTreeMap<String, String> {
        let mut guard = self.folded_swarm_tool_calls.lock().unwrap();
        if let Some((call_id, canon)) = entry {
            guard
                .entry(key.to_owned())
                .or_default()
                .insert(call_id.clone(), canon.clone());
        }
        guard.get(key).cloned().unwrap_or_default()
    }

    pub(crate) fn remove_folded_swarm_tool_calls(&self, key: &str) {
        self.folded_swarm_tool_calls.lock().unwrap().remove(key);
    }

    pub(super) fn try_remove_folded_swarm_tool_calls(&self, key: &str) {
        if let Ok(mut folded) = self.folded_swarm_tool_calls.lock() {
            folded.remove(key);
        }
    }

    /// Atomically rotates active turn ownership under `active_turns`, invoking `rotate_session`
    /// inside the critical section (strict lock order `active_turns -> live_sessions ->
    /// pending_permissions -> msg_id_cell`), then migrates hooks and folded swarm tool calls.
    pub(super) fn rotate_turn_message(
        &self,
        thread_id: &str,
        old_msg_id: &str,
        new_msg_id: &str,
        rotate_session: impl FnOnce(),
    ) {
        {
            let mut active = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ctx) = active.get_mut(thread_id)
                && ctx.assistant_msg_id == old_msg_id
            {
                ctx.assistant_msg_id = new_msg_id.to_owned();
            }
            rotate_session();
        }
        if let Some(hook) = self.take_delegation_writeback(old_msg_id) {
            self.register_delegation_writeback(new_msg_id.to_owned(), hook);
        }
        if let Some(hook) = self.take_workflow_hook(old_msg_id) {
            self.register_workflow_hook(new_msg_id.to_owned(), hook);
        }
        if let Some(hook) = self.take_merge_batch_hook(old_msg_id) {
            self.register_merge_batch_hook(new_msg_id.to_owned(), hook);
        }
        if let Some(hook) = self.take_autopilot_hook(old_msg_id) {
            self.register_autopilot_hook(new_msg_id.to_owned(), hook);
        }
        if let Ok(mut folded) = self.folded_swarm_tool_calls.lock()
            && let Some(entries) = folded.remove(old_msg_id)
        {
            folded
                .entry(new_msg_id.to_owned())
                .or_default()
                .extend(entries);
        }
    }

    pub(super) fn clear_all(&self) {
        self.delegation_writebacks.lock().unwrap().clear();
        self.workflow_hooks.lock().unwrap().clear();
        self.merge_batch_hooks.lock().unwrap().clear();
        self.autopilot_hooks.lock().unwrap().clear();
        self.active_turns.lock().unwrap().clear();
        self.folded_swarm_tool_calls.lock().unwrap().clear();
    }
}

/// Drop guard that releases an active per-thread turn reservation and ensures any unconsumed
/// [`DelegationWriteback`], [`WorkflowTurnHook`], [`MergeBatchTurnHook`], or still-streaming
/// `ChatMessage` / active `AcpSessionRecord` is finalized if the spawned task panics, is aborted,
/// exits on graceful server stop, or fails abnormally.
struct ActiveTurnGuard {
    server: Arc<AppServer>,
    thread_id: String,
    assistant_msg_id: Arc<Mutex<String>>,
    acp_session_id: String,
    disarmed: bool,
}

impl ActiveTurnGuard {
    fn current_msg_id(&self) -> String {
        self.assistant_msg_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Marks the turn as cleanly settled and releases its active-turn reservation immediately
    /// so back-to-back turns can proceed without racing abnormal drop cleanup.
    fn disarm(&mut self) {
        self.disarmed = true;
        let active_msg_id = self.current_msg_id();
        self.server
            .acp_runtime
            .release_active_turn(&self.thread_id, &active_msg_id);
        self.server
            .acp_runtime
            .turns
            .try_remove_folded_swarm_tool_calls(&active_msg_id);
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        let active_msg_id = self.current_msg_id();
        if self.disarmed {
            self.server
                .acp_runtime
                .release_active_turn(&self.thread_id, &active_msg_id);
            self.server
                .acp_runtime
                .turns
                .try_remove_folded_swarm_tool_calls(&active_msg_id);
            return;
        }
        let abrupt_crash = self.server.sim.sim_abrupt_crash.load(Ordering::SeqCst);
        let graceful_stop = self.server.stopped();
        let unwinding = std::thread::panicking();
        let can_lock_store = !unwinding || self.server.store.try_lock().is_ok();
        if !abrupt_crash {
            // If this turn still owns `live_sessions[thread_id]` on drop, `drive_acp_turn`
            // exited abnormally (panic, abort, unhandled error, or graceful stop) without
            // settling cleanly. Route through the state machine (`TurnGuardDropped`) to evict,
            // signal waiting steer/send, revoke the process-scoped MCP token, and converge DB/hooks.
            self.server.handle_turn_guard_drop_eviction(
                &self.thread_id,
                &self.assistant_msg_id,
                &active_msg_id,
                graceful_stop,
                can_lock_store,
            );
            self.server
                .acp_runtime
                .turns
                .try_remove_folded_swarm_tool_calls(&active_msg_id);
            // Cancel and remove only pending permissions bound strictly to this turn's
            // `assistant_msg_id` so a newer turn reusing `acp_session_id` is never disturbed.
            let cancelled_responders = self
                .server
                .acp_runtime
                .sessions
                .try_take_permissions_for_message(&active_msg_id);
            if !cancelled_responders.is_empty() {
                self.server
                    .cancel_permission_responders(cancelled_responders);
            }
            if can_lock_store {
                let now_ms = self.server.now_ms();
                let (final_msg_status, final_sess_state, err_reason) = if graceful_stop {
                    (
                        ChatMessageStatus::Interrupted,
                        AcpSessionState::Interrupted,
                        "Agent turn interrupted by server shutdown",
                    )
                } else {
                    (
                        ChatMessageStatus::Failed,
                        AcpSessionState::Failed,
                        "Agent turn terminated unexpectedly",
                    )
                };
                let mut store_guard = if unwinding {
                    self.server.store.try_lock().ok()
                } else {
                    self.server.store.lock().ok()
                };
                let cleanup_res = store_guard.as_mut().and_then(|store| {
                    let msg_streaming = store
                        .db()
                        .get_chat_message(&active_msg_id)
                        .ok()
                        .flatten()
                        .is_some_and(|m| m.status == ChatMessageStatus::Streaming);
                    if !msg_streaming {
                        return None;
                    }
                    // Re-check turn ownership INSIDE `store.lock()` (strict lock order:
                    // `store -> active_turns -> live_sessions`) so a concurrently prepared
                    // newer turn reusing `acp_session_id` (`Starting`) can never be clobbered.
                    let superseded_now = self
                        .server
                        .is_turn_superseded(&self.thread_id, &active_msg_id);
                    store
                        .write_topic("chat", |db| {
                            let mut finalized_msg = None;
                            if let Some(mut msg) = db.get_chat_message(&active_msg_id)?
                                && msg.status == ChatMessageStatus::Streaming
                            {
                                if msg.parts.is_empty()
                                    && final_msg_status == ChatMessageStatus::Failed
                                {
                                    msg.parts.push(ChatContentPart::Text {
                                        text: err_reason.to_owned(),
                                    });
                                }
                                msg.status = final_msg_status;
                                msg.updated_at = now_ms;
                                db.update_chat_message(&msg)?;
                                finalized_msg = Some(msg);
                            }
                            if !superseded_now
                                && finalized_msg.is_some()
                                && let Some(mut sess) = db.get_acp_session(&self.acp_session_id)?
                                && sess.state.is_active()
                            {
                                sess.state = final_sess_state;
                                if final_sess_state == AcpSessionState::Failed {
                                    sess.last_error = Some(err_reason.to_owned());
                                }
                                sess.updated_at = now_ms;
                                db.save_acp_session(&sess)?;
                            }
                            let (orch_count, orch_msgs) =
                                if !superseded_now && finalized_msg.is_some() {
                                    db.reconcile_orchestration_for_thread(
                                        &self.thread_id,
                                        Some(&self.acp_session_id),
                                        now_ms,
                                        err_reason,
                                    )?
                                } else {
                                    (0, Vec::new())
                                };
                            let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                            if let Some(ref mut msg) = finalized_msg
                                && let Some(refreshed) = db.get_chat_message(&msg.id)?
                            {
                                *msg = refreshed;
                            }
                            Ok((finalized_msg, orch_count, orch_msgs))
                        })
                        .ok()
                });
                drop(store_guard);
                if let Some((finalized_msg, orch_count, orch_msgs)) = cleanup_res {
                    // On graceful shutdown, keep `channel_pending_reply:{msg_id}` intact so
                    // `notify_interrupted_channel_replies()` delivers the restart notice on boot.
                    if !graceful_stop {
                        self.server
                            .clear_pending_channel_reply_target(&active_msg_id);
                    }
                    if let Some(ref msg) = finalized_msg {
                        self.server.emit_chat_delta(&self.thread_id, msg);
                    }
                    for extra in &orch_msgs {
                        if finalized_msg.as_ref().is_none_or(|m| m.id != extra.id) {
                            self.server.emit_chat_delta(&self.thread_id, extra);
                        }
                    }
                    if orch_count > 0 || !orch_msgs.is_empty() {
                        self.server
                            .emit_orchestration_delta(&self.thread_id, None, None, None);
                    }
                    self.server.wake_runtime();
                }
            }
        }
        if let Some(hook) = self
            .server
            .acp_runtime
            .take_delegation_writeback(&active_msg_id)
            && !abrupt_crash
            && can_lock_store
        {
            if graceful_stop {
                self.server.apply_delegation_writeback(
                    &hook,
                    "interrupted",
                    None,
                    Some("Delegated turn interrupted by server shutdown".to_owned()),
                );
            } else {
                self.server.apply_delegation_writeback(
                    &hook,
                    "failed",
                    None,
                    Some("Delegated turn terminated unexpectedly".to_owned()),
                );
            }
        }
        if let Some(wf_hook) = self.server.acp_runtime.take_workflow_hook(&active_msg_id)
            && !abrupt_crash
            && can_lock_store
        {
            if graceful_stop {
                self.server.apply_workflow_turn_outcome(
                    &wf_hook,
                    ChatMessageStatus::Interrupted,
                    None,
                    Some("Workflow bot turn interrupted by server shutdown".to_owned()),
                );
            } else {
                self.server.apply_workflow_turn_outcome(
                    &wf_hook,
                    ChatMessageStatus::Failed,
                    None,
                    Some("Workflow bot turn terminated unexpectedly".to_owned()),
                );
            }
        }
        if let Some(mb_hook) = self
            .server
            .acp_runtime
            .take_merge_batch_hook(&active_msg_id)
            && !abrupt_crash
            && !graceful_stop
            && can_lock_store
        {
            // On graceful shutdown, leave `MergeBatch` in `running` so `reconcile_startup_db`
            // re-queues and resumes the Merge Agent on restart without discarding merge progress.
            self.server.apply_merge_batch_turn_outcome(
                &mb_hook,
                ChatMessageStatus::Failed,
                Some("Merge batch turn terminated unexpectedly".to_owned()),
                true,
            );
        }
        if let Some(ap_hook) = self.server.acp_runtime.take_autopilot_hook(&active_msg_id)
            && !abrupt_crash
            && !graceful_stop
            && can_lock_store
        {
            self.server.apply_autopilot_turn_outcome(
                &ap_hook,
                ChatMessageStatus::Failed,
                Some("Autopilot turn terminated unexpectedly".to_owned()),
            );
        }
        // Release `active_turns[thread_id]` last so no newer turn can race in mid-cleanup.
        self.server
            .acp_runtime
            .release_active_turn(&self.thread_id, &active_msg_id);
    }
}

/// Drop guard that releases an unbound active turn slot reservation (`assistant_msg_id == ""`)
/// if turn preparation fails before spawning.
struct SlotReleaseGuard<'a> {
    server: &'a AppServer,
    thread_id: String,
    armed: bool,
}

impl Drop for SlotReleaseGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.server
                .acp_runtime
                .release_active_turn(&self.thread_id, "");
        }
    }
}

impl AppServer {
    /// Spawns or drives a session prompt turn asynchronously on the server's Tokio runtime.
    ///
    /// Returns the created streaming assistant `ChatMessage` ID immediately after persisting
    /// the initial `streaming` row so callers can correlate deltas.
    pub fn spawn_session_turn(self: &Arc<Self>, req: SessionTurnRequest) -> Result<Option<String>> {
        self.spawn_session_turn_with_outbound_target(req, None)
    }

    pub(crate) fn spawn_session_turn_with_hooks(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        inherited_hooks: InheritedTurnHooks,
    ) -> Result<Option<String>> {
        let handle = self.workers.runtime_handle.lock().unwrap().clone();
        let Some(handle) = handle else {
            return Ok(None);
        };
        let canonical_tid = bots::canonical_thread_id(&req.thread_id).to_owned();
        let thread_lock = self.acp_runtime.thread_lock(&canonical_tid);
        let _thread_guard = thread_lock.lock().unwrap();
        let cancel = self.acp_runtime.try_acquire_active_turn(
            &canonical_tid,
            TurnSlotScope {
                bot_id: req
                    .bot_id
                    .as_deref()
                    .map(|b| bots::canonical_bot_id(b).to_owned()),
                delegation_chain: inherited_hooks.delegation_chain.clone(),
                workflow_run_id: req.workflow_run_id.clone(),
                workflow_step_key: req.workflow_step_key.clone(),
                card_id: req.card_id.clone(),
            },
        )?;
        let mut slot_guard = SlotReleaseGuard {
            server: self,
            thread_id: canonical_tid,
            armed: true,
        };
        let prepared = self.prepare_acp_turn(&req)?;
        slot_guard.armed = false;
        let assistant_msg_id = self.spawn_prepared_acp_turn_with_hooks(
            handle,
            req,
            prepared,
            cancel,
            inherited_hooks,
            None,
        );
        Ok(Some(assistant_msg_id))
    }

    pub(crate) fn spawn_session_turn_with_outbound_target(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> Result<Option<String>> {
        self.spawn_session_turn_inner(req, None, Vec::new(), outbound_target)
    }

    /// Spawns a session prompt turn asynchronously, optionally registering a [`DelegationWriteback`]
    /// hook and `delegation_chain` so the caller Bot's `Subagent` part is updated when the target
    /// turn finishes and nested delegations cannot form cycles.
    pub(crate) fn spawn_session_turn_with_delegation(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        delegation: Option<DelegationWriteback>,
        delegation_chain: Vec<String>,
    ) -> Result<Option<String>> {
        self.spawn_session_turn_inner(req, delegation, delegation_chain, None)
    }

    pub(crate) fn spawn_prepared_acp_turn(
        self: &Arc<Self>,
        handle: tokio::runtime::Handle,
        req: SessionTurnRequest,
        prepared: PreparedAcpTurn,
        cancel: TurnCancelToken,
        delegation: Option<DelegationWriteback>,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> String {
        self.spawn_prepared_acp_turn_with_hooks(
            handle,
            req,
            prepared,
            cancel,
            InheritedTurnHooks {
                delegation,
                ..Default::default()
            },
            outbound_target,
        )
    }

    pub(crate) fn spawn_prepared_acp_turn_with_hooks(
        self: &Arc<Self>,
        handle: tokio::runtime::Handle,
        req: SessionTurnRequest,
        prepared: PreparedAcpTurn,
        cancel: TurnCancelToken,
        inherited_hooks: InheritedTurnHooks,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> String {
        let canonical_tid = bots::canonical_thread_id(&req.thread_id).to_owned();
        let assistant_msg_id = prepared.assistant_msg.id.clone();
        let acp_session_id = prepared.acp_session_id.clone();
        self.emit_chat_delta(&prepared.thread.id, &prepared.assistant_msg);
        self.acp_runtime.bind_active_turn_message(
            &canonical_tid,
            &assistant_msg_id,
            req.trigger_message_id.clone(),
            prepared.bot_opt.as_ref().map(|b| b.id.clone()),
        );
        if let Some(hook) = inherited_hooks.delegation {
            self.acp_runtime
                .register_delegation_writeback(assistant_msg_id.clone(), hook);
        }
        if let Some(wf_hook) = inherited_hooks.workflow {
            self.acp_runtime
                .register_workflow_hook(assistant_msg_id.clone(), wf_hook);
        } else if let (Some(wf_run_id), Some(wf_step_key)) =
            (req.workflow_run_id.clone(), req.workflow_step_key.clone())
        {
            self.acp_runtime.register_workflow_hook(
                assistant_msg_id.clone(),
                WorkflowTurnHook {
                    workflow_run_id: wf_run_id,
                    workflow_step_key: wf_step_key,
                    visit: req.workflow_visit,
                    card_id: req.card_id.clone(),
                    bot_id: prepared
                        .bot_opt
                        .as_ref()
                        .map(|b| b.id.clone())
                        .or_else(|| req.bot_id.clone()),
                    thread_id: prepared.thread.id.clone(),
                },
            );
        }
        if let Some(mb_hook) = inherited_hooks.merge_batch {
            self.acp_runtime
                .register_merge_batch_hook(assistant_msg_id.clone(), mb_hook);
        } else if let Some(batch_id) = req.merge_batch_id.clone() {
            self.acp_runtime.register_merge_batch_hook(
                assistant_msg_id.clone(),
                MergeBatchTurnHook { batch_id },
            );
        }
        if let Some(ap_hook) = inherited_hooks.autopilot {
            self.acp_runtime
                .register_autopilot_hook(assistant_msg_id.clone(), ap_hook);
        }
        if let Some(target) = outbound_target {
            self.persist_pending_channel_reply_target(&assistant_msg_id, &target);
            self.channels
                .runtime
                .lock()
                .unwrap()
                .pending_reply_targets
                .insert(assistant_msg_id.clone(), target);
        }
        let server = Arc::clone(self);
        let active_msg_id_cell = Arc::new(Mutex::new(assistant_msg_id.clone()));
        let guard = ActiveTurnGuard {
            server: Arc::clone(self),
            thread_id: canonical_tid,
            assistant_msg_id: Arc::clone(&active_msg_id_cell),
            acp_session_id: acp_session_id.clone(),
            disarmed: false,
        };
        const DST_INJECTED_PANIC_BEFORE_CANCEL_SETTLE: &str =
            "DST injected panic before ACP cancel settle";
        handle.spawn(async move {
            let mut turn_guard = guard;
            let res = server
                .drive_acp_turn(req, Arc::clone(&active_msg_id_cell), prepared, cancel)
                .await;
            match res {
                Ok(()) => {
                    // Injectable DST fault seam: simulate an unexpected task panic right
                    // after `drive_acp_turn` settles cleanly, before `ActiveTurnGuard` is
                    // disarmed, verifying that an armed drop never clobbers a newer turn.
                    // Unwind `turn_guard` inside `catch_unwind` so `ActiveTurnGuard::drop`
                    // runs under real `std::thread::panicking() == true` without tripping
                    // Turmoil's `UnhandledPanic::ShutdownRuntime` under `--cfg tokio_unstable`.
                    if server
                        .check_failpoint("acp.turn.panic_after_cancel_settle")
                        .is_err()
                    {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                            let _guard = turn_guard;
                            panic!("DST injected panic after ACP turn settle before guard disarm");
                        }));
                        return;
                    }
                    // Preserve canonical graceful-shutdown (`self.stopped()`) and simulated
                    // abrupt-crash drop semantics; disarm on clean non-shutdown completion.
                    if !server.stopped() && !server.sim.sim_abrupt_crash.load(Ordering::SeqCst) {
                        turn_guard.disarm();
                        let done_msg_id = active_msg_id_cell
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        server
                            .drain_queued_workflow_after_turn(&turn_guard.thread_id, &done_msg_id);
                        // Injectable DST scheduling seam: keep the task alive briefly after
                        // disarming so a back-to-back `chat.send` can start on the reused
                        // session before `turn_guard` drops.
                        if server
                            .check_failpoint("acp.turn.delay_after_disarm")
                            .is_err()
                        {
                            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        }
                    }
                }
                Err(err) => {
                    if err.to_string() == DST_INJECTED_PANIC_BEFORE_CANCEL_SETTLE {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                            let _guard = turn_guard;
                            panic!("{DST_INJECTED_PANIC_BEFORE_CANCEL_SETTLE}");
                        }));
                        return;
                    }
                    let cur_msg_id = active_msg_id_cell
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    server.mark_acp_turn_failed(&cur_msg_id, &acp_session_id, &err.to_string());
                }
            }
        });
        assistant_msg_id
    }

    fn spawn_session_turn_inner(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        delegation: Option<DelegationWriteback>,
        delegation_chain: Vec<String>,
        outbound_target: Option<crate::channels::OutboundReplyTarget>,
    ) -> Result<Option<String>> {
        let handle = self.workers.runtime_handle.lock().unwrap().clone();
        let Some(handle) = handle else {
            return Ok(None);
        };
        let canonical_tid = bots::canonical_thread_id(&req.thread_id).to_owned();
        let thread_lock = self.acp_runtime.thread_lock(&canonical_tid);
        let _thread_guard = thread_lock.lock().unwrap();
        let cancel = self.acp_runtime.try_acquire_active_turn(
            &canonical_tid,
            TurnSlotScope {
                bot_id: req
                    .bot_id
                    .as_deref()
                    .map(|b| bots::canonical_bot_id(b).to_owned()),
                delegation_chain,
                workflow_run_id: req.workflow_run_id.clone(),
                workflow_step_key: req.workflow_step_key.clone(),
                card_id: req.card_id.clone(),
            },
        )?;
        let mut slot_guard = SlotReleaseGuard {
            server: self,
            thread_id: canonical_tid.clone(),
            armed: true,
        };
        let prepared = self.prepare_acp_turn(&req)?;
        slot_guard.armed = false;
        let assistant_msg_id = self.spawn_prepared_acp_turn(
            handle,
            req,
            prepared,
            cancel,
            delegation,
            outbound_target,
        );
        Ok(Some(assistant_msg_id))
    }

    /// Runs a session prompt turn to completion directly on the caller's async task (useful in DST
    /// and deterministic in-process verification).
    pub async fn run_session_turn(
        self: &Arc<Self>,
        req: SessionTurnRequest,
    ) -> Result<ChatMessage> {
        let canonical_tid = bots::canonical_thread_id(&req.thread_id).to_owned();
        let (assistant_msg_id, acp_session_id, prepared, cancel, mut turn_guard) = {
            let thread_lock = self.acp_runtime.thread_lock(&canonical_tid);
            let _thread_guard = thread_lock.lock().unwrap();
            let cancel = self.acp_runtime.try_acquire_active_turn(
                &canonical_tid,
                TurnSlotScope {
                    bot_id: req
                        .bot_id
                        .as_deref()
                        .map(|b| bots::canonical_bot_id(b).to_owned()),
                    delegation_chain: Vec::new(),
                    workflow_run_id: req.workflow_run_id.clone(),
                    workflow_step_key: req.workflow_step_key.clone(),
                    card_id: req.card_id.clone(),
                },
            )?;
            let mut slot_guard = SlotReleaseGuard {
                server: self,
                thread_id: canonical_tid.clone(),
                armed: true,
            };
            let prepared = self.prepare_acp_turn(&req)?;
            slot_guard.armed = false;
            let assistant_msg_id = prepared.assistant_msg.id.clone();
            let acp_session_id = prepared.acp_session_id.clone();
            self.emit_chat_delta(&prepared.thread.id, &prepared.assistant_msg);
            self.acp_runtime.bind_active_turn_message(
                &canonical_tid,
                &assistant_msg_id,
                req.trigger_message_id.clone(),
                prepared.bot_opt.as_ref().map(|b| b.id.clone()),
            );
            if let (Some(wf_run_id), Some(wf_step_key)) =
                (req.workflow_run_id.clone(), req.workflow_step_key.clone())
            {
                self.acp_runtime.register_workflow_hook(
                    assistant_msg_id.clone(),
                    WorkflowTurnHook {
                        workflow_run_id: wf_run_id,
                        workflow_step_key: wf_step_key,
                        visit: req.workflow_visit,
                        card_id: req.card_id.clone(),
                        bot_id: prepared
                            .bot_opt
                            .as_ref()
                            .map(|b| b.id.clone())
                            .or_else(|| req.bot_id.clone()),
                        thread_id: prepared.thread.id.clone(),
                    },
                );
            }
            if let Some(batch_id) = req.merge_batch_id.clone() {
                self.acp_runtime.register_merge_batch_hook(
                    assistant_msg_id.clone(),
                    MergeBatchTurnHook { batch_id },
                );
            }
            let active_msg_id_cell = Arc::new(Mutex::new(assistant_msg_id.clone()));
            let turn_guard = ActiveTurnGuard {
                server: Arc::clone(self),
                thread_id: canonical_tid,
                assistant_msg_id: Arc::clone(&active_msg_id_cell),
                acp_session_id: acp_session_id.clone(),
                disarmed: false,
            };
            (
                active_msg_id_cell,
                acp_session_id,
                prepared,
                cancel,
                turn_guard,
            )
        };
        if let Err(err) = self
            .drive_acp_turn(req, Arc::clone(&assistant_msg_id), prepared, cancel)
            .await
        {
            let cur_msg_id = assistant_msg_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.mark_acp_turn_failed(&cur_msg_id, &acp_session_id, &err.to_string());
            return Err(err);
        }
        if !self.stopped() && !self.sim.sim_abrupt_crash.load(Ordering::SeqCst) {
            turn_guard.disarm();
            let done_msg_id = assistant_msg_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            self.drain_queued_workflow_after_turn(&turn_guard.thread_id, &done_msg_id);
        }
        let final_msg_id = assistant_msg_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let store = self.store.lock().unwrap();
        store
            .db()
            .get_chat_message(&final_msg_id)?
            .context("assistant chat message missing after agent turn")
    }

    pub(crate) fn ensure_card_worktree_for_thread(
        &self,
        canonical_tid: &str,
        cwd_override: Option<&str>,
    ) {
        if cwd_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let card_id_for_worktree = canonical_tid
                .strip_prefix("thread:card:")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    let store = self.store.lock().unwrap();
                    store
                        .db()
                        .get_chat_thread(canonical_tid)
                        .ok()
                        .flatten()
                        .and_then(|th| match th.owner {
                            canban_bots::ThreadOwner::Resource(r) if r.kind == "card" => Some(r.id),
                            _ => None,
                        })
                });
            if let Some(card_id) = card_id_for_worktree {
                let _ = self.ensure_card_worktree(&card_id, None);
            }
        }
    }

    fn prepare_acp_turn(&self, req: &SessionTurnRequest) -> Result<PreparedAcpTurn> {
        let config = self.config();
        let now_ms = self.now_ms();
        let canonical_tid = bots::canonical_thread_id(&req.thread_id);
        self.flush_buffered_idle_events_before_turn(canonical_tid);
        self.ensure_card_worktree_for_thread(canonical_tid, req.cwd.as_deref());
        let mut store = self.store.lock().unwrap();
        store.write_topic("chat", |db| {
            self.prepare_acp_turn_in_tx(db, &config, now_ms, req)
        })
    }

    pub(crate) fn prepare_acp_turn_in_tx(
        &self,
        db: Db<'_>,
        config: &Config,
        now_ms: u64,
        req: &SessionTurnRequest,
    ) -> Result<PreparedAcpTurn> {
        let canonical_tid = bots::canonical_thread_id(&req.thread_id);
        let thread = db
            .get_chat_thread(canonical_tid)?
            .with_context(|| format!("Chat thread not found: {}", req.thread_id))?;
        let default_acp_agent =
            bots::resolve_default_acp_agent(config, self.platform.exec_runner.as_ref());
        let raw_req_profile = req
            .profile_id
            .as_deref()
            .map(str::trim)
            .map(|s| s.trim_start_matches('@'))
            .filter(|s| !s.is_empty());
        // If `req.profile_id` matches a user-created Bot, honor that Bot first (even if its slug
        // happens to match a legacy role alias). Otherwise, treat legacy role aliases
        // (`developer`/`reviewer`/`planner`/`merger`) as no explicit override.
        let profile_bot_match = if req.bot_id.is_none()
            && let Some(candidate) = raw_req_profile
        {
            let cbid = bots::canonical_bot_id(candidate);
            db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?)
        } else {
            None
        };
        let req_profile_id = raw_req_profile
            .filter(|rp| profile_bot_match.is_some() || !canban_types::is_legacy_role_id(rp));
        let role_free_runtime = req.bot_id.is_none() && req_profile_id.is_some();
        let (bot_opt, matched_via_role_alias) = if let Some(found) = profile_bot_match {
            (Some(found), true)
        } else if role_free_runtime {
            (None, false)
        } else if let Some(bid) = req.bot_id.as_deref().or(thread.bot_id.as_deref()) {
            let cbid = bots::canonical_bot_id(bid);
            let found = db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?);
            (found, false)
        } else {
            (None, false)
        };
        if let Some(ref bot) = bot_opt {
            anyhow::ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
        }
        let req_matches_bot_alias = bot_opt
            .as_ref()
            .is_some_and(|b| req_profile_id.is_some_and(|rp| rp == b.id || rp == b.slug));
        let thread_acp_agent = thread
            .acp_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s));
        let bot_agent = || {
            bot_opt
                .as_ref()
                .map(|b| {
                    let agent = b.acp_agent.trim();
                    if !agent.is_empty() {
                        agent
                    } else {
                        b.profile_id.trim()
                    }
                })
                .filter(|s| !s.is_empty() && !canban_types::is_legacy_role_id(s))
        };
        let resolved_profile_id =
            if matched_via_role_alias || req_matches_bot_alias || req_profile_id.is_none() {
                thread_acp_agent
                    .or_else(bot_agent)
                    .or(req_profile_id.filter(|rp| !canban_types::is_legacy_role_id(rp)))
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_acp_agent.clone())
            } else {
                req_profile_id
                    .or(thread_acp_agent)
                    .or_else(bot_agent)
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_acp_agent.clone())
            };
        let profile = self.resolve_acp_runtime(config, &resolved_profile_id)?;
        let backend_kind = canban_runtimes::acp_backend_for_runtime(&profile)
            .map(map_profile_backend)
            .with_context(|| {
                format!(
                    "Runtime '{}' is not backed by a supported agent backend",
                    profile.id
                )
            })?;
        let cwd = self.resolve_thread_cwd(db, &thread, req.cwd.as_deref());
        let prev_session = db.latest_acp_session_for_thread(&thread.id)?;

        let role_instruction = bot_opt
            .as_ref()
            .map(|b| b.role_instruction.clone())
            .unwrap_or_default();
        let memory = match bot_opt.as_ref() {
            Some(b) => db.get_bot_memory(&b.id)?,
            None => None,
        };
        let recent_messages = db.list_recent_chat_messages(&thread.id, 20)?;
        let prev_turn_bot_id: Option<String> = recent_messages
            .iter()
            .rev()
            .find(|m| matches!(m.sender_kind, ChatSenderKind::Bot | ChatSenderKind::Agent))
            .and_then(|m| (m.sender_kind == ChatSenderKind::Bot).then(|| m.sender_id.clone()));
        let current_bot_id = bot_opt.as_ref().map(|b| b.id.clone());
        let same_bot_as_prev = prev_turn_bot_id == current_bot_id
            || (prev_turn_bot_id.is_none() && current_bot_id == thread.bot_id);
        let can_resume_prev = !req.force_new_context
            && same_bot_as_prev
            && prev_session.as_ref().is_some_and(|prev| {
                prev.profile_id == profile.id
                    && prev.backend_kind == backend_kind.as_str()
                    && prev.cwd == cwd
            });
        let compacted = build_compacted_turn_context(
            &thread,
            &cwd,
            req,
            role_instruction,
            memory,
            recent_messages,
        );

        let generation = if req.force_new_context {
            prev_session
                .as_ref()
                .map_or(1, |s| s.generation.saturating_add(1))
        } else {
            prev_session.as_ref().map_or(1, |s| s.generation)
        };

        let (has_warm_session_for_prev, has_idle_warm_session_for_prev) =
            prev_session.as_ref().map_or((false, false), |prev| {
                self.acp_runtime
                    .sessions
                    .has_warm_session_for_prev(&thread.id, &prev.id)
            });
        let acp_session_id = if can_resume_prev
            && let Some(prev) = prev_session.as_ref()
            && (prev.state == AcpSessionState::Idle
                || (prev.state == AcpSessionState::Interrupted && has_warm_session_for_prev)
                || has_idle_warm_session_for_prev)
        {
            prev.id.clone()
        } else {
            format!("acp-{}", self.next_id())
        };

        let max_agents = config.scheduler.max_agents;
        if max_agents > 0 {
            let admission = db.admission_snapshot()?;
            let active = canban_scheduler::active_count_at(&admission, now_ms);
            let already_active_same_id = admission
                .acp_sessions
                .iter()
                .any(|s| s.id == acp_session_id && s.state.is_active());
            let reserved_by_this_batch = req.merge_batch_id.as_deref().is_some_and(|bid| {
                admission.merge_batches.iter().any(|b| {
                    b.id == bid
                        && matches!(
                            b.state.as_str(),
                            "starting" | "unknown" | "running" | "working"
                        )
                        && !b.thread_id.as_deref().is_some_and(|tid| {
                            admission
                                .acp_sessions
                                .iter()
                                .any(|s| s.thread_id == tid && s.state.is_active())
                        })
                })
            });
            let effective_active = if reserved_by_this_batch {
                active.saturating_sub(1)
            } else {
                active
            };
            if !already_active_same_id && effective_active >= max_agents {
                anyhow::bail!(
                    "Agent concurrency budget reached ({effective_active}/{max_agents}); wait for an active run to finish"
                );
            }
        }

        let session_rec = AcpSessionRecord {
            id: acp_session_id.clone(),
            thread_id: thread.id.clone(),
            profile_id: profile.id.clone(),
            backend_kind: backend_kind.as_str().to_owned(),
            provider_session_id: if can_resume_prev {
                prev_session
                    .as_ref()
                    .and_then(|s| s.provider_session_id.clone())
            } else {
                None
            },
            cwd: cwd.clone(),
            state: AcpSessionState::Starting,
            owner: thread.owner.clone(),
            generation,
            last_error: None,
            created_at: prev_session
                .as_ref()
                .filter(|p| p.id == acp_session_id)
                .map_or(now_ms, |p| p.created_at),
            updated_at: now_ms,
        };
        db.save_acp_session(&session_rec)?;
        let resumable_prev_session = if can_resume_prev { prev_session } else { None };

        let (sender_kind, sender_id, msg_profile_id) = match bot_opt.as_ref() {
            Some(bot) => (ChatSenderKind::Bot, bot.id.clone(), None),
            None => (
                ChatSenderKind::Agent,
                if thread.owner.is_conversation() {
                    "agent".to_owned()
                } else {
                    "task_agent".to_owned()
                },
                Some(profile.id.clone()),
            ),
        };
        let assistant_msg = ChatMessage {
            id: format!("msg-{}", self.next_id()),
            thread_id: thread.id.clone(),
            sequence: 0,
            client_request_key: None,
            sender_kind,
            sender_id,
            profile_id: msg_profile_id,
            external_sender: None,
            parts: Vec::new(),
            status: ChatMessageStatus::Streaming,
            created_at: now_ms,
            updated_at: now_ms,
        };
        let (inserted, _) = db.append_chat_message(&assistant_msg)?;
        // Bind `(assistant_msg_id, trigger_message_id)` while still holding `store.lock()`
        // (strict lock order `store -> active_turns`) so zero unlocked race window exists
        // between committing `U2`/`A2` and an idle pump update seeing the queued turn.
        self.acp_runtime.bind_active_turn_message(
            canonical_tid,
            &inserted.id,
            req.trigger_message_id.clone(),
            bot_opt.as_ref().map(|b| b.id.clone()),
        );
        if let Some(pid) = thread
            .scope_id
            .as_deref()
            .or_else(|| thread.owner.scope_id())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_global_project_id(s))
        {
            self.acp_runtime
                .turns
                .bind_active_turn_project(canonical_tid, pid);
        }
        Ok(PreparedAcpTurn {
            assistant_msg: inserted,
            acp_session_id,
            backend_kind,
            profile_id: profile.id,
            cwd,
            bot_opt,
            thread,
            prev_session: resumable_prev_session,
            compacted_ctx: compacted,
        })
    }

    async fn drive_acp_turn(
        self: &Arc<Self>,
        req: SessionTurnRequest,
        active_msg_id_cell: Arc<Mutex<String>>,
        prepared: PreparedAcpTurn,
        cancel: TurnCancelToken,
    ) -> Result<()> {
        let turn = LiveTurnHandle {
            thread: &prepared.thread,
            acp_session_id: &prepared.acp_session_id,
            backend_kind: prepared.backend_kind,
            active_msg_id_cell: &active_msg_id_cell,
            cancel: &cancel,
        };
        let assistant_msg_id = turn.current_msg_id();
        self.check_failpoint("acp.turn.before_connect")?;
        if turn.is_cancelled() {
            return Ok(());
        }

        let Some(AcquiredTurnSession {
            session,
            provider_session_id,
            started_fresh,
            abort_turn: turn_abort_notify,
            aborted: turn_aborted,
            pump,
            mut turn_closed_rx,
        }) = self
            .acquire_turn_session(&turn, &req, &prepared, &assistant_msg_id)
            .await?
        else {
            return Ok(());
        };

        if turn.is_cancelled() {
            self.handle_prepare_turn_cancel(&turn, &assistant_msg_id, Some(&pump));
            return Ok(());
        }

        // Update persisted ACP session row to Running with provider_session_id only if the turn
        // is still Starting and not cancelled inside the store lock.
        let transitioned = self.update_acp_session_state(
            turn.acp_session_id,
            AcpSessionState::Running,
            Some(provider_session_id.clone()),
            None,
            &cancel,
        )?;
        if !transitioned {
            if turn.is_cancelled() {
                self.handle_prepare_turn_cancel(&turn, &assistant_msg_id, Some(&pump));
                self.finalize_acp_turn(
                    turn.turn_identity(&assistant_msg_id),
                    TurnFinalOutcome::interrupted(),
                );
            } else {
                self.fail_live_session_before_prompt(
                    &turn,
                    &assistant_msg_id,
                    "Agent session state changed unexpectedly before turn started".to_owned(),
                );
            }
            return Ok(());
        }

        let prompt_params = build_session_prompt_params(
            &req,
            turn.thread_id(),
            provider_session_id,
            turn.backend_kind,
            started_fresh,
            &prepared.compacted_ctx,
        );

        // If the persistent pump already observed session close before `session/prompt`
        // dispatch, transition via `StreamClosed` and fail this turn (unless stopping/crashing).
        match turn_closed_rx.try_recv() {
            Ok(err_msg) => {
                if self.stopped() || self.sim.sim_abrupt_crash.load(Ordering::SeqCst) {
                    return Ok(());
                }
                self.handle_pre_prompt_stream_closed(&turn, &assistant_msg_id, err_msg);
                return Ok(());
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                if self.stopped() || self.sim.sim_abrupt_crash.load(Ordering::SeqCst) {
                    return Ok(());
                }
                self.handle_pre_prompt_stream_closed(
                    &turn,
                    &assistant_msg_id,
                    "Agent session closed before session/prompt".to_owned(),
                );
                return Ok(());
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
        }

        if turn.is_cancelled() {
            self.handle_prepare_turn_cancel(&turn, &assistant_msg_id, Some(&pump));
            return Ok(());
        }

        // Construct the `session_prompt` future BEFORE transitioning `PromptStarted` so
        // `AcpStdioClient::start_session_prompt` synchronously registers its `ActivePromptSlot`
        // with zero pre-registration race window against immediate `chat.steer` calls.
        let mut prompt_fut = session.session_prompt(prompt_params);

        // Transition state machine into `RunningPrompt` before polling `session/prompt`.
        self.acp_runtime.sessions.transition_prompt_started(
            turn.thread_id(),
            &assistant_msg_id,
            session.supports_native_steer(),
        );

        // Capture pre-turn Git state concurrently off the prompt-dispatch critical path so
        // `session/prompt` dispatches with 0ms git subprocess delay.
        let git_before_task = turn
            .thread
            .scope_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_global_project_id(s))
            .map(|pid| {
                let srv = Arc::clone(self);
                let pid = pid.to_owned();
                self.spawn_work(move || srv.capture_turn_git_snapshot(Some(&pid)))
            });

        // Drive `session_prompt` while the persistent per-session pump consumes `session.next_event()`
        // and routes updates/permissions to `assistant_msg_id`. Listen for forced eviction/cancel-timeout
        // abort or mid-turn stream close signaled by the pump.
        let final_res: Result<canban_acp::AcpSessionPromptResult> = tokio::select! {
            biased;
            res = &mut prompt_fut => res,
            _ = async {
                loop {
                    let notified = turn_abort_notify.notified();
                    if turn_aborted.load(Ordering::SeqCst) {
                        return;
                    }
                    notified.await;
                    if turn_aborted.load(Ordering::SeqCst) {
                        return;
                    }
                }
            } => {
                Err(anyhow::anyhow!(
                    "Agent turn aborted after cancel timeout or session eviction"
                ))
            }
            closed = &mut turn_closed_rx => {
                match closed {
                    Ok(reason) => Err(anyhow::anyhow!(reason)),
                    Err(_) => Err(anyhow::anyhow!("Agent event stream closed mid-turn")),
                }
            }
        };

        // Determine whether `final_res` represents a healthy settle (`Ok(stop_reason)` OR
        // standard JSON-RPC cancellation error while cancelling) vs an unexpected failure/EOF.
        let settled_cancelled = match &final_res {
            Ok(prompt_res) => Some(prompt_res.parsed_stop_reason() == AcpStopReason::Cancelled),
            Err(err) => {
                let is_cancelling = turn.is_cancelled()
                    || self
                        .acp_runtime
                        .sessions
                        .is_cell_cancelling(turn.thread_id(), &active_msg_id_cell);
                if is_cancelling && is_acp_cancel_error(err) {
                    Some(true)
                } else {
                    None
                }
            }
        };

        if let Some(was_cancelled) = settled_cancelled {
            // Injectable DST fault seam: simulate an unexpected task panic while still owning
            // `live_sessions[thread_id]` in `CancellingPrompt`, exercising armed
            // `ActiveTurnGuard::drop` -> `TurnGuardDropped` while a steered Turn 2 is `Starting`.
            if was_cancelled
                && self
                    .check_failpoint("acp.turn.panic_before_cancel_settle")
                    .is_err()
            {
                return Err(anyhow::anyhow!(
                    "DST injected panic before ACP cancel settle"
                ));
            }
            // Flush all trailing buffered frames from the wire reader onto the latest active
            // assistant message (processing any trailing `SteerBoundary` + post-steer chunks)
            // and hold Idle transitions until `finalize_acp_turn` + state transition finish.
            let parked_turn = pump.detach_turn().await;

            if !was_cancelled && turn.backend_kind == AcpBackendKind::Agy {
                let _ = self.poll_swarm_observations(turn.thread_id());
            }

            let prompt_token_usage = final_res
                .as_ref()
                .ok()
                .and_then(|r| r.token_usage(turn.backend_kind));

            let (saw_concurrent_at_settle, start_project_turn_epoch) = self
                .acp_runtime
                .turns
                .snapshot_project_concurrency(turn.thread_id());

            let current_msg_id = self.settle_turn_session_outcome(
                &turn,
                was_cancelled,
                prompt_token_usage,
                parked_turn,
            );

            if !was_cancelled
                && !turn.is_cancelled()
                && !self.sim.sim_abrupt_crash.load(Ordering::SeqCst)
                && let Some(before_handle) = git_before_task
            {
                let srv = Arc::clone(self);
                let tid = turn.thread_id().to_owned();
                let mid = current_msg_id;
                let sid = turn.acp_session_id.to_owned();
                let turn_cwd = prepared.cwd.clone();
                let cancel_git = cancel.clone();
                tokio::spawn(async move {
                    if srv.sim.sim_abrupt_crash.load(Ordering::SeqCst)
                        || cancel_git.is_cancelled()
                        || !srv.can_attach_post_turn_git_changes(&tid, &mid, &sid)
                    {
                        return;
                    }
                    if let Ok(git_before) = before_handle.await
                        && !git_before.is_empty()
                    {
                        if srv.sim.sim_abrupt_crash.load(Ordering::SeqCst)
                            || cancel_git.is_cancelled()
                            || !srv.can_attach_post_turn_git_changes(&tid, &mid, &sid)
                        {
                            return;
                        }
                        let srv_blocking = Arc::clone(&srv);
                        let _ = srv
                            .run_work(move || {
                                srv_blocking.attach_observed_git_changes_to_message(
                                    crate::mcp::PostTurnGitObservation {
                                        thread_id: &tid,
                                        msg_id: &mid,
                                        acp_session_id: &sid,
                                        turn_cwd: &turn_cwd,
                                        saw_concurrent_at_settle,
                                        start_project_turn_epoch,
                                        cancel: &cancel_git,
                                        before: &git_before,
                                    },
                                );
                            })
                            .await;
                    }
                });
            }
            Ok(())
        } else {
            let err = final_res.unwrap_err();
            // On graceful server stop or simulated abrupt crash, return `Ok(())` so
            // `ActiveTurnGuard::drop` performs canonical shutdown (`Interrupted`, preserving
            // channel reply notices and `MergeBatch` `running`) or crash no-op recovery.
            if self.stopped() || self.sim.sim_abrupt_crash.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.fail_turn_session_on_error(&turn, err)
        }
    }

    /// Cancels an active ACP turn on `thread_id`, marks partial streaming messages `interrupted`,
    /// supersedes open permission actions for that session, and frees the slot while keeping a
    /// healthy warm ACP child process and its MCP token alive for fast warm reuse on the next turn.
    pub fn cancel_acp_turn(&self, thread_id: &str) -> Result<bool> {
        let thread_lock = self.acp_runtime.thread_lock(thread_id);
        let _thread_guard = thread_lock.lock().unwrap();
        self.cancel_acp_turn_inner(thread_id)
    }

    pub(crate) fn cancel_acp_turn_inner(&self, thread_id: &str) -> Result<bool> {
        let (cancelled, _) = self.cancel_acp_turn_inner_mode(thread_id, CancelMode::Cancel)?;
        Ok(cancelled)
    }

    /// Executes an already-claimed native steer RPC asynchronously, falling back seamlessly to
    /// cancel-then-prompt (preserving all inherited hooks) if the backend rejects native steer.
    pub(crate) fn spawn_native_steer_or_fallback(
        self: &Arc<Self>,
        handle: tokio::runtime::Handle,
        thread_id: String,
        claim: NativeSteerClaim,
        steer_params: AcpSessionSteerParams,
        fallback_turn_req: SessionTurnRequest,
    ) {
        let server = Arc::clone(self);
        let handle_for_fallback = handle.clone();
        handle.spawn(async move {
            let NativeSteerClaim {
                session,
                turn_msg_cell,
                turn_cancel,
                prev_steer_done,
                done_tx,
                ..
            } = claim;
            let _done_tx = done_tx;
            if let Some(prev) = prev_steer_done {
                let _ = prev.await;
            }
            // If an explicit `chat.cancel` cancelled this turn while we waited in FIFO order
            // (even if the cancel already settled the session back to `Idle`), abort cleanly
            // without sending a stale steer or resurrecting the cancelled turn.
            if turn_cancel
                .as_ref()
                .is_some_and(TurnCancelToken::is_cancelled)
            {
                return;
            }
            if server
                .acp_runtime
                .sessions
                .is_cell_cancelling(&thread_id, &turn_msg_cell)
            {
                return;
            }
            match session.session_steer(steer_params).await {
                Ok(_) => {
                    server
                        .acp_runtime
                        .sessions
                        .mark_native_steer_succeeded(&thread_id, &turn_msg_cell);
                }
                Err(_) => {
                    // Fallback to cancel-then-prompt (or immediate warm prompt if turn just ended),
                    // inheriting any active workflow/delegation/merge-batch hooks.
                    // Acquire `thread_lock` BEFORE transitioning `NativeSteerFailed` so no
                    // concurrent `chat.steer` can claim a second native steer before we cancel.
                    let thread_lock = server.acp_runtime.thread_lock(&thread_id);
                    let _thread_guard = thread_lock.lock().unwrap();
                    let explicitly_cancelled = turn_cancel
                        .as_ref()
                        .is_some_and(TurnCancelToken::is_cancelled)
                        || server
                            .acp_runtime
                            .sessions
                            .handle_native_steer_failed(&thread_id, &turn_msg_cell);
                    if explicitly_cancelled {
                        return;
                    }
                    let current_msg_id = turn_msg_cell
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    // Guard against stale-claim race: if a newer turn has already superseded
                    // `current_msg_id` on this thread, abort the stale fallback without clobbering it.
                    if server.is_turn_superseded(&thread_id, &current_msg_id) {
                        return;
                    }
                    // Guard against archived threads and explicitly interrupted turns (defense in
                    // depth if `chat.cancel` settled to `Idle` before fallback ran).
                    let abort_fallback = {
                        let store = server.store.lock().unwrap();
                        let archived = store
                            .db()
                            .get_chat_thread(&thread_id)
                            .ok()
                            .flatten()
                            .is_some_and(|th| th.archived);
                        let claimed_interrupted = turn_cancel.is_none()
                            && store
                                .db()
                                .get_chat_message(&current_msg_id)
                                .ok()
                                .flatten()
                                .is_some_and(|m| m.status == ChatMessageStatus::Interrupted);
                        archived || claimed_interrupted
                    };
                    if abort_fallback {
                        return;
                    }
                    server.ensure_card_worktree_for_thread(
                        &thread_id,
                        fallback_turn_req.cwd.as_deref(),
                    );
                    let Ok((_, inherited, cancel)) = server.cancel_acp_turn_and_reserve_steer(
                        &thread_id,
                        fallback_turn_req
                            .bot_id
                            .as_deref()
                            .map(|b| bots::canonical_bot_id(b).to_owned()),
                    ) else {
                        return;
                    };
                    struct FallbackHooksGuard<'a> {
                        server: &'a AppServer,
                        hooks: Option<InheritedTurnHooks>,
                    }
                    impl Drop for FallbackHooksGuard<'_> {
                        fn drop(&mut self) {
                            if let Some(hooks) = self.hooks.take()
                                && !hooks.is_empty()
                            {
                                self.server.fire_inherited_hooks_interrupted(hooks);
                            }
                        }
                    }
                    let mut hooks_guard = FallbackHooksGuard {
                        server: &server,
                        hooks: (!inherited.is_empty()).then_some(inherited),
                    };
                    let mut slot_guard = SlotReleaseGuard {
                        server: &server,
                        thread_id: thread_id.clone(),
                        armed: true,
                    };
                    // Injectable DST concurrency seam: simulate a competing turn attempting to
                    // acquire `active_turns[thread_id]` immediately after steer cancel. With
                    // atomic slot reservation, the competitor is cleanly rejected as busy.
                    let _sim_competitor = if server
                        .check_failpoint("acp.steer.concurrent_competitor_after_cancel")
                        .is_err()
                    {
                        server
                            .acp_runtime
                            .try_acquire_active_turn(&thread_id, TurnSlotScope::default())
                            .ok()
                            .map(|_| SlotReleaseGuard {
                                server: &server,
                                thread_id: thread_id.clone(),
                                armed: true,
                            })
                    } else {
                        None
                    };
                    if _sim_competitor.is_some() {
                        return;
                    }
                    let mut req = fallback_turn_req;
                    if let Some(wf) = hooks_guard.hooks.as_ref().and_then(|h| h.workflow.as_ref()) {
                        req.workflow_run_id = Some(wf.workflow_run_id.clone());
                        req.workflow_step_key = Some(wf.workflow_step_key.clone());
                        req.workflow_visit = wf.visit;
                        req.card_id = wf.card_id.clone();
                    }
                    if let Some(mb) = hooks_guard
                        .hooks
                        .as_ref()
                        .and_then(|h| h.merge_batch.as_ref())
                    {
                        req.merge_batch_id = Some(mb.batch_id.clone());
                    }
                    if let Ok(prepared) = server.prepare_acp_turn(&req) {
                        slot_guard.armed = false;
                        let inherited = hooks_guard.hooks.take().unwrap_or_default();
                        server.spawn_prepared_acp_turn_with_hooks(
                            handle_for_fallback,
                            req,
                            prepared,
                            cancel,
                            inherited,
                            None,
                        );
                    }
                }
            }
        });
    }

    /// Returns `true` if a newer turn has already reserved or started on `thread_id`
    /// (`active_turns` or `live_sessions`), strictly honoring lock order
    /// `active_turns -> live_sessions` (safe to call while holding `store.lock()`).
    pub(crate) fn is_turn_superseded(&self, thread_id: &str, assistant_msg_id: &str) -> bool {
        self.acp_runtime
            .turns
            .is_superseded(thread_id, assistant_msg_id)
            || self
                .acp_runtime
                .sessions
                .is_superseded(thread_id, assistant_msg_id)
    }

    /// Fires extracted [`InheritedTurnHooks`] as `Interrupted` if a steering replacement turn
    /// fails to launch after extracting them.
    pub(crate) fn fire_inherited_hooks_interrupted(&self, hooks: InheritedTurnHooks) {
        if let Some(hook) = hooks.delegation {
            self.apply_delegation_writeback(
                &hook,
                "interrupted",
                None,
                Some("Delegated turn cancelled".to_owned()),
            );
        }
        if let Some(wf_hook) = hooks.workflow {
            self.apply_workflow_turn_outcome(
                &wf_hook,
                ChatMessageStatus::Interrupted,
                None,
                Some("Workflow bot turn cancelled".to_owned()),
            );
        }
        if let Some(mb_hook) = hooks.merge_batch {
            self.apply_merge_batch_turn_outcome(
                &mb_hook,
                ChatMessageStatus::Interrupted,
                Some("Merge batch turn cancelled".to_owned()),
                false,
            );
        }
    }

    /// Atomically cancels any active turn on `thread_id` in `CancelMode::Steer` AND reserves the
    /// replacement turn's `active_turns[thread_id]` slot in the same mutex critical section so
    /// `active_turns[thread_id]` NEVER has a `None` gap while `session/cancel` is in flight.
    pub(crate) fn cancel_acp_turn_and_reserve_steer(
        &self,
        thread_id: &str,
        bot_id: Option<String>,
    ) -> Result<(bool, InheritedTurnHooks, TurnCancelToken)> {
        let (cancelled, hooks, token_opt) = self.cancel_acp_turn_inner_mode_with_reserve(
            thread_id,
            CancelMode::Steer,
            Some(bot_id),
        )?;
        Ok((
            cancelled,
            hooks,
            token_opt.expect("steer slot reservation must return a TurnCancelToken"),
        ))
    }

    pub(crate) fn cancel_acp_turn_inner_mode(
        &self,
        thread_id: &str,
        mode: CancelMode,
    ) -> Result<(bool, InheritedTurnHooks)> {
        let (cancelled, hooks, _) =
            self.cancel_acp_turn_inner_mode_with_reserve(thread_id, mode, None)?;
        Ok((cancelled, hooks))
    }

    fn cancel_acp_turn_inner_mode_with_reserve(
        &self,
        thread_id: &str,
        mode: CancelMode,
        reserve_bot_id: Option<Option<String>>,
    ) -> Result<(bool, InheritedTurnHooks, Option<TurnCancelToken>)> {
        let thread_id = bots::canonical_thread_id(thread_id);
        let for_steer = mode == CancelMode::Steer;
        let now_ms = self.now_ms();
        let mut replacement_token = None;
        let mut reserve_guard = SlotReleaseGuard {
            server: self,
            thread_id: thread_id.to_owned(),
            armed: false,
        };
        let removed_active = {
            let mut active = self.acp_runtime.turns.active_turns.lock().unwrap();
            let prev = active.remove(thread_id);
            if let Some(bot_id) = reserve_bot_id {
                let token = TurnCancelToken::new();
                active.insert(
                    thread_id.to_owned(),
                    ActiveTurnContext {
                        assistant_msg_id: String::new(),
                        trigger_message_id: None,
                        bot_id,
                        project_id: None,
                        saw_concurrent_project_turn: false,
                        start_project_turn_epoch: 0,
                        delegation_chain: prev
                            .as_ref()
                            .map(|c| c.delegation_chain.clone())
                            .unwrap_or_default(),
                        workflow_run_id: prev.as_ref().and_then(|c| c.workflow_run_id.clone()),
                        workflow_step_key: prev.as_ref().and_then(|c| c.workflow_step_key.clone()),
                        card_id: prev.as_ref().and_then(|c| c.card_id.clone()),
                        cancel: token.clone(),
                    },
                );
                replacement_token = Some(token);
                reserve_guard.armed = true;
            }
            prev
        };
        let mut explicit_msg_ids: Vec<String> = Vec::new();
        let mut inherited = InheritedTurnHooks::default();
        if let Some(ref ctx) = removed_active {
            if !ctx.assistant_msg_id.is_empty() {
                explicit_msg_ids.push(ctx.assistant_msg_id.clone());
            }
            ctx.cancel.cancel();
            if for_steer {
                inherited.delegation_chain = ctx.delegation_chain.clone();
            }
        }
        let (had_active_live, live_active_msg_id) =
            self.cancel_live_session_for_turn(thread_id, for_steer, &mut explicit_msg_ids);

        let (cancelled, interrupted_msgs, reconciled_orch_count, orch_updated_msgs) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                let mut changed = had_active_live || removed_active.is_some();
                let mut interrupted = Vec::new();
                let msgs = db.list_recent_chat_messages(thread_id, 50)?;
                for mut msg in msgs {
                    if msg.status == ChatMessageStatus::Streaming {
                        msg.status = ChatMessageStatus::Interrupted;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        interrupted.push(msg);
                        changed = true;
                    }
                }
                // Also explicitly interrupt any active/async message IDs tracked in memory even if
                // more than 50 messages were appended since that turn began.
                for mid in &explicit_msg_ids {
                    if interrupted.iter().any(|m| m.id == *mid) {
                        continue;
                    }
                    if let Some(mut msg) = db.get_chat_message(mid)?
                        && msg.status == ChatMessageStatus::Streaming
                    {
                        msg.status = ChatMessageStatus::Interrupted;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        interrupted.push(msg);
                        changed = true;
                    }
                }
                if db.mark_active_acp_sessions_interrupted_for_thread(thread_id, now_ms)? > 0 {
                    changed = true;
                }
                let (orch_reconciled, orch_msgs) = db.reconcile_orchestration_for_thread(
                    thread_id,
                    None,
                    now_ms,
                    "Turn cancelled",
                )?;
                if orch_reconciled > 0 || !orch_msgs.is_empty() {
                    changed = true;
                }
                let superseded_perms = db.supersede_orphaned_permission_actions(now_ms)?;
                if superseded_perms > 0 {
                    changed = true;
                }
                // Refresh interrupted messages so emitted chat.delta reflects reconciled inline parts
                // (orchestration updates and superseded permission ActionCards).
                for msg in &mut interrupted {
                    if let Some(refreshed) = db.get_chat_message(&msg.id)? {
                        *msg = refreshed;
                    } else if let Some(refreshed) = orch_msgs.iter().find(|m| m.id == msg.id) {
                        *msg = refreshed.clone();
                    }
                }
                Ok((changed, interrupted, orch_reconciled, orch_msgs))
            })?;
        for msg in &interrupted_msgs {
            self.clear_pending_channel_reply_target(&msg.id);
            self.emit_chat_delta(thread_id, msg);
            if let Some(hook) = self.acp_runtime.take_delegation_writeback(&msg.id) {
                if for_steer {
                    inherited.delegation = Some(hook);
                } else {
                    self.apply_delegation_writeback(
                        &hook,
                        "interrupted",
                        msg.preview_text(400),
                        Some("Delegated turn cancelled".to_owned()),
                    );
                }
            }
            if let Some(wf_hook) = self.acp_runtime.take_workflow_hook(&msg.id) {
                if for_steer {
                    inherited.workflow = Some(wf_hook);
                } else {
                    self.apply_workflow_turn_outcome(
                        &wf_hook,
                        ChatMessageStatus::Interrupted,
                        msg.preview_text(400),
                        Some("Workflow bot turn cancelled".to_owned()),
                    );
                }
            }
            if let Some(mb_hook) = self.acp_runtime.take_merge_batch_hook(&msg.id) {
                if for_steer {
                    inherited.merge_batch = Some(mb_hook);
                } else {
                    self.apply_merge_batch_turn_outcome(
                        &mb_hook,
                        ChatMessageStatus::Interrupted,
                        Some("Merge batch turn cancelled".to_owned()),
                        false,
                    );
                }
            }
            if let Some(ap_hook) = self.acp_runtime.take_autopilot_hook(&msg.id) {
                if for_steer {
                    inherited.autopilot = Some(ap_hook);
                } else {
                    self.apply_autopilot_turn_outcome(
                        &ap_hook,
                        ChatMessageStatus::Interrupted,
                        Some("Autopilot turn cancelled".to_owned()),
                    );
                }
            }
        }
        // Also check `removed_active.assistant_msg_id` and `live_active_msg_id` in case the
        // previous turn's message was already finalized or not in `interrupted_msgs` while hooks
        // were still registered.
        if for_steer {
            for candidate_mid in removed_active
                .as_ref()
                .map(|c| c.assistant_msg_id.as_str())
                .filter(|s| !s.is_empty())
                .into_iter()
                .chain(live_active_msg_id.as_deref())
            {
                if inherited.delegation.is_none() {
                    inherited.delegation =
                        self.acp_runtime.take_delegation_writeback(candidate_mid);
                }
                if inherited.workflow.is_none() {
                    inherited.workflow = self.acp_runtime.take_workflow_hook(candidate_mid);
                }
                if inherited.merge_batch.is_none() {
                    inherited.merge_batch = self.acp_runtime.take_merge_batch_hook(candidate_mid);
                }
                if inherited.autopilot.is_none() {
                    inherited.autopilot = self.acp_runtime.take_autopilot_hook(candidate_mid);
                }
            }
        }
        if reserve_guard.armed {
            let mut active = self.acp_runtime.turns.active_turns.lock().unwrap();
            if let Some(ctx) = active.get_mut(thread_id)
                && ctx.assistant_msg_id.is_empty()
            {
                if !inherited.delegation_chain.is_empty() {
                    ctx.delegation_chain = inherited.delegation_chain.clone();
                }
                if let Some(ref wf) = inherited.workflow {
                    ctx.workflow_run_id = Some(wf.workflow_run_id.clone());
                    ctx.workflow_step_key = Some(wf.workflow_step_key.clone());
                    ctx.card_id = wf.card_id.clone();
                }
            }
            // Ownership of the reserved slot now transfers to the caller.
            reserve_guard.armed = false;
        }
        for msg in &orch_updated_msgs {
            if !interrupted_msgs.iter().any(|m| m.id == msg.id) {
                self.emit_chat_delta(thread_id, msg);
            }
        }
        if reconciled_orch_count > 0 || !orch_updated_msgs.is_empty() {
            self.emit_orchestration_delta(thread_id, None, None, None);
        }
        if cancelled {
            self.wake_runtime();
        }
        Ok((cancelled, inherited, replacement_token))
    }

    /// Cancels any active ACP turn associated with `workflow_run_id`.
    pub fn cancel_workflow_turns(&self, workflow_run_id: &str) -> bool {
        let threads = self
            .acp_runtime
            .active_threads_for_workflow_run(workflow_run_id);
        let mut any = false;
        for tid in threads {
            if self.cancel_acp_turn(&tid).unwrap_or(false) {
                any = true;
            }
        }
        any
    }

    /// Cancels any active workflow-bound ACP turn associated with `card_id`.
    pub fn cancel_card_workflow_turns(&self, card_id: &str) -> bool {
        let threads = self.acp_runtime.active_threads_for_card_workflows(card_id);
        let mut any = false;
        for tid in threads {
            if self.cancel_acp_turn(&tid).unwrap_or(false) {
                any = true;
            }
        }
        any
    }

    pub(crate) fn can_attach_post_turn_git_changes(
        &self,
        thread_id: &str,
        msg_id: &str,
        acp_session_id: &str,
    ) -> bool {
        if self.sim.sim_abrupt_crash.load(Ordering::SeqCst) {
            return false;
        }
        if self.acp_runtime.turns.has_active_turn(thread_id) {
            return false;
        }
        if self.acp_runtime.sessions.has_active_turn(thread_id) {
            return false;
        }
        let store = self.store.lock().unwrap();
        let db = store.db();
        if let Ok(Some(latest_sess)) = db.latest_acp_session_for_thread(thread_id)
            && latest_sess.id != acp_session_id
        {
            return false;
        }
        let Ok(Some(msg)) = db.get_chat_message(msg_id) else {
            return false;
        };
        if msg.status != ChatMessageStatus::Completed {
            return false;
        }
        if let Ok(recent) = db.list_recent_chat_messages(thread_id, 1)
            && let Some(latest_msg) = recent.last()
            && latest_msg.sequence > msg.sequence
        {
            return false;
        }
        true
    }

    fn update_acp_session_state(
        &self,
        acp_session_id: &str,
        state: AcpSessionState,
        provider_session_id: Option<String>,
        last_error: Option<String>,
        cancel: &TurnCancelToken,
    ) -> Result<bool> {
        let now_ms = self.now_ms();
        self.store.lock().unwrap().write_topic("chat", |db| {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            if let Some(mut sess) = db.get_acp_session(acp_session_id)? {
                if state == AcpSessionState::Running && sess.state != AcpSessionState::Starting {
                    return Ok(false);
                }
                sess.state = state;
                if provider_session_id.is_some() {
                    sess.provider_session_id = provider_session_id;
                }
                sess.last_error = last_error;
                sess.updated_at = now_ms;
                db.save_acp_session(&sess)?;
                return Ok(true);
            }
            Ok(false)
        })
    }

    pub(super) fn finalize_acp_turn(&self, turn: TurnIdentity<'_>, outcome: TurnFinalOutcome) {
        let TurnIdentity {
            msg_id,
            thread_id,
            acp_session_id,
        } = turn;
        let TurnFinalOutcome {
            msg_status,
            sess_state,
            last_error,
            unexpected_exit,
            preserve_merge_batch_running,
        } = outcome;
        let now_ms = self.now_ms();
        self.acp_runtime
            .turns
            .remove_folded_swarm_tool_calls(msg_id);
        // Cancel and remove only pending permissions strictly bound to this turn's `msg_id`
        // so a newer turn reusing `acp_session_id` is never disturbed.
        let cancelled_responders = self
            .acp_runtime
            .sessions
            .take_permissions_for_message(msg_id);
        if !cancelled_responders.is_empty() {
            self.cancel_permission_responders(cancelled_responders);
        }
        let last_error_for_hook = last_error.clone();
        let (final_msg, orch_reconciled, orch_updated_msgs) = {
            let mut store = self.store.lock().unwrap();
            // Re-check turn ownership INSIDE `store.lock()` (strict lock order:
            // `store -> active_turns -> live_sessions`) so a superseded turn can never
            // clobber a newer turn's `AcpSessionRecord` (`Starting`) or orchestration rows.
            let superseded_now = self.is_turn_superseded(thread_id, msg_id);
            store
                .write_topic("chat", |db| {
                    if let Some(mut msg) = db.get_chat_message(msg_id)?
                        && msg.status == ChatMessageStatus::Streaming
                    {
                        if msg_status == ChatMessageStatus::Failed
                            && msg.parts.is_empty()
                            && let Some(ref err_text) = last_error
                        {
                            let trimmed = err_text.trim();
                            msg.parts.push(ChatContentPart::Text {
                                text: if trimmed.is_empty() {
                                    "Turn failed".to_owned()
                                } else {
                                    trimmed.to_owned()
                                },
                            });
                        }
                        msg.status = msg_status;
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        if !superseded_now
                            && let Some(mut sess) = db.get_acp_session(acp_session_id)?
                        {
                            sess.state = sess_state;
                            sess.last_error = last_error;
                            sess.updated_at = now_ms;
                            db.save_acp_session(&sess)?;
                        }
                        let (orch_count, orch_msgs) = if superseded_now {
                            (0, Vec::new())
                        } else if sess_state != AcpSessionState::Idle {
                            let reason = match sess_state {
                                AcpSessionState::Failed => "Agent turn failed",
                                _ => "Agent turn interrupted",
                            };
                            db.reconcile_orchestration_for_thread(
                                thread_id,
                                Some(acp_session_id),
                                now_ms,
                                reason,
                            )?
                        } else {
                            db.settle_completed_turn_orchestration(
                                thread_id,
                                msg_id,
                                acp_session_id,
                                now_ms,
                            )?
                        };
                        let _ = db.supersede_orphaned_permission_actions(now_ms)?;
                        let refreshed = db.get_chat_message(msg_id)?.unwrap_or(msg);
                        return Ok((Some(refreshed), orch_count, orch_msgs));
                    }
                    Ok((None, 0, Vec::new()))
                })
                .unwrap_or((None, 0, Vec::new()))
        };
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
            } else {
                self.clear_pending_channel_reply_target(&msg.id);
            }
            if msg_status == ChatMessageStatus::Completed {
                let preview = msg
                    .preview_text(160)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Bot turn completed".to_owned());
                self.dispatch_web_push(WebPushMessage {
                    title: "Bot reply".to_owned(),
                    body: preview,
                    url: crate::web_push::build_deep_link(&[("thread", thread_id)]),
                    tag: Some(format!("thread:{thread_id}")),
                });
            }
        }
        if let Some(hook) = self.acp_runtime.take_delegation_writeback(msg_id) {
            let (status, summary, error) = match msg_status {
                ChatMessageStatus::Completed => (
                    "completed",
                    final_msg.as_ref().and_then(|m| m.preview_text(400)),
                    None,
                ),
                ChatMessageStatus::Interrupted => (
                    "interrupted",
                    final_msg.as_ref().and_then(|m| m.preview_text(400)),
                    Some("Delegated turn interrupted".to_owned()),
                ),
                _ => (
                    "failed",
                    None,
                    last_error_for_hook
                        .clone()
                        .or_else(|| Some("Delegated turn failed".to_owned())),
                ),
            };
            self.apply_delegation_writeback(&hook, status, summary, error);
        }
        if let Some(wf_hook) = self.acp_runtime.take_workflow_hook(msg_id) {
            self.apply_workflow_turn_outcome(
                &wf_hook,
                msg_status,
                final_msg.as_ref().and_then(|m| m.preview_text(2000)),
                last_error_for_hook.clone(),
            );
        }
        if let Some(mb_hook) = self.acp_runtime.take_merge_batch_hook(msg_id)
            && !preserve_merge_batch_running
        {
            self.apply_merge_batch_turn_outcome(
                &mb_hook,
                msg_status,
                last_error_for_hook.clone(),
                unexpected_exit,
            );
        }
        if let Some(ap_hook) = self.acp_runtime.take_autopilot_hook(msg_id) {
            self.apply_autopilot_turn_outcome(&ap_hook, msg_status, last_error_for_hook);
        }
        self.wake_runtime();
    }

    pub(super) fn mark_acp_turn_failed(&self, msg_id: &str, acp_session_id: &str, err_text: &str) {
        let thread_id = self
            .store
            .lock()
            .unwrap()
            .db()
            .get_acp_session(acp_session_id)
            .ok()
            .flatten()
            .map(|s| s.thread_id)
            .unwrap_or_default();
        // Route through unified `finalize_acp_turn` with `unexpected_exit = true`.
        // MCP token revocation is strictly bound to `live_process_id` (via state machine or
        // `UninsertedProcTokenGuard`), NEVER revoked by cross-turn `acp_session_id`.
        self.finalize_acp_turn(
            TurnIdentity {
                msg_id,
                thread_id: &thread_id,
                acp_session_id,
            },
            TurnFinalOutcome::unexpected_failure(err_text.to_owned()),
        );
    }

    /// Advances or fails a `WorkflowRun` `Agent` step when its bound Bot ACP turn finishes.
    pub(crate) fn apply_workflow_turn_outcome(
        &self,
        hook: &WorkflowTurnHook,
        msg_status: ChatMessageStatus,
        summary: Option<String>,
        error: Option<String>,
    ) {
        let now_ms = self.now_ms();
        let config = self.config();
        let outcome = self.store.lock().unwrap().write(|db| {
            let Ok(mut run) = db.get::<WorkflowRun>(&hook.workflow_run_id) else {
                return Ok(None);
            };
            if !run.active()
                || run.state != "waiting_agent"
                || run.step.as_deref() != Some(hook.workflow_step_key.as_str())
                || hook.visit.is_some_and(|v| run.visit != v)
            {
                return Ok(None);
            }
            if let Some(card_id) = run.card_id.clone() {
                let Ok(mut card) = db.get::<Card>(&card_id) else {
                    return Ok(None);
                };
                let actor = format!("agent:{}", hook.bot_id.as_deref().unwrap_or("bot"));
                if msg_status == ChatMessageStatus::Completed {
                    let summary_text = summary
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Bot completed workflow step")
                        .to_owned();
                    let report = Report {
                        id: self.next_id(),
                        terminal_id: None,
                        workflow_run_id: Some(run.id.clone()),
                        actor: actor.clone(),
                        project_id: card.project_id.clone(),
                        card_id: card.id.clone(),
                        state: "completed".into(),
                        message: summary_text.clone(),
                        path: None,
                        request_key: format!(
                            "acp:{}:{}:{}:{}",
                            run.id, hook.workflow_step_key, run.visit, now_ms
                        ),
                        fingerprint: String::new(),
                        created_at: now_ms,
                    };
                    db.save(&report)?;
                    log(
                        db,
                        &card,
                        crate::CardEvent {
                            kind: "execution.reported",
                            actor: &actor,
                            message: &summary_text,
                            terminal_id: None,
                            data: json!({
                                "report_id": report.id,
                                "state": "completed",
                                "workflow_run_id": run.id,
                                "step": hook.workflow_step_key,
                                "bot_id": hook.bot_id,
                                "thread_id": hook.thread_id,
                            }),
                        },
                        now_ms,
                    )?;
                    crate::workflow::reported(db, &config, &mut card, None, &report, now_ms)?;
                    db.save(&card)?;
                } else {
                    let event_name = if msg_status == ChatMessageStatus::Interrupted {
                        "interrupted"
                    } else {
                        "failed"
                    };
                    let reason = error
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            if msg_status == ChatMessageStatus::Interrupted {
                                "Workflow bot turn interrupted".to_owned()
                            } else {
                                "Workflow bot turn failed".to_owned()
                            }
                        });
                    let report = Report {
                        id: self.next_id(),
                        terminal_id: None,
                        workflow_run_id: Some(run.id.clone()),
                        actor: actor.clone(),
                        project_id: card.project_id.clone(),
                        card_id: card.id.clone(),
                        state: "failed".into(),
                        message: reason.clone(),
                        path: None,
                        request_key: format!(
                            "acp:{}:{}:{}:failed:{}",
                            run.id, hook.workflow_step_key, run.visit, now_ms
                        ),
                        fingerprint: String::new(),
                        created_at: now_ms,
                    };
                    db.save(&report)?;
                    log(
                        db,
                        &card,
                        crate::CardEvent {
                            kind: "execution.reported",
                            actor: &actor,
                            message: &reason,
                            terminal_id: None,
                            data: json!({
                                "report_id": report.id,
                                "state": "failed",
                                "workflow_run_id": run.id,
                                "step": hook.workflow_step_key,
                                "bot_id": hook.bot_id,
                                "thread_id": hook.thread_id,
                            }),
                        },
                        now_ms,
                    )?;
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("bot_dispatch");
                    }
                    run.state = "failed".into();
                    run.error = Some(reason.clone());
                    run.history.push(json!({
                        "step": hook.workflow_step_key,
                        "visit": run.visit,
                        "event": event_name,
                        "error": reason,
                        "bot_id": hook.bot_id,
                        "thread_id": hook.thread_id,
                        "at": now_ms,
                    }));
                    run.updated_at = now_ms;
                    db.save(&run)?;
                    attention(db, &mut card, &reason, now_ms)?;
                    card.revision += 1;
                    db.save(&card)?;
                    crate::workflow::record_card_workflow_failed(db, &card, &run, &reason, now_ms)?;
                }
                return Ok(Some(Some(card_id)));
            }

            // Cardless WorkflowRun (`card_id: None`)
            let wf_tx = canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms);
            if msg_status == ChatMessageStatus::Completed {
                let summary_text = summary.unwrap_or_default();
                wf_tx.complete_cardless_agent(
                    &mut run,
                    json!({
                        "message": summary_text,
                        "bot_id": hook.bot_id,
                        "thread_id": hook.thread_id,
                    }),
                    "completed",
                )?;
            } else {
                let reason = error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if msg_status == ChatMessageStatus::Interrupted {
                            "Workflow bot turn interrupted".to_owned()
                        } else {
                            "Workflow bot turn failed".to_owned()
                        }
                    });
                if let Some(obj) = run.inputs.as_object_mut() {
                    obj.remove("bot_dispatch");
                }
                wf_tx.complete_cardless_agent(
                    &mut run,
                    json!({
                        "error": reason,
                        "message": reason,
                        "bot_id": hook.bot_id,
                        "thread_id": hook.thread_id,
                    }),
                    "failed",
                )?;
            }
            Ok(Some(None))
        });

        if let Ok(Some(card_id_opt)) = outcome {
            self.emit("application", card_id_opt);
            let _ = self.pump_workflow_bot_outputs();
            self.request_deliveries();
            self.request_scripts();
            self.wake_runtime();
        }
    }

    /// Updates a caller Bot message's matching `ChatContentPart::Subagent` card when a delegated
    /// target Bot turn finishes (works even if the caller message has already transitioned to
    /// `Completed`), and emits a `chat.delta` event on the caller thread.
    pub(crate) fn apply_delegation_writeback(
        &self,
        hook: &DelegationWriteback,
        status: &str,
        summary: Option<String>,
        error: Option<String>,
    ) {
        let now_ms = self.now_ms();
        let (updated, updated_run_id) = {
            let mut store = self.store.lock().unwrap();
            store
                .write_topic("chat", |db| {
                    let Some(mut msg) = db.get_chat_message(&hook.caller_message_id)? else {
                        return Ok((None, None));
                    };
                    let mut touched = false;
                    for part in &mut msg.parts {
                        if let ChatContentPart::Subagent {
                            id,
                            status: part_status,
                            summary: part_summary,
                            error: part_error,
                            started_at,
                            finished_at,
                            ..
                        } = part
                            && id == &hook.subagent_id
                        {
                            *part_status = status.to_owned();
                            if summary.is_some() {
                                *part_summary = summary.clone();
                            }
                            if error.is_some() {
                                *part_error = error.clone();
                            }
                            *finished_at = Some(started_at.map_or(now_ms, |s| now_ms.max(s)));
                            touched = true;
                            break;
                        }
                    }
                    if touched {
                        let mut run_id_opt = None;
                        if let Some(mut run) = db.get_agent_run_by_message_key(
                            &hook.caller_message_id,
                            &hook.subagent_id,
                        )? {
                            if !run.status.is_terminal() {
                                run.status = canban_bots::AgentRunStatus::from_str_lossy(status);
                            }
                            if summary.is_some() {
                                run.summary = summary.clone();
                            }
                            if error.is_some() {
                                run.error = error.clone();
                            }
                            if run.finished_at.is_none() {
                                run.finished_at = Some(now_ms.max(run.started_at));
                            }
                            run.updated_at = now_ms;
                            db.save_agent_run(&run)?;
                            run_id_opt = Some(run.id);
                        }
                        msg.updated_at = now_ms;
                        db.update_chat_message(&msg)?;
                        Ok((Some(msg), run_id_opt))
                    } else {
                        Ok((None, None))
                    }
                })
                .unwrap_or((None, None))
        };
        if let Some(msg) = updated {
            self.emit_chat_delta(&hook.caller_thread_id, &msg);
            if let Some(rid) = updated_run_id {
                self.emit_orchestration_delta(&hook.caller_thread_id, None, Some(rid), None);
            }
        }
    }
}
