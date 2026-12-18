//! Optimistic snapshot projection, synthetic offline receipts, and offline resolve previews.
use crate::outbox::{Mutation, MutationKind, MutationState, Outbox};
use anyhow::{Context, Result};
use canban_types::{
    Card, CardContent, CardRead, CardResolution, ChatContentPart, ChatMessage, ChatMessageStatus,
    ChatReadCursor, ChatSenderKind, ChatThread, ChatThreadSummary, Event, GLOBAL_PROJECT_ID,
    MAIN_BOT_ID, OrchestratorConfig, Snapshot, SyncMark, ThreadOwner, agent_activity_warning,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn next_backlog_board_order(snapshot: &Snapshot, project_id: &str) -> i64 {
    snapshot
        .cards
        .iter()
        .filter(|c| {
            c.active() && !c.resolved() && c.project_id == project_id && c.stage == "backlog"
        })
        .map(Card::board_rank)
        .max()
        .map_or(0, |max| max.saturating_add(1024))
}

fn parse_offline_assignee(raw: &Value) -> Option<String> {
    raw.as_str()
        .map(str::trim)
        .map(|s| s.trim_start_matches('@'))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_offline_card(op: &Mutation, snapshot: &Snapshot) -> Result<Card> {
    let project_id = op.params["project_id"]
        .as_str()
        .context("Missing project_id in card.create")?
        .to_owned();
    let title = op.params["title"]
        .as_str()
        .context("Missing title in card.create")?
        .trim()
        .to_owned();
    let body = op.params["body"].as_str().unwrap_or("").to_owned();
    let stage = op
        .params
        .get("stage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("backlog")
        .to_owned();
    let assignee = op.params.get("assignee").and_then(parse_offline_assignee);
    let order = next_backlog_board_order(snapshot, &project_id);
    Ok(Card {
        schedule_source: None,
        source_trust: Some("local".into()),
        hold_auto_merge: false,
        github_links: Vec::new(),
        created_by: "Local".into(),
        assignee,
        content: CardContent::Local,
        removed_at: None,
        pull_request: None,
        pull_request_history: Vec::new(),
        delivery_mode: None,
        workspace: None,
        workspace_history: Vec::new(),
        id: op.card_id.clone(),
        project_id,
        number: 0,
        board_order: Some(order),
        title,
        body,
        context_notes: None,
        stage,
        revision: 0,
        attention: None,
        archived_at: None,
        archive: None,
        archive_error: None,
        worktree: None,
        branch: None,
        base_commit: None,
        human_gate: None,
        delivery: None,
        resolution: None,
        created_at: op.created_at,
    })
}

fn extract_thread_id(op: &Mutation) -> &str {
    op.params
        .get("thread_id")
        .or_else(|| op.params.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(op.card_id.as_str())
}

fn extract_client_request_key(op: &Mutation) -> &str {
    op.params
        .get("client_request_key")
        .or_else(|| op.params.get("request_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(op.id.as_str())
}

fn build_synthetic_chat_message(op: &Mutation) -> ChatMessage {
    let thread_id = extract_thread_id(op);
    let client_request_key = extract_client_request_key(op);
    let sender_kind = op
        .params
        .get("sender_kind")
        .and_then(Value::as_str)
        .map(ChatSenderKind::from_str_lossy)
        .unwrap_or(ChatSenderKind::User);
    let sender_id = op
        .params
        .get("sender_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("user")
        .to_owned();
    let profile_id = op
        .params
        .get("profile_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut parts: Vec<ChatContentPart> = op
        .params
        .get("parts")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value::<Vec<ChatContentPart>>(v.clone()).ok())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| {
            let text = op.params.get("text").and_then(Value::as_str).unwrap_or("");
            if !text.trim().is_empty() {
                vec![ChatContentPart::Text {
                    text: text.to_owned(),
                }]
            } else {
                Vec::new()
            }
        });
    if let Some(images) = op.params.get("images").and_then(Value::as_array) {
        for img in images {
            let Some(mime_type) = img.get("mime_type").and_then(Value::as_str) else {
                continue;
            };
            let Some(data_base64) = img.get("data_base64").and_then(Value::as_str) else {
                continue;
            };
            let name = img
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("image")
                .to_owned();
            parts.push(ChatContentPart::Image {
                name,
                mime_type: mime_type.to_owned(),
                data_base64: data_base64.to_owned(),
                width: img.get("width").and_then(Value::as_u64).map(|v| v as u32),
                height: img.get("height").and_then(Value::as_u64).map(|v| v as u32),
            });
        }
    }

    ChatMessage {
        id: format!("optimistic:{client_request_key}"),
        thread_id: thread_id.to_owned(),
        sequence: u64::MAX,
        client_request_key: Some(client_request_key.to_owned()),
        sender_kind,
        sender_id,
        profile_id,
        external_sender: None,
        parts,
        status: ChatMessageStatus::Completed,
        created_at: op.created_at,
        updated_at: op.created_at,
    }
}

fn build_synthetic_chat_thread(op: &Mutation) -> ChatThread {
    let raw_tid = extract_thread_id(op);
    let conv_id = raw_tid
        .strip_prefix("thread:")
        .unwrap_or(raw_tid)
        .to_owned();
    let thread_id = if raw_tid.starts_with("thread:") {
        raw_tid.to_owned()
    } else {
        format!("thread:{conv_id}")
    };
    let project_id = op
        .params
        .get("project_id")
        .or_else(|| op.params.get("scope_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(GLOBAL_PROJECT_ID)
        .to_owned();
    let title = op
        .params
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("New conversation")
        .to_owned();
    let acp_agent = op
        .params
        .get("acp_agent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let acp_model = op
        .params
        .get("acp_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let reasoning_effort = op
        .params
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let orchestrator = op
        .params
        .get("orchestrator")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value::<OrchestratorConfig>(v.clone()).ok());
    ChatThread {
        id: thread_id,
        owner: ThreadOwner::conversation(conv_id, project_id.clone()),
        scope_id: Some(project_id),
        bot_id: Some(MAIN_BOT_ID.to_owned()),
        title,
        acp_agent,
        acp_model,
        reasoning_effort,
        orchestrator,
        pinned: false,
        last_message_at: op.created_at,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        created_at: op.created_at,
    }
}

fn summary_from_thread(th: &ChatThread) -> ChatThreadSummary {
    ChatThreadSummary {
        id: th.id.clone(),
        owner: th.owner.clone(),
        scope_id: th.scope_id.clone(),
        bot_id: th.bot_id.clone(),
        title: th.title.clone(),
        acp_agent: th.acp_agent.clone(),
        acp_model: th.acp_model.clone(),
        reasoning_effort: th.reasoning_effort.clone(),
        orchestrator: th.orchestrator.clone(),
        pinned: th.pinned,
        last_message_at: th.last_message_at,
        last_sequence: th.last_sequence,
        last_read_sequence: 0,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: th.archived,
        external_channel: th.external_channel.clone(),
        created_at: th.created_at,
    }
}

fn thread_from_summary(s: &ChatThreadSummary) -> ChatThread {
    ChatThread {
        id: s.id.clone(),
        owner: s.owner.clone(),
        scope_id: s.scope_id.clone(),
        bot_id: s.bot_id.clone(),
        title: s.title.clone(),
        acp_agent: s.acp_agent.clone(),
        acp_model: s.acp_model.clone(),
        reasoning_effort: s.reasoning_effort.clone(),
        orchestrator: s.orchestrator.clone(),
        pinned: s.pinned,
        last_message_at: s.last_message_at,
        last_sequence: s.last_sequence,
        archived: s.archived,
        external_channel: s.external_channel.clone(),
        created_at: s.created_at,
    }
}

fn apply_one(snapshot: &mut Snapshot, host_id: &str, op: &Mutation) {
    match op.kind {
        MutationKind::CreateCard => {
            if !snapshot.cards.iter().any(|c| c.id == op.card_id)
                && let Ok(card) = build_offline_card(op, snapshot)
            {
                snapshot
                    .entity_hosts
                    .insert(card.id.clone(), host_id.to_owned());
                snapshot.cards.push(card);
            }
        }
        MutationKind::UpdateCard => {
            if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == op.card_id) {
                if let Some(t) = op.params.get("title").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        card.title = trimmed.to_owned();
                    }
                }
                if let Some(b) = op.params.get("body").and_then(Value::as_str) {
                    card.body = b.to_owned();
                }
                if let Some(raw) = op.params.get("assignee") {
                    card.assignee = parse_offline_assignee(raw);
                }
            }
        }
        MutationKind::MoveCard => {
            if let Some(stage) = op.params.get("stage").and_then(Value::as_str)
                && let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == op.card_id)
            {
                card.stage = stage.to_owned();
                card.attention = None;
                card.human_gate = None;
            }
        }
        MutationKind::ResolveCard => {
            if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == op.card_id) {
                let reason = op.params["message"]
                    .as_str()
                    .or_else(|| op.params["reason"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                card.resolution = Some(CardResolution {
                    resolved_at: op.created_at,
                    kind: "manual".into(),
                    reason,
                    actor: "user".into(),
                });
                card.attention = None;
                card.human_gate = None;
            }
        }
        MutationKind::ArchiveCard => {
            if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == op.card_id) {
                card.archived_at = Some(op.created_at);
                card.attention = None;
                card.human_gate = None;
            }
        }
        MutationKind::RestoreCard => {
            if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == op.card_id) {
                card.archived_at = None;
                card.removed_at = None;
                card.archive = None;
            }
        }
        MutationKind::ReopenCard => {
            if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == op.card_id) {
                card.resolution = None;
            }
        }
        MutationKind::NotificationsRead => {
            if let Some(seq) = op.params.get("sequence").and_then(Value::as_u64) {
                if let Some(existing) = snapshot
                    .card_reads
                    .iter_mut()
                    .find(|r| r.card_id == op.card_id)
                {
                    existing.sequence = existing.sequence.max(seq);
                } else if let Some(card) = snapshot.cards.iter().find(|c| c.id == op.card_id) {
                    snapshot.card_reads.push(CardRead {
                        id: card.id.clone(),
                        project_id: card.project_id.clone(),
                        card_id: card.id.clone(),
                        sequence: seq,
                    });
                }
            }
        }
        MutationKind::ChatSend | MutationKind::ChatSteer => {
            let thread_id = extract_thread_id(op);
            if let Some(thread) = snapshot.chat_threads.iter_mut().find(|t| t.id == thread_id) {
                thread.last_message_at = thread.last_message_at.max(op.created_at);
                if let Some(preview) = build_synthetic_chat_message(op).preview_text(120) {
                    thread.last_preview = Some(preview);
                }
            }
        }
        MutationKind::ChatCancel | MutationKind::ChatNewContext => {
            let thread_id = extract_thread_id(op);
            if let Some(thread) = snapshot.chat_threads.iter_mut().find(|t| t.id == thread_id)
                && thread.active_acp_state.is_some_and(|s| s.is_active())
            {
                thread.active_acp_state = None;
            }
        }
        MutationKind::ChatMarkRead => {
            let thread_id = extract_thread_id(op);
            if let Some(thread) = snapshot.chat_threads.iter_mut().find(|t| t.id == thread_id) {
                let seq = op
                    .params
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .filter(|&s| crate::is_valid_chat_sequence(s))
                    .unwrap_or(thread.last_sequence);
                thread.last_read_sequence = thread.last_read_sequence.max(seq);
                if thread.last_read_sequence >= thread.last_sequence {
                    thread.unread_count = 0;
                    thread.has_unread_error = false;
                    thread.last_error = None;
                }
            }
        }
        MutationKind::ChatThreadCreate => {
            let thread = build_synthetic_chat_thread(op);
            if !snapshot.chat_threads.iter().any(|t| t.id == thread.id) {
                snapshot
                    .entity_hosts
                    .insert(thread.id.clone(), host_id.to_owned());
                snapshot.chat_threads.push(summary_from_thread(&thread));
            }
        }
        MutationKind::ChatThreadUpdate => {
            let thread_id = extract_thread_id(op);
            if let Some(thread) = snapshot.chat_threads.iter_mut().find(|t| t.id == thread_id) {
                if let Some(title) = op.params.get("title").and_then(Value::as_str) {
                    let trimmed = title.trim();
                    if !trimmed.is_empty() {
                        thread.title = trimmed.to_owned();
                    }
                }
                if let Some(archived) = op.params.get("archived").and_then(Value::as_bool) {
                    thread.archived = archived;
                }
                if let Some(agent_val) = op.params.get("acp_agent") {
                    if agent_val.is_null() {
                        thread.acp_agent = None;
                    } else if let Some(s) = agent_val.as_str() {
                        let trimmed = s.trim();
                        thread.acp_agent = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                    }
                }
                if let Some(model_val) = op.params.get("acp_model") {
                    if model_val.is_null() {
                        thread.acp_model = None;
                    } else if let Some(s) = model_val.as_str() {
                        let trimmed = s.trim();
                        thread.acp_model = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                    }
                }
                if let Some(effort_val) = op.params.get("reasoning_effort") {
                    if effort_val.is_null() {
                        thread.reasoning_effort = None;
                    } else if let Some(s) = effort_val.as_str() {
                        let trimmed = s.trim();
                        thread.reasoning_effort = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                    }
                }
                if let Some(orch_val) = op.params.get("orchestrator") {
                    if orch_val.is_null() {
                        thread.orchestrator = None;
                    } else if let Ok(cfg) =
                        serde_json::from_value::<OrchestratorConfig>(orch_val.clone())
                    {
                        thread.orchestrator = cfg.into_non_empty();
                    }
                }
            }
        }
        MutationKind::ChatThreadDelete => {
            let thread_id = extract_thread_id(op);
            snapshot.chat_threads.retain(|t| t.id != thread_id);
        }
        MutationKind::ActionResolve => {
            if matches!(op.state, MutationState::Queued | MutationState::InFlight) {
                let action_id = op
                    .params
                    .get("action_id")
                    .or_else(|| op.params.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(op.card_id.as_str());
                let req_key = op
                    .params
                    .get("resolution_request_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(op.id.as_str());
                if let Some(pa) = snapshot
                    .pending_actions
                    .iter_mut()
                    .find(|pa| pa.id == action_id && pa.status.is_open())
                {
                    pa.status = canban_types::PendingActionStatus::Resolved;
                    pa.resolved_at = Some(op.created_at);
                    pa.resolution_request_key = Some(req_key.to_owned());
                }
            }
        }
        MutationKind::AddComment | MutationKind::SyncGlobalEnv => {}
    }
}

/// Compute per-card sync markers from an ordered slice of pending mutations.
pub fn compute_pending_sync(ops: &[Mutation]) -> BTreeMap<String, SyncMark> {
    let mut marks = BTreeMap::new();
    for op in ops {
        if matches!(
            op.kind,
            MutationKind::SyncGlobalEnv
                | MutationKind::NotificationsRead
                | MutationKind::ChatSend
                | MutationKind::ChatSteer
                | MutationKind::ChatCancel
                | MutationKind::ChatNewContext
                | MutationKind::ChatMarkRead
                | MutationKind::ChatThreadCreate
                | MutationKind::ChatThreadUpdate
                | MutationKind::ChatThreadDelete
                | MutationKind::ActionResolve
        ) || op.card_id.is_empty()
        {
            continue;
        }
        let next = match op.state {
            MutationState::Failed { .. } => SyncMark::Failed,
            MutationState::Conflict { .. } => SyncMark::Conflict,
            MutationState::Queued | MutationState::InFlight => SyncMark::Pending,
        };
        marks
            .entry(op.card_id.clone())
            .and_modify(|cur| {
                // Failed > Conflict > Pending
                let rank = |m: SyncMark| match m {
                    SyncMark::Pending => 1,
                    SyncMark::Conflict => 2,
                    SyncMark::Failed => 3,
                };
                if rank(next) > rank(*cur) {
                    *cur = next;
                }
            })
            .or_insert(next);
    }
    marks
}

/// Apply all queued mutations onto a clone/working `Snapshot` and populate `pending_sync`.
pub fn apply(snapshot: &mut Snapshot, host_id: &str, ops: &[Mutation]) {
    for op in ops {
        apply_one(snapshot, host_id, op);
    }
    for (card_id, mark) in compute_pending_sync(ops) {
        snapshot.pending_sync.insert(card_id, mark);
    }
}

/// Build the synthetic RPC receipt returned to callers when `op` is queued offline.
pub fn synthetic_receipt(
    op: &Mutation,
    base_snapshot: &Snapshot,
    all_ops: &[Mutation],
    host_id: &str,
) -> Result<Value> {
    let mut snap = base_snapshot.clone();
    apply(&mut snap, host_id, all_ops);
    if !all_ops.iter().any(|m| m.id == op.id) {
        apply_one(&mut snap, host_id, op);
    }
    let card_opt = snap.cards.iter().find(|c| c.id == op.card_id);
    if matches!(op.kind, MutationKind::ChatSend | MutationKind::ChatSteer) {
        let msg = build_synthetic_chat_message(op);
        let client_request_key = extract_client_request_key(op);
        let mut receipt = json!({
            "thread_id": msg.thread_id,
            "client_request_key": client_request_key,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "message": msg,
            "created": true,
            "idempotent": false,
            "assistant_message_id": Value::Null,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        });
        if op.kind == MutationKind::ChatSteer
            && let Some(obj) = receipt.as_object_mut()
        {
            obj.insert("steered".into(), json!(true));
            obj.insert("cancelled_previous".into(), json!(false));
        }
        return Ok(receipt);
    }
    if op.kind == MutationKind::ChatCancel {
        let thread_id = extract_thread_id(op);
        return Ok(json!({
            "thread_id": thread_id,
            "cancelled": true,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::ChatNewContext {
        let thread_id = extract_thread_id(op);
        return Ok(json!({
            "thread_id": thread_id,
            "generation": 0,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::NotificationsRead {
        let project_id = card_opt
            .map(|c| c.project_id.clone())
            .or_else(|| {
                snap.card_reads
                    .iter()
                    .find(|r| r.card_id == op.card_id)
                    .map(|r| r.project_id.clone())
            })
            .unwrap_or_default();
        let seq = op
            .params
            .get("sequence")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return Ok(json!({
            "id": op.card_id,
            "project_id": project_id,
            "card_id": op.card_id,
            "sequence": seq,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::ChatMarkRead {
        let thread_id = extract_thread_id(op);
        let seq = op
            .params
            .get("sequence")
            .and_then(Value::as_u64)
            .filter(|&s| crate::is_valid_chat_sequence(s))
            .or_else(|| {
                snap.chat_threads
                    .iter()
                    .find(|t| t.id == thread_id)
                    .map(|t| t.last_sequence)
            })
            .unwrap_or(0);
        let cursor = ChatReadCursor {
            thread_id: thread_id.to_owned(),
            last_read_sequence: seq,
            updated_at: op.created_at,
        };
        return Ok(json!({
            "thread_id": thread_id,
            "read_cursor": cursor,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::ChatThreadCreate {
        let thread = build_synthetic_chat_thread(op);
        return Ok(json!({
            "thread": thread,
            "thread_id": thread.id,
            "created": true,
            "idempotent": false,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::ChatThreadUpdate {
        let thread_id = extract_thread_id(op);
        let thread = snap
            .chat_threads
            .iter()
            .find(|t| t.id == thread_id)
            .map(thread_from_summary)
            .unwrap_or_else(|| build_synthetic_chat_thread(op));
        return Ok(json!({
            "thread": thread,
            "thread_id": thread_id,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::ChatThreadDelete {
        let thread_id = extract_thread_id(op);
        return Ok(json!({
            "deleted": true,
            "thread_id": thread_id,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::ActionResolve {
        let action_id = op
            .params
            .get("action_id")
            .or_else(|| op.params.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(op.card_id.as_str());
        let resolution_request_key = op
            .params
            .get("resolution_request_key")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(op.id.as_str());
        return Ok(json!({
            "action_id": action_id,
            "resolution_request_key": resolution_request_key,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "status": "queued",
            "created_at": op.created_at,
            "accepted": true,
            "offline_queued": true,
        }));
    }
    if op.kind == MutationKind::AddComment {
        let project_id = card_opt
            .map(|c| c.project_id.clone())
            .or_else(|| op.params["project_id"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let card_revision = card_opt.map(|c| c.revision).unwrap_or(0);
        let body = op.params["body"].as_str().unwrap_or("").to_owned();
        let comment_id = op.params["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| op.id.clone());
        // Emit `"body"` without `"message"` (`Event` uses `#[serde(alias = "body")]` on `message`).
        return Ok(json!({
            "id": comment_id,
            "project_id": project_id,
            "card_id": op.card_id,
            "sequence": u64::MAX,
            "kind": "comment.created",
            "actor": "user",
            "body": body,
            "data": {
                "body": body,
                "pending": true,
                "mutation_id": op.id,
            },
            "created_at": op.created_at,
            "card_revision": card_revision,
            "accepted": true,
            "request_key": op.id,
            "mutation_id": op.id,
            "host_id": host_id,
            "offline_queued": true,
        }));
    }

    let mut val = if let Some(card) = card_opt {
        serde_json::to_value(card)?
    } else {
        json!({
            "id": op.card_id,
            "number": 0,
            "stage": op.params.get("stage").and_then(Value::as_str).unwrap_or("backlog"),
            "revision": op.params.get("revision").and_then(Value::as_u64).unwrap_or(0),
        })
    };
    if let Some(obj) = val.as_object_mut() {
        obj.insert("accepted".into(), json!(true));
        obj.insert("request_key".into(), json!(op.id));
        obj.insert("mutation_id".into(), json!(op.id));
        obj.insert("host_id".into(), json!(host_id));
        obj.insert("offline_queued".into(), json!(true));
    }
    Ok(val)
}

/// Construct synthetic pending `ChatMessage` structs for offline/cache-first `chat.messages.list`.
pub fn pending_chat_messages(ops: &[Mutation], thread_id: &str) -> Vec<ChatMessage> {
    let raw_target = canban_types::unqualified_entity_id(thread_id);
    ops.iter()
        .filter(|m| {
            matches!(m.kind, MutationKind::ChatSend | MutationKind::ChatSteer)
                && canban_types::unqualified_entity_id(extract_thread_id(m)) == raw_target
        })
        .map(build_synthetic_chat_message)
        .collect()
}

/// Append synthetic pending `ChatMessage` entries from `outbox` into a `chat.messages.list`
/// JSON response (mutating `response["messages"]` in place), skipping entries that have
/// already been confirmed on the server or are already present.
pub fn augment_chat_messages_with_pending(outbox: &Outbox, thread_id: &str, response: &mut Value) {
    if thread_id.is_empty() {
        return;
    }
    let pending = pending_chat_messages(&outbox.ops, thread_id);
    if pending.is_empty() {
        return;
    }
    if let Some(arr) = response.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in pending {
            let already_confirmed = msg.client_request_key.as_deref().is_some_and(|key| {
                arr.iter().any(|existing| {
                    let is_opt = existing
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with("optimistic:"));
                    !is_opt
                        && existing.get("client_request_key").and_then(Value::as_str) == Some(key)
                })
            });
            let already_present = arr.iter().any(|existing| {
                existing.get("id").and_then(Value::as_str) == Some(msg.id.as_str())
            });
            if !already_confirmed
                && !already_present
                && let Ok(v) = serde_json::to_value(msg)
            {
                arr.push(v);
            }
        }
    }
}

/// Construct synthetic pending `Event` structs for offline `timeline.list` responses.
pub fn pending_comment_events(ops: &[Mutation], card_id: &str, snapshot: &Snapshot) -> Vec<Event> {
    let project_id = snapshot
        .cards
        .iter()
        .find(|c| c.id == card_id)
        .map(|c| c.project_id.clone())
        .unwrap_or_default();
    ops.iter()
        .filter(|m| m.card_id == card_id && m.kind == MutationKind::AddComment)
        .map(|m| {
            let body = m.params["body"].as_str().unwrap_or("").to_owned();
            let event_id = m.params["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| m.id.clone());
            Event {
                id: event_id,
                project_id: project_id.clone(),
                card_id: card_id.to_owned(),
                sequence: u64::MAX,
                kind: "comment.created".into(),
                actor: "user".into(),
                message: body.clone(),
                data: json!({
                    "body": body,
                    "pending": true,
                    "mutation_id": m.id,
                }),
                created_at: m.created_at,
            }
        })
        .collect()
}

/// Append synthetic pending `comment.created` events from `outbox` into a `timeline.list`
/// JSON response (mutating `response["events"]` in place).
pub fn augment_timeline_with_pending(
    outbox: &Outbox,
    snapshot: &Snapshot,
    card_id: &str,
    response: &mut Value,
) {
    if card_id.is_empty() {
        return;
    }
    let pending = pending_comment_events(&outbox.ops, card_id, snapshot);
    if pending.is_empty() {
        return;
    }
    if let Some(arr) = response.get_mut("events").and_then(Value::as_array_mut) {
        for ev in pending {
            let already_present = arr
                .iter()
                .any(|existing| existing.get("id").and_then(Value::as_str) == Some(ev.id.as_str()));
            if already_present {
                continue;
            }
            let msg = ev.message.clone();
            if let Ok(mut v) = serde_json::to_value(ev) {
                if let Some(obj) = v.as_object_mut() {
                    obj.entry("body".to_owned()).or_insert_with(|| json!(msg));
                    let data = obj
                        .entry("data")
                        .or_insert_with(|| Value::Object(serde_json::Map::new()));
                    if let Some(data_obj) = data.as_object_mut() {
                        data_obj.insert("pending".into(), json!(true));
                    }
                }
                arr.push(v);
            }
        }
    }
}

/// Build an offline `card.resolve.preview` response from the cached + projected snapshot.
pub fn offline_resolve_preview(
    snapshot: &Snapshot,
    card_id: &str,
    host_name: &str,
) -> Result<Value> {
    let card = snapshot
        .cards
        .iter()
        .find(|c| c.id == card_id)
        .with_context(|| format!("Card '{card_id}' not found in cached snapshot"))?;
    let mut warnings = Vec::new();
    if snapshot
        .workflow_runs
        .iter()
        .any(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active())
    {
        warnings.push("Active workflow run will be stopped".to_owned());
    }
    let agent_warning = agent_activity_warning(&card.id, &snapshot.terminals);
    let has_active_agent = agent_warning.is_some();
    if let Some(w) = agent_warning {
        warnings.push(w);
    }
    warnings.push(format!(
        "Offline: worktree changes could not be checked; Resolve will be applied when {host_name} reconnects"
    ));
    Ok(json!({
        "card_id": card.id,
        "revision": card.revision,
        "has_active_agent": has_active_agent,
        "warnings": warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use canban_types::{Project, Workflow};

    fn base_snap() -> Snapshot {
        let mut s = Snapshot::default();
        s.projects.push(Project {
            github: None,
            detected_github: None,
            github_disconnected: false,
            delivery_mode: Default::default(),
            agent_overrides: Default::default(),
            tags: vec![],
            id: "p1".into(),
            name: "Proj".into(),
            directory: "/tmp/proj".into(),
            workflow: Workflow::default(),
            target_branch: None,
            created_at: 1,
        });
        s.cards.push(Card {
            schedule_source: None,
            source_trust: Some("local".into()),
            hold_auto_merge: false,
            github_links: Vec::new(),
            created_by: String::new(),
            assignee: None,
            content: CardContent::Local,
            removed_at: None,
            pull_request: None,
            pull_request_history: Vec::new(),
            delivery_mode: None,
            workspace: None,
            workspace_history: Vec::new(),
            id: "c-existing".into(),
            project_id: "p1".into(),
            number: 1,
            board_order: Some(0),
            title: "Existing".into(),
            body: "Body".into(),
            context_notes: None,
            stage: "backlog".into(),
            revision: 3,
            attention: Some("waiting".into()),
            archived_at: None,
            archive: None,
            archive_error: None,
            worktree: Some("/tmp/wt".into()),
            branch: None,
            base_commit: None,
            human_gate: None,
            delivery: None,
            resolution: None,
            created_at: 1,
        });
        s
    }

    #[test]
    fn projects_all_mutation_kinds_and_preserves_base_revision() {
        let mut snap = base_snap();
        let ops = vec![
            Mutation {
                id: "m1".into(),
                host_id: "h1".into(),
                card_id: "c-new".into(),
                kind: MutationKind::CreateCard,
                params: json!({"id": "c-new", "project_id": "p1", "title": "New Card", "body": "Text"}),
                base: Default::default(),
                sent_params: Value::Null,
                retry_same_params: false,
                state: MutationState::Queued,
                created_at: 10,
                attempts: 0,
            },
            Mutation {
                id: "m2".into(),
                host_id: "h1".into(),
                card_id: "c-existing".into(),
                kind: MutationKind::UpdateCard,
                params: json!({"card_id": "c-existing", "title": "Updated", "body": "NewBody"}),
                base: Default::default(),
                sent_params: Value::Null,
                retry_same_params: false,
                state: MutationState::Queued,
                created_at: 11,
                attempts: 0,
            },
            Mutation {
                id: "m3".into(),
                host_id: "h1".into(),
                card_id: "c-existing".into(),
                kind: MutationKind::MoveCard,
                params: json!({"card_id": "c-existing", "stage": "develop"}),
                base: Default::default(),
                sent_params: Value::Null,
                retry_same_params: false,
                state: MutationState::Queued,
                created_at: 12,
                attempts: 0,
            },
            Mutation {
                id: "m4".into(),
                host_id: "h1".into(),
                card_id: "c-existing".into(),
                kind: MutationKind::ResolveCard,
                params: json!({"card_id": "c-existing"}),
                base: Default::default(),
                sent_params: Value::Null,
                retry_same_params: false,
                state: MutationState::Failed {
                    message: "oops".into(),
                },
                created_at: 13,
                attempts: 1,
            },
        ];

        apply(&mut snap, "h1", &ops);
        let new_c = snap.cards.iter().find(|c| c.id == "c-new").unwrap();
        assert_eq!(new_c.number, 0);
        assert_eq!(new_c.revision, 0);
        assert_eq!(new_c.stage, "backlog");
        assert_eq!(snap.pending_sync.get("c-new"), Some(&SyncMark::Pending));

        let ex = snap.cards.iter().find(|c| c.id == "c-existing").unwrap();
        assert_eq!(ex.title, "Updated");
        assert_eq!(ex.stage, "develop");
        assert!(ex.resolved());
        assert_eq!(ex.revision, 3);
        assert_eq!(snap.pending_sync.get("c-existing"), Some(&SyncMark::Failed));

        let preview = offline_resolve_preview(&snap, "c-existing", "Home Linux").unwrap();
        assert!(
            preview["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w.as_str().unwrap().contains("Home Linux"))
        );

        let comment_op = Mutation {
            id: "m5".into(),
            host_id: "h1".into(),
            card_id: "c-existing".into(),
            kind: MutationKind::AddComment,
            params: json!({"id": "ev123", "card_id": "c-existing", "body": "Offline comment"}),
            base: Default::default(),
            sent_params: Value::Null,
            retry_same_params: false,
            state: MutationState::Queued,
            created_at: 14,
            attempts: 0,
        };
        let receipt = synthetic_receipt(&comment_op, &base_snap(), &ops, "h1").unwrap();
        assert_eq!(receipt["offline_queued"], true);
        let decoded: Event = serde_json::from_value(receipt).unwrap();
        assert_eq!(decoded.id, "ev123");
        assert_eq!(decoded.sequence, u64::MAX);
    }
}
