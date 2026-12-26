//! Unified subagent (`AgentRun`) and multi-agent coordination (`SwarmGroup` / `SwarmBoard`)
//! persistence, bounded inline chat projection, permission correlation, deterministic swarm
//! sidecar observation, and on-demand paginated RPC handlers.

use super::*;
use canban_acp::{
    AcpNormalizedEvent, AgentRunControlAction, AgentRunOrigin, AgentRunStatus, ChildTranscriptItem,
    SubagentVisibilityTier, SwarmPlanStep, SwarmStatus, is_unsupported_capability,
};
use canban_bots::{
    AgentRunItemRecord, AgentRunRecord, ChatContentPart, ChatMessage, MAX_AGENT_RUN_DEPTH,
    MAX_INLINE_SUBAGENT_STEPS, MAX_INLINE_SWARM_ROSTER, MAX_SWARM_ACTIVITY_CHARS,
    MAX_SWARM_PREVIEW_CHARS, MAX_SWARM_TITLE_CHARS, SwarmBoardMessageRecord, SwarmBoardPreview,
    SwarmGroupRecord, SwarmPlanProgress, SwarmWorkerSummary, truncate_bounded_chars,
};
use canban_runtimes::RuntimeOrchestrationCaps;

/// Outcome of applying a batch of normalized orchestration events within one DB transaction.
#[derive(Clone, Debug, Default)]
pub(crate) struct OrchestrationApplyResult {
    pub msg_changed: bool,
    pub touched_swarm_id: Option<String>,
    pub touched_run_id: Option<String>,
    pub board_head_seq: Option<u64>,
    /// Any prior message (e.g. an earlier turn's pinned `SwarmAnchor` owner message) that was
    /// updated in place inside the same transaction and should emit a `chat.delta`.
    pub extra_updated_messages: Vec<ChatMessage>,
}

fn compute_plan_progress(steps: &[SwarmPlanStep]) -> Option<SwarmPlanProgress> {
    if steps.is_empty() {
        return None;
    }
    let total = steps.len().min(u16::MAX as usize) as u16;
    let done = steps
        .iter()
        .filter(|s| {
            matches!(
                s.status.trim().to_ascii_lowercase().as_str(),
                "completed" | "done" | "skipped"
            )
        })
        .count()
        .min(u16::MAX as usize) as u16;
    Some(SwarmPlanProgress { done, total })
}

fn find_depth_one_ancestor(db: Db<'_>, run: &AgentRunRecord) -> Result<Option<AgentRunRecord>> {
    let mut cursor = run.parent_run_id.clone();
    let mut hops = 0usize;
    while let Some(pid) = cursor {
        hops += 1;
        if hops > (MAX_AGENT_RUN_DEPTH as usize + 2) {
            break;
        }
        let Some(parent) = db.get_agent_run(&pid)? else {
            break;
        };
        if parent.depth <= 1 || parent.parent_run_id.is_none() {
            return Ok(Some(parent));
        }
        cursor = parent.parent_run_id;
    }
    Ok(None)
}

/// Synchronizes a single bounded `ChatContentPart::Subagent` inline projection for `run`
/// (`depth <= 1`, non-swarm). Always enforces `steps.len() <= MAX_INLINE_SUBAGENT_STEPS` (8).
pub(crate) fn sync_subagent_part_for_run(
    db: Db<'_>,
    msg: &mut ChatMessage,
    run: &AgentRunRecord,
) -> Result<bool> {
    if run.swarm_id.is_some() {
        return Ok(false);
    }
    // Nested depth >= 2 runs are persisted in `agent_runs` and summarized via `nested_run_count`
    // on their depth-1 ancestor to preserve flat chat hierarchy.
    if run.depth > 1 {
        let before_len = msg.parts.len();
        msg.parts.retain(|p| {
            !matches!(
                p,
                ChatContentPart::Subagent { id, run_id, .. }
                    if run_id.as_deref() == Some(run.id.as_str())
                        || id == &run.provider_run_key
                        || id == &run.id
            )
        });
        let removed_stale = msg.parts.len() != before_len;
        if let Some(root) = find_depth_one_ancestor(db, run)? {
            let root_changed = sync_subagent_part_for_run(db, msg, &root)?;
            return Ok(removed_stale || root_changed);
        }
        return Ok(removed_stale);
    }

    let steps = db.latest_agent_run_steps(&run.id, MAX_INLINE_SUBAGENT_STEPS)?;
    let nested_run_count = db.count_nested_agent_runs(&run.id)?;
    let descendant_pending_action = if run.pending_action_id.is_none() && !run.status.is_terminal()
    {
        db.find_descendant_pending_permission(&run.id)?
    } else {
        None
    };
    let effective_pending_action = run
        .pending_action_id
        .clone()
        .or(descendant_pending_action.clone());
    let effective_status = if descendant_pending_action.is_some() {
        AgentRunStatus::WaitingPermission.as_str().to_owned()
    } else {
        run.status.as_str().to_owned()
    };

    let existing_idx = msg.parts.iter().position(|p| {
        matches!(
            p,
            ChatContentPart::Subagent { id, run_id, .. }
                if run_id.as_deref() == Some(run.id.as_str())
                    || id == &run.provider_run_key
                    || id == &run.id
        )
    });

    let projected = ChatContentPart::Subagent {
        id: run.provider_run_key.clone(),
        role: run.role.clone(),
        model: run.model.clone(),
        status: effective_status,
        task: truncate_bounded_chars(&run.task, 256),
        latest_activity: run
            .latest_activity
            .as_deref()
            .map(|s| truncate_bounded_chars(s, MAX_SWARM_ACTIVITY_CHARS)),
        steps,
        summary: run
            .summary
            .as_deref()
            .map(|s| truncate_bounded_chars(s, 512))
            .filter(|s| !s.is_empty()),
        error: run
            .error
            .as_deref()
            .map(|s| truncate_bounded_chars(s, 256))
            .filter(|s| !s.is_empty()),
        started_at: Some(run.started_at),
        finished_at: run.finished_at,
        target_thread_id: run.target_thread_id.clone(),
        run_id: Some(run.id.clone()),
        parent_run_id: run.parent_run_id.clone(),
        depth: run.depth,
        nested_run_count,
        swarm_id: run.swarm_id.clone(),
        child_session_id: run.provider_session_id.clone(),
        step_count: run.step_count,
        has_transcript: run.has_transcript,
        pending_action_id: effective_pending_action,
        visibility_tier: run.visibility_tier,
    };

    if let Some(idx) = existing_idx {
        if msg.parts[idx] != projected {
            msg.parts[idx] = projected;
            return Ok(true);
        }
        return Ok(false);
    }
    msg.parts.push(projected);
    Ok(true)
}

/// Synchronizes the bounded inline `ChatContentPart::SwarmAnchor` block for `swarm`
/// (`title <= 120` chars, `roster <= 32`, worker activity `<= 96`, board preview `<= 120`).
pub(crate) fn sync_swarm_anchor_part(
    db: Db<'_>,
    msg: &mut ChatMessage,
    swarm: &SwarmGroupRecord,
) -> Result<bool> {
    let workers = db.list_agent_runs(&swarm.thread_id, None, Some(&swarm.id), true)?;
    let mut attention_count: u16 = 0;
    let mut roster = Vec::with_capacity(workers.len().min(MAX_INLINE_SWARM_ROSTER));
    for worker in &workers {
        let worker_attention = u16::from(worker.status.needs_attention());
        attention_count = attention_count.saturating_add(worker_attention);
        if roster.len() < MAX_INLINE_SWARM_ROSTER {
            roster.push(SwarmWorkerSummary {
                run_id: worker.id.clone(),
                name: worker
                    .roster_name
                    .clone()
                    .unwrap_or_else(|| worker.role.clone()),
                status: worker.status.as_str().to_owned(),
                model: worker.model.clone(),
                latest_activity: worker
                    .latest_activity
                    .as_deref()
                    .map(|s| truncate_bounded_chars(s, MAX_SWARM_ACTIVITY_CHARS)),
                attention_count: worker_attention,
                has_transcript: worker.has_transcript || worker.provider_session_id.is_some(),
            });
        }
    }

    let board_message_count = db.count_swarm_board_messages(&swarm.id)?;
    let latest_board_preview =
        db.latest_swarm_board_message(&swarm.id)?
            .map(|b| SwarmBoardPreview {
                seq: b.seq,
                sender: b.sender,
                text: truncate_bounded_chars(&b.text, MAX_SWARM_PREVIEW_CHARS),
                at: b.created_at,
            });
    let plan_progress = compute_plan_progress(&swarm.plan_steps);

    let projected = ChatContentPart::SwarmAnchor {
        swarm_id: swarm.id.clone(),
        title: truncate_bounded_chars(&swarm.title, MAX_SWARM_TITLE_CHARS),
        status: swarm.status.as_str().to_owned(),
        started_at: Some(swarm.started_at),
        finished_at: swarm.finished_at,
        roster,
        board_message_count,
        latest_board_preview,
        attention_count,
        plan_progress,
    };

    if let Some(idx) = msg.parts.iter().position(|p| {
        matches!(
            p,
            ChatContentPart::SwarmAnchor { swarm_id, .. } if swarm_id == &swarm.id
        )
    }) {
        if msg.parts[idx] != projected {
            msg.parts[idx] = projected;
            return Ok(true);
        }
        return Ok(false);
    }
    msg.parts.push(projected);
    Ok(true)
}

