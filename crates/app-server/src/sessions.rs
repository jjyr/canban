use super::*;

pub(super) fn conversation(
    db: Db<'_>,
    card: &Card,
    profile: &RuntimeConfig,
    now_ms: u64,
) -> Result<Conversation> {
    let key = Conversation::key(&card.id, &profile.id);
    if let Ok(old) = db.get::<Conversation>(&key) {
        return Ok(old);
    }
    let item = Conversation {
        id: key,
        project_id: card.project_id.clone(),
        card_id: card.id.clone(),
        profile_id: profile.id.clone(),
        provider: profile.command_name(),
        provider_session_id: None,
        created_at: now_ms,
    };
    db.save(&item)?;
    db.agent_terminal(&item)?;
    Ok(item)
}

/// Look up a persisted `Bot` by `id` or `slug` (supporting leading `@` and canonical aliases).
pub(super) fn find_bot_by_target(db: Db<'_>, target: &str) -> Result<Option<Bot>> {
    let clean = target.trim().trim_start_matches('@');
    if clean.is_empty() {
        return Ok(None);
    }
    let cbid = crate::bots::canonical_bot_id(clean);
    if let Some(bot) = db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?) {
        return Ok(Some(bot));
    }
    if cbid != clean
        && let Some(bot) = db.get_bot(clean)?.or(db.get_bot_by_slug(clean)?)
    {
        return Ok(Some(bot));
    }
    Ok(None)
}

