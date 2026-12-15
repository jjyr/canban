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

#[allow(dead_code)]
pub(super) fn enqueue_interactive(
    db: Db<'_>,
    config: &Config,
    card: &mut Card,
    project: &Project,
    profile_id: &str,
    now_ms: u64,
) -> Result<TerminalEntry> {
    let stage = canban_workflow_engine::stage(&project.workflow, &card.stage)?;
    let init_prompt = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../prompts/runtime/interactive_init.txt"
    ))
    .trim_end()
    .to_owned();
    enqueue(
        db,
        config,
        card,
        project,
        stage,
        ExecutionTrigger::Interactive,
        Some(profile_id),
        Some(init_prompt),
        now_ms,
    )?
    .context("Agent was not queued")
}

pub(super) const CARD_MENTION_TASK_TEMPLATE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../prompts/runtime/card_mention_task.txt"
));

pub(super) fn render_card_mention_instruction(
    profile_id: &str,
    message_body: Option<&str>,
) -> String {
    let (target, message_block) = match message_body.map(str::trim).filter(|s| !s.is_empty()) {
        Some(body) => ("the user's message below", format!("\n\n{body}")),
        None => (
            "the user's message in the Card title and description",
            String::new(),
        ),
    };
    canban_context::render_template(
        CARD_MENTION_TASK_TEMPLATE.trim_end(),
        &[
            ("profile_id", profile_id),
            ("target", target),
            ("message_block", &message_block),
        ],
    )
}

/// Resolved Card/Workflow agent target: either a configured `Bot` or a role-free `RuntimeConfig`.
#[derive(Clone, Debug)]
pub(super) enum ResolvedAgentTarget {
    Bot {
        bot: Box<Bot>,
        runtime: RuntimeConfig,
    },
    Runtime(RuntimeConfig),
}

impl ResolvedAgentTarget {
    pub(super) fn runtime(&self) -> &RuntimeConfig {
        match self {
            Self::Bot { runtime, .. } | Self::Runtime(runtime) => runtime,
        }
    }

    pub(super) fn into_runtime(self) -> RuntimeConfig {
        match self {
            Self::Bot { runtime, .. } | Self::Runtime(runtime) => runtime,
        }
    }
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

/// Materialize an executable `RuntimeConfig` from a `Bot`'s `acp_agent`, `model`,
/// `reasoning_effort`, `orchestrator`, and `role_instruction`.
pub(super) fn runtime_from_bot(config: &Config, home: &Path, bot: &Bot) -> Result<RuntimeConfig> {
    let engine_id = {
        let acp = bot.acp_agent.trim();
        if !acp.is_empty() {
            acp
        } else {
            bot.profile_id.trim()
        }
    };
    let effective_engine = if !engine_id.is_empty() {
        engine_id
    } else if let Some(def) = config
        .default_acp_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        def
    } else {
        config.default_agent.as_str()
    };
    let mut runtime = if let Some(configured) = config
        .runtimes
        .iter()
        .find(|r| r.id == effective_engine && !r.is_identity())
    {
        configured.clone()
    } else {
        canban_runtimes::resolve_engine(config, effective_engine, Some(home)).or_else(|_| {
            config
                .runtimes
                .iter()
                .find(|r| r.id == effective_engine)
                .cloned()
                .with_context(|| {
                    format!(
                        "Bot '{}' references unknown runtime '{}'",
                        bot.name, effective_engine
                    )
                })
        })?
    };
    runtime.id = if !bot.slug.trim().is_empty() {
        bot.slug.trim().to_owned()
    } else {
        bot.id.clone()
    };
    runtime.name = Some(bot.name.clone());
    runtime.identity = true;
    runtime.enabled = bot.enabled;
    if let Some(m) = bot
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        runtime.model = Some(m.to_owned());
    }
    if let Some(e) = bot
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        runtime.effort = Some(e.to_owned());
    }
    if let Some(orch) = bot.orchestrator.clone() {
        runtime.orchestrator = Some(orch);
    }
    if runtime.is_orchestrator() {
        runtime.effort = None;
    }
    runtime.role_instruction = bot.role_instruction.clone();
    Ok(runtime)
}