/// Pins `SwarmAnchor` updates to `swarm.message_id` so multi-turn swarm updates never spawn a
/// duplicate `SwarmAnchor` onto a later turn's assistant message.
/// Returns `true` if the owner message's inline `SwarmAnchor` actually changed.
fn sync_swarm_anchor_to_owner_in_tx(
    db: Db<'_>,
    current_msg: &mut ChatMessage,
    swarm: &SwarmGroupRecord,
    now_ms: u64,
    out: &mut OrchestrationApplyResult,
) -> Result<bool> {
    if swarm.message_id == current_msg.id {
        if sync_swarm_anchor_part(db, current_msg, swarm)? {
            out.msg_changed = true;
            return Ok(true);
        }
        return Ok(false);
    }
    if let Some(mut owner_msg) = db.get_chat_message(&swarm.message_id)?
        && sync_swarm_anchor_part(db, &mut owner_msg, swarm)?
    {
        owner_msg.updated_at = now_ms;
        db.update_chat_message(&owner_msg)?;
        if let Some(existing) = out
            .extra_updated_messages
            .iter_mut()
            .find(|m| m.id == owner_msg.id)
        {
            *existing = owner_msg;
        } else {
            out.extra_updated_messages.push(owner_msg);
        }
        return Ok(true);
    }
    Ok(false)
}

fn sync_swarm_anchor_and_record_in_tx(
    db: Db<'_>,
    current_msg: &mut ChatMessage,
    swarm: &SwarmGroupRecord,
    swarm_or_child_changed: bool,
    synced_swarms: &mut std::collections::BTreeSet<String>,
    now_ms: u64,
    out: &mut OrchestrationApplyResult,
) -> Result<()> {
    let anchor_changed = if swarm_or_child_changed || !synced_swarms.contains(&swarm.id) {
        let changed = sync_swarm_anchor_to_owner_in_tx(db, current_msg, swarm, now_ms, out)?;
        synced_swarms.insert(swarm.id.clone());
        changed
    } else {
        false
    };
    if swarm_or_child_changed || anchor_changed {
        out.touched_swarm_id = Some(swarm.id.clone());
        out.board_head_seq = Some(swarm.board_head_seq);
    }
    Ok(())
}

fn sync_run_part_in_msg(db: Db<'_>, msg: &mut ChatMessage, run: &AgentRunRecord) -> Result<bool> {
    if let Some(ref sid) = run.swarm_id
        && let Some(sw) = db.get_swarm_group(sid)?
    {
        sync_swarm_anchor_part(db, msg, &sw)
    } else {
        sync_subagent_part_for_run(db, msg, run)
    }
}

fn sync_run_inline_message_in_tx(
    db: Db<'_>,
    run: &AgentRunRecord,
    now_ms: u64,
) -> Result<Option<ChatMessage>> {
    let Some(mut msg) = db.get_chat_message(&run.message_id)? else {
        return Ok(None);
    };
    if sync_run_part_in_msg(db, &mut msg, run)? {
        msg.updated_at = now_ms;
        db.update_chat_message(&msg)?;
        return Ok(Some(msg));
    }
    Ok(None)
}

fn build_control_meta(thread_id: &str, client_request_key: Option<&str>) -> Option<Value> {
    let mut canban_meta = serde_json::Map::new();
    canban_meta.insert("thread_id".to_owned(), json!(thread_id));
    if let Some(req_key) = client_request_key {
        canban_meta.insert("client_request_key".to_owned(), json!(req_key));
    }
    Some(json!({ "canban": Value::Object(canban_meta) }))
}

fn build_control_response(
    run: &AgentRunRecord,
    action: &AgentRunControlAction,
    provider_result: Value,
    noop: bool,
) -> Value {
    let mut response = json!({
        "ok": true,
        "run": run,
        "action": action.kind_str(),
        "provider_result": provider_result,
    });
    if noop {
        response["noop"] = json!(true);
    }
    response
}

fn save_cached_operation(
    db: Db<'_>,
    op_key: Option<&str>,
    fingerprint: &str,
    response: &Value,
) -> Result<()> {
    if let Some(key) = op_key {
        db.conn.execute(
            "INSERT INTO operations(id,fingerprint,result) VALUES(?1,?2,?3)",
            params![key, fingerprint, serde_json::to_string(response)?],
        )?;
    }
    Ok(())
}

#[derive(Default)]
struct SwarmGroupPatch<'a> {
    title: Option<&'a str>,
    status: Option<SwarmStatus>,
    plan_steps: Option<Vec<SwarmPlanStep>>,
}

impl SwarmGroupPatch<'_> {
    fn apply_to(&mut self, existing: &mut SwarmGroupRecord) -> bool {
        let mut changed = false;
        if let Some(t) = self.title.map(str::trim).filter(|s| !s.is_empty()) {
            let bounded = truncate_bounded_chars(t, MAX_SWARM_TITLE_CHARS);
            if existing.title != bounded {
                existing.title = bounded;
                changed = true;
            }
        }
        // Reject stale active updates once swarm has reached a terminal state.
        if let Some(next_status) = self.status
            && (!existing.status.is_terminal() || next_status.is_terminal())
            && existing.status != next_status
        {
            existing.status = next_status;
            changed = true;
        }
        if let Some(steps) = self.plan_steps.take()
            && !steps.is_empty()
        {
            let before_steps = existing.plan_steps.clone();
            if steps.len() == 1
                && let Some(ref incoming_id) = steps[0].id
                && !existing.plan_steps.is_empty()
            {
                let incoming = &steps[0];
                if let Some(target) = existing
                    .plan_steps
                    .iter_mut()
                    .find(|s| s.id.as_deref() == Some(incoming_id.as_str()))
                {
                    if !incoming.label.trim().is_empty() {
                        target.label = incoming.label.clone();
                    }
                    if !incoming.status.trim().is_empty() {
                        target.status = incoming.status.clone();
                    }
                    if incoming.owner.is_some() {
                        target.owner = incoming.owner.clone();
                    }
                } else if existing.plan_steps.len() < 64 {
                    existing.plan_steps.push(incoming.clone());
                }
            } else {
                let mut bounded = steps;
                bounded.truncate(64);
                existing.plan_steps = bounded;
            }
            if existing.plan_steps != before_steps {
                changed = true;
            }
        }
        changed
    }

    fn into_new_record(
        self,
        id: String,
        thread_id: &str,
        msg_id: &str,
        swarm_ref: &str,
        now_ms: u64,
    ) -> SwarmGroupRecord {
        let title_str = self
            .title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(swarm_ref);
        let initial_status = self.status.unwrap_or(SwarmStatus::Active);
        let mut initial_plan_steps = self.plan_steps.unwrap_or_default();
        initial_plan_steps.truncate(64);
        SwarmGroupRecord {
            id,
            thread_id: thread_id.to_owned(),
            message_id: msg_id.to_owned(),
            provider_swarm_ref: swarm_ref.to_owned(),
            title: truncate_bounded_chars(title_str, MAX_SWARM_TITLE_CHARS),
            status: initial_status,
            plan_steps: initial_plan_steps,
            board_head_seq: 0,
            started_at: now_ms,
            finished_at: initial_status.is_terminal().then_some(now_ms),
            updated_at: now_ms,
        }
    }
}

fn ensure_swarm_group_in_tx(
    db: Db<'_>,
    thread_id: &str,
    msg_id: &str,
    swarm_ref: &str,
    mut patch: SwarmGroupPatch<'_>,
    now_ms: u64,
    next_id: &mut impl FnMut() -> String,
) -> Result<(SwarmGroupRecord, bool)> {
    if let Some(mut existing) = db.get_swarm_group_by_ref(thread_id, swarm_ref)? {
        let mut changed = patch.apply_to(&mut existing);
        if existing.status.is_terminal() && existing.finished_at.is_none() {
            existing.finished_at = Some(now_ms.max(existing.started_at));
            changed = true;
        }
        if changed {
            existing.updated_at = now_ms;
            db.save_swarm_group(&existing)?;
        }
        return Ok((existing, changed));
    }

    let id = format!("swarm-{}", next_id());
    let record = patch.into_new_record(id, thread_id, msg_id, swarm_ref, now_ms);
    db.save_swarm_group(&record)?;
    Ok((record, true))
}

