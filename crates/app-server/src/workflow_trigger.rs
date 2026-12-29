//! Queueable manual workflow trigger (`workflow.trigger`, `workflow.queue.cancel`)
//! and atomic Conversation -> Card promotion + post-turn kernel drain.
//!
//! 100% delegates workflow execution to `canban_workflow_engine::WorkflowTx::start` on
//! enabled `event == "manual"` rules. Serializes busy-vs-idle checks and post-disarm
//! drain under `acp_runtime.thread_lock(thread_id)` following the lock order:
//! `thread_lock -> store -> active_turns -> live_sessions`.

use crate::AppServer;
use anyhow::{Context, Result, bail, ensure};
use canban_storage::Db;
use canban_types::{
    AcpSessionState, Card, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
    ChatThread, EmbedField, GLOBAL_PROJECT_ID, Project, QueuedWorkflowTrigger, ResourceRef,
    RichEmbed, ThreadOwner, WorkflowRevision, WorkflowRun, WorkflowSource,
};
use canban_workflow_engine::runtime as engine;
use serde_json::{Value, json};

enum TriggerTarget {
    Card {
        card: Box<Card>,
    },
    Conversation {
        thread: Box<ChatThread>,
        project_id: String,
    },
}

fn resolve_trigger_target(db: Db<'_>, thread_id: &str) -> Result<TriggerTarget> {
    if let Some(card_id) = thread_id.strip_prefix("thread:card:") {
        let card: Card = db
            .get(card_id)
            .with_context(|| format!("card '{card_id}' not found"))?;
        validate_card_workflow_eligibility(db, &card)?;
        return Ok(TriggerTarget::Card {
            card: Box::new(card),
        });
    }
    let thread = db
        .get_chat_thread(thread_id)?
        .ok_or_else(|| anyhow::anyhow!("thread '{thread_id}' not found"))?;
    let is_conversation = matches!(
        &thread.owner,
        ThreadOwner::Resource(r) if r.kind == "conversation"
    );
    ensure!(
        is_conversation,
        "workflow.trigger is only supported on Card threads and Project-bound Conversations"
    );
    let project_id = thread
        .scope_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != GLOBAL_PROJECT_ID)
        .ok_or_else(|| anyhow::anyhow!("workflow.trigger requires a Project-bound Conversation"))?
        .to_owned();
    let _project: Project = db
        .get(&project_id)
        .with_context(|| format!("project '{project_id}' not found"))?;
    Ok(TriggerTarget::Conversation {
        thread: Box::new(thread),
        project_id,
    })
}

fn validate_card_workflow_eligibility(db: Db<'_>, card: &Card) -> Result<()> {
    ensure!(
        card.removed_at.is_none() && card.active(),
        "Cannot run workflow on an archived or removed Card"
    );
    ensure!(!card.resolved(), "Cannot run workflow on a resolved Card");
    ensure!(
        card.human_gate.is_none(),
        "Cannot run workflow while Card is waiting on a Human Gate"
    );
    let has_active_run = db
        .list::<WorkflowRun>()?
        .into_iter()
        .any(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active());
    ensure!(!has_active_run, "Card already has an active workflow");
    Ok(())
}

pub(crate) fn select_scoped_workflow_source(
    db: Db<'_>,
    project_id: &str,
    workflow_id: &str,
) -> Result<Option<WorkflowSource>> {
    let sources = db.list::<WorkflowSource>()?;
    if let Some(proj_src) = sources
        .iter()
        .find(|s| s.workflow_id == workflow_id && s.project_id == project_id)
    {
        return Ok(Some(proj_src.clone()));
    }
    Ok(sources
        .into_iter()
        .find(|s| s.workflow_id == workflow_id && s.project_id == GLOBAL_PROJECT_ID))
}

pub(crate) fn resolve_thread_project_id(db: Db<'_>, thread_id: &str) -> Result<Option<String>> {
    if let Some(card_id) = thread_id.strip_prefix("thread:card:") {
        return Ok(db.get::<Card>(card_id).ok().map(|c| c.project_id));
    }
    Ok(db
        .get_chat_thread(thread_id)?
        .and_then(|t| t.scope_id)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s != GLOBAL_PROJECT_ID))
}