/// Resolve an agent target (`@<bot-slug>`, `@<bot-id>`, or `@<runtime-id>`) against
/// BOTH enabled `Bot`s and configured `RuntimeConfig`s.
pub(super) fn resolve_agent_target(
    db: Db<'_>,
    config: &Config,
    project: Option<&Project>,
    home: &Path,
    target: &str,
) -> Result<ResolvedAgentTarget> {
    let clean = target.trim().trim_start_matches('@');
    ensure!(!clean.is_empty(), "Agent target cannot be empty");
    if let Some(bot) = find_bot_by_target(db, clean)? {
        ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
        let runtime = runtime_from_bot(config, home, &bot)?;
        return Ok(ResolvedAgentTarget::Bot {
            bot: Box::new(bot),
            runtime,
        });
    }
    let runtime = canban_scheduler::select_in_project(config, project, Some(clean))?;
    Ok(ResolvedAgentTarget::Runtime(runtime))
}

/// Returns `true` if `target` refers to either an enabled `Bot` (by `slug`/`id`) or
/// an enabled `RuntimeConfig` in `config.runtimes`.
pub(super) fn is_enabled_agent_target(db: Db<'_>, config: &Config, target: &str) -> bool {
    let clean = target.trim().trim_start_matches('@');
    if clean.is_empty() {
        return false;
    }
    if let Ok(Some(bot)) = find_bot_by_target(db, clean) {
        return bot.enabled;
    }
    config.runtimes.iter().any(|r| r.id == clean && r.enabled)
}