fn ensure_provisional_run_in_tx(
    db: Db<'_>,
    thread_id: &str,
    msg_id: &str,
    acp_session_id: Option<&str>,
    run_key: &str,
    now_ms: u64,
    next_id: &mut impl FnMut() -> String,
) -> Result<(AgentRunRecord, bool)> {
    if let Some(existing) = db.get_agent_run_by_message_key(msg_id, run_key)? {
        return Ok((existing, false));
    }
    if let Some(existing) = db.find_agent_run_by_correlation(thread_id, Some(msg_id), run_key)? {
        return Ok((existing, false));
    }
    if let Some(existing) = db.find_agent_run_by_provider_session(thread_id, run_key)? {
        return Ok((existing, false));
    }
    let record = AgentRunRecord {
        id: format!("run-{}", next_id()),
        thread_id: thread_id.to_owned(),
        message_id: msg_id.to_owned(),
        acp_session_id: acp_session_id.map(str::to_owned),
        parent_run_id: None,
        swarm_id: None,
        provider_run_key: run_key.to_owned(),
        provider_session_id: None,
        origin: AgentRunOrigin::SubagentTool,
        role: "subagent".to_owned(),
        roster_name: None,
        model: None,
        status: AgentRunStatus::Running,
        task: String::new(),
        latest_activity: None,
        summary: None,
        error: None,
        target_thread_id: None,
        workspace_path: None,
        workspace_mode: None,
        depth: 1,
        generation: 1,
        provisional: true,
        step_count: 0,
        has_transcript: false,
        pending_action_id: None,
        visibility_tier: SubagentVisibilityTier::StreamingSteps,
        started_at: now_ms,
        finished_at: None,
        updated_at: now_ms,
    };
    db.save_agent_run(&record)?;
    Ok((record, true))
}