fn resolve_manual_workflow(
    db: Db<'_>,
    project_id: &str,
    workflow_id: &str,
    entry: &str,
) -> Result<(WorkflowRevision, String)> {
    let all_revisions: Vec<WorkflowRevision> = db
        .list::<WorkflowRevision>()?
        .into_iter()
        .filter(|r| r.workflow_id == workflow_id)
        .collect();
    if all_revisions.is_empty() {
        bail!("workflow '{workflow_id}' not found");
    }
    let w = all_revisions
        .iter()
        .filter(|r| r.project_id == project_id)
        .max_by_key(|r| r.revision)
        .or_else(|| {
            all_revisions
                .iter()
                .filter(|r| r.project_id == GLOBAL_PROJECT_ID)
                .max_by_key(|r| r.revision)
        })
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Workflow belongs to a different Project"))?;
    let source = db
        .list::<WorkflowSource>()?
        .into_iter()
        .find(|s| s.workflow_id == w.workflow_id && s.project_id == w.project_id)
        .ok_or_else(|| anyhow::anyhow!("Workflow source '{workflow_id}' not found"))?;
    ensure!(
        source.enabled
            && source
                .rules
                .get(entry)
                .is_some_and(|r| r.enabled && r.event == "manual" && !r.cardless),
        "This Workflow entry is disabled or is not a manual trigger"
    );
    let workflow_name = if w.definition.name.trim().is_empty() {
        w.workflow_id.clone()
    } else {
        w.definition.name.clone()
    };
    Ok((w, workflow_name))
}

fn derive_conversation_card_fields(db: Db<'_>, thread: &ChatThread) -> Result<(String, String)> {
    let recent = db.list_recent_chat_messages(&thread.id, 12)?;
    let mut lines = Vec::new();
    let mut first_user_text: Option<String> = None;
    for msg in &recent {
        if msg.sender_kind == ChatSenderKind::System {
            continue;
        }
        let Some(txt) = msg.preview_text(600) else {
            continue;
        };
        let trimmed = txt.trim();
        if trimmed.is_empty() {
            continue;
        }
        if msg.sender_kind == ChatSenderKind::User && first_user_text.is_none() {
            first_user_text = Some(trimmed.to_owned());
        }
        let role = match msg.sender_kind {
            ChatSenderKind::User | ChatSenderKind::External => "User",
            ChatSenderKind::Bot | ChatSenderKind::Agent => "Assistant",
            ChatSenderKind::System => "System",
        };
        lines.push(format!("**{role}**: {trimmed}"));
    }
    let raw_title = if !thread.title.trim().is_empty()
        && thread.title.trim() != "New Conversation"
        && thread.title.trim() != "Conversation"
    {
        thread.title.trim().to_owned()
    } else if let Some(u) = first_user_text {
        u.lines().next().unwrap_or(&u).trim().to_owned()
    } else {
        "Promoted Conversation".to_owned()
    };
    let title: String = raw_title.chars().take(120).collect();
    let body = if lines.is_empty() {
        title.clone()
    } else {
        lines.join("\n\n")
    };
    Ok((title, body))
}

fn promote_conversation_in_tx(
    server: &AppServer,
    db: Db<'_>,
    thread: &ChatThread,
    project_id: &str,
    now_ms: u64,
) -> Result<(Card, ChatMessage)> {
    let project = crate::load_card_project(db, &server.home, project_id)?;
    let (title, body) = derive_conversation_card_fields(db, thread)?;
    let card_id = server.next_id();
    let mut card = canban_kanban::create_with_id_at(
        db,
        &project,
        &title,
        &body,
        "user",
        Some(card_id.as_str()),
        now_ms,
    )?;
    card.created_by = server
        .active_github_login()
        .unwrap_or_else(|| "Local".into());
    db.save(&card)?;

    let embed = RichEmbed {
        kind: "card".to_owned(),
        title: card.title.clone(),
        subtitle: Some(format!("#{} · {}", card.number, card.stage)),
        status: Some(card.stage.clone()),
        resource_ref: Some(ResourceRef::new(
            "card",
            card.id.clone(),
            Some(card.project_id.clone()),
        )),
        fields: vec![
            EmbedField {
                label: "Card".to_owned(),
                value: format!("#{}", card.number),
            },
            EmbedField {
                label: "Stage".to_owned(),
                value: card.stage.clone(),
            },
        ],
        payload: json!({
            "card_id": card.id,
            "card_number": card.number,
            "project_id": card.project_id,
            "stage": card.stage,
            "source_thread_id": thread.id,
        }),
    };
    let embed_msg = ChatMessage {
        id: format!("msg-{}", server.next_id()),
        thread_id: thread.id.clone(),
        sequence: 0,
        client_request_key: None,
        sender_kind: ChatSenderKind::System,
        sender_id: "system".to_owned(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::RichEmbed(embed)],
        status: ChatMessageStatus::Completed,
        created_at: now_ms,
        updated_at: now_ms,
    };
    let (inserted, _) = db.append_chat_message(&embed_msg)?;
    Ok((card, inserted))
}