/// Scan prose for standalone enabled `@<bot-slug>` / `@<bot-id>` / `@<runtime-id>` mentions,
/// preserving Markdown code/quote exclusions and deduplicating Bot aliases.
pub(super) fn addressed_targets(db: Db<'_>, config: &Config, body: &str) -> Vec<String> {
    let mut candidates = config.runtimes.clone();
    let bots = db.list_bots().unwrap_or_default();
    for bot in bots.iter().filter(|b| b.enabled) {
        for alias in [bot.slug.as_str(), bot.id.as_str()] {
            let trimmed = alias.trim();
            if !trimmed.is_empty() && !candidates.iter().any(|c| c.id == trimmed) {
                candidates.push(RuntimeConfig {
                    id: trimmed.to_owned(),
                    enabled: true,
                    ..Default::default()
                });
            }
        }
    }
    let raw = canban_runtimes::addressed(body, &candidates);
    let mut out = Vec::with_capacity(raw.len());
    for token in raw {
        let canonical = bots
            .iter()
            .find(|b| b.enabled && (b.slug == token || b.id == token))
            .map(|b| {
                if !b.slug.trim().is_empty() {
                    b.slug.trim().to_owned()
                } else {
                    b.id.clone()
                }
            })
            .unwrap_or(token);
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

/// Collect all valid workflow agent target IDs: configured `RuntimeConfig` IDs plus
/// enabled `Bot` slugs and IDs.
pub(super) fn valid_agent_target_ids(db: Option<Db<'_>>, config: &Config) -> Vec<String> {
    let mut ids: Vec<String> = config.runtimes.iter().map(|r| r.id.clone()).collect();
    if let Some(db) = db
        && let Ok(bots) = db.list_bots()
    {
        for bot in bots.into_iter().filter(|b| b.enabled) {
            for alias in [bot.slug, bot.id] {
                let trimmed = alias.trim();
                if !trimmed.is_empty() && !ids.iter().any(|existing| existing == trimmed) {
                    ids.push(trimmed.to_owned());
                }
            }
        }
    }
    ids
}

/// Resolve and validate an optional `assignee` RPC field (`null`/empty clears, string selects an enabled Bot or Runtime).
pub(super) fn parse_assignee_param(
    db: Db<'_>,
    config: &Config,
    project: Option<&Project>,
    home: &Path,
    p: &Value,
) -> Result<Option<Option<String>>> {
    let Some(raw) = p.get("assignee") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(Some(None));
    }
    let text = raw
        .as_str()
        .context("assignee must be a Bot or Runtime ID string or null")?;
    let trimmed = text.trim().trim_start_matches('@');
    if trimmed.is_empty() {
        return Ok(Some(None));
    }
    let resolved = resolve_agent_target(db, config, project, home, trimmed)?;
    Ok(Some(Some(resolved.runtime().id.clone())))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn queue_card_mentions(
    db: Db<'_>,
    config: &Config,
    home: &Path,
    card: &mut Card,
    project: &Project,
    p: &Value,
    prose_sources: &[&str],
    now_ms: u64,
) -> Result<()> {
    let mut mentions = strings(p, "mentions");
    // Explicit recipients distinguish addressing an Agent from discussing its name.
    // When `mentions` is omitted, explicit `@bot` / `@runtime` mentions in prose take precedence
    // and only fall back to `card.assignee` when no Agent was explicitly addressed.
    if p.get("mentions").is_none() {
        for source in prose_sources {
            for name in addressed_targets(db, config, source) {
                if !mentions.contains(&name) {
                    mentions.push(name);
                }
            }
        }
        if mentions.is_empty()
            && let Some(assignee) = card.assignee.as_deref()
            && is_enabled_agent_target(db, config, assignee)
        {
            mentions.push(assignee.to_owned());
        }
    }
    mentions.sort();
    mentions.dedup();
    if mentions.is_empty() {
        return Ok(());
    }
    let stage = canban_workflow_engine::stage(&project.workflow, &card.stage)?;
    let anchor_event_id: String = db
        .conn
        .query_row(
            "SELECT id FROM events WHERE project_id=?1 AND card_id=?2 ORDER BY number DESC LIMIT 1",
            params![&card.project_id, &card.id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| format!("card:{}", card.id));
    let question_body = if card.body.trim().is_empty() {
        card.title.clone()
    } else {
        format!("{}\n\n{}", card.title, card.body.trim())
    };
    let created_at = now_ms;
    for agent in mentions {
        let resolved = resolve_agent_target(db, config, Some(project), home, &agent)?;
        let runtime = resolved.into_runtime();
        let qid = format!("{anchor_event_id}:{}", runtime.id);
        if db.get::<Question>(&qid).is_ok() {
            continue;
        }
        let context = conversation(db, card, &runtime, now_ms)?;
        let active = db.get::<TerminalEntry>(&context.id).ok().filter(|t| {
            t.agent.as_ref().is_some_and(|a| {
                a.card_id == card.id
                    && a.profile.id == runtime.id
                    && (!(card.human_gate.is_some()
                        && a.state == "queued"
                        && canban_scheduler::automatic(a))
                        && matches!(
                            a.state.as_str(),
                            "queued" | "starting" | "running" | "working" | "blocked"
                        )
                        || matches!(a.state.as_str(), "completed" | "backlog")
                            && a.profile == runtime
                            && a.terminal.is_some()
                            && !a.finished())
            })
        });
        let entry = if let Some(entry) = active {
            entry
        } else {
            let instruction = render_card_mention_instruction(&runtime.id, None);
            enqueue_runtime(
                db,
                card,
                project,
                stage,
                ExecutionTrigger::Comment {
                    comment_id: anchor_event_id.clone(),
                },
                runtime.clone(),
                true,
                Some(instruction),
                now_ms,
            )?
            .context("Card mention was not queued")?
        };
        let question = Question {
            id: qid,
            project_id: card.project_id.clone(),
            card_id: card.id.clone(),
            profile_id: runtime.id,
            comment_id: anchor_event_id.clone(),
            body: question_body.clone(),
            terminal_id: Some(entry.id),
            state: "pending".into(),
            error: None,
            reply_path: None,
            created_at,
        };
        db.save(&question)?;
    }
    Ok(())
}

pub(super) fn retry_agent(
    db: Db<'_>,
    card: &Card,
    entry: &mut TerminalEntry,
    now_ms: u64,
) -> Result<()> {
    let previous = entry
        .agent
        .clone()
        .context("Terminal has no Agent execution to retry")?;
    let number = u32::try_from(db.counter(&format!("card-attempt:{}", card.id))?)?;
    let mut next = canban_scheduler::agent_run_at(
        &previous.project_id,
        &card.id,
        number,
        &previous.stage,
        previous.trigger.clone(),
        previous.profile.clone(),
        previous.instruction.clone(),
        previous.on_completed.clone(),
        now_ms,
    );
    next.workflow_run_id = previous.workflow_run_id.clone();
    next.workflow_step = previous.workflow_step.clone();
    next.card_number = card.number;
    next.require_human_review = previous.require_human_review;
    next.resume_session = previous.provider_session_id.is_some() || previous.resume_session;
    if next.resume_session {
        next.workspace = previous.workspace.or_else(|| {
            previous.directory.map(|directory| WorkspaceBinding {
                directory,
                path: previous.cwd.clone(),
                branch: None,
                base_commit: None,
                target_branch: None,
            })
        });
        next.cwd = previous.cwd;
        next.provider_session_id = previous.provider_session_id;
    }
    entry.agent = Some(next);
    db.save(entry)?;
    if let Some(run_id) = entry.agent.as_ref().and_then(|a| a.workflow_run_id.clone())
        && let Ok(mut wf_run) = db.get::<WorkflowRun>(&run_id)
        && wf_run.active()
        && wf_run.terminal_id.as_deref() == Some(&entry.id)
    {
        wf_run.terminal_id = Some(entry.id.clone());
        db.save(&wf_run)?;
    }
    Ok(())
}

impl AppServer {
    pub(super) fn bind_session(&self, p: Value) -> Result<Value> {
        if p["schedule_run_id"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
            || p["terminal_id"]
                .as_str()
                .is_some_and(|s| s.trim().starts_with("scheduled:"))
        {
            return self.schedule_bind(p);
        }
        if p["batch_id"].as_str().is_some_and(|s| !s.trim().is_empty())
            || p["terminal_id"]
                .as_str()
                .is_some_and(|s| s.trim().starts_with("merge-queue:"))
        {
            return self.batch_bind(p);
        }
        let config = self.config();
        self.mutate("agent.bind", &p, |db| {
            let session = strp(&p, "session_id")?;
            ensure!(
                !session.is_empty() && session.len() < 512,
                "Invalid provider session ID"
            );
            let terminals = db.list::<TerminalEntry>()?;
            let (card, profile, mut entry_opt) = if let Some(tid) = p["terminal_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let entry: TerminalEntry = db.get(tid)?;
                let run = entry
                    .agent
                    .as_ref()
                    .context("Terminal has no Card Agent run")?;
                let card: Card = db.get(&run.card_id)?;
                let prof = run.profile.clone();
                (card, prof, Some(entry))
            } else {
                let card = super::resolve_card(db, &p)?;
                let project: Project = db.get(&card.project_id)?;
                let requested_prof = p["profile_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let active_entry = terminals
                    .iter()
                    .rev()
                    .find(|t| {
                        t.agent.as_ref().is_some_and(|a| {
                            a.card_id == card.id
                                && !a.finished()
                                && requested_prof.is_none_or(|pid| a.profile.id == pid)
                        })
                    })
                    .cloned();
                let prof = if let Some(entry) = &active_entry {
                    entry.agent.as_ref().unwrap().profile.clone()
                } else {
                    canban_scheduler::select_in_project(&config, Some(&project), requested_prof)?
                };
                (card, prof, active_entry)
            };
            let mut context = conversation(db, &card, &profile, self.now_ms())?;
            if let Some(old) = &context.provider_session_id {
                ensure!(
                    old == session,
                    "Provider conversation changed unexpectedly; inspect the selected terminal"
                );
            }
            ensure!(
                !db.list::<Conversation>()?.iter().any(|c| c.id != context.id
                    && c.provider == context.provider
                    && c.provider_session_id.as_deref() == Some(session)
                    && terminals
                        .iter()
                        .any(|t| t.conversation_id.as_deref() == Some(&c.id)
                            && t.agent.as_ref().is_some_and(|a| {
                                a.provider_session_id.as_deref() == Some(session)
                            }))),
                "Provider session is already bound to another Card/profile"
            );
            context.provider_session_id = Some(session.into());
            db.save(&context)?;
            if let Some(ref mut entry) = entry_opt
                && let Some(ref mut run) = entry.agent
            {
                run.provider_session_id = Some(session.into());
                db.save(entry)?;
            } else if let Ok(mut entry) = db.get::<TerminalEntry>(&context.id)
                && let Some(ref mut run) = entry.agent
            {
                run.provider_session_id = Some(session.into());
                db.save(&entry)?;
            }
            Ok(json!({"bound":true,"conversation_id":context.id,"session_id":session}))
        })
    }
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
            let bot_ref = p
                .get("bot_id")
                .and_then(Value::as_str)
                .or_else(|| p.get("profile_id").and_then(Value::as_str))
                .map(str::trim)
                .map(|s| s.trim_start_matches('@'))
                .filter(|s| !s.is_empty())
                .or_else(|| card.as_ref().and_then(|c| c.assignee.as_deref()));
            let (resolved_bot_id, resolved_profile_id, thread_id) = if let Some(ref c) = card {
                let card_thread_id = format!("thread:card:{}", c.id);
                let matched_bot =
                    bot_ref.and_then(|raw| find_bot_by_target(db, raw).ok().flatten());
                if let Some(ref bot) = matched_bot {
                    ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                } else if let Some(raw) = bot_ref
                    && let Some(disabled_rt) = self
                        .config()
                        .runtimes
                        .iter()
                        .find(|r| r.id == raw && !r.enabled)
                {
                    anyhow::bail!("Runtime '{}' is disabled", disabled_rt.id);
                }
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
                        created_at: now_ms,
                    };
                    db.save_chat_thread(&created)?;
                }
                let bid = matched_bot.as_ref().map(|b| b.id.clone());
                let pid = if bid.is_some() {
                    None
                } else {
                    bot_ref.map(str::to_owned)
                };
                (bid, pid, card_thread_id)
            } else {
                let (bot, thread) = crate::workflow::resolve_bot_and_thread(
                    db,
                    bot_ref,
                    project_id.as_deref(),
                    now_ms,
                )?;
                (Some(bot.id), None, thread.id)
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
                    server_arc.spawn_acp_turn(crate::acp_runtime::AcpTurnRequest {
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
                    })?
                && let Some(obj) = res.as_object_mut()
            {
                obj.insert("assistant_message_id".into(), json!(assistant_msg_id));
            }
        }
        Ok(res)
    }
    pub fn continue_assignment(&self, entry: &TerminalEntry, snapshot: &Snapshot) -> Result<()> {
        let old = entry
            .agent
            .as_ref()
            .context("Terminal has no retained Agent run")?;
        let pending = old
            .pending
            .as_ref()
            .context("Terminal has no queued assignment to continue")?;
        let project = snapshot
            .projects
            .iter()
            .find(|p| p.id == old.project_id)
            .context("Project missing")?;
        let card = snapshot
            .cards
            .iter()
            .find(|c| c.id == old.card_id)
            .context("Card missing")?;
        let client = self.herdr_client();
        ensure!(
            Some(self.verified_core_id()?) == old.core_id,
            "Original Core changed"
        );
        let terminal = old.terminal.as_ref().context("Terminal missing")?;
        let actual = client.get(terminal)?;
        ensure!(
            actual["state"] == "live"
                && matches!(actual["status"]["state"].as_str(), Some("idle" | "done")),
            "Retained Agent is no longer idle"
        );
        self.capture_output(entry)?;
        let prev_number = old.number;
        let next_number = u32::try_from(
            self.store
                .lock()
                .unwrap()
                .write(|db| db.counter(&format!("card-attempt:{}", card.id)))?,
        )?;
        let now_ms = self.now_ms();
        let mut promoted_entry = entry.clone();
        {
            let run = promoted_entry.agent.as_mut().unwrap();
            run.promote_pending_at(now_ms);
            run.card_number = card.number;
            run.number = next_number;
            run.started_at = Some(now_ms);
            run.state = "running".into();
            run.output_path = None;
            run.response_path = None;
            run.close_state.clear();
            run.error = None;
            run.completed_at = None;
            run.completion_turn = None;
            run.turn_ended_at = None;
            run.close_requested_at = None;
            run.observed = Some(json!({"state":"live","status":{"state":"working"}}));
            run.lifecycle.observed_at = Some(now_ms);
            run.lifecycle.waiting = None;
            run.lifecycle.idle_since = None;
            run.lifecycle.close_reason.clear();
            run.lifecycle.interactive_followup = false;
        }
        let card_events = self.store.lock().unwrap().db().events_for_card(&card.id)?;
        let input = canban_context::capture_with_durability(
            &self.home,
            project,
            card,
            &promoted_entry,
            snapshot,
            &card_events,
            self.fs_durability,
        )?;
        promoted_entry.agent.as_mut().unwrap().input_path = input.clone();
        let _ = pending;
        let prompt = std::fs::read_to_string(self.home.join(&input))?;
        let card_number = card.number.to_string();
        let text = canban_context::render_template(
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../prompts/runtime/continue_assignment.txt"
            ))
            .trim_end(),
            &[("card_number", &card_number), ("prompt", &prompt)],
        );
        let mut delivering_questions = Vec::new();
        self.store.lock().unwrap().write(|db| {
            let mut current: TerminalEntry = db.get(&entry.id)?;
            current.agent = promoted_entry.agent.clone();
            db.save(&current)?;
            for mut q in db
                .list::<Question>()?
                .into_iter()
                .filter(|q| q.terminal_id.as_deref() == Some(&entry.id) && q.state == "pending")
            {
                q.state = "delivering".into();
                delivering_questions.push(q.id.clone());
                db.save(&q)?;
            }
            log(
                db,
                card,
                "execution.continued",
                "system",
                "Started a new assignment in the retained Agent terminal",
                Some(entry.id.clone()),
                json!({"previous_run":prev_number,"run_number":next_number}),
                self.now_ms(),
            )
        })?;
        let send_res = client
            .call("terminal.send", json!({"terminal":terminal,"text":text}))
            .and_then(|_| self.check_failpoint(canban_types::FP_HERDR_AFTER_SEND_BEFORE_DB));
        if let Err(e) = send_res {
            let err_msg = format!("Assignment delivery uncertain: {e:#}");
            let failed_at = self.now_ms();
            self.store.lock().unwrap().write(|db| {
                let mut current: TerminalEntry = db.get(&entry.id)?;
                if let Some(run) = &mut current.agent {
                    run.state = "unknown".into();
                    run.error = Some(err_msg.clone());
                }
                db.save(&current)?;
                let mut marked_unknown = false;
                for qid in &delivering_questions {
                    if let Ok(mut q) = db.get::<Question>(qid)
                        && q.state == "delivering"
                    {
                        q.state = "delivery_unknown".into();
                        q.error = Some(err_msg.clone());
                        db.save(&q)?;
                        marked_unknown = true;
                    }
                }
                let mut c: Card = db.get(&card.id)?;
                let notice = if marked_unknown {
                    "Assignment and question delivery needs inspection; open the Agent terminal. It was not automatically resent."
                } else {
                    "Assignment delivery needs inspection; open the Agent terminal. It was not automatically resent."
                };
                attention(db, &mut c, notice, failed_at)?;
                if let Some(gate) = &mut c.human_gate
                    && gate.terminal_id.is_none()
                {
                    gate.terminal_id = Some(entry.id.clone());
                }
                c.revision += 1;
                db.save(&c)?;
                Ok(())
            })?;
            if !delivering_questions.is_empty() {
                self.emit("question", Some(card.id.clone()));
            }
            self.emit("runtime", Some(card.id.clone()));
            return Err(e);
        }
        if !delivering_questions.is_empty() {
            self.store.lock().unwrap().write(|db| {
                for qid in &delivering_questions {
                    if let Ok(mut q) = db.get::<Question>(qid)
                        && q.state == "delivering"
                    {
                        q.state = "delivered".into();
                        db.save(&q)?;
                    }
                }
                Ok(())
            })?;
            self.emit("question", Some(card.id.clone()));
        }
        self.emit("runtime", Some(card.id.clone()));
        Ok(())
    }
    pub(super) fn control_agent(&self, p: Value, end: bool) -> Result<Value> {
        let terminal_id = strp(&p, "terminal_id")?;
        let entry: TerminalEntry = self.store.lock().unwrap().db().get(terminal_id)?;
        let run = entry
            .agent
            .as_ref()
            .context("Terminal has no Card Agent run")?;
        let client = self.herdr_client();
        ensure!(
            Some(self.verified_core_id()?) == run.core_id,
            "Original Herdr core is unavailable"
        );
        let terminal = run.terminal.as_deref().context("Agent has no terminal")?;
        let card_id = run.card_id.clone();
        let run_number = run.number;
        // Commit the intent before sending a physical control action. A repeated
        // request key returns its saved result and never interrupts twice.
        let method = if end { "agent.end" } else { "agent.interrupt" };
        let mut execute = false;
        let saved = self.mutate(method, &p, |db| {
            let card: Card = db.get(&card_id)?;
            log(db, &card, "execution.control_requested", "user",
                "User requested terminal control", Some(entry.id.clone()),
                json!({"run_number":run_number,"action":method}), self.now_ms())?;
            execute = true;
            Ok(json!({"state":"unknown","message":"Control requested; inspect the terminal before repeating an uncertain action"}))
        })?;
        if !execute {
            return Ok(saved);
        }
        let result = match client.call(
            if end {
                "terminal.kill"
            } else {
                "terminal.interrupt"
            },
            json!({"terminal":terminal}),
        ) {
            Ok(value) => json!({"state":"sent","result":value}),
            Err(error) => {
                json!({"state":"unknown","message":format!("{error:#}; inspect the terminal before retrying")})
            }
        };
        self.store.lock().unwrap().write(|db| {
            if let Some(key) = p["request_key"].as_str() {
                db.conn.execute(
                    "UPDATE operations SET result=?2 WHERE id=?1",
                    params![key, serde_json::to_string(&result)?],
                )?;
            }
            let card: Card = db.get(&card_id)?;
            log(
                db,
                &card,
                if end {
                    "execution.ended"
                } else {
                    "execution.interrupted"
                },
                "user",
                "Terminal control delivery observed",
                Some(entry.id.clone()),
                json!({"run_number":run_number,"result":result}),
                self.now_ms(),
            )?;
            Ok(())
        })?;
        self.emit("runtime", Some(card_id));
        Ok(result)
    }
}