/// Applies normalized subagent and swarm events to SQLite tables and updates the bounded inline
/// projections on `msg`.
pub(crate) fn apply_normalized_events_in_tx(
    db: Db<'_>,
    thread_id: &str,
    msg: &mut ChatMessage,
    acp_session_id: Option<&str>,
    events: Vec<AcpNormalizedEvent>,
    now_ms: u64,
    next_id: &mut impl FnMut() -> String,
) -> Result<OrchestrationApplyResult> {
    let mut out = OrchestrationApplyResult::default();
    let mut synced_swarms: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for ev in events {
        match ev {
            AcpNormalizedEvent::SwarmUpsert {
                swarm_ref,
                title,
                status,
                plan_steps,
            } => {
                let (swarm, swarm_changed) = ensure_swarm_group_in_tx(
                    db,
                    thread_id,
                    &msg.id,
                    &swarm_ref,
                    SwarmGroupPatch {
                        title: title.as_deref(),
                        status: Some(status),
                        plan_steps: Some(plan_steps),
                    },
                    now_ms,
                    next_id,
                )?;
                sync_swarm_anchor_and_record_in_tx(
                    db,
                    msg,
                    &swarm,
                    swarm_changed,
                    &mut synced_swarms,
                    now_ms,
                    &mut out,
                )?;
            }
            AcpNormalizedEvent::SwarmBoardPost {
                swarm_ref,
                seq,
                sender,
                kind,
                mentions,
                text,
                timestamp_ms,
            } => {
                let (mut swarm, swarm_changed) = ensure_swarm_group_in_tx(
                    db,
                    thread_id,
                    &msg.id,
                    &swarm_ref,
                    SwarmGroupPatch::default(),
                    now_ms,
                    next_id,
                )?;
                let already_exists: bool = db.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM swarm_board_messages WHERE swarm_id = ?1 AND seq = ?2)",
                    params![swarm.id, seq as i64],
                    |r| r.get(0),
                )?;
                let board_changed = if already_exists && swarm.board_head_seq >= seq {
                    false
                } else {
                    let post = SwarmBoardMessageRecord {
                        swarm_id: swarm.id.clone(),
                        seq,
                        sender,
                        kind,
                        mentions,
                        text,
                        created_at: timestamp_ms.max(1),
                    };
                    let inserted = db.upsert_swarm_board_message(&post)?;
                    let head_advanced = seq > swarm.board_head_seq;
                    swarm.board_head_seq = swarm.board_head_seq.max(seq);
                    inserted || head_advanced
                };
                sync_swarm_anchor_and_record_in_tx(
                    db,
                    msg,
                    &swarm,
                    swarm_changed || board_changed,
                    &mut synced_swarms,
                    now_ms,
                    &mut out,
                )?;
            }
            AcpNormalizedEvent::AgentRunUpsert {
                key,
                parent_key,
                swarm_ref,
                origin,
                role,
                roster_name,
                model,
                status,
                task,
                latest_activity,
                summary,
                error,
                child_session_id,
                target_thread_id,
                workspace_path,
                workspace_mode,
                depth: explicit_depth,
                visibility_tier,
            } => {
                let swarm = if let Some(sref) = swarm_ref.as_deref() {
                    Some(ensure_swarm_group_in_tx(
                        db,
                        thread_id,
                        &msg.id,
                        sref,
                        SwarmGroupPatch::default(),
                        now_ms,
                        next_id,
                    )?)
                } else {
                    None
                };

                let parent_run = if let Some(pkey) = parent_key
                    .as_deref()
                    .filter(|p| !p.is_empty() && *p != key.as_str())
                {
                    let (parent, parent_created) = ensure_provisional_run_in_tx(
                        db,
                        thread_id,
                        &msg.id,
                        acp_session_id,
                        pkey,
                        now_ms,
                        next_id,
                    )?;
                    if parent.provisional && sync_subagent_part_for_run(db, msg, &parent)? {
                        out.msg_changed = true;
                    }
                    if parent_created {
                        out.touched_run_id = Some(parent.id.clone());
                    }
                    Some(parent)
                } else {
                    None
                };

                let mut existing = if let Some((ref sw, _)) = swarm {
                    db.find_agent_run_by_correlation(thread_id, None, &key)
                        .ok()
                        .flatten()
                        .filter(|r| r.swarm_id.as_deref() == Some(sw.id.as_str()))
                        .or_else(|| {
                            db.get_agent_run_by_message_key(&msg.id, &key)
                                .ok()
                                .flatten()
                        })
                } else {
                    db.get_agent_run_by_message_key(&msg.id, &key)?.or_else(|| {
                        db.find_agent_run_by_correlation(thread_id, Some(&msg.id), &key)
                            .ok()
                            .flatten()
                    })
                };

                // Canonical `agent_id` / `child_session_id` resume aliasing:
                // attach resumed work strictly via explicit `provider_session_id` match rather
                // than thread-wide `toolCallId` lookup (preventing cross-turn `toolCallId` collisions).
                let mut merged_provisional = false;
                let mut preserved_pending_action: Option<String> = None;
                let mut detached_roots: Vec<String> = Vec::new();
                if let Some(ref cid) = child_session_id {
                    match existing {
                        None => {
                            existing = db.find_agent_run_by_provider_session(thread_id, cid)?;
                        }
                        Some(ref prov) if prov.provisional => {
                            if let Some(mut canon) =
                                db.find_agent_run_by_provider_session(thread_id, cid)?
                                && canon.id != prov.id
                            {
                                let prov_id = prov.id.clone();
                                let prov_key = prov.provider_run_key.clone();
                                let (prov_pending, detached) =
                                    db.merge_provisional_run_into_canonical(&prov_id, &canon.id)?;
                                preserved_pending_action = prov_pending;
                                detached_roots.extend(detached);
                                merged_provisional = true;
                                let before = msg.parts.len();
                                msg.parts.retain(|p| {
                                    !matches!(
                                        p,
                                        ChatContentPart::Subagent { id, run_id, .. }
                                            if run_id.as_deref() == Some(prov_id.as_str())
                                                || id == &prov_key
                                                || id == &prov_id
                                    )
                                });
                                if msg.parts.len() != before {
                                    out.msg_changed = true;
                                }
                                canon.step_count = db.count_agent_run_items(&canon.id)?;
                                if canon.step_count > 0 {
                                    canon.has_transcript = true;
                                }
                                existing = Some(canon);
                            }
                        }
                        _ => {}
                    }
                }

                let candidate_run_id = existing.as_ref().map(|ex| ex.id.as_str()).unwrap_or("");
                let (validated_parent_id, computed_depth) = if let Some(ref parent) = parent_run {
                    if let Some(chain_depth) =
                        db.validated_parent_chain_depth(candidate_run_id, &parent.id)?
                    {
                        (Some(parent.id.clone()), chain_depth.saturating_add(1))
                    } else {
                        // Detach rather than creating a cycle or exceeding MAX_AGENT_RUN_DEPTH (8).
                        (None, 1)
                    }
                } else {
                    (
                        None,
                        explicit_depth.unwrap_or(1).clamp(1, MAX_AGENT_RUN_DEPTH),
                    )
                };

                let bounded_activity = latest_activity
                    .as_deref()
                    .map(|s| truncate_bounded_chars(s, MAX_SWARM_ACTIVITY_CHARS))
                    .filter(|s| !s.is_empty());

                // Never revive or insert active workers inside an already-terminal SwarmGroup.
                let effective_status = if swarm
                    .as_ref()
                    .is_some_and(|(sw, _)| sw.status.is_terminal())
                    && status.is_active()
                {
                    AgentRunStatus::Stopped
                } else {
                    status
                };

                let is_new_run = existing.is_none();
                let before_run = existing.clone();
                let prev_depth = existing.as_ref().map(|ex| ex.depth);
                let mut run = if let Some(mut ex) = existing {
                    let is_resumed_alias = (ex.provider_run_key != key || ex.message_id != msg.id)
                        && child_session_id.is_some()
                        && ex.provider_session_id.as_deref() == child_session_id.as_deref();

                    // Enforce monotonic lifecycle within the same generation:
                    // - Terminal runs never regress or switch terminal states within the same generation.
                    // - `Stopped -> active` revival or explicit `agent_id` resume under a new
                    //   `toolCallId`/turn bumps `generation`, rebinds `(message_id, provider_run_key)`
                    //   to the active turn (supporting both active and single-shot terminal-first
                    //   resumes), and keeps Turn-1's historical inline card untouched (blocked above
                    //   when the owning swarm group is terminal).
                    // - Active `WaitingPermission` with a live `pending_action_id` is preserved
                    //   against interleaved non-terminal `Running` updates until resolved/terminal.
                    if is_resumed_alias {
                        if ex.status.is_terminal() {
                            ex.generation = ex.generation.saturating_add(1);
                            ex.finished_at = effective_status
                                .is_terminal()
                                .then_some(now_ms.max(ex.started_at));
                            ex.error = None;
                            ex.pending_action_id = None;
                            ex.status = effective_status;
                        } else if !(ex.status == AgentRunStatus::WaitingPermission
                            && ex.pending_action_id.is_some()
                            && !effective_status.is_terminal())
                        {
                            ex.status = effective_status;
                        }
                        ex.message_id = msg.id.clone();
                        ex.provider_run_key = key;
                        if let Some(sid) = acp_session_id {
                            ex.acp_session_id = Some(sid.to_owned());
                        }
                    } else if !ex.status.is_terminal() {
                        if ex.status == AgentRunStatus::Stopped && effective_status.is_active() {
                            ex.generation = ex.generation.saturating_add(1);
                            ex.finished_at = None;
                        }
                        if !(ex.status == AgentRunStatus::WaitingPermission
                            && ex.pending_action_id.is_some()
                            && !effective_status.is_terminal())
                        {
                            ex.status = effective_status;
                        }
                    }
                    if let Some(pend_act) = preserved_pending_action
                        && !ex.status.is_terminal()
                        && ex.pending_action_id.is_none()
                    {
                        ex.pending_action_id = Some(pend_act);
                        ex.status = AgentRunStatus::WaitingPermission;
                    }
                    if let Some(r) = role.filter(|s| !s.trim().is_empty()) {
                        ex.role = r;
                    }
                    if roster_name.is_some() {
                        ex.roster_name = roster_name;
                    }
                    if model.is_some() {
                        ex.model = model;
                    }
                    if let Some(t) = task.filter(|s| !s.trim().is_empty()) {
                        ex.task = t;
                    }
                    if bounded_activity.is_some() {
                        ex.latest_activity = bounded_activity;
                    }
                    if summary.is_some() {
                        ex.summary = summary;
                    }
                    if error.is_some() {
                        ex.error = error;
                    }
                    if child_session_id.is_some() {
                        ex.provider_session_id = child_session_id;
                        ex.has_transcript = true;
                    }
                    if target_thread_id.is_some() {
                        ex.target_thread_id = target_thread_id;
                    }
                    if workspace_path.is_some() {
                        ex.workspace_path = workspace_path;
                    }
                    if workspace_mode.is_some() {
                        ex.workspace_mode = workspace_mode;
                    }
                    if let Some((ref sw, _)) = swarm {
                        ex.swarm_id = Some(sw.id.clone());
                    }
                    if let Some(ref pid) = validated_parent_id
                        && pid != &ex.id
                        && ex.parent_run_id.is_none()
                    {
                        ex.parent_run_id = Some(pid.clone());
                        ex.depth = computed_depth;
                    }
                    if ex.provisional {
                        ex.provisional = false;
                        ex.origin = origin;
                    }
                    if matches!(
                        visibility_tier,
                        SubagentVisibilityTier::FullTranscript
                            | SubagentVisibilityTier::StreamingSteps
                    ) && !matches!(ex.visibility_tier, SubagentVisibilityTier::FullTranscript)
                    {
                        ex.visibility_tier = visibility_tier;
                    }
                    if ex.status.is_terminal() {
                        ex.pending_action_id = None;
                        if ex.finished_at.is_none() {
                            ex.finished_at = Some(now_ms.max(ex.started_at));
                        }
                    }
                    ex
                } else {
                    let has_transcript = child_session_id.is_some()
                        || matches!(
                            visibility_tier,
                            SubagentVisibilityTier::FullTranscript
                                | SubagentVisibilityTier::StreamingSteps
                        );
                    AgentRunRecord {
                        id: format!("run-{}", next_id()),
                        thread_id: thread_id.to_owned(),
                        message_id: msg.id.clone(),
                        acp_session_id: acp_session_id.map(str::to_owned),
                        parent_run_id: validated_parent_id,
                        swarm_id: swarm.as_ref().map(|(s, _)| s.id.clone()),
                        provider_run_key: key,
                        provider_session_id: child_session_id,
                        origin,
                        role: role
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| roster_name.clone())
                            .unwrap_or_else(|| "subagent".to_owned()),
                        roster_name,
                        model,
                        status: effective_status,
                        task: task.unwrap_or_default(),
                        latest_activity: bounded_activity,
                        summary,
                        error,
                        target_thread_id,
                        workspace_path,
                        workspace_mode,
                        depth: computed_depth,
                        generation: 1,
                        provisional: false,
                        step_count: 0,
                        has_transcript,
                        pending_action_id: None,
                        visibility_tier,
                        started_at: now_ms,
                        finished_at: effective_status.is_terminal().then_some(now_ms),
                        updated_at: now_ms,
                    }
                };

                // Re-validate parent chain before saving (propagates real DB/failpoint errors).
                if let Some(ref pid) = run.parent_run_id {
                    if let Some(chain_depth) = db.validated_parent_chain_depth(&run.id, pid)? {
                        run.depth = chain_depth.saturating_add(1);
                    } else {
                        run.parent_run_id = None;
                        run.depth = 1;
                    }
                }

                // Compare all semantic fields (ignoring `updated_at`, which has not been bumped).
                let semantic_changed = is_new_run
                    || merged_provisional
                    || before_run.as_ref().is_none_or(|b| b != &run);
                if semantic_changed {
                    run.updated_at = now_ms;
                    db.save_agent_run(&run)?;
                    if prev_depth.is_some_and(|old| old != run.depth) || merged_provisional {
                        detached_roots.extend(db.refresh_descendant_depths(&run.id, run.depth)?);
                    }
                }

                let mut part_changed = false;
                if let Some((ref sw, swarm_changed)) = swarm {
                    sync_swarm_anchor_and_record_in_tx(
                        db,
                        msg,
                        sw,
                        swarm_changed || semantic_changed,
                        &mut synced_swarms,
                        now_ms,
                        &mut out,
                    )?;
                } else if sync_subagent_part_for_run(db, msg, &run)? {
                    out.msg_changed = true;
                    part_changed = true;
                }
                for detached_id in detached_roots {
                    if let Some(detached_run) = db.get_agent_run(&detached_id)?
                        && sync_subagent_part_for_run(db, msg, &detached_run)?
                    {
                        out.msg_changed = true;
                        part_changed = true;
                    }
                }
                if semantic_changed || part_changed {
                    out.touched_run_id = Some(run.id);
                }
            }
            AcpNormalizedEvent::AgentRunStep {
                run_key,
                step_id,
                kind,
                name,
                status,
                detail,
                raw_payload,
            } => {
                let (mut run, created_provisional) = ensure_provisional_run_in_tx(
                    db,
                    thread_id,
                    &msg.id,
                    acp_session_id,
                    &run_key,
                    now_ms,
                    next_id,
                )?;
                let item_name = {
                    let trimmed = name.trim();
                    (!trimmed.is_empty() && trimmed != "tool").then(|| trimmed.to_owned())
                };
                let item = AgentRunItemRecord {
                    run_id: run.id.clone(),
                    sequence: 0,
                    provider_item_id: Some(step_id),
                    kind,
                    role: None,
                    name: item_name,
                    status: Some(status),
                    text: None,
                    detail: detail.clone(),
                    payload: raw_payload,
                    created_at: now_ms,
                };
                let existing_item: Option<AgentRunItemRecord> =
                    if let Some(ref pid) = item.provider_item_id {
                        db.conn
                            .query_row(
                                "SELECT run_id, sequence, provider_item_id, kind, role, name, \
                                 status, text, detail, payload_json, created_at \
                                 FROM agent_run_items \
                                 WHERE run_id = ?1 AND provider_item_id = ?2",
                                params![run.id, pid],
                                |r| {
                                    let payload_str: String = r.get(9)?;
                                    let payload =
                                        serde_json::from_str(&payload_str).unwrap_or(Value::Null);
                                    Ok(AgentRunItemRecord {
                                        run_id: r.get(0)?,
                                        sequence: r.get::<_, i64>(1)?.max(0) as u64,
                                        provider_item_id: r.get(2)?,
                                        kind: r.get(3)?,
                                        role: r.get(4)?,
                                        name: r.get(5)?,
                                        status: r.get(6)?,
                                        text: r.get(7)?,
                                        detail: r.get(8)?,
                                        payload,
                                        created_at: r.get::<_, i64>(10)?.max(0) as u64,
                                    })
                                },
                            )
                            .optional()?
                    } else {
                        None
                    };
                let (saved_item, item_changed) = if let Some(ex_it) = existing_item {
                    let existing_terminal = ex_it
                        .status
                        .as_deref()
                        .is_some_and(|s| AgentRunStatus::from_str_lossy(s).is_terminal());
                    let incoming_terminal = item
                        .status
                        .as_deref()
                        .is_some_and(|s| AgentRunStatus::from_str_lossy(s).is_terminal());
                    let effective_status = if existing_terminal && !incoming_terminal {
                        ex_it.status.clone()
                    } else {
                        item.status.clone().or_else(|| ex_it.status.clone())
                    };
                    let effective_role = item.role.clone().or_else(|| ex_it.role.clone());
                    let effective_name = item.name.clone().or_else(|| ex_it.name.clone());
                    let effective_text = item.text.clone().or_else(|| ex_it.text.clone());
                    let effective_detail = item.detail.clone().or_else(|| ex_it.detail.clone());
                    let changed = ex_it.kind != item.kind
                        || ex_it.role != effective_role
                        || ex_it.name != effective_name
                        || ex_it.status != effective_status
                        || ex_it.text != effective_text
                        || ex_it.detail != effective_detail
                        || ex_it.payload != item.payload;
                    if changed {
                        (db.upsert_agent_run_item(&item)?, true)
                    } else {
                        (ex_it, false)
                    }
                } else {
                    (db.upsert_agent_run_item(&item)?, true)
                };

                let run_before = run.clone();
                run.step_count = db.count_agent_run_items(&run.id)?;
                run.has_transcript = true;
                if matches!(
                    run.visibility_tier,
                    SubagentVisibilityTier::Opaque | SubagentVisibilityTier::Coarse
                ) {
                    run.visibility_tier = SubagentVisibilityTier::StreamingSteps;
                }
                let effective_name = saved_item
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool");
                let effective_detail = saved_item.detail.as_deref().or(detail.as_deref());
                let active_label = match effective_detail {
                    Some(d) if !d.is_empty() && effective_name != "tool" => {
                        format!("{effective_name}: {d}")
                    }
                    Some(d) if !d.is_empty() => d.to_owned(),
                    _ => effective_name.to_owned(),
                };
                run.latest_activity = Some(truncate_bounded_chars(
                    &active_label,
                    MAX_SWARM_ACTIVITY_CHARS,
                ));
                let run_changed = created_provisional || run != run_before;
                if run_changed {
                    run.updated_at = now_ms;
                    db.save_agent_run(&run)?;
                }

                let step_mutated = item_changed || run_changed;
                let mut part_changed = false;
                if let Some(ref sid) = run.swarm_id
                    && let Some(sw) = db.get_swarm_group(sid)?
                {
                    sync_swarm_anchor_and_record_in_tx(
                        db,
                        msg,
                        &sw,
                        step_mutated,
                        &mut synced_swarms,
                        now_ms,
                        &mut out,
                    )?;
                } else if sync_subagent_part_for_run(db, msg, &run)? {
                    out.msg_changed = true;
                    part_changed = true;
                }
                if step_mutated || part_changed {
                    out.touched_run_id = Some(run.id);
                }
            }
        }
    }

    Ok(out)
}

