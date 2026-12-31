//! AppServer workflow operations; interpretation lives in canban-workflow-engine.
use super::*;
use canban_workflow_engine::runtime as engine;
fn latest(db: Db<'_>, id: &str) -> Result<WorkflowRevision> {
    engine::latest(db, id)
}
pub(crate) fn record_card_workflow_failed(
    db: Db<'_>,
    card: &Card,
    run: &WorkflowRun,
    message: &str,
    now_ms: u64,
) -> Result<()> {
    log(
        db,
        card,
        crate::CardEvent {
            kind: "workflow.failed",
            actor: "system",
            message,
            terminal_id: run.terminal_id.as_deref(),
            data: json!({
                "workflow_run_id": run.id,
                "step": run.step,
                "visit": run.visit,
                "state": run.state,
            }),
        },
        now_ms,
    )
}
pub(super) fn stop_card(
    db: Db<'_>,
    client: &canban_pty::Client,
    card: &str,
    state: &str,
    now_ms: u64,
) -> Result<()> {
    let _ = db.delete_queued_workflows_for_card(card);
    crate::scripts::kill_card_scripts_db(db, client, card);
    engine::WorkflowTx::at(db, now_ms).stop_card(card, state)
}
pub(super) fn initialize(db: Db<'_>, config: &Config) -> Result<()> {
    engine::initialize(db, config)
}
pub(super) fn reported(
    db: Db<'_>,
    _config: &Config,
    card: &mut Card,
    terminal: Option<&TerminalEntry>,
    report: &Report,
    now_ms: u64,
) -> Result<()> {
    engine::WorkflowTx::at(db, now_ms).reported(card, terminal, report)
}
pub(super) fn advance(
    db: Db<'_>,
    _config: &Config,
    card: &mut Card,
    terminal: Option<&TerminalEntry>,
    now_ms: u64,
) -> Result<()> {
    engine::WorkflowTx::at(db, now_ms).advance(card, terminal)
}
pub(super) fn published(db: Db<'_>, id: &str) -> Result<WorkflowRevision> {
    latest(db, id)
}
pub(super) fn start_event(
    db: Db<'_>,
    _config: &Config,
    card: &mut Card,
    w: WorkflowRevision,
    entry: &str,
    event: &str,
    now_ms: u64,
) -> Result<WorkflowRun> {
    engine::WorkflowTx::at(db, now_ms).start(
        card,
        engine::StartWorkflowSpec::from_revision(w, entry, Some(event.into())),
    )
}
pub(super) fn start_scheduled(
    db: Db<'_>,
    _config: &Config,
    card: &mut Card,
    w: WorkflowRevision,
    entry: &str,
    now_ms: u64,
) -> Result<WorkflowRun> {
    engine::WorkflowTx::at(db, now_ms).start(
        card,
        engine::StartWorkflowSpec::from_revision(w, entry, None),
    )
}
pub(super) fn reconcile(db: Db<'_>, now_ms: u64) -> Result<()> {
    engine::WorkflowTx::at(db, now_ms).reconcile()
}

fn resolve_default_project_or_main_bot(
    db: Db<'_>,
    _project_id: Option<&str>,
    now_ms: u64,
) -> Result<Bot> {
    if let Some(main_bot) = db.get_bot(MAIN_BOT_ID)? {
        return Ok(main_bot);
    }
    let main_bot = Bot::default_main(now_ms, canban_bots::DEFAULT_ACP_AGENT);
    db.save_bot(&main_bot)?;
    Ok(main_bot)
}

/// Computes the effective [`SourceTrust`] by combining any explicit source-trust string
/// (e.g. `"external_pr"`, `"external"`, `"untrusted_external"`) with the Card's trust level.
/// Any untrusted signal propagates as [`SourceTrust::UntrustedExternal`].
/// Resolves fail-closed [`SourceTrust`] for a [`WorkflowRun`] (both `bot.ask` and `agent` steps).
/// Any untrusted signal on the Card, `trigger_event`, or explicit `inputs["source_trust"]`
/// propagates as [`SourceTrust::UntrustedExternal`].
fn resolve_workflow_run_source_trust(
    db: Db<'_>,
    run: &WorkflowRun,
    card: Option<&Card>,
) -> SourceTrust {
    let raw_trust = run.inputs["source_trust"]
        .as_str()
        .or_else(|| run.inputs["event"]["data"]["source_trust"].as_str());
    if let Some(cid) = run.card_id.as_deref() {
        let fetched = if card.is_none() {
            db.get::<Card>(cid).ok()
        } else {
            None
        };
        let resolved_card = card.or(fetched.as_ref());
        return match resolved_card {
            Some(c) => resolve_effective_source_trust(raw_trust, Some(c)),
            None => SourceTrust::UntrustedExternal,
        };
    }
    let explicit_untrusted = raw_trust
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|raw| SourceTrust::from_str_lossy(raw) == SourceTrust::UntrustedExternal);
    let event_untrusted = crate::scripts::cardless_run_source_trust(run)
        .is_none_or(|raw| SourceTrust::from_str_lossy(raw) == SourceTrust::UntrustedExternal);
    if explicit_untrusted || event_untrusted {
        SourceTrust::UntrustedExternal
    } else {
        SourceTrust::TrustedOwner
    }
}

pub(crate) fn resolve_effective_source_trust(
    explicit: Option<&str>,
    card: Option<&Card>,
) -> SourceTrust {
    let is_trusted_tag = |raw: &str| {
        raw.eq_ignore_ascii_case("trusted_owner") || crate::env::is_trusted_source(Some(raw))
    };
    let explicit_untrusted = explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|raw| {
            SourceTrust::from_str_lossy(raw) == SourceTrust::UntrustedExternal
                || !is_trusted_tag(raw)
        });
    let card_untrusted = card.is_some_and(|c| !is_trusted_tag(c.trust_level()));
    if explicit_untrusted || card_untrusted {
        SourceTrust::UntrustedExternal
    } else {
        SourceTrust::TrustedOwner
    }
}

/// Resolves a workflow `bot:` reference to a configured `Bot` (by `id`/`slug`, or default `MAIN_BOT_ID`)
/// and its target `ChatThread`.
///
/// - When `card_id` is `Some` and the Card exists, routes to the Card's thread (`thread:card:<card_id>`).
/// - Otherwise (cardless/global runs), routes to the matched Bot's thread or `MAIN_THREAD_ID`.
pub(super) fn resolve_card_or_bot_thread(
    db: Db<'_>,
    bot_ref: Option<&str>,
    project_id: Option<&str>,
    card_id: Option<&str>,
    now_ms: u64,
) -> Result<(Bot, ChatThread)> {
    let matched_bot =
        bot_ref.and_then(|raw| crate::sessions::find_bot_by_target(db, raw).ok().flatten());
    let bot = if let Some(bot) = matched_bot {
        ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
        bot
    } else {
        resolve_default_project_or_main_bot(db, project_id, now_ms)?
    };
    if let Some(cid) = card_id.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(card) = db.get::<Card>(cid)
    {
        let tid = canban_bots::resource_thread_id("card", &card.id);
        let thread = if let Some(existing) = db.get_chat_thread(&tid)? {
            existing
        } else {
            let created = ChatThread {
                id: tid,
                owner: ThreadOwner::Resource(ResourceRef::new(
                    "card",
                    card.id.clone(),
                    Some(card.project_id.clone()),
                )),
                scope_id: Some(card.project_id.clone()),
                bot_id: None,
                title: card.title.clone(),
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
            created
        };
        return Ok((bot, thread));
    }

    let owner = ThreadOwner::Bot {
        bot_id: bot.id.clone(),
    };
    let thread = if let Some(existing) = db
        .get_chat_thread_by_owner(&owner)?
        .or(db.get_chat_thread(canban_bots::MAIN_THREAD_ID)?)
    {
        existing
    } else {
        let created = ChatThread {
            id: bot_thread_id(&bot.id),
            owner,
            scope_id: bot.scope_id.clone(),
            bot_id: Some(bot.id.clone()),
            title: bot.name.clone(),
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: bot.is_main(),
            last_message_at: now_ms,
            last_sequence: 0,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms,
        };
        db.save_chat_thread(&created)?;
        created
    };
    Ok((bot, thread))
}

pub(super) fn resolve_bot_and_thread(
    db: Db<'_>,
    bot_ref: Option<&str>,
    project_id: Option<&str>,
    now_ms: u64,
) -> Result<(Bot, ChatThread)> {
    resolve_card_or_bot_thread(db, bot_ref, project_id, None, now_ms)
}

/// Routing coordinates for a bot-authored chat message or interactive action.
#[derive(Clone, Copy)]
pub(super) struct BotMessageTarget<'a> {
    pub bot_ref: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub card_id: Option<&'a str>,
}

impl BotMessageTarget<'_> {
    pub(super) fn resolve_thread(self, db: Db<'_>, now_ms: u64) -> Result<(Bot, ChatThread)> {
        resolve_card_or_bot_thread(db, self.bot_ref, self.project_id, self.card_id, now_ms)
    }
}

pub(super) struct BotPostRequest<'a> {
    pub target: BotMessageTarget<'a>,
    pub title: Option<&'a str>,
    pub message: &'a str,
    pub embed: Option<&'a Value>,
    pub resource_ref: Option<ResourceRef>,
    pub client_request_key: Option<String>,
}

