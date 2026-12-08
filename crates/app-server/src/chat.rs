//! Chat thread/message RPCs (`chat.*`) and atomic CAS PendingAction RPCs (`action.*`).

use super::*;
use crate::acp_runtime::AcpTurnRequest;
use canban_bots::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, PendingActionStatus,
    SourceTrust, ThreadOwner,
};
use canban_storage::ResolvePendingActionOutcome;

impl AppServer {
    pub(super) fn chat_threads_list_rpc(&self, p: Value) -> Result<Value> {
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
        let scope_id = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let store = self.store.lock().unwrap();
        let mut threads = store.db().list_chat_thread_summaries(limit)?;
        if let Some(scope) = scope_id {
            threads.retain(|t| t.scope_id.as_deref() == Some(scope));
        }
        if let Some(bid) = bot_id {
            threads.retain(|t| t.bot_id.as_deref() == Some(bid));
        }
        Ok(json!({ "threads": threads }))
    }

    pub(super) fn chat_messages_list_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = strp(&p, "thread_id")?;
        let before_sequence = p.get("before_sequence").and_then(Value::as_u64);
        let after_sequence = p.get("after_sequence").and_then(Value::as_u64);
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
        let store = self.store.lock().unwrap();
        let db = store.db();
        let thread = db
            .get_chat_thread(thread_id)?
            .with_context(|| format!("Chat thread not found: {thread_id}"))?;
        let messages =
            db.list_chat_messages_page(&thread.id, before_sequence, after_sequence, limit)?;
        let read_cursor = db.get_chat_read(&thread.id)?;
        Ok(json!({
            "thread": thread,
            "messages": messages,
            "read_cursor": read_cursor,
        }))
    }

    /// Idempotent `chat.send` using `(thread_id, client_request_key)` partial unique index.
    ///
    /// When `created == false` (duplicate `client_request_key`), returns the existing message
    /// without starting a second ACP turn.
    pub(super) fn chat_send_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = strp(&p, "thread_id")?.to_owned();
        let client_request_key = p
            .get("client_request_key")
            .or_else(|| p.get("request_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let text = p
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let explicit_parts: Option<Vec<ChatContentPart>> = match p.get("parts") {
            Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone())?),
            _ => None,
        };
        let parts = match explicit_parts {
            Some(parts) if !parts.is_empty() => parts,
            _ => {
                ensure!(
                    !text.trim().is_empty(),
                    "Either non-empty text or parts is required"
                );
                vec![ChatContentPart::Text { text: text.clone() }]
            }
        };
        let sender_kind = p
            .get("sender_kind")
            .and_then(Value::as_str)
            .map(ChatSenderKind::from_str_lossy)
            .unwrap_or(ChatSenderKind::User);
        let sender_id = p
            .get("sender_id")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_owned();
        let profile_override = p
            .get("profile_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_trust = p
            .get("source_trust")
            .and_then(Value::as_str)
            .map(SourceTrust::from_str_lossy)
            .unwrap_or(SourceTrust::TrustedOwner);
        let trigger_turn = p
            .get("trigger_turn")
            .and_then(Value::as_bool)
            .unwrap_or(sender_kind == ChatSenderKind::User);
        let cwd_override = p
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let now_ms = self.now_ms();
        let (saved_msg, created, thread_bot_id, thread_scope_id, thread_owner) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                let thread = match db.get_chat_thread(&thread_id)? {
                    Some(th) => th,
                    None => {
                        if let Some(card_id) = thread_id.strip_prefix("thread:card:")
                            && let Ok(card) = db.get::<Card>(card_id)
                        {
                            let created = canban_bots::ChatThread {
                                id: thread_id.clone(),
                                owner: ThreadOwner::Resource(canban_bots::ResourceRef::new(
                                    "card",
                                    card.id.clone(),
                                    Some(card.project_id.clone()),
                                )),
                                scope_id: Some(card.project_id.clone()),
                                bot_id: None,
                                title: card.title.clone(),
                                pinned: false,
                                last_message_at: now_ms,
                                last_sequence: 0,
                                archived: false,
                                created_at: now_ms,
                            };
                            db.save_chat_thread(&created)?;
                            created
                        } else {
                            anyhow::bail!("Chat thread not found: {thread_id}");
                        }
                    }
                };
                let msg = ChatMessage {
                    id: format!("msg-{}", self.next_id()),
                    thread_id: thread.id.clone(),
                    sequence: 0,
                    client_request_key: client_request_key.clone(),
                    sender_kind,
                    sender_id: sender_id.clone(),
                    profile_id: profile_override.clone(),
                    parts,
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                let (inserted, created) = db.append_chat_message(&msg)?;
                if created && sender_kind == ChatSenderKind::User {
                    let _ = db.mark_chat_read(&thread.id, inserted.sequence, now_ms);
                }
                Ok((
                    inserted,
                    created,
                    thread.bot_id,
                    thread.scope_id,
                    thread.owner,
                ))
            })?;

        let mut assistant_message_id: Option<String> = None;
        if created {
            self.emit_chat_delta(&thread_id, &saved_msg);
            self.emit("chat", None);

            // Trigger an ACP turn when the server has an active Tokio runtime and caller requested it.
            if trigger_turn
                && let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade)
            {
                let prompt_text = if !text.trim().is_empty() {
                    text
                } else {
                    saved_msg.preview_text(4000).unwrap_or_default()
                };
                let bot_id_for_turn = thread_bot_id.or(match thread_owner {
                    ThreadOwner::Bot { bot_id } => Some(bot_id),
                    ThreadOwner::Resource(_) => None,
                });
                let _ = thread_scope_id;
                if let Ok(Some(aid)) = server_arc.spawn_acp_turn(AcpTurnRequest {
                    thread_id: thread_id.clone(),
                    prompt_text,
                    bot_id: bot_id_for_turn,
                    profile_id: profile_override,
                    cwd: cwd_override,
                    source_trust,
                    force_new_context: false,
                    extra_system_prompt: None,
                }) {
                    assistant_message_id = Some(aid);
                }
            }
        }

        Ok(json!({
            "message": saved_msg,
            "created": created,
            "idempotent": !created,
            "assistant_message_id": assistant_message_id,
        }))
    }

    pub(super) fn chat_cancel_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = strp(&p, "thread_id")?;
        let cancelled = self.cancel_acp_turn(thread_id)?;
        Ok(json!({
            "thread_id": thread_id,
            "cancelled": cancelled,
        }))
    }

    pub(super) fn chat_new_context_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = strp(&p, "thread_id")?;
        let generation = self.reset_thread_context(thread_id)?;
        Ok(json!({
            "thread_id": thread_id,
            "generation": generation,
        }))
    }

    pub(super) fn chat_mark_read_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = strp(&p, "thread_id")?;
        let now_ms = self.now_ms();
        let cursor = self.store.lock().unwrap().write_topic("chat", |db| {
            let thread = db
                .get_chat_thread(thread_id)?
                .with_context(|| format!("Chat thread not found: {thread_id}"))?;
            let seq = p
                .get("sequence")
                .and_then(Value::as_u64)
                .unwrap_or(thread.last_sequence);
            db.mark_chat_read(&thread.id, seq, now_ms)
        })?;
        self.emit("chat", None);
        Ok(json!({ "read_cursor": cursor }))
    }

    pub(super) fn action_list_rpc(&self, p: Value) -> Result<Value> {
        let status = p
            .get("status")
            .and_then(Value::as_str)
            .map(PendingActionStatus::from_str_lossy);
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
        let thread_id = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let scope_id = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let store = self.store.lock().unwrap();
        let mut actions = store.db().list_pending_actions(status, limit)?;
        if let Some(tid) = thread_id {
            actions.retain(|a| a.thread_id == tid);
        }
        if let Some(bid) = bot_id {
            actions.retain(|a| a.bot_id.as_deref() == Some(bid));
        }
        if let Some(sid) = scope_id {
            actions.retain(|a| a.scope_id.as_deref() == Some(sid));
        }
        Ok(json!({ "actions": actions }))
    }

    /// Atomic CAS `action.resolve` handler.
    ///
    /// Executes side effects (ACP permission response, approved MCP tool execution,
    /// approved bot routing, card proposal dispatch) strictly once when CAS transitions
    /// `open -> resolved`. Returns idempotent OK when replayed with the same
    /// `resolution_request_key` and `409 Conflict` on mismatch.
    pub(crate) fn resolve_action_rpc(&self, p: Value) -> Result<Value> {
        let action_id = p
            .get("action_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("action_id is required")?
            .to_owned();
        let request_key = p
            .get("resolution_request_key")
            .or_else(|| p.get("request_key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let resolved_by = p
            .get("resolved_by")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_owned();
        let resolution = p.get("resolution").cloned().unwrap_or_else(|| {
            let mut obj = serde_json::Map::new();
            for key in ["decision", "option_id", "approved", "choice", "feedback"] {
                if let Some(v) = p.get(key) {
                    obj.insert(key.to_owned(), v.clone());
                }
            }
            Value::Object(obj)
        });
        let now_ms = self.now_ms();

        let outcome = self.store.lock().unwrap().write_topic("chat", |db| {
            let outcome = db.resolve_pending_action(
                &action_id,
                now_ms,
                &resolved_by,
                &request_key,
                &resolution,
            )?;
            if let ResolvePendingActionOutcome::Resolved(ref act) = outcome {
                // Append a durable `bot.action_resolved` event for workflow/event subscribers.
                let mut ev = canban_timeline::event_at(
                    act.scope_id.as_deref().unwrap_or(GLOBAL_PROJECT_ID),
                    act.resource_ref
                        .as_ref()
                        .filter(|r| r.kind == "card")
                        .map(|r| r.id.as_str())
                        .unwrap_or(""),
                    "bot.action_resolved",
                    &resolved_by,
                    &act.title,
                    json!({
                        "action_id": act.id,
                        "kind": act.kind,
                        "thread_id": act.thread_id,
                        "bot_id": act.bot_id,
                        "source_trust": act.source_trust.as_str(),
                        "resolution": resolution,
                    }),
                    now_ms,
                );
                ev.id = self.next_id();
                let _ = db.append(ev);
            }
            Ok(outcome)
        })?;

        match outcome {
            ResolvePendingActionOutcome::NotFound => {
                bail!("Pending action not found: {action_id}")
            }
            ResolvePendingActionOutcome::Conflict(existing) => {
                bail!(
                    "409 Conflict: pending action '{}' is already {} (key={:?})",
                    existing.id,
                    existing.status.as_str(),
                    existing.resolution_request_key
                )
            }
            ResolvePendingActionOutcome::IdempotentDuplicate(existing) => Ok(json!({
                "resolved": true,
                "idempotent": true,
                "action": existing,
            })),
            ResolvePendingActionOutcome::Resolved(action) => {
                let side_effect =
                    self.execute_action_resolution_side_effect(&action, &resolution)?;
                self.emit("chat", None);
                Ok(json!({
                    "resolved": true,
                    "idempotent": false,
                    "action": action,
                    "side_effect": side_effect,
                }))
            }
        }
    }

    fn execute_action_resolution_side_effect(
        &self,
        action: &canban_bots::PendingAction,
        resolution: &Value,
    ) -> Result<Value> {
        let is_approved = resolution.get("approved").and_then(Value::as_bool) == Some(true)
            || matches!(
                resolution
                    .get("decision")
                    .or_else(|| resolution.get("choice"))
                    .or_else(|| resolution.get("option_id"))
                    .and_then(Value::as_str),
                Some("approve" | "approved" | "dispatch" | "allow" | "allow_once" | "allow_always")
            );

        match action.kind.as_str() {
            "permission" => {
                let delivered = self.resolve_acp_permission(action, resolution)?;
                Ok(json!({ "permission_responded": delivered }))
            }
            "mcp_approval" => {
                if is_approved {
                    let result = self.execute_approved_mcp_action(action)?;
                    Ok(json!({ "executed": true, "result": result }))
                } else {
                    Ok(json!({ "executed": false, "denied": true }))
                }
            }
            "bot_route" => {
                if is_approved {
                    let target_bot_id = action
                        .payload
                        .get("target_bot_id")
                        .and_then(Value::as_str)
                        .context("bot_route action missing target_bot_id")?;
                    let message = action
                        .payload
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let delivered = self.deliver_routed_bot_message(
                        target_bot_id,
                        action.bot_id.as_deref().unwrap_or("system"),
                        message,
                        action.source_trust,
                    )?;
                    Ok(json!({ "routed": true, "delivery": delivered }))
                } else {
                    Ok(json!({ "routed": false, "denied": true }))
                }
            }
            "bot_ask" => {
                let choice = resolution
                    .get("choice")
                    .or_else(|| resolution.get("option_id"))
                    .or_else(|| resolution.get("decision"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context(
                        "bot_ask resolution requires a non-empty choice, option_id, or decision",
                    )?;
                let now_ms = self.now_ms();
                let config = self.config();
                let (resumed_workflow, affected_card, resumed_schedule) =
                    self.store.lock().unwrap().write(|db| {
                        if let Some(msg_id) = action.message_id.as_deref() {
                            super::workflow::mark_action_card_status(
                                db, msg_id, &action.id, "resolved", now_ms,
                            )?;
                        }
                        let mut resumed_workflow: Option<String> = None;
                        let mut affected_card: Option<String> = None;
                        let mut resumed_schedule: Option<String> = None;

                        let wf_run_id = action
                            .resource_ref
                            .as_ref()
                            .filter(|r| r.kind == "workflow_run")
                            .map(|r| r.id.as_str())
                            .or_else(|| action.payload["workflow_run_id"].as_str());
                        if let Some(run_id) = wf_run_id {
                            if let Ok(mut run) = db.get::<canban_types::WorkflowRun>(run_id)
                                && run.state == "waiting_bot_ask"
                            {
                                if let Some(card_id) = run.card_id.clone() {
                                    if let Ok(mut card) = db.get::<canban_types::Card>(&card_id) {
                                        let mut q = super::enqueue;
                                        canban_workflow_engine::runtime::resolve_bot_ask_card_at(
                                            db, &config, &mut card, &mut run, choice, &mut q,
                                            now_ms,
                                        )?;
                                        affected_card = Some(card_id);
                                    }
                                } else {
                                    canban_workflow_engine::runtime::resolve_bot_ask_at(
                                        db, &mut run, choice, now_ms,
                                    )?;
                                }
                                super::workflow::materialize_workflow_run_bot_outputs(
                                    db,
                                    self.id_gen.as_ref(),
                                    &mut run,
                                    now_ms,
                                )?;
                                resumed_workflow = Some(run_id.to_owned());
                            }
                        } else {
                            let sched_run_id = action
                                .resource_ref
                                .as_ref()
                                .filter(|r| r.kind == "scheduled_run")
                                .map(|r| r.id.as_str())
                                .or_else(|| action.payload["scheduled_run_id"].as_str());
                            if let Some(run_id) = sched_run_id
                                && super::schedules::resolve_scheduled_bot_ask_db(
                                    db, run_id, choice, now_ms,
                                )?
                            {
                                resumed_schedule = Some(run_id.to_owned());
                            }
                        }
                        Ok((resumed_workflow, affected_card, resumed_schedule))
                    })?;
                let _ = self.pump_workflow_bot_outputs();
                self.emit("actions", None);
                if resumed_schedule.is_some() {
                    self.emit("schedules", None);
                }
                if let Some(card_id) = affected_card {
                    self.emit("application", Some(card_id));
                }
                Ok(json!({
                    "resolved": true,
                    "choice": choice,
                    "workflow_run_id": resumed_workflow,
                    "scheduled_run_id": resumed_schedule,
                }))
            }
            "card_proposal" => {
                if is_approved {
                    let mut create_params = action.payload.clone();
                    if let Some(obj) = create_params.as_object_mut()
                        && obj.get("project_id").is_none_or(Value::is_null)
                        && let Some(scope) = action.scope_id.as_deref()
                    {
                        obj.insert("project_id".to_owned(), json!(scope));
                    }
                    let created = self.call("card.create", create_params)?;
                    Ok(json!({ "dispatched": true, "card": created }))
                } else {
                    Ok(json!({ "dispatched": false }))
                }
            }
            _ => Ok(json!({ "acknowledged": true })),
        }
    }
}