/// Correlates an incoming child ACP permission request with its matching [`AgentRunRecord`],
/// transitioning the run to `WaitingPermission`, linking `pending_action_id`, and updating the
/// inline `Subagent` / `SwarmAnchor` projection on `msg`.
pub(crate) fn correlate_permission_to_agent_run_in_tx(
    db: Db<'_>,
    thread_id: &str,
    msg: &mut ChatMessage,
    correlation: &str,
    action_id: &str,
    now_ms: u64,
) -> Result<Option<(Option<String>, String)>> {
    let Some(mut run) = db
        .find_agent_run_by_correlation(thread_id, Some(&msg.id), correlation)?
        .or(db.find_agent_run_by_provider_session(thread_id, correlation)?)
    else {
        return Ok(None);
    };
    if run.status.is_terminal() {
        return Ok(None);
    }
    run.status = AgentRunStatus::WaitingPermission;
    run.pending_action_id = Some(action_id.to_owned());
    run.updated_at = now_ms;
    db.save_agent_run(&run)?;

    let _ = sync_run_part_in_msg(db, msg, &run)?;

    Ok(Some((run.swarm_id, run.id)))
}

/// Outcome of clearing a resolved `PendingAction` from its correlated `AgentRun`.
pub(crate) struct ClearedPermissionRun {
    pub thread_id: String,
    pub updated_msg: Option<ChatMessage>,
    pub swarm_id: Option<String>,
    pub run_id: String,
}

/// Clears `pending_action_id` and restores `WaitingPermission -> Running` on any [`AgentRunRecord`]
/// linked to `action_id` once `action.resolve` succeeds.
pub(crate) fn clear_permission_from_agent_run_in_tx(
    db: Db<'_>,
    action_id: &str,
    now_ms: u64,
) -> Result<Option<ClearedPermissionRun>> {
    let Some(mut run) = db.find_agent_run_by_pending_action(action_id)? else {
        return Ok(None);
    };
    run.pending_action_id = None;
    if run.status == AgentRunStatus::WaitingPermission {
        run.status = AgentRunStatus::Running;
    }
    run.updated_at = now_ms;
    db.save_agent_run(&run)?;

    let updated_msg = sync_run_inline_message_in_tx(db, &run, now_ms)?;

    Ok(Some(ClearedPermissionRun {
        thread_id: run.thread_id,
        updated_msg,
        swarm_id: run.swarm_id,
        run_id: run.id,
    }))
}