impl BotPostRequest<'_> {
    pub(super) fn persist(
        self,
        db: Db<'_>,
        id_gen: &dyn canban_types::IdGen,
        now_ms: u64,
    ) -> Result<ChatMessage> {
        let (bot, thread) = self.target.resolve_thread(db, now_ms)?;
        let mut parts = Vec::new();
        let trimmed_title = self.title.map(str::trim).filter(|s| !s.is_empty());
        let trimmed_msg = self.message.trim();
        let has_embed = self.embed.is_some_and(|v| !v.is_null());
        if !has_embed {
            let text = match (trimmed_title, trimmed_msg.is_empty()) {
                (Some(t), false) => format!("**{t}**\n{trimmed_msg}"),
                (Some(t), true) => t.to_owned(),
                (None, _) => trimmed_msg.to_owned(),
            };
            parts.push(ChatContentPart::Text { text });
        } else {
            if !trimmed_msg.is_empty() {
                parts.push(ChatContentPart::Text {
                    text: trimmed_msg.to_owned(),
                });
            }
            if let Some(val) = self.embed {
                let rich = serde_json::from_value::<RichEmbed>(val.clone()).unwrap_or_else(|_| {
                    RichEmbed {
                        kind: "workflow".into(),
                        title: trimmed_title.unwrap_or("Workflow update").to_owned(),
                        subtitle: None,
                        status: None,
                        resource_ref: self.resource_ref,
                        fields: Vec::new(),
                        payload: val.clone(),
                    }
                });
                parts.push(ChatContentPart::RichEmbed(rich));
            }
        }
        let msg = ChatMessage {
            id: id_gen.next_id(),
            thread_id: thread.id,
            sequence: 0,
            client_request_key: self.client_request_key,
            sender_kind: ChatSenderKind::Bot,
            sender_id: bot.id,
            profile_id: None,
            external_sender: None,
            parts,
            status: ChatMessageStatus::Completed,
            created_at: now_ms,
            updated_at: now_ms,
        };
        let (saved, _) = db.append_chat_message(&msg)?;
        Ok(saved)
    }
}

pub(super) struct BotAskRequest<'a> {
    pub action_id: String,
    pub target: BotMessageTarget<'a>,
    pub title: &'a str,
    pub message: &'a str,
    pub options: &'a [BotAskOption],
    pub expires_at: Option<u64>,
    pub source_trust: SourceTrust,
    pub resource_ref: Option<ResourceRef>,
    pub payload: Value,
    pub client_request_key: Option<String>,
}

impl BotAskRequest<'_> {
    pub(super) fn persist(
        self,
        db: Db<'_>,
        id_gen: &dyn canban_types::IdGen,
        now_ms: u64,
    ) -> Result<(ChatMessage, PendingAction)> {
        let (bot, thread) = self.target.resolve_thread(db, now_ms)?;
        let card_options: Vec<ActionCardOption> = self
            .options
            .iter()
            .map(|opt| ActionCardOption {
                id: opt.id.clone(),
                label: opt.label.clone(),
                style: opt.style.clone(),
            })
            .collect();
        let msg = ChatMessage {
            id: id_gen.next_id(),
            thread_id: thread.id.clone(),
            sequence: 0,
            client_request_key: self.client_request_key,
            sender_kind: ChatSenderKind::Bot,
            sender_id: bot.id.clone(),
            profile_id: None,
            external_sender: None,
            parts: vec![ChatContentPart::ActionCard(ActionCard {
                action_id: self.action_id.clone(),
                kind: "bot_ask".into(),
                title: self.title.to_owned(),
                body: self.message.to_owned(),
                status: "open".into(),
                options: card_options,
                resource_ref: self.resource_ref.clone(),
                payload: self.payload.clone(),
            })],
            status: ChatMessageStatus::Completed,
            created_at: now_ms,
            updated_at: now_ms,
        };
        let (saved_msg, _) = db.append_chat_message(&msg)?;
        let scope_id = self
            .target
            .project_id
            .filter(|pid| !is_global_project_id(pid))
            .map(str::to_owned);
        let action = PendingAction {
            id: self.action_id,
            host_id: "local".into(),
            kind: "bot_ask".into(),
            status: PendingActionStatus::Open,
            thread_id: thread.id,
            message_id: Some(saved_msg.id.clone()),
            bot_id: Some(bot.id),
            scope_id,
            resource_ref: self.resource_ref,
            acp_session_id: None,
            source_trust: self.source_trust,
            title: self.title.to_owned(),
            payload: self.payload,
            expires_at: self.expires_at,
            created_at: now_ms,
            resolved_at: None,
            resolved_by: None,
            resolution_request_key: None,
            resolution: None,
            host_offline: false,
        };
        db.save_pending_action(&action)?;
        Ok((saved_msg, action))
    }
}

pub(super) fn mark_action_card_status(
    db: Db<'_>,
    message_id: &str,
    action_id: &str,
    status: &str,
    now_ms: u64,
) -> Result<()> {
    let Some(mut msg) = db.get_chat_message(message_id)? else {
        return Ok(());
    };
    let mut updated = false;
    for part in &mut msg.parts {
        if let ChatContentPart::ActionCard(card) = part
            && card.action_id == action_id
            && card.status != status
        {
            card.status = status.to_owned();
            updated = true;
        }
    }
    if updated {
        msg.updated_at = now_ms;
        db.update_chat_message(&msg)?;
    }
    Ok(())
}