fn is_thread_busy(server: &AppServer, db: Db<'_>, thread_id: &str) -> Result<bool> {
    if server.acp_runtime.has_active_turn(thread_id) {
        return Ok(true);
    }
    if let Some(sess) = db.latest_acp_session_for_thread(thread_id)?
        && matches!(
            sess.state,
            AcpSessionState::Starting
                | AcpSessionState::Running
                | AcpSessionState::WaitingPermission
        )
    {
        return Ok(true);
    }
    Ok(false)
}

fn latest_streaming_message_id(db: Db<'_>, thread_id: &str) -> Result<Option<String>> {
    let recent = db.list_recent_chat_messages(thread_id, 6)?;
    Ok(recent
        .into_iter()
        .rev()
        .find(|m| m.status == ChatMessageStatus::Streaming)
        .map(|m| m.id))
}

impl AppServer {
    pub(crate) fn workflow_trigger_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = p["thread_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("thread_id is required"))?
            .to_owned();
        let workflow_id = p["workflow_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("workflow_id is required"))?
            .to_owned();
        let entry = p["entry"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("entry is required"))?
            .to_owned();
        let request_key = p["request_key"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("wft-{}", self.next_id()));

        let mut promoted_embed: Option<(String, ChatMessage)> = None;
        let mut started_now = false;

        let res = {
            let tlock = self.acp_runtime.thread_lock(&thread_id);
            let _guard = tlock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ms = self.now_ms();
            self.mutate("workflow.trigger", &p, |db| {
                let target = resolve_trigger_target(db, &thread_id)?;
                let (project_id, card_id_opt) = match &target {
                    TriggerTarget::Card { card } => {
                        (card.project_id.clone(), Some(card.id.clone()))
                    }
                    TriggerTarget::Conversation { project_id, .. } => (project_id.clone(), None),
                };
                let (w, workflow_name) =
                    resolve_manual_workflow(db, &project_id, &workflow_id, &entry)?;

                if is_thread_busy(self, db, &thread_id)? {
                    let after_message_id = latest_streaming_message_id(db, &thread_id)?;
                    let queued = QueuedWorkflowTrigger {
                        thread_id: thread_id.clone(),
                        project_id,
                        card_id: card_id_opt,
                        workflow_id: workflow_id.clone(),
                        workflow_name,
                        entry: entry.clone(),
                        request_key: request_key.clone(),
                        after_message_id,
                        created_at: now_ms,
                    };
                    db.upsert_queued_workflow(&queued)?;
                    return Ok(json!({
                        "status": "queued",
                        "queued": queued,
                    }));
                }

                let _ = db.delete_queued_workflow(&thread_id);
                match target {
                    TriggerTarget::Card { mut card } => {
                        let run = engine::WorkflowTx::at(db, now_ms).start(
                            &mut card,
                            engine::StartWorkflowSpec::new(w.definition, w.revision, &entry),
                        )?;
                        started_now = true;
                        Ok(json!({
                            "status": "started",
                            "promoted": false,
                            "card": card,
                            "card_id": card.id,
                            "card_thread_id": format!("thread:card:{}", card.id),
                            "run": run,
                        }))
                    }
                    TriggerTarget::Conversation { thread, project_id } => {
                        let (mut card, embed_msg) =
                            promote_conversation_in_tx(self, db, &thread, &project_id, now_ms)?;
                        let run = engine::WorkflowTx::at(db, now_ms).start(
                            &mut card,
                            engine::StartWorkflowSpec::new(w.definition, w.revision, &entry),
                        )?;
                        started_now = true;
                        promoted_embed = Some((thread.id.clone(), embed_msg));
                        Ok(json!({
                            "status": "started",
                            "promoted": true,
                            "card": card,
                            "card_id": card.id,
                            "card_thread_id": format!("thread:card:{}", card.id),
                            "run": run,
                        }))
                    }
                }
            })?
        };

        if let Some((tid, msg)) = promoted_embed {
            self.emit_chat_delta(&tid, &msg);
        }
        if started_now {
            let _ = self.pump_workflow_bot_outputs();
        }
        Ok(res)
    }

    pub(crate) fn workflow_queue_cancel_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = p["thread_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("thread_id is required"))?
            .to_owned();
        let tlock = self.acp_runtime.thread_lock(&thread_id);
        let _guard = tlock.lock().unwrap_or_else(|e| e.into_inner());
        self.mutate("workflow.queue.cancel", &p, |db| {
            let cancelled = db.delete_queued_workflow(&thread_id)?;
            Ok(json!({
                "thread_id": thread_id,
                "cancelled": cancelled,
            }))
        })
    }

    /// Post-turn kernel drain called strictly AFTER `ActiveTurnGuard::disarm()` so
    /// `active_turns` is already released and `pump_workflow_bot_outputs()` can immediately
    /// dispatch the first workflow Agent step without being skipped or deadlocking.
    pub(crate) fn drain_queued_workflow_after_turn(&self, thread_id: &str, completed_msg_id: &str) {
        if self.stopped() {
            return;
        }
        let mut promoted_embed: Option<(String, ChatMessage)> = None;
        let mut error_notice: Option<(String, ChatMessage)> = None;
        let mut started_now = false;
        let mut started_card_id: Option<String> = None;
        let mut consumed = false;

        let outcome: Result<()> = {
            let tlock = self.acp_runtime.thread_lock(thread_id);
            let _guard = tlock.lock().unwrap_or_else(|e| e.into_inner());
            let now_ms = self.now_ms();
            let mut store = self.store.lock().unwrap();
            store.write_topic("application", |db| {
                // Only auto-dispatch when the finishing turn completed cleanly.
                let Some(done_msg) = db.get_chat_message(completed_msg_id)? else {
                    return Ok(());
                };
                if done_msg.status != ChatMessageStatus::Completed {
                    return Ok(());
                }
                let Some(queued) = db.get_queued_workflow(thread_id)? else {
                    return Ok(());
                };
                // If bound to a specific turn message (e.g. before a host reboot), never
                // accidentally fire on a different unrelated turn.
                if let Some(expected_msg_id) = queued.after_message_id.as_deref()
                    && expected_msg_id != completed_msg_id
                {
                    return Ok(());
                }
                // Consume atomically in the same transaction as execution.
                let _ = db.delete_queued_workflow(thread_id)?;
                consumed = true;

                let exec_res: Result<()> = (|| {
                    let target = resolve_trigger_target(db, thread_id)?;
                    let project_id = match &target {
                        TriggerTarget::Card { card } => card.project_id.clone(),
                        TriggerTarget::Conversation { project_id, .. } => project_id.clone(),
                    };
                    let (w, _) = resolve_manual_workflow(
                        db,
                        &project_id,
                        &queued.workflow_id,
                        &queued.entry,
                    )?;
                    match target {
                        TriggerTarget::Card { mut card } => {
                            let _ = engine::WorkflowTx::at(db, now_ms).start(
                                &mut card,
                                engine::StartWorkflowSpec::new(
                                    w.definition,
                                    w.revision,
                                    &queued.entry,
                                ),
                            )?;
                            started_now = true;
                            started_card_id = Some(card.id.clone());
                        }
                        TriggerTarget::Conversation { thread, project_id } => {
                            let (mut card, embed_msg) =
                                promote_conversation_in_tx(self, db, &thread, &project_id, now_ms)?;
                            let _ = engine::WorkflowTx::at(db, now_ms).start(
                                &mut card,
                                engine::StartWorkflowSpec::new(
                                    w.definition,
                                    w.revision,
                                    &queued.entry,
                                ),
                            )?;
                            started_now = true;
                            started_card_id = Some(card.id.clone());
                            promoted_embed = Some((thread.id.clone(), embed_msg));
                        }
                    }
                    Ok(())
                })();

                if let Err(err) = exec_res {
                    // Permanent precondition failure (e.g., workflow disabled, Card archived/resolved):
                    // keep the queued row deleted and record a visible system message on the thread.
                    let notice = ChatMessage {
                        id: format!("msg-{}", self.next_id()),
                        thread_id: thread_id.to_owned(),
                        sequence: 0,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::System,
                        sender_id: "system".to_owned(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: format!(
                                "Queued workflow '{}' could not start: {}",
                                queued.workflow_name, err
                            ),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms,
                        updated_at: now_ms,
                    };
                    if let Ok((inserted, _)) = db.append_chat_message(&notice) {
                        error_notice = Some((thread_id.to_owned(), inserted));
                    }
                }
                Ok(())
            })
        };

        let _ = outcome;
        if let Some((tid, msg)) = promoted_embed {
            self.emit_chat_delta(&tid, &msg);
        }
        if let Some((tid, msg)) = error_notice {
            self.emit_chat_delta(&tid, &msg);
        }
        if started_now {
            let _ = self.pump_admissions();
            self.emit("application", started_card_id);
            self.request_deliveries();
            self.request_scripts();
            let _ = self.pump_workflow_bot_outputs();
        } else if consumed {
            self.emit("application", None);
        }
    }
}