/// Scan prose for standalone enabled `@<bot.slug>` / `@<bot.id>` mentions,
/// preserving Markdown code/quote/email exclusions and deduplicating by Bot ID.
pub(super) fn addressed_bots(db: Db<'_>, body: &str) -> Vec<Bot> {
    let bots = db.list_bots().unwrap_or_default();
    let mut candidates = Vec::new();
    for bot in bots.iter().filter(|b| b.enabled) {
        for alias in [bot.slug.as_str(), bot.id.as_str()] {
            let trimmed = alias.trim();
            if !trimmed.is_empty() && !candidates.iter().any(|c: &RuntimeConfig| c.id == trimmed) {
                candidates.push(RuntimeConfig {
                    id: trimmed.to_owned(),
                    enabled: true,
                    ..Default::default()
                });
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let raw = canban_runtimes::addressed(body, &candidates);
    let mut out: Vec<Bot> = Vec::with_capacity(raw.len());
    for token in raw {
        if let Some(bot) = bots
            .iter()
            .find(|b| b.enabled && (b.slug.trim() == token || b.id.trim() == token))
            && !out.iter().any(|existing| existing.id == bot.id)
        {
            out.push(bot.clone());
        }
    }
    out
}

/// Collect all valid workflow Bot target IDs (enabled Bot slugs and IDs).
pub(super) fn valid_bot_ids(db: Option<Db<'_>>) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(db) = db
        && let Ok(bots) = db.list_bots()
    {
        for bot in bots.into_iter().filter(|b| b.enabled) {
            for alias in [bot.slug, bot.id] {
                let trimmed = alias.trim();
                if !trimmed.is_empty() && !ids.iter().any(|existing: &String| existing == trimmed) {
                    ids.push(trimmed.to_owned());
                }
            }
        }
    }
    ids
}

/// Collect all valid workflow direct Runtime IDs (excluding legacy role identities).
pub(super) fn valid_runtime_ids(config: &Config) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for rt in &config.runtimes {
        if !rt.is_identity() && !ids.iter().any(|existing| existing == &rt.id) {
            ids.push(rt.id.clone());
        }
    }
    ids
}

/// Collect `(valid_bot_ids, valid_runtime_ids)` for workflow validation and instantiation.
pub(super) fn valid_bot_and_runtime_ids(
    db: Option<Db<'_>>,
    config: &Config,
) -> (Vec<String>, Vec<String>) {
    (valid_bot_ids(db), valid_runtime_ids(config))
}

impl AppServer {
    pub(super) fn open_agent(&self, p: Value) -> Result<Value> {
        struct OpenAgentTurnDispatch {
            bot_id: Option<String>,
            profile_id: Option<String>,
            thread_id: String,
            saved_msg: ChatMessage,
            prompt_text: String,
            cwd: Option<String>,
            card_id: Option<String>,
            source_trust: SourceTrust,
        }
        let now_ms = self.now_ms();
        let mut turn_dispatch: Option<OpenAgentTurnDispatch> = None;
        let force_new_context = p["fresh"] == true;

        let mut res = self.mutate("agent.open", &p, |db| {
            let has_card_ref = p
                .get("card_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
                || p.get("card_number").and_then(Value::as_u64).is_some();
            let card = if has_card_ref {
                let c = super::resolve_card(db, &p)?;
                ensure!(
                    c.archived_at.is_none(),
                    "Restore this Card before opening its Agent"
                );
                Some(c)
            } else {
                None
            };
            let project_id = card.as_ref().map(|c| c.project_id.clone()).or_else(|| {
                p.get("project_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
            let explicit_bot_id = p
                .get("bot_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(|s| s.trim_start_matches('@'))
                .filter(|s| !s.is_empty());
            let explicit_runtime_id = p
                .get("runtime_id")
                .or_else(|| p.get("profile_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .map(|s| s.trim_start_matches('@'))
                .filter(|s| !s.is_empty());
            let (resolved_bot_id, resolved_profile_id, thread_id) = if let Some(ref c) = card {
                let card_thread_id = format!("thread:card:{}", c.id);
                let (bid, pid) = if let Some(bot_raw) = explicit_bot_id {
                    let bot = find_bot_by_target(db, bot_raw)?
                        .with_context(|| format!("Bot not found: {bot_raw}"))?;
                    ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                    (Some(bot.id), None)
                } else if let Some(rt_raw) = explicit_runtime_id {
                    if let Some(bot) = find_bot_by_target(db, rt_raw)? {
                        ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                        (Some(bot.id), None)
                    } else if canban_types::is_legacy_role_id(rt_raw) {
                        (None, None)
                    } else {
                        if let Some(disabled_rt) = self
                            .config()
                            .runtimes
                            .iter()
                            .find(|r| r.id == rt_raw && !r.is_identity() && !r.enabled)
                        {
                            anyhow::bail!("Runtime '{}' is disabled", disabled_rt.id);
                        }
                        (None, Some(rt_raw.to_owned()))
                    }
                } else {
                    (None, None)
                };
                if db.get_chat_thread(&card_thread_id)?.is_none() {
                    let created = canban_bots::ChatThread {
                        id: card_thread_id.clone(),
                        owner: canban_bots::ThreadOwner::Resource(canban_bots::ResourceRef::new(
                            "card",
                            c.id.clone(),
                            Some(c.project_id.clone()),
                        )),
                        scope_id: Some(c.project_id.clone()),
                        bot_id: None,
                        title: c.title.clone(),
                        acp_agent: None,
                        acp_model: None,
                        reasoning_effort: None,
                        orchestrator: None,
                        pinned: false,
                        last_message_at: now_ms,
                        last_sequence: 0,
                        archived: false,
                        external_channel: None,
                        selected_worktree_path: None,
                        created_at: now_ms,
                    };
                    db.save_chat_thread(&created)?;
                }
                (bid, pid, card_thread_id)
            } else {
                let (bot, thread) = crate::workflow::resolve_bot_and_thread(
                    db,
                    explicit_bot_id,
                    project_id.as_deref(),
                    now_ms,
                )?;
                if explicit_bot_id.is_none()
                    && let Some(rt_raw) =
                        explicit_runtime_id.filter(|raw| !canban_types::is_legacy_role_id(raw))
                {
                    if let Some(disabled_rt) = self
                        .config()
                        .runtimes
                        .iter()
                        .find(|r| r.id == rt_raw && !r.is_identity() && !r.enabled)
                    {
                        anyhow::bail!("Runtime '{}' is disabled", disabled_rt.id);
                    }
                    (None, Some(rt_raw.to_owned()), thread.id)
                } else {
                    (Some(bot.id), None, thread.id)
                }
            };

            let prompt_text = p
                .get("prompt")
                .or_else(|| p.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let Some(prompt) = prompt_text {
                let client_request_key = p
                    .get("request_key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|k| format!("agent_open:{k}"));
                let msg = ChatMessage {
                    id: format!("msg-{}", self.next_id()),
                    thread_id: thread_id.clone(),
                    sequence: 0,
                    client_request_key,
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".to_owned(),
                    profile_id: resolved_profile_id.clone(),
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: prompt.clone(),
                    }],
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                let (saved_msg, created) = db.append_chat_message(&msg)?;
                if created {
                    let _ = db.mark_chat_read(&thread_id, saved_msg.sequence, now_ms);
                    let cwd = card.as_ref().and_then(|c| {
                        c.worktree
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| {
                                c.workspace
                                    .as_ref()
                                    .map(|w| w.path.as_str())
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .map(str::to_owned)
                    });
                    let source_trust = crate::workflow::resolve_effective_source_trust(
                        p.get("source_trust").and_then(Value::as_str),
                        card.as_ref(),
                    );
                    turn_dispatch = Some(OpenAgentTurnDispatch {
                        bot_id: resolved_bot_id.clone(),
                        profile_id: resolved_profile_id.clone(),
                        thread_id: thread_id.clone(),
                        saved_msg,
                        prompt_text: prompt,
                        cwd,
                        card_id: card.as_ref().map(|c| c.id.clone()),
                        source_trust,
                    });
                }
            }

            Ok(json!({
                "ok": true,
                "bot_id": resolved_bot_id,
                "profile_id": resolved_profile_id,
                "thread_id": thread_id,
                "routed_to_bot": true,
            }))
        })?;

        if let Some(dispatch) = turn_dispatch {
            self.emit_chat_delta(&dispatch.thread_id, &dispatch.saved_msg);
            self.emit("chat", None);
            if let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade)
                && let Some(assistant_msg_id) =
                    server_arc.spawn_session_turn(crate::acp_runtime::SessionTurnRequest {
                        thread_id: dispatch.thread_id,
                        prompt_text: dispatch.prompt_text,
                        prompt_blocks: Vec::new(),
                        bot_id: dispatch.bot_id,
                        profile_id: dispatch.profile_id,
                        cwd: dispatch.cwd,
                        source_trust: dispatch.source_trust,
                        force_new_context,
                        extra_system_prompt: None,
                        workflow_run_id: None,
                        workflow_step_key: None,
                        workflow_visit: None,
                        card_id: dispatch.card_id,
                        merge_batch_id: None,
                        trigger_message_id: Some(dispatch.saved_msg.id.clone()),
                        client_request_key: dispatch.saved_msg.client_request_key.clone(),
                    })?
                && let Some(obj) = res.as_object_mut()
            {
                obj.insert("assistant_message_id".into(), json!(assistant_msg_id));
            }
        }
        Ok(res)
    }
}