pub(super) fn materialize_workflow_run_bot_outputs(
    db: Db<'_>,
    id_gen: &dyn canban_types::IdGen,
    run: &mut WorkflowRun,
    now_ms: u64,
) -> Result<bool> {
    let mut changed = false;
    let scope_id = (!is_global_project_id(&run.project_id)).then(|| run.project_id.clone());
    let resource_ref = Some(ResourceRef::new("workflow_run", run.id.clone(), scope_id));

    if let Some(posts) = run.inputs["pending_bot_posts"].as_array().cloned()
        && !posts.is_empty()
    {
        for (idx, entry) in posts.iter().enumerate() {
            let step = entry["step"].as_str().unwrap_or("bot_post");
            let visit = entry["visit"].as_u64().unwrap_or(run.visit as u64);
            let bot = entry["bot"].as_str();
            let title = entry["title"].as_str();
            let message = entry["message"].as_str().unwrap_or_default();
            let embed = entry.get("embed").filter(|v| !v.is_null());
            BotPostRequest {
                target: BotMessageTarget {
                    bot_ref: bot,
                    project_id: Some(run.project_id.as_str()),
                    card_id: run.card_id.as_deref(),
                },
                title,
                message,
                embed,
                resource_ref: resource_ref.clone(),
                client_request_key: Some(format!(
                    "wf:{}:bot_post:{}:{}:{}",
                    run.id, step, visit, idx
                )),
            }
            .persist(db, id_gen, now_ms)?;
        }
        if let Some(obj) = run.inputs.as_object_mut() {
            obj.remove("pending_bot_posts");
        }
        changed = true;
    }

    if run.state == "waiting_bot_ask"
        && let Some(ask) = run.inputs.get("pending_bot_ask").and_then(Value::as_object)
        && ask.get("action_id").and_then(Value::as_str).is_none()
    {
        let step = ask
            .get("step")
            .and_then(Value::as_str)
            .unwrap_or("bot_ask")
            .to_owned();
        let visit = ask
            .get("visit")
            .and_then(Value::as_u64)
            .unwrap_or(run.visit as u64);
        let bot = ask.get("bot").and_then(Value::as_str).map(str::to_owned);
        let title = ask
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Decision required")
            .to_owned();
        let message = ask
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let options: Vec<BotAskOption> = ask
            .get("options")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let expires_at = ask.get("expires_at").and_then(Value::as_u64);
        let on_timeout = ask.get("on_timeout").cloned().unwrap_or(Value::Null);
        let default_choice = ask.get("default_choice").cloned().unwrap_or(Value::Null);
        let source_trust = resolve_workflow_run_source_trust(db, run, None);
        let action_id = format!("bot_ask:{}:{}:{}", run.id, step, visit);
        let payload = json!({
            "workflow_run_id": run.id,
            "card_id": run.card_id,
            "step": step,
            "visit": visit,
            "message": message,
            "options": options,
            "default_choice": default_choice,
            "on_timeout": on_timeout,
        });
        BotAskRequest {
            action_id: action_id.clone(),
            target: BotMessageTarget {
                bot_ref: bot.as_deref(),
                project_id: Some(run.project_id.as_str()),
                card_id: run.card_id.as_deref(),
            },
            title: &title,
            message: &message,
            options: &options,
            expires_at,
            source_trust,
            resource_ref,
            payload,
            client_request_key: Some(format!("wf:{}:bot_ask:{}:{}", run.id, step, visit)),
        }
        .persist(db, id_gen, now_ms)?;
        if let Some(ask_mut) = run
            .inputs
            .get_mut("pending_bot_ask")
            .and_then(Value::as_object_mut)
        {
            ask_mut.insert("action_id".into(), json!(action_id));
        }
        changed = true;
    }

    if changed {
        run.updated_at = now_ms;
        db.save(run)?;
    }
    Ok(changed)
}
impl AppServer {
    /// Releases workflow runs waiting at `admit` gates when capacity allows.
    /// Runs before scheduler dispatch so admitted Agent work is queued in Board order.
    pub(crate) fn pump_admissions(&self) -> Result<bool> {
        let config = self.config();
        let now_ms = self.now_ms();
        let admitted = self.store.lock().unwrap().write(|db| {
            let waiting: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM workflow_runs WHERE json_extract(data,'$.state')='waiting_capacity')",
                [],
                |row| row.get(0),
            )?;
            if !waiting {
                return Ok(Vec::new());
            }
            // Admission never consumes Timeline/report/GitHub history. Loading that
            // history here puts its full cost on every mutation's response path.
            let mut snapshot = db.admission_snapshot()?;
            snapshot.acp_sessions = db.list_acp_sessions(200)?;
            let ids = canban_scheduler::admissions_at(&snapshot, config.scheduler.max_agents, now_ms);
            if canban_types::DST_ASSERT_ENABLED {
                let active_now = canban_scheduler::active_count_at(&snapshot, now_ms);
                let agent_slot_admitted = ids
                    .iter()
                    .filter(|id| {
                        snapshot.workflow_runs.iter().any(|r| {
                            r.id == **id
                                && matches!(
                                    r.step.as_ref().and_then(|k| r.definition.steps.get(k)),
                                    Some(WorkflowStep::Admit { agent_slot: true, .. })
                                )
                        })
                    })
                    .count();
                canban_types::dst_assert!(
                    agent_slot_admitted == 0
                        || active_now + agent_slot_admitted <= config.scheduler.max_agents,
                    "scheduler admission invariant violated: active_now={active_now} + agent_slot_admitted={agent_slot_admitted} > max_agents={}",
                    config.scheduler.max_agents
                );
            }
            let mut cards = Vec::new();
            for id in ids {
                let mut run: WorkflowRun = db.get(&id)?;
                if run.state != "waiting_capacity" {
                    continue;
                }
                let Some(card_id) = run.card_id.as_deref() else {
                    continue;
                };
                let mut card: Card = db.get(card_id)?;
                engine::WorkflowTx::at(db, now_ms).admit(&mut card, &mut run)?;
                materialize_workflow_run_bot_outputs(db, self.platform.id_gen.as_ref(), &mut run, now_ms)?;
                cards.push(card.id);
            }
            Ok(cards)
        })?;
        let changed = !admitted.is_empty();
        for card in admitted {
            self.emit("application", Some(card));
        }
        Ok(changed)
    }

    /// Materializes `pending_bot_posts` and `pending_bot_ask` outputs emitted by
    /// `canban-workflow-engine` onto Bot `ChatThread`s and open `PendingAction`s.
    pub(super) fn pump_workflow_bot_outputs(&self) -> Result<bool> {
        let now_ms = self.now_ms();
        let (changed, push_messages) = self.store.lock().unwrap().write(|db| {
            let mut any = false;
            let mut pushes = Vec::new();
            for mut run in db.list::<WorkflowRun>()? {
                let has_posts = run.inputs["pending_bot_posts"]
                    .as_array()
                    .is_some_and(|arr| !arr.is_empty());
                let has_unmaterialized_ask = run.state == "waiting_bot_ask"
                    && run.inputs.get("pending_bot_ask").is_some_and(|v| {
                        v.is_object() && v.get("action_id").and_then(Value::as_str).is_none()
                    });
                if (has_posts || has_unmaterialized_ask)
                    && materialize_workflow_run_bot_outputs(
                        db,
                        self.platform.id_gen.as_ref(),
                        &mut run,
                        now_ms,
                    )?
                {
                    if has_unmaterialized_ask
                        && let Some(action_id) = run
                            .inputs
                            .get("pending_bot_ask")
                            .and_then(|v| v.get("action_id"))
                            .and_then(Value::as_str)
                        && let Ok(Some(act)) = db.get_pending_action(action_id)
                    {
                        pushes.push(WebPushMessage {
                            title: "Workflow needs your input".to_owned(),
                            body: act.title,
                            url: crate::web_push::build_deep_link(&[
                                ("thread", &act.thread_id),
                                ("action", &act.id),
                            ]),
                            tag: Some(format!("action:{}", act.id)),
                        });
                    }
                    any = true;
                }
            }
            Ok((any, pushes))
        })?;
        if changed {
            self.emit("chat", None);
            self.emit("actions", None);
        }
        for msg in push_messages {
            self.dispatch_web_push(msg);
        }
        let dispatched_agents = self.pump_workflow_agent_steps()?;
        let dispatched_parallel = self.pump_workflow_parallel_steps()?;
        Ok(changed || dispatched_agents || dispatched_parallel)
    }

    /// Dispatches active `WorkflowRun`s paused at `WorkflowStep::Agent` (`waiting_agent`)
    /// onto their resolved Bot's `ChatThread` via ACP instead of launching PTY-Agent terminals.
    ///
    /// Idempotent per `(run.id, step_key, run.visit)` via `run.inputs["bot_dispatch"]` and
    /// `AcpRuntime::has_active_workflow_turn`.
    pub(crate) fn pump_workflow_agent_steps(&self) -> Result<bool> {
        let Some(server_arc) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            return Ok(false);
        };
        if self.workers.runtime_handle.lock().unwrap().is_none() {
            return Ok(false);
        }
        let now_ms = self.now_ms();

        struct PendingBotDispatch {
            run_id: String,
            project_id: String,
            step_key: String,
            visit: u32,
            card_id: Option<String>,
            bot_id: Option<String>,
            profile_id: Option<String>,
            thread_id: String,
            saved_msg: ChatMessage,
            saved_created: bool,
            prompt_text: String,
            cwd: Option<String>,
            source_trust: SourceTrust,
            workspace_config: WorkspaceSettings,
        }

        let config = self.config();
        let max_agents = config.scheduler.max_agents.max(1);
        let dispatches: Vec<PendingBotDispatch> = self.store.lock().unwrap().write(|db| {
            let active_now = canban_scheduler::active_count_at(&db.admission_snapshot()?, now_ms);
            let mut out = Vec::new();
            let mut reserved_threads = std::collections::BTreeSet::new();
            for mut run in db.list::<WorkflowRun>()? {
                if active_now + out.len() >= max_agents {
                    break;
                }
                if !run.active() || run.state != "waiting_agent" {
                    continue;
                }
                let Some(step_key) = run.step.clone() else {
                    continue;
                };
                let Some(WorkflowStep::Agent {
                    bot: step_bot,
                    runtime: step_runtime,
                    instruction: step_instruction,
                    ..
                }) = run.definition.steps.get(&step_key).cloned()
                else {
                    continue;
                };
                // Idempotency: never dispatch duplicate turns for the same (run, step, visit).
                if let Some(prev) = run.inputs.get("bot_dispatch").and_then(Value::as_object)
                    && prev.get("step").and_then(Value::as_str) == Some(step_key.as_str())
                    && prev.get("visit").and_then(Value::as_u64) == Some(u64::from(run.visit))
                {
                    continue;
                }
                if self
                    .acp_runtime
                    .has_active_workflow_turn(&run.id, &step_key)
                {
                    continue;
                }

                let card = run
                    .card_id
                    .as_deref()
                    .and_then(|cid| db.get::<Card>(cid).ok());
                let pending_agent = run.inputs.get("pending_agent");
                let clean_opt = |s: Option<&str>| {
                    s.map(str::trim)
                        .map(|v| v.trim_start_matches('@'))
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                };
                let pending_bot = clean_opt(
                    pending_agent
                        .and_then(|v| v.get("bot"))
                        .and_then(Value::as_str),
                );
                let pending_runtime = clean_opt(
                    pending_agent
                        .and_then(|v| v.get("runtime"))
                        .and_then(Value::as_str),
                );
                let (target_bot_raw, target_runtime_raw) =
                    if pending_bot.is_some() || pending_runtime.is_some() {
                        (pending_bot, pending_runtime)
                    } else if step_bot.is_some() || step_runtime.is_some() {
                        (
                            clean_opt(step_bot.as_deref()),
                            clean_opt(step_runtime.as_deref()),
                        )
                    } else if let Some(legacy) = clean_opt(
                        pending_agent
                            .and_then(|v| v.get("bot_ref"))
                            .and_then(Value::as_str),
                    )
                    .or_else(|| {
                        clean_opt(
                            pending_agent
                                .and_then(|v| v.get("profile"))
                                .and_then(Value::as_str),
                        )
                    }) {
                        if let Some(bot) = crate::sessions::find_bot_by_target(db, &legacy)
                            .ok()
                            .flatten()
                        {
                            (Some(bot.id), None)
                        } else {
                            canban_types::classify_legacy_target(&legacy)
                        }
                    } else {
                        (None, None)
                    };
                let raw_instruction = pending_agent
                    .and_then(|v| v.get("instruction"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| step_instruction.trim());
                let prompt_text = if let Some(ref c) = card {
                    let mut header = format!("Card #{}: {}", c.number, c.title.trim());
                    if !c.body.trim().is_empty() {
                        header.push_str("\n\n");
                        header.push_str(c.body.trim());
                    }
                    if raw_instruction.is_empty() {
                        header
                    } else {
                        format!("{header}\n\n{raw_instruction}")
                    }
                } else {
                    raw_instruction.to_owned()
                };

                let (resolved_bot_id, resolved_profile_id, thread_id, saved_msg, saved_created) =
                    if let Some(ref c) = card {
                        let card_thread_id = format!("thread:card:{}", c.id);
                        if self.acp_runtime.has_active_turn(&card_thread_id)
                            || reserved_threads.contains(&card_thread_id)
                        {
                            continue;
                        }
                        let (bot_id_opt, profile_id_opt) = if let Some(ref raw_bot) = target_bot_raw
                        {
                            let bot = crate::sessions::find_bot_by_target(db, raw_bot)?
                                .with_context(|| format!("Bot not found: {raw_bot}"))?;
                            ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                            (Some(bot.id), None)
                        } else if let Some(ref raw_rt) = target_runtime_raw {
                            if canban_types::is_legacy_role_id(raw_rt) {
                                (None, None)
                            } else {
                                if let Some(disabled_rt) = config
                                    .runtimes
                                    .iter()
                                    .find(|r| r.id == *raw_rt && !r.is_identity() && !r.enabled)
                                {
                                    anyhow::bail!("Runtime '{}' is disabled", disabled_rt.id);
                                }
                                (None, Some(raw_rt.clone()))
                            }
                        } else {
                            (None, None)
                        };
                        if db.get_chat_thread(&card_thread_id)?.is_none() {
                            let created = canban_bots::ChatThread {
                                id: card_thread_id.clone(),
                                owner: canban_bots::ThreadOwner::Resource(ResourceRef::new(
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
                        let retry_attempt = run
                            .inputs
                            .get("bot_retry_attempt")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let req_key = if retry_attempt > 0 {
                            format!(
                                "wf:{}:agent:{}:{}:retry:{retry_attempt}",
                                run.id, step_key, run.visit
                            )
                        } else {
                            format!("wf:{}:agent:{}:{}", run.id, step_key, run.visit)
                        };
                        let msg = ChatMessage {
                            id: format!("msg-{}", self.platform.id_gen.next_id()),
                            thread_id: card_thread_id.clone(),
                            sequence: 0,
                            client_request_key: Some(req_key),
                            sender_kind: canban_bots::ChatSenderKind::System,
                            sender_id: format!("workflow:{}", run.id),
                            profile_id: profile_id_opt.clone(),
                            external_sender: None,
                            parts: vec![canban_bots::ChatContentPart::Text {
                                text: prompt_text.clone(),
                            }],
                            status: canban_bots::ChatMessageStatus::Completed,
                            created_at: now_ms,
                            updated_at: now_ms,
                        };
                        let (saved, created) = db.append_chat_message(&msg)?;
                        (bot_id_opt, profile_id_opt, card_thread_id, saved, created)
                    } else {
                        let matched_bot = if let Some(ref raw_bot) = target_bot_raw {
                            let bot = crate::sessions::find_bot_by_target(db, raw_bot)?
                                .with_context(|| format!("Bot not found: {raw_bot}"))?;
                            ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                            Some(bot)
                        } else {
                            None
                        };
                        let role_free_runtime_id = if matched_bot.is_none()
                            && let Some(ref raw_rt) = target_runtime_raw
                            && !canban_types::is_legacy_role_id(raw_rt)
                        {
                            if let Some(rt) = config
                                .runtimes
                                .iter()
                                .find(|r| r.id == *raw_rt && !r.is_identity())
                            {
                                ensure!(rt.enabled, "Runtime '{}' is disabled", rt.id);
                                Some(rt.id.clone())
                            } else if canban_runtimes::resolve_engine(
                                &config,
                                raw_rt,
                                Some(&self.home),
                            )
                            .is_ok()
                            {
                                Some(raw_rt.clone())
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let (bot, thread) = resolve_bot_and_thread(
                            db,
                            matched_bot.as_ref().map(|b| b.id.as_str()),
                            Some(run.project_id.as_str()),
                            now_ms,
                        )?;
                        if self.acp_runtime.has_active_turn(&thread.id)
                            || reserved_threads.contains(&thread.id)
                        {
                            continue;
                        }
                        let scope_id = (!is_global_project_id(&run.project_id))
                            .then(|| run.project_id.clone());
                        let resource_ref =
                            Some(ResourceRef::new("workflow_run", run.id.clone(), scope_id));
                        let title = format!("Workflow step: {step_key}");
                        let retry_attempt = run
                            .inputs
                            .get("bot_retry_attempt")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let bot_req_key = if retry_attempt > 0 {
                            format!(
                                "wf:{}:agent:{}:{}:retry:{retry_attempt}",
                                run.id, step_key, run.visit
                            )
                        } else {
                            format!("wf:{}:agent:{}:{}", run.id, step_key, run.visit)
                        };
                        if let Some(rt_id) = role_free_runtime_id {
                            let msg = ChatMessage {
                                id: self.platform.id_gen.next_id(),
                                thread_id: thread.id.clone(),
                                sequence: 0,
                                client_request_key: Some(bot_req_key),
                                sender_kind: canban_bots::ChatSenderKind::System,
                                sender_id: format!("workflow:{}", run.id),
                                profile_id: Some(rt_id.clone()),
                                external_sender: None,
                                parts: vec![canban_bots::ChatContentPart::Text {
                                    text: prompt_text.clone(),
                                }],
                                status: canban_bots::ChatMessageStatus::Completed,
                                created_at: now_ms,
                                updated_at: now_ms,
                            };
                            let (saved, created) = db.append_chat_message(&msg)?;
                            (None, Some(rt_id), thread.id, saved, created)
                        } else {
                            let saved = BotPostRequest {
                                target: BotMessageTarget {
                                    bot_ref: Some(bot.id.as_str()),
                                    project_id: Some(run.project_id.as_str()),
                                    card_id: None,
                                },
                                title: Some(&title),
                                message: &prompt_text,
                                embed: None,
                                resource_ref,
                                client_request_key: Some(bot_req_key),
                            }
                            .persist(
                                db,
                                self.platform.id_gen.as_ref(),
                                now_ms,
                            )?;
                            if let Some(explicit_bot) = matched_bot {
                                (Some(explicit_bot.id), None, thread.id, saved, true)
                            } else {
                                (None, None, thread.id, saved, true)
                            }
                        }
                    };

                let cwd = card
                    .as_ref()
                    .and_then(|c| {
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
                    })
                    .or_else(|| {
                        (!is_global_project_id(&run.project_id))
                            .then(|| db.get::<Project>(&run.project_id).ok())
                            .flatten()
                            .map(|p| p.directory)
                            .filter(|d| !d.trim().is_empty())
                    });

                let source_trust = resolve_workflow_run_source_trust(db, &run, card.as_ref());

                run.inputs["bot_dispatch"] = json!({
                    "step": step_key,
                    "visit": run.visit,
                    "bot_id": resolved_bot_id,
                    "profile_id": resolved_profile_id,
                    "thread_id": thread_id,
                    "message_id": saved_msg.id,
                    "dispatched_at": now_ms,
                });
                run.history.push(json!({
                    "step": step_key,
                    "visit": run.visit,
                    "event": "bot_dispatched",
                    "bot_id": resolved_bot_id,
                    "profile_id": resolved_profile_id,
                    "thread_id": thread_id,
                    "at": now_ms,
                }));
                run.updated_at = now_ms;
                db.save(&run)?;

                let workspace_config = run.definition.workspace.clone();
                let project_id = run.project_id.clone();
                reserved_threads.insert(thread_id.clone());
                out.push(PendingBotDispatch {
                    run_id: run.id,
                    project_id,
                    step_key,
                    visit: run.visit,
                    card_id: run.card_id,
                    bot_id: resolved_bot_id,
                    profile_id: resolved_profile_id,
                    thread_id,
                    saved_msg,
                    saved_created,
                    prompt_text,
                    cwd,
                    source_trust,
                    workspace_config,
                });
            }
            Ok(out)
        })?;

        if dispatches.is_empty() {
            return Ok(false);
        }

        let mut had_failure = false;
        for mut item in dispatches {
            if item.saved_created {
                self.emit_chat_delta(&item.thread_id, &item.saved_msg);
            }
            let mut prep_err: Option<anyhow::Error> = None;
            if let Some(ref card_id) = item.card_id
                && item.workspace_config.create_worktree
            {
                match self.prepare_card_workspace_for_workflow(
                    card_id,
                    &item.project_id,
                    &item.workspace_config,
                ) {
                    Ok(ws_path) => {
                        item.cwd = Some(ws_path.to_string_lossy().into_owned());
                    }
                    Err(err) => {
                        prep_err = Some(err);
                    }
                }
            }
            let spawn_res = if let Some(err) = prep_err {
                Err(err)
            } else {
                server_arc.spawn_session_turn(crate::acp_runtime::SessionTurnRequest {
                    thread_id: item.thread_id.clone(),
                    prompt_text: item.prompt_text,
                    prompt_blocks: Vec::new(),
                    bot_id: item.bot_id.clone(),
                    profile_id: item.profile_id.clone(),
                    cwd: item.cwd,
                    source_trust: item.source_trust,
                    force_new_context: false,
                    extra_system_prompt: None,
                    workflow_run_id: Some(item.run_id.clone()),
                    workflow_step_key: Some(item.step_key.clone()),
                    workflow_visit: Some(item.visit),
                    card_id: item.card_id.clone(),
                    merge_batch_id: None,
                    trigger_message_id: Some(item.saved_msg.id.clone()),
                    client_request_key: item.saved_msg.client_request_key.clone(),
                })
            };
            if let Err(err) = spawn_res {
                let err_msg = err.to_string();
                let is_busy = err_msg.contains("already has an active agent turn")
                    || err_msg.contains("Agent concurrency budget reached");
                let fail_now = self.now_ms();
                let _ = self.store.lock().unwrap().write(|db| {
                    let Ok(mut run) = db.get::<WorkflowRun>(&item.run_id) else {
                        return Ok(());
                    };
                    if !run.active()
                        || run.state != "waiting_agent"
                        || run.step.as_deref() != Some(item.step_key.as_str())
                        || run.visit != item.visit
                    {
                        return Ok(());
                    }
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("bot_dispatch");
                    }
                    if is_busy {
                        run.updated_at = fail_now;
                        db.save(&run)?;
                        return Ok(());
                    }
                    if let Some(cid) = run.card_id.clone() {
                        run.state = "failed".into();
                        run.error = Some(err_msg.clone());
                        run.history.push(json!({
                            "step": item.step_key,
                            "visit": run.visit,
                            "event": "failed",
                            "error": err_msg,
                            "bot_id": item.bot_id,
                            "thread_id": item.thread_id,
                            "at": fail_now,
                        }));
                        run.updated_at = fail_now;
                        db.save(&run)?;
                        if let Ok(mut card) = db.get::<Card>(&cid) {
                            let _ = attention(db, &mut card, &err_msg, fail_now);
                            card.revision += 1;
                            let _ = db.save(&card);
                            let _ =
                                record_card_workflow_failed(db, &card, &run, &err_msg, fail_now);
                        } else {
                            let _ = db.append(canban_timeline::event_at(
                                &run.project_id,
                                &cid,
                                "workflow.failed",
                                "system",
                                &err_msg,
                                json!({
                                    "workflow_run_id": run.id,
                                    "step": run.step,
                                    "visit": run.visit,
                                    "state": run.state,
                                }),
                                fail_now,
                            ));
                        }
                        had_failure = true;
                    } else {
                        let _ = engine::WorkflowTx::at(db, fail_now).complete_cardless_agent(
                            &mut run,
                            json!({
                                "error": err_msg,
                                "message": err_msg,
                                "bot_id": item.bot_id,
                                "thread_id": item.thread_id,
                            }),
                            "failed",
                        );
                        had_failure = true;
                    }
                    Ok(())
                });
            }
        }
        self.emit("chat", None);
        self.emit("application", None);
        if had_failure {
            let _ = self.pump_autopilots();
        }
        Ok(true)
    }

    fn prepare_card_workspace_for_workflow(
        &self,
        card_id: &str,
        project_id: &str,
        workspace_config: &WorkspaceSettings,
    ) -> Result<PathBuf> {
        let (project, card) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let project: Project = db.get(project_id)?;
            let card: Card = db.get(card_id)?;
            (project, card)
        };
        let directory = card
            .workspace
            .as_ref()
            .map(|w| w.directory.clone())
            .unwrap_or_else(|| project.directory.clone());
        let ops = self.ops();
        let mut bound = project;
        bound.workflow.workspace = workspace_config.clone();
        bound.directory = directory.clone();
        ops.normalize_local_sync_base(&mut bound);

        let mut prepared = card.clone();
        if let Some(existing) = &card.workspace
            && existing.directory == directory
        {
            let path = if bound.workflow.workspace.create_worktree || card.worktree.is_some() {
                ops.resume(&self.home, &bound, &prepared)?
            } else {
                PathBuf::from(&existing.path)
            };
            return Ok(path);
        }

        let pr_tracking = self.prepare_pr_card_source(&prepared, &mut bound, &ops)?;
        let path = ops.prepare(&self.home, &bound, &prepared)?;
        let path_str = path.to_string_lossy().into_owned();
        if card.worktree.as_deref() != Some(path_str.as_str()) {
            self.git_changed();
        }
        prepared.worktree = Some(path_str.clone());
        let (branch, base_commit) = ops.workspace_head_meta(&path, &prepared);
        if let Some(target) = &pr_tracking
            && path != Path::new(&directory)
            && let Some(branch) = branch.as_deref().filter(|b| !b.is_empty())
        {
            ops.configure_pr_tracking(&path, branch, target)?;
        }
        let binding = WorkspaceBinding {
            directory,
            path: path_str,
            branch,
            base_commit,
            target_branch: bound.target_branch.clone(),
        };
        self.store.lock().unwrap().write(|db| {
            let mut current: Card = db.get(&card.id)?;
            if current.workspace.as_ref() != Some(&binding) {
                if let Some(old) = current.workspace.replace(binding.clone())
                    && old.directory != binding.directory
                {
                    current.workspace_history.push(old);
                    current.delivery = None;
                }
                current.worktree = Some(binding.path.clone());
                current.branch = binding.branch.clone();
                current.base_commit = binding.base_commit.clone();
                log(
                    db,
                    &current,
                    crate::CardEvent {
                        kind: "workspace.prepared",
                        actor: "system",
                        message: "Card workspace prepared",
                        terminal_id: None,
                        data: json!({"workspace": binding}),
                    },
                    self.now_ms(),
                )?;
                db.save(&current)?;
            }
            Ok(())
        })?;
        Ok(path)
    }
    pub(super) fn workflow_call(&self, method: &str, p: Value) -> Result<Value> {
        match method {
            "workflow.schema" => {
                let yaml = json!({
                    "schema":canban_workflow_engine::migrations::CURRENT,
                    "id":"Workflow ID",
                    "name":"Display name",
                    "scope":"optional: project (default) | global (host-level global schedules/scripts without Board columns or Cards)",
                    "enabled":"optional boolean, default true",
                    "env":"optional { KEY: VALUE } map applied to every `script` and `agent` step (overrides host env and built-in `CANBAN_*` context, overridden by `$CANBAN_ENV` and step `env`)",
                    "columns":[{"id":"column ID (e.g. backlog, design, develop, qa, review)","name":"Column display name"}],
                    "on":{"rule_id":{"event":"manual | card.created | card.column_entered | card.column_left | github.pr.ci_failed | github.pr.ci_succeeded | schedule | ...","cron":"optional 5-field POSIX cron expression or @hourly/@daily/@weekly/@monthly (makes this rule a scheduled trigger; GitHub Actions `on: { schedule: [{ cron: ... }] }` shorthand is also accepted)","timezone":"optional IANA timezone (e.g. UTC, Local, Asia/Shanghai, America/New_York) or fixed offset (+08:00); defaults to Local","overlap":"optional overlap policy when previous run is still active: skip (default) | queue | allow","card":"optional { column: 'develop', title: 'Nightly ({{date}})', body: '...' } — creates a scheduled Board Card on each run; omit `card` to run a Cardless Terminal Agent / Script (and use `on_failure` to escalate to an Agent that keeps its PTY alive on `--state blocked` for human input)","match":"EventSelector without types; Project scope implicit","start_at":"step ID","enabled":"optional boolean"}},
                    "steps":[{"id":"stable step ID","name":"optional display name","uses":"agent | script | card.move | approval | deliver | admit | condition | notify | complete (optional when top-level `run` is given)","run":"shorthand shell command (equivalent to `uses: script` + `with.run`; cannot be combined with non-script `uses` or `with.run`)","shell":"optional shorthand shell for `script` steps (default bash -eo pipefail; supports sh, zsh, python3, or custom command)","working_directory":"optional relative path within Card worktree (or Project directory / $CANBAN_HOME for global)","timeout_minutes":"optional integer script timeout (minutes)","timeout_seconds":"optional integer script timeout (seconds)","continue_on_error":"optional boolean for `script` steps, default false","on_failure":"optional target step ID jumped to ONCE on first non-zero script failure; second failure pauses in human review","env":"optional { KEY: VALUE } map applied on this `script` or `agent` step (highest precedence)","with":"arguments as described in step_types below","next":"optional explicit successor; defaults to next item; card.move may use $entry (target column entry rule start, or end of run)","on_changes_requested":"optional approval/deliver rework target","stage":"optional Board column this step belongs to (Studio Stage); inferred when absent","enabled":"optional boolean, default true; false skips the step at compile time and references continue at its successor (a disabled condition follows otherwise)"}]
                });
                let source_operations = json!({
                    "workflow.sources":{"project_id":"Project ID or `__global`"},
                    "workflow.check / workflow.apply":{"project_id":"Project ID or `__global`","revision":"collection revision from workflow.sources","sources":[{"filename":"name.yaml","source":"original YAML"}]},
                    "workflow.prompt":{"project_id":"Project ID or `__global`"},
                    "configuration.open":{"project_id":"Project ID or `__global`","runtime_id":"optional Runtime ID; defaults to host default_acp_agent","prompt":"optional reviewed Prompt","fresh":"explicit new conversation","auto_fresh":"start fresh when an ended session lacks exact resume"}
                });
                let step_types = json!({
                    "agent":{"bot":"optional Bot slug/ID (mutually exclusive with runtime)","runtime":"optional direct Runtime ID (mutually exclusive with bot); when both are omitted, uses the thread or host default agent runtime","instruction":"optional string; uses built-in step default prompt when omitted","env":"optional { KEY: VALUE } map layered after workflow env and $CANBAN_ENV","next":"optional step ID"},
                    "script":{"run":"command or multi-line script body (either top-level `run:` shorthand or `uses: script` + `with.run`)","shell":"optional interpreter (default bash with -eo pipefail, fallback sh -e; supports zsh, python3, etc.)","working_directory":"optional relative path inside the Card worktree (or Project dir)","timeout_minutes":"optional integer timeout in minutes (default 60)","timeout_seconds":"optional integer timeout in seconds","continue_on_error":"optional boolean, default false; proceed even on non-zero exit","on_failure":"optional target step ID jumped to ONCE on first failure (carries exit code and log tail in rework feedback); second consecutive failure pauses for human action","env":"optional { KEY: VALUE } map layered on top of workflow env and $CANBAN_ENV","outputs":"writes KEY=VALUE pairs or multiline delimiters to $CANBAN_OUTPUT (stored at outputs.<step_id>.<key>) and $CANBAN_ENV (shared with subsequent script & agent steps)","next":"optional step ID"},
                    "card.move":{"column":"column ID, or $next for the column after the step's stage","next":"optional step ID or $entry"},
                    "approval":{"title":"string","next":"optional step ID","rework":"optional step ID"},
                    "deliver":{"bot":"optional Bot slug/ID for automatic merge-conflict / batch-failure resolution (mutually exclusive with runtime)","runtime":"optional direct Runtime ID for automatic merge-conflict / batch-failure resolution (mutually exclusive with bot); defaults to host default agent runtime","target_branch":"optional target branch","strategy":"optional: rebase (default) | squash | merge","sync_upstream":"optional boolean, default true (false merges locally without pushing upstream)","batch_size":"optional integer 1..50, default 5; combines up to N queued Cards into one integration + test + push batch","test_command":"optional non-empty shell command executed once per integrated batch before fast-forward and push","max_conflict_attempts":"optional integer, default 3; merge conflicts or failed batch checks automatically route to the configured Bot, Runtime, or host default agent runtime up to this many times per run, then pause for a human; 0 disables","next":"optional step ID","rework":"optional step ID (human Request changes target)"},
                    "admit":{"agent_slot":"optional boolean, default true; wait for a free automatic Agent slot (scheduler.max_agents)","max_ready":"optional integer 1..100; at most this many Cards that passed this gate may remain in its column","next":"optional step ID","note":"waiting runs are admitted in Board order within their column"},
                    "condition":{"pointer":"JSON pointer into inputs/outputs/card (e.g. /card/source_trust or /outputs/<step_id>/<key>)","equals":"JSON value (e.g. external_pr | collaborator | local)","then":"step ID","otherwise":"step ID"},
                    "notify":{"message":"string","next":"optional step ID"},
                    "bot.post":{"bot":"target Bot slug","title":"optional string","message":"string","embed":"optional JSON RichEmbed payload","next":"optional step ID"},
                    "bot.ask":{"bot":"target Bot slug","title":"string","message":"string","options":[{"id":"choice_id","label":"button label","style":"optional primary|danger|secondary"}],"timeout_seconds":"optional integer timeout in seconds","on_timeout":"optional step ID jumped to on timeout","default_choice":"optional option id selected automatically on timeout","next":"optional step ID"},
                    "complete":{}
                });
                let parameters = json!({
                    "workflow.sources":{"project_id":"Project ID or `__global`"},
                    "workflow.check":{"project_id":"Project ID or `__global`","revision":"collection revision from workflow.sources","sources":[{"filename":"name.yaml","source":"original YAML"}]},
                    "workflow.apply":{"project_id":"Project ID or `__global`","revision":"collection revision from workflow.sources","sources":[{"filename":"name.yaml","source":"original YAML"}],"request_key":"optional idempotency key"},
                    "workflow.default.get":{},
                    "workflow.default.set":{"project_id":"Project ID (or pass sources array directly)","sources":[{"filename":"name.yaml","source":"original YAML"}],"request_key":"optional idempotency key"},
                    "workflow.default.reset":{"request_key":"optional idempotency key"},
                    "project.create":{"workflow_mode":"optional: default (uses saved global default if present, else built-in) | builtin | project","workflow_source_project_id":"optional Project ID to clone workflows from (implies workflow_mode: project)","workflow_yaml":"optional explicit single-file development.yaml override"},
                    "workflow.start":{"card_id":"Card ID","workflow_id":"published ID","entry":"entry name","request_key":"optional idempotency key"},
                    "workflow.get":{"workflow_id":"published ID","revision":"optional historical revision"},
                    "workflow.run":{"run_id":"WorkflowRun ID"},
                    "workflow.runs":{"card_id":"optional Card ID"},
                    "workflow.decide":{"run_id":"WorkflowRun ID","visit":"current run.visit","revision":"current Card.revision","decision":"approve | rework","feedback":"optional rework instructions","grant_reworks":"optional additional rework cycles when circuit breaker tripped","request_key":"optional idempotency key"},
                    "workflow.step.output":{"run_id":"WorkflowRun ID","step_id":"Step ID","visit":"optional visit number"},
                    "workflow.replay":{"run_id":"WorkflowRun ID","step_id":"Step ID to replay from","revision":"current Card.revision (when card-bound)","confirm_side_effects":"optional bool","skip_completed_side_effects":"optional bool (default true)","request_key":"optional idempotency key"},
                    "workflow.deliver":{"card_id":"Card ID","revision":"current Card.revision","request_key":"optional idempotency key"},
                    "workflow.stop":{"run_id":"WorkflowRun ID"},
                    "schedule.list":{"project_id":"optional Project ID or `__global`"},
                    "schedule.runs":{"project_id":"optional Project ID or `__global`","schedule_id":"optional ScheduleState ID","limit":"optional 1..200"},
                    "schedule.create":{"scope":"optional: global | project (default global if project_id omitted)","project_id":"Project ID or `__global`","name":"string","cron":"5-field cron or preset","timezone":"optional timezone","overlap":"optional: skip | queue | allow","mode":"script | script_agent | agent | card","script":"script body (for script modes)","shell":"optional shell","working_directory":"optional relative working dir","bot_id":"optional Bot slug/ID","runtime_id":"optional direct Runtime ID","instruction":"optional Agent instruction","card_column":"optional Card column","card_title":"optional Card title template","card_body":"optional Card body template","enabled":"optional bool","request_key":"optional idempotency key"},
                    "schedule.trigger":{"schedule_id":"ScheduleState ID (or project_id + filename/workflow_id + rule_id)","request_key":"optional idempotency key"},
                    "schedule.toggle":{"schedule_id":"ScheduleState ID (or project_id + filename + rule_id)","enabled":"boolean","request_key":"optional idempotency key"},
                    "schedule.delete":{"schedule_id":"ScheduleState ID (or project_id + filename + rule_id)","request_key":"optional idempotency key"},
                    "schedule.read_artifact":{"schedule_run_id":"ScheduledRun ID","path":"relative artifact path"},
                    "worktree.gc":{"merged_before":"duration like 7d (default 7d)","project_id":"optional Project ID","dry_run":"optional boolean"},
                    "card.hold_auto_merge":{"card_id":"Card ID","revision":"current Card.revision","hold":"optional boolean; toggles when omitted"},
                    "subscription.save":{"subscription_id":"omit for creation","revision":"current revision; 0 creates","enabled":"boolean; default false","selector":"EventSelector","target":"SubscriptionTarget"},
                    "subscription.deliveries":{"subscription_id":"optional subscription ID"},
                    "subscription.ack":{"delivery_id":"consumer receipt ID"},
                    "subscription.retry":{"delivery_id":"failed receipt ID"},
                    "event.list":{"after":"journal offset; default 0","limit":"1..500","selector":"optional EventSelector"}
                });
                Ok(json!({
                    "schema_version":canban_workflow_engine::migrations::CURRENT,
                    "supported_schemas":[canban_workflow_engine::migrations::BASELINE,canban_workflow_engine::migrations::CURRENT],
                    "authoring_format":"YAML 1.2",
                    "yaml":yaml,
                    "source_operations":source_operations,
                    "step_types":step_types,
                    "operations":["workflow.sources","workflow.check","workflow.apply","workflow.prompt","workflow.default.get","workflow.default.set","workflow.default.reset","workflow.list","workflow.get","workflow.start","workflow.runs","workflow.run","workflow.step.output","workflow.replay","workflow.decide","workflow.deliver","workflow.stop","schedule.list","schedule.runs","schedule.create","schedule.trigger","schedule.toggle","schedule.delete","schedule.read_artifact","worktree.gc","card.hold_auto_merge","event.list","subscription.save","subscription.list","subscription.deliveries","subscription.ack"],
                    "parameters":parameters,
                    "selector_fields":["project_id","card_id","repository","subject","types","column","changed_fields","actor","origin","source_kind","reason","reply_to","include_related","include_initial"],
                    "subscription_targets":[{"type":"consumer"},{"type":"workflow","workflow_id":"published ID","entry":"entry name","card_id":"optional fixed Card ID"}],
                    "workspace":{"create_worktree":"boolean","sync_base":"boolean","base_branch":"optional branch","remote":"remote name"},
                    "activation":"YAML apply atomically publishes sources, optional Board columns, and named triggers. Older schema versions upgrade automatically via linear workflow migrations. Future receipts/runs use the new revision; existing runs and captured receipts retain theirs."
                }))
            }
            "workflow.list" => {
                let store = self.store.lock().unwrap();
                let db = store.db();
                let project_id = p["project_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|raw| super::resolve_workflow_scope(db, raw))
                    .transpose()?;
                Ok(json!(
                    db.list::<WorkflowRevision>()?
                        .into_iter()
                        .filter(|w| {
                            project_id.as_deref().is_none_or(|id| id == w.project_id)
                                && p["workflow_id"]
                                    .as_str()
                                    .is_none_or(|id| id == w.workflow_id)
                        })
                        .collect::<Vec<_>>()
                ))
            }
            "workflow.get" => {
                let store = self.store.lock().unwrap();
                let w = if let Some(rev) = p["revision"].as_u64() {
                    store
                        .db()
                        .get::<WorkflowRevision>(&format!("{}:{rev}", strp(&p, "workflow_id")?))?
                } else {
                    latest(store.db(), strp(&p, "workflow_id")?)?
                };
                Ok(json!(w))
            }
            "workflow.runs" => Ok(json!(
                self.store
                    .lock()
                    .unwrap()
                    .db()
                    .list::<WorkflowRun>()?
                    .into_iter()
                    .filter(|r| {
                        p["card_id"]
                            .as_str()
                            .is_none_or(|v| r.card_id.as_deref() == Some(v))
                    })
                    .collect::<Vec<_>>()
            )),
            "workflow.run" => Ok(json!(
                self.store
                    .lock()
                    .unwrap()
                    .db()
                    .get::<WorkflowRun>(strp(&p, "run_id")?)?
            )),
            "workflow.step.output" => {
                let run_id = strp(&p, "run_id")?;
                let step_id = strp(&p, "step_id")?;
                let visit_filter = p["visit"].as_u64();
                let run: WorkflowRun = self.store.lock().unwrap().db().get(run_id)?;
                ensure!(
                    run.definition.steps.contains_key(step_id),
                    "Unknown step `{step_id}` in run `{run_id}`"
                );
                let output = run.outputs.get(step_id).cloned().unwrap_or(Value::Null);
                let history: Vec<Value> = run
                    .history
                    .iter()
                    .filter(|h| {
                        h["step"].as_str() == Some(step_id)
                            && visit_filter.is_none_or(|v| h["visit"].as_u64() == Some(v))
                    })
                    .cloned()
                    .collect();
                let parallel_state =
                    if run.inputs["parallel_state"]["step"].as_str() == Some(step_id) {
                        run.inputs["parallel_state"].clone()
                    } else {
                        Value::Null
                    };
                Ok(json!({
                    "run_id": run.id,
                    "step_id": step_id,
                    "output": output,
                    "history": history,
                    "parallel_state": parallel_state,
                }))
            }
            "workflow.replay" => {
                ensure!(
                    p["execution"].is_null(),
                    "Replaying a workflow step requires a user invocation"
                );
                let run_id = strp(&p, "run_id")?.to_owned();
                let step_id = strp(&p, "step_id")?.to_owned();
                let confirm_side_effects = p["confirm_side_effects"].as_bool().unwrap_or(false);
                let skip_completed_side_effects =
                    p["skip_completed_side_effects"].as_bool().unwrap_or(true);
                let restored_env = self.load_private_step_env_snapshot(&run_id, &step_id);
                let res = self.mutate(method, &p, |db| {
                    let mut run: WorkflowRun = db.get(&run_id)?;
                    let mut card_opt = match run.card_id.as_deref() {
                        Some(cid) => {
                            let c: Card = db.get(cid)?;
                            revise(&c, &p)?;
                            Some(c)
                        }
                        None => None,
                    };
                    let target_stage = db
                        .list::<WorkflowRevision>()?
                        .into_iter()
                        .find(|r| {
                            r.workflow_id == run.workflow_id
                                && r.revision == run.definition_revision
                        })
                        .and_then(|rev| rev.source_yaml)
                        .and_then(|src| canban_workflow_engine::source::parse(&src).ok())
                        .and_then(|doc| {
                            canban_workflow_engine::source::step_stages(&doc)
                                .get(&step_id)
                                .cloned()
                        });
                    let outcome = engine::WorkflowTx::at(db, self.now_ms()).replay(
                        card_opt.as_mut(),
                        &mut run,
                        engine::ReplayRequest {
                            step_id: &step_id,
                            target_stage: target_stage.as_deref(),
                            confirm_side_effects,
                            skip_completed_side_effects,
                            restored_env: restored_env.as_ref(),
                        },
                    )?;
                    match outcome {
                        engine::ReplayOutcome::RequiresConfirmation { side_effect_steps } => {
                            Ok(json!({
                                "replayed": false,
                                "requires_confirmation": true,
                                "side_effect_steps": side_effect_steps,
                                "run_id": run.id,
                                "step_id": step_id,
                            }))
                        }
                        engine::ReplayOutcome::Replayed => Ok(json!({
                            "replayed": true,
                            "requires_confirmation": false,
                            "run_id": run.id,
                            "card_id": run.card_id,
                            "revision": card_opt.as_ref().map(|c| c.revision),
                            "step_id": step_id,
                            "visit": run.visit,
                            "state": run.state,
                            "stage": card_opt.as_ref().map(|c| c.stage.clone()),
                        })),
                    }
                })?;
                if res["replayed"] == true {
                    let _ = self.pump_workflow_bot_outputs();
                    self.request_deliveries();
                    self.request_scripts();
                }
                Ok(res)
            }
            "workflow.start" => {
                let res = self.mutate(method, &p, |db| {
                    let mut card: Card = db.get(strp(&p, "card_id")?)?;
                    let w = latest(db, strp(&p, "workflow_id")?)?;
                    ensure!(card.project_id == w.project_id, "Wrong Project");
                    if let Some(source) = db
                        .list::<WorkflowSource>()?
                        .iter()
                        .find(|s| s.workflow_id == w.workflow_id)
                    {
                        ensure!(
                            source.enabled
                                && source
                                    .rules
                                    .get(strp(&p, "entry")?)
                                    .is_some_and(|r| r.enabled && r.event == "manual"),
                            "This Workflow entry is disabled or is not a manual trigger"
                        );
                    }
                    Ok(json!(engine::WorkflowTx::at(db, self.now_ms()).start(
                        &mut card,
                        engine::StartWorkflowSpec::new(
                            w.definition,
                            w.revision,
                            strp(&p, "entry")?,
                        ),
                    )?))
                })?;
                let _ = self.pump_workflow_bot_outputs();
                Ok(res)
            }
            "workflow.trigger" => self.workflow_trigger_rpc(p),
            "workflow.queue.cancel" => self.workflow_queue_cancel_rpc(p),
            "workflow.stop" => {
                let run_id = strp(&p, "run_id")?.to_owned();
                let mut stopped_card_id: Option<String> = None;
                let res = self.mutate(method, &p, |db| {
                    let run: WorkflowRun = db.get(&run_id)?;
                    ensure!(
                        p["execution"].is_null(),
                        "Stopping a workflow requires a user invocation"
                    );
                    ensure!(run.active(), "Workflow already ended");
                    if let Some(card_id) = run.card_id.as_deref() {
                        stopped_card_id = Some(card_id.to_owned());
                        stop_card(
                            db,
                            &self.herdr_client(),
                            card_id,
                            "cancelled",
                            self.now_ms(),
                        )?;
                        let mut card: Card = db.get(card_id)?;
                        card.human_gate = None;
                        card.attention = None;
                        card.revision += 1;
                        db.save(&card)?;
                    } else {
                        crate::scripts::kill_run_scripts_db(db, &self.herdr_client(), &run.id);
                        engine::WorkflowTx::at(db, self.now_ms()).stop_run(&run.id, "cancelled")?;
                    }
                    Ok(json!({"stopped":true,"live_agents_terminated":false}))
                })?;
                let cancelled_acp = self.cancel_workflow_turns(&run_id)
                    || self.cancel_parallel_branches_for_run(&run_id);
                if let Some(cid) = stopped_card_id {
                    self.cancel_card_workflow_turns(&cid);
                }
                if cancelled_acp {
                    Ok(json!({"stopped":true,"live_agents_terminated":true}))
                } else {
                    Ok(res)
                }
            }
            "workflow.decide" => {
                ensure!(
                    p["execution"].is_null(),
                    "Human decisions require a user invocation"
                );
                let res = self.mutate(method, &p, |db| {
                    let mut run: WorkflowRun = db.get(strp(&p, "run_id")?)?;
                    ensure!(
                        p["visit"].as_u64() == Some(run.visit as u64),
                        "Decision version changed"
                    );
                    let card_id = run
                        .card_id
                        .as_deref()
                        .context("Cardless workflow run does not support card approval")?;
                    let mut card: Card = db.get(card_id)?;
                    revise(&card, &p)?;
                    let decision = strp(&p, "decision")?;
                    ensure!(matches!(decision, "approve" | "rework"), "Invalid decision");
                    engine::WorkflowTx::at(db, self.now_ms()).approve(
                        &mut card,
                        &mut run,
                        engine::ApprovalDecision::from_flag_with_grant(
                            decision == "rework",
                            p["feedback"].as_str(),
                            p["grant_reworks"].as_u64().map(|v| v as u32),
                        ),
                    )?;
                    Ok(json!(run))
                })?;
                let _ = self.pump_workflow_bot_outputs();
                if matches!(
                    res["state"].as_str(),
                    Some("waiting_delivery" | "waiting_script")
                ) {
                    self.request_deliveries();
                    self.request_scripts();
                    if let Some(id) = res["id"].as_str() {
                        let store = self.store.lock().unwrap();
                        if let Ok(updated) = store.db().get::<WorkflowRun>(id) {
                            return Ok(json!(updated));
                        }
                    }
                }
                Ok(res)
            }
            "workflow.deliver" => {
                ensure!(
                    p["execution"].is_null(),
                    "Triggering auto-merge requires a user invocation"
                );
                let res = self.mutate(method, &p, |db| {
                    let mut card: Card = db.get(strp(&p, "card_id")?)?;
                    revise(&card, &p)?;
                    ensure!(card.active(), "Restore the Card before merging");
                    if let Some(mut run) = db
                        .list::<WorkflowRun>()?
                        .into_iter()
                        .find(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active())
                    {
                        let is_deliver = run.step.as_ref().is_some_and(|k| {
                            matches!(
                                run.definition.steps.get(k),
                                Some(WorkflowStep::Deliver { .. })
                            )
                        });
                        if is_deliver && run.state == "waiting_approval" {
                            engine::WorkflowTx::at(db, self.now_ms()).approve(
                                &mut card,
                                &mut run,
                                engine::ApprovalDecision::Approve,
                            )?;
                            return Ok(json!(run));
                        }
                        if is_deliver && run.state == "waiting_delivery" {
                            let now_ms = self.now_ms();
                            if card.hold_auto_merge || run.inputs["queued_at"].as_u64().is_none() {
                                run.inputs["queued_at"] = json!(
                                    engine::WorkflowTx::at(db, now_ms)
                                        .next_merge_queued_at(&card.project_id)?
                                );
                                run.updated_at = now_ms;
                                db.save(&run)?;
                            }
                            card.hold_auto_merge = false;
                            card.human_gate = None;
                            card.attention = None;
                            card.revision += 1;
                            db.save(&card)?;
                            return Ok(json!(run));
                        }
                        if is_deliver
                            && matches!(run.state.as_str(), "failed" | "blocked" | "waiting_agent")
                        {
                            engine::WorkflowTx::at(db, self.now_ms())
                                .requeue_delivery(&mut card, &mut run)?;
                            return Ok(json!(run));
                        }
                        bail!("Card workflow is currently active at another step");
                    }
                    // No active workflow run: find the latest enabled workflow on this Project
                    // containing a `Deliver` step and start directly from it.
                    let enabled_ids: std::collections::BTreeSet<String> = db
                        .list::<WorkflowSource>()?
                        .into_iter()
                        .filter(|s| s.project_id == card.project_id && s.enabled)
                        .map(|s| s.workflow_id)
                        .collect();
                    let mut latest_by_wf = std::collections::BTreeMap::new();
                    for w in db
                        .list::<WorkflowRevision>()?
                        .into_iter()
                        .filter(|w| w.project_id == card.project_id)
                    {
                        if enabled_ids.is_empty() || enabled_ids.contains(&w.workflow_id) {
                            latest_by_wf.insert(w.workflow_id.clone(), w);
                        }
                    }
                    let (w, step_id) = latest_by_wf
                        .into_values()
                        .find_map(|w| {
                            let stage_entry = w
                                .definition
                                .entries
                                .get(&card.stage)
                                .filter(|k| {
                                    matches!(
                                        w.definition.steps.get(*k),
                                        Some(WorkflowStep::Deliver { .. })
                                    )
                                })
                                .cloned();
                            let any_deliver = stage_entry.or_else(|| {
                                w.definition
                                    .steps
                                    .iter()
                                    .find(|(_, st)| matches!(st, WorkflowStep::Deliver { .. }))
                                    .map(|(k, _)| k.clone())
                            });
                            any_deliver.map(|k| (w, k))
                        })
                        .context(
                            "No Queue merge (deliver) step configured in this Project's workflow",
                        )?;
                    card.hold_auto_merge = false;
                    card.human_gate = None;
                    card.attention = None;
                    card.revision += 1;
                    db.save(&card)?;
                    let run = engine::WorkflowTx::at(db, self.now_ms()).start(
                        &mut card,
                        engine::StartWorkflowSpec::from_revision(w, &step_id, None),
                    )?;
                    Ok(json!(run))
                })?;
                self.request_deliveries();
                self.request_scripts();
                if let Some(id) = res["id"].as_str() {
                    let store = self.store.lock().unwrap();
                    if let Ok(updated) = store.db().get::<WorkflowRun>(id) {
                        return Ok(json!(updated));
                    }
                }
                Ok(res)
            }
            _ => bail!("Unknown workflow operation {method}"),
        }
    }
    pub(super) fn continue_card(&self, p: Value) -> Result<Value> {
        ensure!(
            p["execution"].is_null(),
            "Human review must be approved by the user, not an Agent invocation"
        );
        let config = self.config();
        let res = self.mutate("card.continue", &p, |db| {
            let mut card: Card = db.get(strp(&p, "card_id")?)?;
            revise(&card, &p)?;
            ensure!(card.active(), "Restore the Card before continuing");
            let approval_step = db.list::<WorkflowRun>()?.iter().any(|r| {
                r.card_id.as_deref() == Some(card.id.as_str())
                    && r.active()
                    && r.state == "waiting_approval"
            });
            let _gate = card
                .human_gate
                .clone()
                .context("Card is not waiting for human review")?;
            if let Some(run) = db
                .list::<WorkflowRun>()?
                .into_iter()
                .find(|r| r.card_id.as_deref() == Some(card.id.as_str()) && r.active())
            {
                let mut run = run;
                let now_ms = self.now_ms();
                if run.state == "waiting_approval" {
                    engine::WorkflowTx::at(db, now_ms).approve(
                        &mut card,
                        &mut run,
                        engine::ApprovalDecision::Approve,
                    )?;
                } else if run.step_is_deliver() {
                    engine::WorkflowTx::at(db, now_ms).requeue_delivery(&mut card, &mut run)?;
                } else if run.state == "failed"
                    && run.step.as_ref().is_some_and(|k| {
                        matches!(
                            run.definition.steps.get(k),
                            Some(WorkflowStep::Agent { .. })
                        )
                    })
                {
                    if let Some(obj) = run.inputs.as_object_mut() {
                        obj.remove("bot_dispatch");
                        let next_retry = obj
                            .get("bot_retry_attempt")
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .saturating_add(1);
                        obj.insert("bot_retry_attempt".into(), json!(next_retry));
                    }
                    run.state = "waiting_agent".into();
                    run.error = None;
                    run.updated_at = now_ms;
                    db.save(&run)?;
                    card.human_gate = None;
                    card.attention = None;
                } else {
                    stop_card(
                        db,
                        &self.herdr_client_with_config(config.clone()),
                        &card.id,
                        "superseded",
                        now_ms,
                    )?;
                    card.human_gate = None;
                    card.attention = None;
                    let stage = card.stage.clone();
                    if let Some(source) = db.list::<WorkflowSource>()?.into_iter().find(|s| {
                        s.project_id == card.project_id && s.enabled && s.rules.contains_key(&stage)
                    }) && let Ok(w) = published(db, &source.workflow_id)
                    {
                        engine::WorkflowTx::at(db, now_ms).start(
                            &mut card,
                            engine::StartWorkflowSpec::new(w.definition, w.revision, &stage),
                        )?;
                    }
                }
            } else {
                card.human_gate = None;
                card.attention = None;
            }
            card.revision += 1;
            if !approval_step {
                log(
                    db,
                    &card,
                    crate::CardEvent {
                        kind: "workflow.approved",
                        actor: "user",
                        message: "Human reviewed and continued the workflow",
                        terminal_id: None,
                        data: json!({}),
                    },
                    self.now_ms(),
                )?;
            }
            db.save(&card)?;
            Ok(json!(card))
        })?;
        if let Some(id) = res["id"].as_str() {
            self.cancel_card_workflow_turns(id);
        }
        let _ = self.pump_workflow_bot_outputs();
        self.request_deliveries();
        self.request_scripts();
        if let Some(id) = res["id"].as_str() {
            let store = self.store.lock().unwrap();
            if let Ok(updated) = store.db().get::<Card>(id) {
                return Ok(json!(updated));
            }
        }
        Ok(res)
    }
}