impl AppServer {
    /// Polls all threads with active ACP sessions or active swarm groups on server ticks.
    pub(crate) fn poll_active_swarm_observations(&self) -> Result<usize> {
        let thread_ids: std::collections::BTreeSet<String> = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let mut tids = std::collections::BTreeSet::new();
            for sess in db.list_acp_sessions(200)? {
                if sess.state.is_active()
                    && sess
                        .provider_session_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                {
                    tids.insert(sess.thread_id);
                }
            }
            for thread in db.list_chat_threads(false)? {
                if db
                    .list_swarm_groups_for_thread(&thread.id)?
                    .iter()
                    .any(|g| g.status.is_active())
                {
                    tids.insert(thread.id);
                }
            }
            tids
        };
        let mut total = 0usize;
        for tid in thread_ids {
            if let Ok(n) = self.poll_swarm_observations(&tid) {
                total = total.saturating_add(n);
            }
        }
        Ok(total)
    }

    /// Polls the configured read-only [`canban_runtimes::SwarmObservationSource`] for `thread_id`,
    /// reconciling swarm roster, plan steps, and incremental board messages into SQLite and
    /// refreshing the inline `ChatContentPart::SwarmAnchor`.
    pub fn poll_swarm_observations(&self, thread_id: &str) -> Result<usize> {
        let thread_id = bots::canonical_thread_id(thread_id);
        let now_ms = self.now_ms();
        let (sess_opt, existing_swarm) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let sess = db.latest_acp_session_for_thread(thread_id)?;
            let existing = if let Some(ref s) = sess
                && let Some(prov_id) = s
                    .provider_session_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
            {
                db.get_swarm_group_by_ref(thread_id, prov_id)?
            } else {
                None
            };
            (sess, existing)
        };
        let Some(sess) = sess_opt else {
            return Ok(0);
        };
        let Some(provider_session_id) = sess
            .provider_session_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(0);
        };
        let current_head = existing_swarm
            .as_ref()
            .map(|s| s.board_head_seq)
            .unwrap_or(0);

        let source = self.swarm_observation_source();
        let Some(observed) = source.observe_swarm(
            &sess.backend_kind,
            provider_session_id,
            current_head,
            now_ms,
        )?
        else {
            return Ok(0);
        };

        let has_live_session = self.acp_runtime.live_session_handle(thread_id).is_some();
        let session_dead = matches!(
            sess.state,
            canban_bots::AcpSessionState::Interrupted
                | canban_bots::AcpSessionState::Failed
                | canban_bots::AcpSessionState::Closed
        ) || (!sess.state.is_active() && !has_live_session);
        let existing_swarm_terminal = existing_swarm
            .as_ref()
            .is_some_and(|sw| sw.status.is_terminal());
        let disallow_active = session_dead || existing_swarm_terminal;

        let effective_swarm_status = if disallow_active && observed.status.is_active() {
            existing_swarm
                .as_ref()
                .map(|sw| sw.status)
                .unwrap_or(SwarmStatus::Cancelled)
        } else if observed.members.is_empty()
            && let Some(ref sw) = existing_swarm
        {
            // Preserve existing swarm status across transient torn `members.json` reads.
            sw.status
        } else {
            observed.status
        };

        let mut events = Vec::new();
        events.push(AcpNormalizedEvent::SwarmUpsert {
            swarm_ref: observed.swarm_ref.clone(),
            title: (!observed.title.trim().is_empty()).then(|| observed.title.clone()),
            status: effective_swarm_status,
            plan_steps: observed.plan_steps.clone(),
        });
        for member in &observed.members {
            let key = format!("{}:{}", observed.swarm_ref, member.name);
            let effective_member_status = if disallow_active && member.status.is_active() {
                AgentRunStatus::Stopped
            } else {
                member.status
            };
            events.push(AcpNormalizedEvent::AgentRunUpsert {
                key,
                parent_key: None,
                swarm_ref: Some(observed.swarm_ref.clone()),
                origin: AgentRunOrigin::SwarmWorker,
                role: member.role.clone().or_else(|| Some(member.name.clone())),
                roster_name: Some(member.name.clone()),
                model: member.model.clone(),
                status: effective_member_status,
                task: member.task.clone(),
                latest_activity: member.latest_activity.clone(),
                summary: None,
                error: member.error.clone(),
                child_session_id: member.child_session_id.clone(),
                target_thread_id: None,
                workspace_path: member.workspace_path.clone(),
                workspace_mode: member.workspace_mode.clone(),
                depth: Some(1),
                visibility_tier: if member.has_transcript || member.child_session_id.is_some() {
                    SubagentVisibilityTier::FullTranscript
                } else {
                    SubagentVisibilityTier::Coarse
                },
            });
        }
        for bm in &observed.board_messages {
            events.push(AcpNormalizedEvent::SwarmBoardPost {
                swarm_ref: observed.swarm_ref.clone(),
                seq: bm.seq,
                sender: bm.sender.clone(),
                kind: bm.kind.clone(),
                mentions: bm.mentions.clone(),
                text: bm.text.clone(),
                timestamp_ms: bm.created_at,
            });
        }

        let count = events.len();
        let observed_swarm_ref = observed.swarm_ref.clone();
        let mut next_id = || self.next_id();
        let (updated_msg, apply_res, snapshot_changed) =
            self.store.lock().unwrap().write_silent(|db| {
                let existing_anchor_msg = db
                    .get_swarm_group_by_ref(thread_id, &observed_swarm_ref)?
                    .and_then(|sw| db.get_chat_message(&sw.message_id).ok().flatten());
                let mut target_msg = if let Some(anchor_msg) = existing_anchor_msg {
                    anchor_msg
                } else {
                    let recent = db.list_recent_chat_messages(thread_id, 20)?;
                    let Some(m) = recent
                        .into_iter()
                        .rev()
                        .find(|m| m.sender_kind != canban_bots::ChatSenderKind::User)
                    else {
                        return Ok((None, OrchestrationApplyResult::default(), false));
                    };
                    m
                };
                let badge_before = db.thread_orchestration_badge(thread_id)?;
                let last_msg_before = db.list_recent_chat_messages(thread_id, 1)?.pop();
                let preview_before = last_msg_before.as_ref().and_then(|m| m.preview_text(140));

                let res = apply_normalized_events_in_tx(
                    db,
                    thread_id,
                    &mut target_msg,
                    Some(&sess.id),
                    events,
                    now_ms,
                    &mut next_id,
                )?;
                let saved_msg = if res.msg_changed {
                    target_msg.updated_at = now_ms;
                    db.update_chat_message(&target_msg)?;
                    Some(target_msg)
                } else {
                    None
                };

                let any_change = res.msg_changed
                    || !res.extra_updated_messages.is_empty()
                    || res.touched_swarm_id.is_some()
                    || res.touched_run_id.is_some();
                let snapshot_changed = if any_change {
                    let badge_after = db.thread_orchestration_badge(thread_id)?;
                    let preview_after = if let Some(ref m) = saved_msg
                        && last_msg_before.as_ref().is_some_and(|lm| lm.id == m.id)
                    {
                        m.preview_text(140)
                    } else if let Some(extra) = res
                        .extra_updated_messages
                        .iter()
                        .find(|m| last_msg_before.as_ref().is_some_and(|lm| lm.id == m.id))
                    {
                        extra.preview_text(140)
                    } else {
                        preview_before.clone()
                    };
                    badge_after != badge_before || preview_after != preview_before
                } else {
                    false
                };
                Ok((saved_msg, res, snapshot_changed))
            })?;

        let any_change = updated_msg.is_some()
            || !apply_res.extra_updated_messages.is_empty()
            || apply_res.touched_swarm_id.is_some()
            || apply_res.touched_run_id.is_some();
        if !any_change {
            return Ok(0);
        }

        if let Some(msg) = updated_msg {
            self.emit_chat_delta(thread_id, &msg);
        }
        for extra_msg in &apply_res.extra_updated_messages {
            self.emit_chat_delta(thread_id, extra_msg);
        }
        if apply_res.touched_swarm_id.is_some() || apply_res.touched_run_id.is_some() {
            self.emit_orchestration_delta(
                thread_id,
                apply_res.touched_swarm_id,
                apply_res.touched_run_id,
                apply_res.board_head_seq,
            );
        }
        if snapshot_changed {
            self.emit("chat", None);
        }
        Ok(count)
    }

    // --- On-Demand Paginated Orchestration RPCs ---

    pub(crate) fn agent_runs_list_rpc(&self, p: Value) -> Result<Value> {
        let raw_tid = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("thread_id is required")?;
        let thread_id = bots::canonical_thread_id(raw_tid);
        let message_id = p
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let swarm_id = p
            .get("swarm_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let include_nested = p
            .get("include_nested")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let runs = {
            let store = self.store.lock().unwrap();
            store
                .db()
                .list_agent_runs(thread_id, message_id, swarm_id, include_nested)?
        };
        Ok(json!({ "runs": runs }))
    }

    pub(crate) fn agent_run_transcript_rpc(&self, p: Value) -> Result<Value> {
        match self.prepare_agent_run_transcript(p)? {
            TranscriptPrep::Ready(resp) => Ok(resp),
            TranscriptPrep::LiveFetch {
                run,
                session,
                child_session_id,
                cursor,
                limit,
            } => {
                let fetched = self.block_on_acp(async move {
                    session
                        .fetch_child_transcript(&child_session_id, cursor.as_deref(), limit)
                        .await
                });
                Self::finish_agent_run_transcript(*run, fetched)
            }
        }
    }

    pub(crate) async fn agent_run_transcript_rpc_async(&self, p: Value) -> Result<Value> {
        match self.prepare_agent_run_transcript(p)? {
            TranscriptPrep::Ready(resp) => Ok(resp),
            TranscriptPrep::LiveFetch {
                run,
                session,
                child_session_id,
                cursor,
                limit,
            } => {
                let fetched = session
                    .fetch_child_transcript(&child_session_id, cursor.as_deref(), limit)
                    .await;
                Self::finish_agent_run_transcript(*run, fetched)
            }
        }
    }

    fn prepare_agent_run_transcript(&self, p: Value) -> Result<TranscriptPrep> {
        let raw_tid = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("thread_id is required")?;
        let thread_id = bots::canonical_thread_id(raw_tid);
        let run_id = p
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("run_id is required")?;
        let before_sequence = p.get("before_sequence").and_then(Value::as_u64);
        let after_sequence = p.get("after_sequence").and_then(Value::as_u64);
        let explicit_cursor = p
            .get("cursor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let limit = p
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(50)
            .clamp(1, 200);

        let (run, local_items, local_has_more, sess_opt) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let run = db
                .get_agent_run(run_id)?
                .filter(|r| r.thread_id == thread_id)
                .with_context(|| format!("AgentRun not found: {run_id}"))?;
            let (items, has_more) =
                db.list_agent_run_items_page(&run.id, before_sequence, after_sequence, limit)?;
            let sess = db.latest_acp_session_for_thread(thread_id)?;
            (run, items, has_more, sess)
        };

        // Bot delegations redirect to `chat.messages.list` on `target_thread_id`.
        if run.origin == AgentRunOrigin::BotDelegation && run.target_thread_id.is_some() {
            let items: Vec<ChildTranscriptItem> = local_items.into_iter().map(Into::into).collect();
            return Ok(TranscriptPrep::Ready(json!({
                "run": run,
                "items": items,
                "has_more": local_has_more,
                "source": "bot_thread",
                "target_thread_id": run.target_thread_id,
            })));
        }

        let prefer_live = p
            .get("prefer_live")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // If local DB already has items for this query (and caller didn't explicitly ask for live),
        // return them directly.
        if !prefer_live && !local_items.is_empty() {
            let items: Vec<ChildTranscriptItem> = local_items.into_iter().map(Into::into).collect();
            return Ok(TranscriptPrep::Ready(json!({
                "run": run,
                "items": items,
                "has_more": local_has_more,
                "source": "local_db",
            })));
        }

        // On local cache miss or `prefer_live` with a child session ID, try the read-only
        // SwarmObservationSource first, then fall back to live `StructuredSession::fetch_child_transcript`.
        if let Some(child_session_id) = run
            .provider_session_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            if let Some(ref sess) = sess_opt
                && let Some(ref parent_prov_id) = sess.provider_session_id
                && let Ok(Some(page)) = self.swarm_observation_source().read_worker_transcript(
                    &canban_runtimes::WorkerTranscriptQuery::new(
                        &sess.backend_kind,
                        parent_prov_id,
                        child_session_id,
                        limit,
                        self.now_ms(),
                    )
                    .after(after_sequence)
                    .before(before_sequence),
                )
            {
                return Ok(TranscriptPrep::Ready(json!({
                    "run": run,
                    "items": page.items,
                    "has_more": page.has_more,
                    "source": "provider_live",
                })));
            }

            if let Some(session) = self.acp_runtime.live_session_handle(thread_id) {
                let child_session_id = child_session_id.to_owned();
                let cursor = explicit_cursor
                    .or_else(|| before_sequence.map(|s| format!("before:{s}")))
                    .or_else(|| after_sequence.map(|s| format!("after:{s}")));
                return Ok(TranscriptPrep::LiveFetch {
                    run: Box::new(run),
                    session,
                    child_session_id,
                    cursor,
                    limit,
                });
            }
        }

        Ok(TranscriptPrep::Ready(json!({
            "run": run,
            "items": Vec::<ChildTranscriptItem>::new(),
            "has_more": false,
            "source": "local_db",
        })))
    }

    fn finish_agent_run_transcript(
        run: AgentRunRecord,
        fetched: Result<canban_acp::ChildTranscriptPage>,
    ) -> Result<Value> {
        match fetched {
            Ok(page) => Ok(json!({
                "run": run,
                "items": page.items,
                "has_more": page.has_more,
                "next_cursor": page.next_cursor,
                "source": "provider_live",
            })),
            Err(err) if is_unsupported_capability(&err) => Ok(json!({
                "run": run,
                "items": Vec::<ChildTranscriptItem>::new(),
                "has_more": false,
                "source": "local_db",
            })),
            Err(err) => Err(err),
        }
    }

    pub(crate) fn swarm_list_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(bots::canonical_thread_id);
        let include_completed = p
            .get("include_completed")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let limit = p
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(50)
            .clamp(1, 100);

        if let Some(tid) = thread_id {
            let _ = self.poll_swarm_observations(tid);
        }

        let swarms = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            if let Some(tid) = thread_id {
                let mut list = db.list_swarm_groups_for_thread(tid)?;
                if !include_completed {
                    list.retain(|s| s.status.is_active());
                }
                list.sort_by(|a, b| {
                    (!a.status.is_active())
                        .cmp(&!b.status.is_active())
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                        .then_with(|| a.id.cmp(&b.id))
                });
                list.truncate(limit);
                list
            } else {
                db.list_swarm_groups(include_completed, limit)?
            }
        };
        Ok(json!({ "swarms": swarms }))
    }

    pub(crate) fn swarm_get_rpc(&self, p: Value) -> Result<Value> {
        let raw_tid = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("thread_id is required")?;
        let thread_id = bots::canonical_thread_id(raw_tid);
        let swarm_id = p
            .get("swarm_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("swarm_id is required")?;

        // Refresh sidecar swarm roster/plan/board on demand (ignoring transient torn reads).
        let _ = self.poll_swarm_observations(thread_id);

        let (swarm, roster) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let swarm = db
                .get_swarm_group(swarm_id)?
                .filter(|s| s.thread_id == thread_id)
                .with_context(|| format!("Swarm not found: {swarm_id}"))?;
            let roster = db.list_agent_runs(thread_id, None, Some(&swarm.id), true)?;
            (swarm, roster)
        };
        let plan_steps = swarm.plan_steps.clone();
        let board_head_seq = swarm.board_head_seq;
        Ok(json!({
            "swarm": swarm,
            "roster": roster,
            "plan_steps": plan_steps,
            "board_head_seq": board_head_seq,
        }))
    }

    pub(crate) fn swarm_board_list_rpc(&self, p: Value) -> Result<Value> {
        let raw_tid = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("thread_id is required")?;
        let thread_id = bots::canonical_thread_id(raw_tid);
        let swarm_id = p
            .get("swarm_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("swarm_id is required")?;
        let before_seq = p.get("before_seq").and_then(Value::as_u64);
        let after_seq = p.get("after_seq").and_then(Value::as_u64);
        let limit = p
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(50)
            .clamp(1, 200);

        // Refresh incremental board tail from sidecar on demand (ignoring transient torn reads).
        let _ = self.poll_swarm_observations(thread_id);

        let (messages, head_seq, has_more) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let _swarm = db
                .get_swarm_group(swarm_id)?
                .filter(|s| s.thread_id == thread_id)
                .with_context(|| format!("Swarm not found: {swarm_id}"))?;
            db.list_swarm_board_messages_page(swarm_id, before_seq, after_seq, limit)?
        };
        Ok(json!({
            "messages": messages,
            "head_seq": head_seq,
            "has_more": has_more,
        }))
    }

    pub(crate) fn agent_run_control_rpc(&self, p: Value) -> Result<Value> {
        match self.prepare_agent_run_control(p)? {
            ControlPrep::Cached(resp) => Ok(resp),
            ControlPrep::NoopTerminal {
                thread_id,
                run_id,
                action,
                op_key,
                fingerprint,
                _guard,
            } => {
                self.finish_terminal_control_noop(&thread_id, &run_id, action, op_key, fingerprint)
            }
            ControlPrep::Execute {
                thread_id,
                run_id,
                action,
                client_request_key,
                op_key,
                fingerprint,
                session,
                child_session_id,
                _guard,
            } => {
                let control_meta = build_control_meta(&thread_id, client_request_key.as_deref());
                let action_clone = action.clone();
                let provider_result = self.block_on_acp(async move {
                    session
                        .control_child_with_meta(&child_session_id, action_clone, control_meta)
                        .await
                })?;
                self.finish_agent_run_control(
                    &thread_id,
                    &run_id,
                    action,
                    op_key,
                    fingerprint,
                    provider_result,
                )
            }
        }
    }

    pub(crate) async fn agent_run_control_rpc_async(&self, p: Value) -> Result<Value> {
        match self.prepare_agent_run_control(p)? {
            ControlPrep::Cached(resp) => Ok(resp),
            ControlPrep::NoopTerminal {
                thread_id,
                run_id,
                action,
                op_key,
                fingerprint,
                _guard,
            } => {
                self.finish_terminal_control_noop(&thread_id, &run_id, action, op_key, fingerprint)
            }
            ControlPrep::Execute {
                thread_id,
                run_id,
                action,
                client_request_key,
                op_key,
                fingerprint,
                session,
                child_session_id,
                _guard,
            } => {
                let control_meta = build_control_meta(&thread_id, client_request_key.as_deref());
                let provider_result = session
                    .control_child_with_meta(&child_session_id, action.clone(), control_meta)
                    .await?;
                self.finish_agent_run_control(
                    &thread_id,
                    &run_id,
                    action,
                    op_key,
                    fingerprint,
                    provider_result,
                )
            }
        }
    }

    fn acquire_control_guard(
        &self,
        run_id: &str,
        op_key: Option<&str>,
        fingerprint: &str,
    ) -> Result<ControlOpGuard> {
        let run_guard_key = format!("run:{run_id}");
        let mut map = self.in_flight_control_ops.lock().unwrap();
        if let Some(key) = op_key
            && let Some(existing_fp) = map.get(key)
        {
            if existing_fp != fingerprint {
                bail!(
                    "request_key_conflict: client_request_key already in flight with different parameters"
                );
            }
            bail!("Control operation for this client_request_key is already in flight");
        }
        if map.contains_key(&run_guard_key) {
            bail!("Another control operation is already in flight for AgentRun '{run_id}'");
        }
        let mut keys = Vec::with_capacity(2);
        map.insert(run_guard_key.clone(), fingerprint.to_owned());
        keys.push(run_guard_key);
        if let Some(key) = op_key {
            map.insert(key.to_owned(), fingerprint.to_owned());
            keys.push(key.to_owned());
        }
        Ok(ControlOpGuard {
            table: Arc::clone(&self.in_flight_control_ops),
            keys,
        })
    }

    fn prepare_agent_run_control(&self, p: Value) -> Result<ControlPrep> {
        let raw_tid = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("thread_id is required")?;
        let thread_id = bots::canonical_thread_id(raw_tid).to_owned();
        let run_id = p
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("run_id is required")?
            .to_owned();
        let action_raw = p
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("action is required (steer | interrupt | cancel | resume)")?;
        let text = p
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let client_request_key = p
            .get("client_request_key")
            .or_else(|| p.get("request_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let action = match action_raw.to_ascii_lowercase().as_str() {
            "steer" => {
                let msg = text.context("text is required for steer action")?;
                AgentRunControlAction::Steer { text: msg }
            }
            "interrupt" => AgentRunControlAction::Interrupt,
            "cancel" => AgentRunControlAction::Cancel,
            "resume" => AgentRunControlAction::Resume { text },
            other => bail!("Invalid agent.run.control action: {other}"),
        };

        let op_key = client_request_key
            .as_deref()
            .map(|k| format!("agent.run.control:{k}"));
        let fingerprint = canban_context::digest(&serde_json::to_vec(&json!([
            "agent.run.control",
            thread_id,
            run_id,
            &action
        ]))?);

        // Acquire in-flight guard BEFORE checking cache / calling provider so two concurrent
        // calls with the same `client_request_key` or targeting the same `run_id` never race
        // across `.await` or double-fire provider control RPCs.
        let guard = self.acquire_control_guard(&run_id, op_key.as_deref(), &fingerprint)?;

        // Idempotent replay check before touching runtime or DB.
        if let Some(ref key) = op_key {
            let store = self.store.lock().unwrap();
            if let Some(cached) = Self::lookup_cached_operation(store.db(), key, &fingerprint)? {
                return Ok(ControlPrep::Cached(cached));
            }
        }

        let (run, backend_kind) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let run = db
                .get_agent_run(&run_id)?
                .filter(|r| r.thread_id == thread_id)
                .with_context(|| format!("AgentRun not found: {run_id}"))?;
            let backend_kind = if let Some(ref sid) = run.acp_session_id {
                db.get_acp_session(sid)?.map(|s| s.backend_kind)
            } else {
                db.latest_acp_session_for_thread(&thread_id)?
                    .map(|s| s.backend_kind)
            }
            .unwrap_or_default();
            (run, backend_kind)
        };

        // Capability gate based on RuntimeOrchestrationCaps.
        let caps = RuntimeOrchestrationCaps::for_catalog_id(&backend_kind);
        let supported = match &action {
            AgentRunControlAction::Steer { .. } => caps.interactive_control.steer,
            AgentRunControlAction::Interrupt => caps.interactive_control.interrupt,
            AgentRunControlAction::Cancel => caps.interactive_control.kill,
            AgentRunControlAction::Resume { .. } => caps.interactive_control.resume,
        };
        if !supported {
            return Err(canban_acp::UnsupportedCapabilityError::new(format!(
                "agent.run.control({}) on backend '{}'",
                action.kind_str(),
                backend_kind
            ))
            .into());
        }

        let child_session_id = run
            .provider_session_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                canban_acp::UnsupportedCapabilityError::new(
                    "agent.run.control requires an addressable child_session_id",
                )
            })?;

        // Enforce terminal/generation immutability and reject redundant `Resume` on active runs
        // before invoking provider control RPCs.
        if matches!(action, AgentRunControlAction::Resume { .. })
            && run.status == AgentRunStatus::Running
        {
            bail!(
                "AgentRun '{}' is already running; use steer instead of resume",
                run.id
            );
        }
        if run.status.is_terminal() {
            match &action {
                AgentRunControlAction::Steer { .. } => {
                    bail!(
                        "Cannot steer terminal AgentRun '{}' (status: {}); resume it first",
                        run.id,
                        run.status.as_str()
                    );
                }
                AgentRunControlAction::Interrupt | AgentRunControlAction::Cancel => {
                    return Ok(ControlPrep::NoopTerminal {
                        thread_id,
                        run_id,
                        action,
                        op_key,
                        fingerprint,
                        _guard: guard,
                    });
                }
                AgentRunControlAction::Resume { .. } => {}
            }
        }

        let session = self
            .acp_runtime
            .live_session_handle(&thread_id)
            .context("No active live agent session for thread")?;
        Ok(ControlPrep::Execute {
            thread_id,
            run_id,
            action,
            client_request_key,
            op_key,
            fingerprint,
            session,
            child_session_id,
            _guard: guard,
        })
    }

    fn finish_terminal_control_noop(
        &self,
        thread_id: &str,
        run_id: &str,
        action: AgentRunControlAction,
        op_key: Option<String>,
        fingerprint: String,
    ) -> Result<Value> {
        self.store.lock().unwrap().write_topic("chat", |db| {
            if let Some(ref key) = op_key
                && let Some(cached) = Self::lookup_cached_operation(db, key, &fingerprint)?
            {
                return Ok(cached);
            }
            let run = db
                .get_agent_run(run_id)?
                .filter(|r| r.thread_id == thread_id)
                .with_context(|| format!("AgentRun not found: {run_id}"))?;
            let response = build_control_response(&run, &action, Value::Null, true);
            save_cached_operation(db, op_key.as_deref(), &fingerprint, &response)?;
            Ok(response)
        })
    }

    fn finish_agent_run_control(
        &self,
        thread_id: &str,
        run_id: &str,
        action: AgentRunControlAction,
        op_key: Option<String>,
        fingerprint: String,
        provider_result: Value,
    ) -> Result<Value> {
        let now_ms = self.now_ms();
        let (response, updated_msg, delta_info) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                // Re-check cached operation inside the write transaction to guarantee strict
                // idempotency and never overwrite a conflicting fingerprint.
                if let Some(ref key) = op_key
                    && let Some(cached) = Self::lookup_cached_operation(db, key, &fingerprint)?
                {
                    return Ok((cached, None, None));
                }

                // Reload fresh `AgentRunRecord` inside the write transaction so concurrent
                // streaming updates (`step_count`, `latest_activity`, `summary`, terminal state)
                // that landed while awaiting `control_child` are never clobbered.
                let mut run = db
                    .get_agent_run(run_id)?
                    .filter(|r| r.thread_id == thread_id)
                    .with_context(|| format!("AgentRun not found: {run_id}"))?;

                let mut mutated = false;
                let mut noop = false;
                match &action {
                    AgentRunControlAction::Cancel | AgentRunControlAction::Interrupt => {
                        if run.status.is_terminal() {
                            noop = true;
                        } else {
                            run.status = AgentRunStatus::Cancelled;
                            run.pending_action_id = None;
                            if run.finished_at.is_none() {
                                run.finished_at = Some(now_ms.max(run.started_at));
                            }
                            run.updated_at = now_ms;
                            mutated = true;
                        }
                    }
                    AgentRunControlAction::Resume { .. } => {
                        if run.status == AgentRunStatus::Running {
                            noop = true;
                        } else {
                            run.generation = run.generation.saturating_add(1);
                            run.status = AgentRunStatus::Running;
                            run.finished_at = None;
                            run.error = None;
                            run.updated_at = now_ms;
                            mutated = true;
                        }
                    }
                    AgentRunControlAction::Steer { .. } => {
                        if run.status.is_terminal() {
                            noop = true;
                        } else {
                            run.updated_at = now_ms;
                            mutated = true;
                        }
                    }
                }

                let updated_msg = if mutated {
                    db.save_agent_run(&run)?;
                    sync_run_inline_message_in_tx(db, &run, now_ms)?
                } else {
                    None
                };

                let response = build_control_response(&run, &action, provider_result, noop);
                save_cached_operation(db, op_key.as_deref(), &fingerprint, &response)?;

                let delta_info = mutated.then(|| (run.swarm_id.clone(), run.id.clone()));
                Ok((response, updated_msg, delta_info))
            })?;

        if let Some(msg) = updated_msg {
            self.emit_chat_delta(thread_id, &msg);
        }
        if let Some((swarm_id, rid)) = delta_info {
            self.emit_orchestration_delta(thread_id, swarm_id, Some(rid), None);
        }

        Ok(response)
    }

    pub(crate) fn block_on_acp<F, T>(&self, fut: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                return tokio::task::block_in_place(|| handle.block_on(fut));
            }
            // Never spawn and `.join()` a separate thread when already on a single-threaded
            // Tokio runtime: the live ACP session's reader/writer tasks run on this thread and
            // blocking it would deadlock permanently.
            bail!(
                "Live agent session RPC cannot block synchronously on a CurrentThread Tokio runtime; use async dispatch"
            );
        }
        if let Some(handle) = self.workers.runtime_handle.lock().unwrap().clone() {
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                return handle.block_on(fut);
            }
            bail!(
                "Live agent session RPC cannot block synchronously when AppServer runs on a CurrentThread Tokio runtime; use async dispatch"
            );
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(fut)
    }
}

struct ControlOpGuard {
    table: Arc<Mutex<std::collections::BTreeMap<String, String>>>,
    keys: Vec<String>,
}

impl Drop for ControlOpGuard {
    fn drop(&mut self) {
        let mut map = self.table.lock().unwrap();
        for key in &self.keys {
            map.remove(key);
        }
    }
}

enum TranscriptPrep {
    Ready(Value),
    LiveFetch {
        run: Box<AgentRunRecord>,
        session: Arc<dyn canban_acp::StructuredSession>,
        child_session_id: String,
        cursor: Option<String>,
        limit: usize,
    },
}

enum ControlPrep {
    Cached(Value),
    NoopTerminal {
        thread_id: String,
        run_id: String,
        action: AgentRunControlAction,
        op_key: Option<String>,
        fingerprint: String,
        _guard: ControlOpGuard,
    },
    Execute {
        thread_id: String,
        run_id: String,
        action: AgentRunControlAction,
        client_request_key: Option<String>,
        op_key: Option<String>,
        fingerprint: String,
        session: Arc<dyn canban_acp::StructuredSession>,
        child_session_id: String,
        _guard: ControlOpGuard,
    },
}
