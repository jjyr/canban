//! Bot CRUD, BotMemory, BotSchedules, and host-autonomous Main bot lifecycle.

use super::*;
use canban_bots::{
    Bot, BotMemory, BotSchedule, BotScope, ChatThread, DEFAULT_ACP_AGENT, DEFAULT_MAIN_TOOLSETS,
    MAIN_BOT_ID, MAIN_BOT_SLUG, MAIN_THREAD_ID, PermissionPolicy, PermissionPreset, ThreadOwner,
    allocate_project_bot_slug, bot_thread_id, is_reserved_bot_slug, is_valid_bot_slug,
    sanitize_bot_slug,
};

/// Normalizes an optional JSON `reasoning_effort` parameter (`null` or `""` clears to `None`;
/// non-empty strings are validated via [`canban_acp::normalize_reasoning_effort`]).
pub(crate) fn parse_reasoning_effort_param(v: &Value) -> Result<Option<String>> {
    if v.is_null() {
        return Ok(None);
    }
    let Some(raw) = v.as_str() else {
        bail!("reasoning_effort must be a string or null");
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let normalized = canban_acp::normalize_reasoning_effort(trimmed).with_context(|| {
        format!(
            "Invalid reasoning_effort '{trimmed}'; expected 'low', 'medium', 'high', or 'xhigh'"
        )
    })?;
    Ok(Some(normalized.to_owned()))
}

/// Normalizes an optional JSON `orchestrator` parameter (`null` or empty object clears to `None`).
pub(crate) fn parse_orchestrator_param(
    v: &Value,
) -> Result<Option<canban_bots::OrchestratorConfig>> {
    if v.is_null() {
        return Ok(None);
    }
    let cfg: canban_bots::OrchestratorConfig =
        serde_json::from_value(v.clone()).context("Invalid orchestrator config")?;
    Ok(cfg.into_non_empty())
}

/// Canonicalizes legacy `"chief"` bot ID / slug references to `"main"`.
pub(crate) fn canonical_bot_id(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("chief") {
        MAIN_BOT_ID
    } else {
        trimmed
    }
}

/// Canonicalizes legacy `"thread:bot:chief"` and shorthand `"thread:main"` thread ID references
/// to `"thread:bot:main"`.
pub(crate) fn canonical_thread_id(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed == "thread:bot:chief" || trimmed == "thread:main" {
        MAIN_THREAD_ID
    } else {
        trimmed
    }
}

/// Ensures the dedicated project-scoped Autopilot thread (`thread:autopilot:<project_id>`)
/// exists with `ThreadOwner::Resource(ResourceRef::new("autopilot", project_id, Some(project_id)))`,
/// `scope_id = Some(project_id)`, and `bot_id = Some(bot_id)`.
pub(crate) fn ensure_autopilot_thread(
    db: Db<'_>,
    project_id: &str,
    bot_id: &str,
    now_ms: u64,
) -> Result<ChatThread> {
    let tid = autopilot_thread_id(project_id);
    if let Some(mut existing) = db.get_chat_thread(&tid)? {
        let mut dirty = false;
        if existing.bot_id.as_deref() != Some(bot_id) {
            existing.bot_id = Some(bot_id.to_owned());
            dirty = true;
        }
        if existing.scope_id.as_deref() != Some(project_id) {
            existing.scope_id = Some(project_id.to_owned());
            dirty = true;
        }
        if existing.archived {
            existing.archived = false;
            dirty = true;
        }
        if dirty {
            db.save_chat_thread(&existing)?;
        }
        return Ok(existing);
    }
    let thread = ChatThread {
        id: tid,
        owner: ThreadOwner::Resource(ResourceRef::new(
            "autopilot",
            project_id,
            Some(project_id.to_owned()),
        )),
        scope_id: Some(project_id.to_owned()),
        bot_id: Some(bot_id.to_owned()),
        title: "Autopilot".to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: true,
        last_message_at: 0,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    };
    db.save_chat_thread(&thread)?;
    Ok(thread)
}

/// Resolves the default ACP agent identifier (`"agy"` | `"codex"` | `"pi"`) from config and
/// detected local ACP runtimes via the injected `CommandRunner`.
pub(crate) fn resolve_default_acp_agent(
    config: &Config,
    exec_runner: &dyn canban_exec::CommandRunner,
) -> String {
    if let Some(explicit) = config
        .default_acp_agent
        .as_deref()
        .and_then(canban_runtimes::AcpBackendKind::parse)
    {
        return explicit.as_str().to_owned();
    }
    let empty_env = std::collections::BTreeMap::new();
    let configured = canban_runtimes::AcpBackendKind::parse(&config.default_agent).or_else(|| {
        config
            .runtimes
            .iter()
            .find(|p| p.id == config.default_agent)
            .and_then(canban_runtimes::acp_backend_for_runtime)
    });
    if let Some(kind) = configured
        && canban_runtimes::find_acp_executable_with_runner(kind, &empty_env, exec_runner).is_some()
    {
        return kind.as_str().to_owned();
    }
    for kind in [
        canban_runtimes::AcpBackendKind::Agy,
        canban_runtimes::AcpBackendKind::Codex,
        canban_runtimes::AcpBackendKind::Pi,
    ] {
        if canban_runtimes::find_acp_executable_with_runner(kind, &empty_env, exec_runner).is_some()
        {
            return kind.as_str().to_owned();
        }
    }
    configured
        .map(|k| k.as_str().to_owned())
        .unwrap_or_else(|| DEFAULT_ACP_AGENT.to_owned())
}

pub(crate) fn normalize_acp_agent_from_input(raw: &str, config: &Config) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(kind) = canban_runtimes::AcpBackendKind::parse(trimmed) {
        return Some(kind.as_str().to_owned());
    }
    if let Some(profile) = config.runtimes.iter().find(|p| p.id == trimmed)
        && let Some(kind) = canban_runtimes::acp_backend_for_runtime(profile)
    {
        return Some(kind.as_str().to_owned());
    }
    Some(trimmed.to_owned())
}

/// Idempotently ensures the built-in global `Main` bot, its memory row, and its pinned primary
/// chat thread exist at startup using the first detected/default ACP runtime.
pub(crate) fn ensure_main_bot_in_tx(
    db: Db<'_>,
    config: &Config,
    exec_runner: &dyn canban_exec::CommandRunner,
    now_ms: u64,
) -> Result<()> {
    let default_agent = resolve_default_acp_agent(config, exec_runner);
    let main_bot = match db.get_bot(MAIN_BOT_ID)? {
        Some(mut existing) => {
            let mut changed = false;
            if !existing.enabled {
                existing.enabled = true;
                changed = true;
            }
            if existing.name == "Mentat" {
                existing.name = "Bot".to_owned();
                changed = true;
            }
            if existing.role_instruction.starts_with("You are Mentat,") {
                existing.role_instruction = canban_bots::DEFAULT_MAIN_ROLE_INSTRUCTION.to_owned();
                changed = true;
            }
            if changed {
                existing.updated_at = now_ms;
                db.save_bot(&existing)?;
            }
            existing
        }
        None => {
            let bot = Bot::default_main(now_ms, &default_agent);
            db.save_bot(&bot)?;
            bot
        }
    };
    if db.get_bot_memory(MAIN_BOT_ID)?.is_none() {
        db.save_bot_memory(&BotMemory {
            bot_id: MAIN_BOT_ID.to_owned(),
            content: String::new(),
            revision: 1,
            updated_at: now_ms,
        })?;
    }
    let owner = ThreadOwner::Bot {
        bot_id: MAIN_BOT_ID.to_owned(),
    };
    if let Some(mut existing_thread) = db
        .get_chat_thread_by_owner(&owner)?
        .or(db.get_chat_thread(MAIN_THREAD_ID)?)
    {
        if existing_thread.title == "Mentat" {
            existing_thread.title = "Bot".to_owned();
            db.save_chat_thread(&existing_thread)?;
        }
    } else {
        let thread = ChatThread {
            id: MAIN_THREAD_ID.to_owned(),
            owner,
            scope_id: None,
            bot_id: Some(MAIN_BOT_ID.to_owned()),
            title: main_bot.name,
            acp_agent: None,
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: true,
            last_message_at: now_ms,
            last_sequence: 0,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now_ms,
        };
        db.save_chat_thread(&thread)?;
    }
    Ok(())
}

impl AppServer {
    pub(crate) fn default_acp_agent(&self) -> String {
        let cfg = self.config();
        resolve_default_acp_agent(&cfg, self.platform.exec_runner.as_ref())
    }

    pub(super) fn bot_list_rpc(&self, p: Value) -> Result<Value> {
        let scope_filter = p
            .get("scope")
            .and_then(Value::as_str)
            .map(BotScope::from_str_lossy);
        let scope_id_filter = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let include_disabled = p["include_disabled"].as_bool().unwrap_or(true);
        let store = self.store.lock().unwrap();
        let mut bots = store.db().list_bots()?;
        if let Some(scope) = scope_filter {
            bots.retain(|b| b.scope == scope);
        }
        if let Some(scope_id) = scope_id_filter {
            bots.retain(|b| b.scope_id.as_deref() == Some(scope_id));
        }
        if !include_disabled {
            bots.retain(|b| b.enabled);
        }
        Ok(json!({ "bots": bots }))
    }

    pub(super) fn bot_get_rpc(&self, p: Value) -> Result<Value> {
        let store = self.store.lock().unwrap();
        let db = store.db();
        let bot = if let Some(id) = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
        {
            let cid = canonical_bot_id(id);
            db.get_bot(cid)?
                .or(db.get_bot_by_slug(cid)?)
                .with_context(|| format!("Bot not found: {id}"))?
        } else if let Some(slug) = p.get("slug").and_then(Value::as_str) {
            let cslug = canonical_bot_id(slug);
            db.get_bot_by_slug(cslug)?
                .with_context(|| format!("Bot not found: {slug}"))?
        } else {
            bail!("bot_id or slug is required");
        };
        let memory = db.get_bot_memory(&bot.id)?;
        let thread = db.get_chat_thread_by_owner(&ThreadOwner::Bot {
            bot_id: bot.id.clone(),
        })?;
        Ok(json!({
            "bot": bot,
            "memory": memory,
            "thread": thread,
        }))
    }

    pub(super) fn bot_create_rpc(&self, p: Value) -> Result<Value> {
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Bot name is required")?
            .to_owned();
        let scope = p
            .get("scope")
            .and_then(Value::as_str)
            .map(BotScope::from_str_lossy)
            .unwrap_or(BotScope::Specialist);
        ensure!(
            scope != BotScope::Project,
            "Project bots are retired; create a global or specialist bot instead."
        );
        let scope_id = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let cfg = self.config();
        let default_agent = self.default_acp_agent();
        let acp_agent = p
            .get("acp_agent")
            .and_then(Value::as_str)
            .and_then(|s| normalize_acp_agent_from_input(s, &cfg))
            .or_else(|| {
                p.get("profile_id")
                    .and_then(Value::as_str)
                    .and_then(|s| normalize_acp_agent_from_input(s, &cfg))
            })
            .unwrap_or(default_agent);
        let model = p
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mode = p
            .get("mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let reasoning_effort = match p.get("reasoning_effort") {
            Some(v) => parse_reasoning_effort_param(v)?,
            None => None,
        };
        let orchestrator = match p.get("orchestrator") {
            Some(v) => parse_orchestrator_param(v)?,
            None => None,
        };
        let orchestrator = if p.get("orchestrator").is_none()
            && !model
                .as_deref()
                .is_some_and(canban_bots::is_orchestrator_model_id)
        {
            None
        } else {
            orchestrator
        };
        let role_instruction = p
            .get("role_instruction")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let enabled_toolsets: Vec<String> = match p.get("enabled_toolsets") {
            Some(v) if !v.is_null() => serde_json::from_value(v.clone())?,
            _ => DEFAULT_MAIN_TOOLSETS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };
        let permission_policy =
            if let Some(raw_mode) = p.get("permission_mode").and_then(Value::as_str) {
                let preset = PermissionPreset::parse(raw_mode).with_context(|| {
                    format!("Invalid permission_mode '{raw_mode}'; expected 'strict' or 'auto'")
                })?;
                PermissionPolicy::from_preset(preset)
            } else if let Some(policy) = p.get("permission_policy").filter(|v| !v.is_null()) {
                serde_json::from_value(policy.clone())?
            } else {
                PermissionPolicy::default()
            };
        let enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let explicit_slug = p
            .get("slug")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let now_ms = self.now_ms();
        let bot_id = format!("bot-{}", self.next_id());

        let result = self.mutate("bot.create", &p, |db| {
            let mut used = db.list_bot_slugs()?;
            let slug = if let Some(raw_slug) = explicit_slug.as_deref() {
                ensure!(is_valid_bot_slug(raw_slug), "Invalid bot slug '{raw_slug}'");
                ensure!(
                    !is_reserved_bot_slug(raw_slug),
                    "Slug '{raw_slug}' is reserved"
                );
                ensure!(
                    !used.contains(raw_slug),
                    "Bot slug '{raw_slug}' is already in use"
                );
                raw_slug.to_owned()
            } else {
                let candidate = sanitize_bot_slug(&name);
                if !candidate.is_empty()
                    && !is_reserved_bot_slug(&candidate)
                    && !used.contains(&candidate)
                {
                    candidate
                } else {
                    allocate_project_bot_slug(&name, &bot_id, &mut used)
                }
            };

            let bot = Bot {
                id: bot_id.clone(),
                slug,
                name: name.clone(),
                scope,
                scope_id: scope_id.clone(),
                profile_id: acp_agent.clone(),
                acp_agent: acp_agent.clone(),
                model: model.clone(),
                mode: mode.clone(),
                reasoning_effort: reasoning_effort.clone(),
                orchestrator: orchestrator.clone(),
                role_instruction: role_instruction.clone(),
                enabled_toolsets: enabled_toolsets.clone(),
                permission_policy: permission_policy.clone(),
                external_bindings: std::collections::BTreeMap::new(),
                enabled,
                builtin: false,
                created_at: now_ms,
                updated_at: now_ms,
            };
            db.save_bot(&bot)?;
            db.save_bot_memory(&BotMemory {
                bot_id: bot.id.clone(),
                content: String::new(),
                revision: 1,
                updated_at: now_ms,
            })?;
            let thread = ChatThread {
                id: bot_thread_id(&bot.id),
                owner: ThreadOwner::Bot {
                    bot_id: bot.id.clone(),
                },
                scope_id: bot.scope_id.clone(),
                bot_id: Some(bot.id.clone()),
                title: bot.name.clone(),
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
            db.save_chat_thread(&thread)?;
            Ok(json!({
                "bot": bot,
                "thread": thread,
            }))
        })?;
        self.emit("chat", None);
        self.emit("schedules", None);
        Ok(result)
    }

    pub(super) fn bot_update_rpc(&self, p: Value) -> Result<Value> {
        let raw_bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?;
        let bot_id = canonical_bot_id(raw_bot_id).to_owned();
        let cfg = self.config();
        let now_ms = self.now_ms();
        let mut invalidate_sessions = false;
        let mut became_disabled = false;
        let mut runtime_switch_notice: Option<(String, ChatMessage)> = None;
        let result = self.mutate("bot.update", &p, |db| {
            let mut bot = db
                .get_bot(&bot_id)?
                .with_context(|| format!("Bot not found: {raw_bot_id}"))?;
            let orig_acp_agent = bot.acp_agent.clone();
            let orig_role_instruction = bot.role_instruction.clone();
            let orig_enabled_toolsets = bot.enabled_toolsets.clone();
            let orig_permission_policy = bot.permission_policy.clone();
            let orig_enabled = bot.enabled;

            let mut name_changed = false;
            if let Some(name) = p.get("name").and_then(Value::as_str).map(str::trim) {
                ensure!(!name.is_empty(), "Bot name cannot be empty");
                if bot.name != name {
                    bot.name = name.to_owned();
                    name_changed = true;
                }
            }
            if let Some(slug) = p
                .get("slug")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
            {
                if bot.is_main() {
                    ensure!(slug == MAIN_BOT_SLUG, "Cannot rename Main bot slug");
                } else {
                    ensure!(is_valid_bot_slug(&slug), "Invalid bot slug '{slug}'");
                    ensure!(!is_reserved_bot_slug(&slug), "Slug '{slug}' is reserved");
                    if slug != bot.slug {
                        let used = db.list_bot_slugs()?;
                        ensure!(!used.contains(&slug), "Bot slug '{slug}' is already in use");
                        bot.slug = slug;
                    }
                }
            } else if name_changed && !bot.is_main() {
                let mut used = db.list_bot_slugs()?;
                used.remove(&bot.slug);
                let candidate = sanitize_bot_slug(&bot.name);
                bot.slug = if !candidate.is_empty()
                    && !is_reserved_bot_slug(&candidate)
                    && !used.contains(&candidate)
                {
                    candidate
                } else {
                    allocate_project_bot_slug(&bot.name, &bot.id, &mut used)
                };
            }
            if let Some(acp_agent) = p
                .get("acp_agent")
                .and_then(Value::as_str)
                .and_then(|s| normalize_acp_agent_from_input(s, &cfg))
            {
                bot.acp_agent = acp_agent.clone();
                bot.profile_id = acp_agent;
            } else if let Some(profile_id) = p
                .get("profile_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                bot.profile_id = profile_id.to_owned();
                if let Some(norm) = normalize_acp_agent_from_input(profile_id, &cfg) {
                    bot.acp_agent = norm;
                }
            }
            if let Some(model_val) = p.get("model") {
                if model_val.is_null() {
                    bot.model = None;
                } else if let Some(s) = model_val.as_str() {
                    let trimmed = s.trim();
                    bot.model = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                }
            }
            if let Some(mode_val) = p.get("mode") {
                if mode_val.is_null() {
                    bot.mode = None;
                } else if let Some(s) = mode_val.as_str() {
                    let trimmed = s.trim();
                    bot.mode = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                }
            }
            if let Some(effort_val) = p.get("reasoning_effort") {
                bot.reasoning_effort = parse_reasoning_effort_param(effort_val)?;
            }
            if let Some(orch_val) = p.get("orchestrator") {
                bot.orchestrator = parse_orchestrator_param(orch_val)?;
            } else if p.get("model").is_some()
                && !bot
                    .model
                    .as_deref()
                    .is_some_and(canban_bots::is_orchestrator_model_id)
            {
                bot.orchestrator = None;
            }
            if let Some(role) = p.get("role_instruction").and_then(Value::as_str) {
                bot.role_instruction = role.to_owned();
            }
            if let Some(toolsets) = p.get("enabled_toolsets").filter(|v| !v.is_null()) {
                bot.enabled_toolsets = serde_json::from_value(toolsets.clone())?;
            }
            if let Some(raw_mode) = p.get("permission_mode").and_then(Value::as_str) {
                let preset = PermissionPreset::parse(raw_mode).with_context(|| {
                    format!("Invalid permission_mode '{raw_mode}'; expected 'strict' or 'auto'")
                })?;
                bot.permission_policy = PermissionPolicy::from_preset(preset);
            } else if let Some(policy) = p.get("permission_policy").filter(|v| !v.is_null()) {
                bot.permission_policy = serde_json::from_value(policy.clone())?;
            }
            if let Some(enabled) = p.get("enabled").and_then(Value::as_bool) {
                if bot.builtin || bot.is_main() {
                    ensure!(enabled, "Cannot disable built-in Main bot");
                }
                bot.enabled = enabled;
            }
            bot.updated_at = now_ms;
            db.save_bot(&bot)?;

            became_disabled = orig_enabled && !bot.enabled;
            if became_disabled {
                let _ =
                    crate::autopilot::pause_autopilots_for_unavailable_bot(db, &bot.id, now_ms)?;
            }
            invalidate_sessions = bot.acp_agent != orig_acp_agent
                || bot.role_instruction != orig_role_instruction
                || bot.enabled_toolsets != orig_enabled_toolsets
                || bot.permission_policy != orig_permission_policy
                || bot.enabled != orig_enabled;

            // Keep the bot's primary thread title aligned with its name, and record a visible
            // system divider when switching ACP runtime on a thread with existing history.
            let primary_thread = match db.get_chat_thread_by_owner(&ThreadOwner::Bot {
                bot_id: bot.id.clone(),
            })? {
                Some(th) => Some(th),
                None => db.get_chat_thread(&bot_thread_id(&bot.id))?,
            };
            if let Some(mut thread) = primary_thread {
                if thread.title != bot.name {
                    thread.title = bot.name.clone();
                    db.save_chat_thread(&thread)?;
                }
                if bot.acp_agent != orig_acp_agent && thread.last_sequence > 0 {
                    let rt_label = match bot.acp_agent.as_str() {
                        "agy" => "Antigravity",
                        "codex" => "Codex",
                        "pi" => "Pi",
                        other => other,
                    };
                    let msg = ChatMessage {
                        id: format!("msg-{}", self.next_id()),
                        thread_id: thread.id.clone(),
                        sequence: 0,
                        client_request_key: None,
                        sender_kind: ChatSenderKind::System,
                        sender_id: "system".to_owned(),
                        profile_id: None,
                        external_sender: None,
                        parts: vec![ChatContentPart::Text {
                            text: format!("Switched to {rt_label} · New session"),
                        }],
                        status: ChatMessageStatus::Completed,
                        created_at: now_ms,
                        updated_at: now_ms,
                    };
                    let (saved, _) = db.append_chat_message(&msg)?;
                    runtime_switch_notice = Some((thread.id, saved));
                }
            }
            Ok(json!({ "bot": bot }))
        })?;
        if became_disabled {
            self.cancel_bot_turns(&bot_id);
        } else if invalidate_sessions {
            self.invalidate_bot_sessions(&bot_id);
        }
        if let Some((tid, sys_msg)) = runtime_switch_notice {
            self.emit_chat_delta(&tid, &sys_msg);
        }
        self.emit("chat", None);
        self.emit("schedules", None);
        Ok(result)
    }

    pub(super) fn bot_delete_rpc(&self, p: Value) -> Result<Value> {
        let raw_bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?;
        let bot_id = canonical_bot_id(raw_bot_id).to_owned();
        ensure!(bot_id != MAIN_BOT_ID, "Cannot delete built-in Main bot");
        self.cancel_bot_turns(&bot_id);
        let result = self.mutate("bot.delete", &p, |db| {
            if let Some(bot) = db.get_bot(&bot_id)? {
                ensure!(!bot.builtin, "Cannot delete built-in bot");
            }
            for binding in db.list_channel_bindings(None, Some(&bot_id))? {
                db.delete_channel_binding(&binding.id)?;
            }
            for mut acc in db.list_channel_accounts()? {
                if acc.default_bot_id == bot_id {
                    acc.default_bot_id = MAIN_BOT_ID.to_owned();
                    acc.updated_at = self.now_ms();
                    db.save_channel_account(&acc)?;
                }
            }
            let _ =
                crate::autopilot::pause_autopilots_for_unavailable_bot(db, &bot_id, self.now_ms())?;
            let deleted = db.delete_bot(&bot_id)?;
            Ok(json!({
                "deleted": deleted,
                "bot_id": bot_id,
            }))
        })?;
        self.emit("chat", None);
        self.emit("schedules", None);
        Ok(result)
    }

    pub(super) fn bot_memory_get_rpc(&self, p: Value) -> Result<Value> {
        let raw_bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?;
        let bot_id = canonical_bot_id(raw_bot_id);
        let store = self.store.lock().unwrap();
        let db = store.db();
        ensure!(db.get_bot(bot_id)?.is_some(), "Bot not found: {raw_bot_id}");
        let memory = db.get_bot_memory(bot_id)?.unwrap_or(BotMemory {
            bot_id: bot_id.to_owned(),
            content: String::new(),
            revision: 1,
            updated_at: 0,
        });
        Ok(json!({ "memory": memory }))
    }

    pub(super) fn bot_memory_update_rpc(&self, p: Value) -> Result<Value> {
        let raw_bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?;
        let bot_id = canonical_bot_id(raw_bot_id).to_owned();
        let content = p
            .get("content")
            .and_then(Value::as_str)
            .context("content is required")?
            .to_owned();
        let expected_revision = p.get("expected_revision").and_then(Value::as_u64);
        let now_ms = self.now_ms();
        let result = self.mutate("bot.memory.update", &p, |db| {
            ensure!(
                db.get_bot(&bot_id)?.is_some(),
                "Bot not found: {raw_bot_id}"
            );
            if let Some(expected) = expected_revision
                && let Some(existing) = db.get_bot_memory(&bot_id)?
            {
                ensure!(
                    existing.revision == expected,
                    "409 Conflict: bot memory revision mismatch (expected {expected}, current {})",
                    existing.revision
                );
            }
            let updated = db.upsert_bot_memory(&bot_id, &content, now_ms)?;
            Ok(json!({ "memory": updated }))
        })?;
        self.invalidate_bot_sessions(&bot_id);
        self.emit("chat", None);
        self.emit("schedules", None);
        Ok(result)
    }

    /// Retired compatibility handler for `host.set_primary`.
    /// Every host autonomously owns its own enabled `Main` bot and is never demoted.
    pub(super) fn host_set_primary_rpc(&self, p: Value) -> Result<Value> {
        let force = p.get("force").and_then(Value::as_bool).unwrap_or(false);
        let now_ms = self.now_ms();
        let default_agent = self.default_acp_agent();
        self.store.lock().unwrap().write_topic("chat", |db| {
            let mut main_bot = db
                .get_bot(MAIN_BOT_ID)?
                .unwrap_or_else(|| Bot::default_main(now_ms, &default_agent));
            if !main_bot.enabled {
                main_bot.enabled = true;
                main_bot.updated_at = now_ms;
                db.save_bot(&main_bot)?;
            }
            Ok(())
        })?;
        Ok(json!({
            "primary_host_id": Value::Null,
            "is_primary": true,
            "retired": true,
            "force": force,
            "server_id": self.transport.identity,
        }))
    }

    pub(super) fn persist_default_acp_agent(&self, next_agent: String) -> Result<()> {
        let mut active = self.config.write().unwrap();
        let path = self.home.join("config/agents.json");
        let mut raw: Value = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path)?)?
        } else {
            serde_json::to_value(&*active)?
        };
        let sync_default_agent = active
            .runtimes
            .iter()
            .any(|p| p.id == next_agent && p.enabled && !p.is_identity());
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("default_acp_agent".to_owned(), json!(&next_agent));
            if sync_default_agent {
                obj.insert("default_agent".to_owned(), json!(&next_agent));
            }
        }
        canban_context::atomic_with_durability(
            &path,
            &serde_json::to_vec_pretty(&raw)?,
            self.platform.fs_durability,
        )?;
        active.default_acp_agent = Some(next_agent.clone());
        if sync_default_agent {
            active.default_agent = next_agent;
        }
        drop(active);
        self.emit("configuration", None);
        self.emit("acp_runtimes", None);
        Ok(())
    }

    pub(super) fn bot_schedule_list_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(canonical_bot_id)
            .filter(|s| !s.is_empty());
        let scope_id = p
            .get("project_id")
            .or_else(|| p.get("scope_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut schedules = self.store.lock().unwrap().db().list_bot_schedules(bot_id)?;
        if let Some(scope) = scope_id {
            schedules.retain(|s| s.scope_id.as_deref().unwrap_or(GLOBAL_PROJECT_ID) == scope);
        }
        Ok(json!({ "schedules": schedules }))
    }

    pub(super) fn bot_schedule_create_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(canonical_bot_id)
            .filter(|s| !s.is_empty())
            .unwrap_or(MAIN_BOT_ID)
            .to_owned();
        let raw_scope = p
            .get("project_id")
            .or_else(|| p.get("scope_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let name = strp(&p, "name")?.trim().to_owned();
        if name.is_empty() {
            bail!("Schedule name must be non-empty");
        }
        let cron = strp(&p, "cron")?.trim().to_owned();
        if cron.is_empty() {
            bail!("Cron expression must be non-empty");
        }
        let timezone = p
            .get("timezone")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let prompt = strp(&p, "prompt")?.trim().to_owned();
        if prompt.is_empty() {
            bail!("Schedule prompt must be non-empty");
        }
        let enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);

        // Validate cron expression and timezone up front.
        canban_types::cron::parse_schedule(&cron, timezone.as_deref())
            .map_err(|err| anyhow::anyhow!("Invalid cron schedule '{cron}': {err}"))?;

        let now_ms = self.now_ms();
        let next_run_at = if enabled {
            let next =
                canban_scheduler::timers::compute_next_run_at(&cron, timezone.as_deref(), now_ms)
                    .with_context(|| format!("Cron schedule '{cron}' has no upcoming run time"))?;
            Some(next)
        } else {
            None
        };

        let schedule = self.store.lock().unwrap().write_topic("schedules", |db| {
            let bot = db
                .get_bot(&bot_id)?
                .with_context(|| format!("Bot not found: {bot_id}"))?;
            let scope_id = match raw_scope.as_deref() {
                None => GLOBAL_PROJECT_ID.to_owned(),
                Some(raw) if is_global_project_id(raw) => GLOBAL_PROJECT_ID.to_owned(),
                Some(raw) => super::resolve_project_id(db, raw).unwrap_or_else(|_| raw.to_owned()),
            };
            let sched = BotSchedule {
                id: format!("bsched-{}", self.next_id()),
                bot_id: bot.id,
                scope_id: Some(scope_id),
                name,
                cron,
                timezone,
                prompt,
                enabled,
                next_run_at,
                last_run_at: None,
                last_status: None,
                created_at: now_ms,
                updated_at: now_ms,
            };
            db.save_bot_schedule(&sched)?;
            Ok(sched)
        })?;
        self.emit("schedules", None);
        Ok(json!({ "schedule": schedule }))
    }

    pub(super) fn bot_schedule_update_rpc(&self, p: Value) -> Result<Value> {
        let id = strp(&p, "id")?.trim().to_owned();
        if id.is_empty() {
            bail!("Schedule id is required");
        }
        let now_ms = self.now_ms();
        let schedule = self.store.lock().unwrap().write_topic("schedules", |db| {
            let mut sched = db
                .get_bot_schedule(&id)?
                .with_context(|| format!("Bot schedule not found: {id}"))?;
            let was_enabled = sched.enabled;
            let mut timing_changed = false;

            if let Some(scope_val) = p.get("project_id").or_else(|| p.get("scope_id")) {
                if scope_val.is_null() {
                    sched.scope_id = Some(GLOBAL_PROJECT_ID.to_owned());
                } else if let Some(raw) = scope_val.as_str().map(str::trim) {
                    if raw.is_empty() || is_global_project_id(raw) {
                        sched.scope_id = Some(GLOBAL_PROJECT_ID.to_owned());
                    } else {
                        sched.scope_id = Some(
                            super::resolve_project_id(db, raw).unwrap_or_else(|_| raw.to_owned()),
                        );
                    }
                }
            }

            if let Some(name) = p.get("name").and_then(Value::as_str) {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    bail!("Schedule name must be non-empty");
                }
                sched.name = trimmed.to_owned();
            }
            if let Some(prompt) = p.get("prompt").and_then(Value::as_str) {
                let trimmed = prompt.trim();
                if trimmed.is_empty() {
                    bail!("Schedule prompt must be non-empty");
                }
                sched.prompt = trimmed.to_owned();
            }
            if let Some(cron) = p.get("cron").and_then(Value::as_str) {
                let trimmed = cron.trim();
                if trimmed.is_empty() {
                    bail!("Cron expression must be non-empty");
                }
                if sched.cron != trimmed {
                    sched.cron = trimmed.to_owned();
                    timing_changed = true;
                }
            }
            if let Some(tz_val) = p.get("timezone") {
                let next_tz = if tz_val.is_null() {
                    None
                } else {
                    tz_val
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                };
                if sched.timezone != next_tz {
                    sched.timezone = next_tz;
                    timing_changed = true;
                }
            }
            if let Some(enabled) = p.get("enabled").and_then(Value::as_bool) {
                sched.enabled = enabled;
            }

            if timing_changed || (!was_enabled && sched.enabled) || sched.enabled {
                canban_types::cron::parse_schedule(&sched.cron, sched.timezone.as_deref())
                    .map_err(|err| {
                        anyhow::anyhow!("Invalid cron schedule '{}': {err}", sched.cron)
                    })?;
            }

            if !sched.enabled {
                sched.next_run_at = None;
            } else if timing_changed || !was_enabled || sched.next_run_at.is_none() {
                let next = canban_scheduler::timers::compute_next_run_at(
                    &sched.cron,
                    sched.timezone.as_deref(),
                    now_ms,
                )
                .with_context(|| {
                    format!("Cron schedule '{}' has no upcoming run time", sched.cron)
                })?;
                sched.next_run_at = Some(next);
            }

            sched.updated_at = now_ms;
            db.save_bot_schedule(&sched)?;
            Ok(sched)
        })?;
        self.emit("schedules", None);
        Ok(json!({ "schedule": schedule }))
    }

    pub(super) fn bot_schedule_delete_rpc(&self, p: Value) -> Result<Value> {
        let id = strp(&p, "id")?.trim().to_owned();
        if id.is_empty() {
            bail!("Schedule id is required");
        }
        let deleted = self
            .store
            .lock()
            .unwrap()
            .write_topic("schedules", |db| db.delete_bot_schedule(&id))?;
        if deleted {
            self.emit("schedules", None);
        }
        Ok(json!({ "deleted": deleted, "id": id }))
    }

    pub(super) fn bot_schedule_trigger_rpc(&self, p: Value) -> Result<Value> {
        let id = strp(&p, "id")?.trim().to_owned();
        if id.is_empty() {
            bail!("Schedule id is required");
        }
        self.trigger_bot_schedule_now(&id)
    }

    pub(super) fn acp_runtimes_list_rpc(&self, p: Value) -> Result<Value> {
        let force_refresh = p
            .get("force_refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !force_refresh {
            return Ok(
                self.build_acp_runtimes_list_response(&std::collections::BTreeMap::new(), true)
            );
        }
        self.block_on_acp(self.acp_runtimes_list_rpc_async(p))
    }

    pub(crate) async fn acp_runtimes_list_rpc_async(&self, p: Value) -> Result<Value> {
        let force_refresh = p
            .get("force_refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !force_refresh {
            return Ok(
                self.build_acp_runtimes_list_response(&std::collections::BTreeMap::new(), true)
            );
        }

        // Ensure any persisted disk capabilities are loaded BEFORE force-refresh probes run so
        // failed probes retain prior cache and later reads do not clobber fresh probe results.
        let _ = self.acp_agent_capabilities();
        self.clear_runtime_probe_throttle();
        self.clear_model_probe_caches();
        if self.platform.exec_runner.is_system() {
            let _ = self
                .run_work(|| {
                    canban_pty::refresh_local_shell_path_if_stale(std::time::Duration::ZERO);
                })
                .await;
        }

        let allow_system_fs =
            self.platform.exec_runner.is_system() && !self.acp_runtime.is_custom_transport();
        let probe_one = |kind: canban_runtimes::AcpBackendKind| async move {
            let empty_env = std::collections::BTreeMap::new();
            let found_path = canban_runtimes::find_acp_executable_with_runner(
                kind,
                &empty_env,
                self.platform.exec_runner.as_ref(),
            )?;
            let prog = found_path.to_string_lossy().into_owned();
            let res = self.probe_acp_runtime_now(kind, Some(prog)).await;
            Some((kind, kind.as_str().to_owned(), res))
        };
        let (r_agy, r_codex, r_pi) = tokio::join!(
            probe_one(canban_runtimes::AcpBackendKind::Agy),
            probe_one(canban_runtimes::AcpBackendKind::Codex),
            probe_one(canban_runtimes::AcpBackendKind::Pi),
        );

        let catalog = canban_runtimes::builtin_catalog();
        let mut probe_errors = std::collections::BTreeMap::new();
        let mut any_emitted = false;
        let mut any_succeeded = false;
        for outcome in [r_agy, r_codex, r_pi].into_iter().flatten() {
            let (kind, id, res) = outcome;
            match res {
                Ok((changed, had_models)) => {
                    any_succeeded = true;
                    if changed {
                        any_emitted = true;
                    }
                    if kind == canban_runtimes::AcpBackendKind::Codex
                        && !had_models
                        && allow_system_fs
                    {
                        let existing_caps = self.acp_runtime.cached_capabilities("codex");
                        if existing_caps.as_ref().is_none_or(|c| c.models.is_empty()) {
                            let (disk_models, from_disk) =
                                codex_models_from_disk_or_catalog(&catalog, true);
                            if from_disk && !disk_models.is_empty() {
                                let mut caps = existing_caps.unwrap_or_default();
                                caps.models = disk_models;
                                if caps.current_model_id.is_none() {
                                    caps.current_model_id =
                                        caps.models.first().map(|m| m.id.clone());
                                }
                                if caps.current_effort.is_none()
                                    && let Some(cur_id) = caps.current_model_id.as_deref()
                                {
                                    caps.current_effort = caps
                                        .models
                                        .iter()
                                        .find(|m| m.id.eq_ignore_ascii_case(cur_id))
                                        .and_then(|m| m.default_effort.clone());
                                }
                                if self.record_acp_capabilities("codex", caps) {
                                    any_emitted = true;
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    self.mark_runtime_probed(&id);
                    if kind == canban_runtimes::AcpBackendKind::Codex && allow_system_fs {
                        let existing_caps = self.acp_runtime.cached_capabilities("codex");
                        if existing_caps.as_ref().is_none_or(|c| c.models.is_empty()) {
                            let (disk_models, from_disk) =
                                codex_models_from_disk_or_catalog(&catalog, true);
                            if from_disk && !disk_models.is_empty() {
                                let mut caps = existing_caps.unwrap_or_default();
                                caps.models = disk_models;
                                if caps.current_model_id.is_none() {
                                    caps.current_model_id =
                                        caps.models.first().map(|m| m.id.clone());
                                }
                                if caps.current_effort.is_none()
                                    && let Some(cur_id) = caps.current_model_id.as_deref()
                                {
                                    caps.current_effort = caps
                                        .models
                                        .iter()
                                        .find(|m| m.id.eq_ignore_ascii_case(cur_id))
                                        .and_then(|m| m.default_effort.clone());
                                }
                                if self.record_acp_capabilities("codex", caps) {
                                    any_emitted = true;
                                }
                            }
                        }
                    }
                    probe_errors.insert(id, err);
                }
            }
        }

        if any_succeeded && !any_emitted {
            self.emit("acp_runtimes", None);
        }

        Ok(self.build_acp_runtimes_list_response(&probe_errors, false))
    }

    fn build_acp_runtimes_list_response(
        &self,
        probe_errors: &std::collections::BTreeMap<String, String>,
        spawn_bg_if_empty: bool,
    ) -> Value {
        let empty_env = std::collections::BTreeMap::new();
        let cfg = self.config();
        let default_agent = self.default_acp_agent();
        let cached_caps = self.acp_agent_capabilities();
        let catalog = canban_runtimes::builtin_catalog();
        let allow_system_fs =
            self.platform.exec_runner.is_system() && !self.acp_runtime.is_custom_transport();
        let specs = [
            (canban_runtimes::AcpBackendKind::Agy, "Antigravity (agy)"),
            (canban_runtimes::AcpBackendKind::Codex, "Codex (codex)"),
            (canban_runtimes::AcpBackendKind::Pi, "Pi (pi)"),
        ];
        let runtimes: Vec<Value> = specs
            .into_iter()
            .map(|(kind, label)| {
                let id = kind.as_str();
                let found_path = canban_runtimes::find_acp_executable_with_runner(
                    kind,
                    &empty_env,
                    self.platform.exec_runner.as_ref(),
                );
                let bin = found_path
                    .as_deref()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| canban_runtimes::acp_binary_for_backend(kind))
                    .to_owned();
                let installed = found_path.is_some();
                let mut caps = cached_caps.get(id).cloned();
                if spawn_bg_if_empty
                    && installed
                    && caps.as_ref().is_none_or(|c| c.models.is_empty())
                    && !self.acp_runtime.is_custom_transport()
                {
                    self.maybe_spawn_background_commands_probe(id);
                }
                // Populate Codex models from fresh `~/.codex/models_cache.json` (on real hosts)
                // or catalog fallback with per-model `supported_efforts` when live handshake has
                // not populated a dynamic model list.
                if kind == canban_runtimes::AcpBackendKind::Codex
                    && installed
                    && caps.as_ref().is_none_or(|c| c.models.is_empty())
                {
                    let mut fallback = caps.unwrap_or_default();
                    let (models, _) = codex_models_from_disk_or_catalog(&catalog, allow_system_fs);
                    if !models.is_empty() {
                        fallback.models = models;
                        if fallback.current_model_id.is_none() {
                            fallback.current_model_id =
                                fallback.models.first().map(|m| m.id.clone());
                        }
                        if fallback.current_effort.is_none()
                            && let Some(cur_id) = fallback.current_model_id.as_deref()
                        {
                            fallback.current_effort = fallback
                                .models
                                .iter()
                                .find(|m| m.id.eq_ignore_ascii_case(cur_id))
                                .and_then(|m| m.default_effort.clone());
                        }
                    }
                    caps = Some(fallback);
                }
                let acp_backend = match kind {
                    canban_runtimes::AcpBackendKind::Agy => canban_acp::AcpBackendKind::Agy,
                    canban_runtimes::AcpBackendKind::Codex => canban_acp::AcpBackendKind::Codex,
                    canban_runtimes::AcpBackendKind::Pi => canban_acp::AcpBackendKind::Pi,
                };
                let caps =
                    caps.map(|c| canban_acp::normalize_capabilities_for_backend(acp_backend, &c));
                let rt_defaults = self.resolve_runtime_defaults(&cfg, acp_backend, None);
                let (default_model, default_effort, default_orchestrator) =
                    normalize_runtime_defaults_for_caps(acp_backend, rt_defaults, caps.as_ref());
                let mut entry = json!({
                    "id": id,
                    "name": label,
                    "binary": bin,
                    "installed": installed,
                    "path": found_path.map(|p| p.to_string_lossy().into_owned()),
                    "is_default": default_agent == id,
                    "supports_orchestrator": kind == canban_runtimes::AcpBackendKind::Agy,
                    "orchestration_caps": kind.orchestration_caps(),
                    "capabilities": caps,
                    "default_model": default_model,
                    "default_effort": default_effort,
                    "default_orchestrator": default_orchestrator,
                });
                if let Some(err) = probe_errors.get(id) {
                    entry["probe_error"] = json!(err);
                }
                entry
            })
            .collect();
        json!({
            "default_acp_agent": default_agent,
            "runtimes": runtimes,
        })
    }

    pub(super) fn acp_runtimes_set_default_rpc(&self, p: Value) -> Result<Value> {
        let raw = p
            .get("agent")
            .or_else(|| p.get("acp_agent"))
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("agent is required")?;
        let kind = canban_runtimes::AcpBackendKind::parse(raw).with_context(|| {
            format!("Unsupported agent runtime '{raw}'; expected agy, codex, or pi")
        })?;
        let agent = kind.as_str().to_owned();
        self.persist_default_acp_agent(agent.clone())?;
        Ok(json!({ "default_acp_agent": agent }))
    }
}

fn codex_models_from_disk_or_catalog(
    catalog: &[canban_runtimes::CatalogEntry],
    allow_system_fs: bool,
) -> (Vec<canban_acp::AcpModelOption>, bool) {
    let meta = catalog.iter().find(|m| m.id == "codex");
    let (raw_models, from_disk) = if allow_system_fs
        && let Some(disk_models) = crate::agents::probe_codex_cached_models_opt()
    {
        (disk_models, true)
    } else if let Some(meta) = meta {
        (meta.default_models.clone(), false)
    } else {
        (Vec::new(), false)
    };
    let models = raw_models
        .iter()
        .map(|m| {
            let supported_efforts = if let Some(effs) = m.supported_efforts.as_ref()
                && !effs.is_empty()
            {
                effs.clone()
            } else if let Some(meta) = meta {
                canban_runtimes::model_supported_efforts(meta, &raw_models, Some(m.id.as_str()))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            canban_acp::AcpModelOption {
                id: m.id.clone(),
                name: m.label.clone(),
                description: None,
                supported_efforts,
                default_effort: m.default_effort.clone(),
                effort_labels: m.effort_labels.clone(),
            }
        })
        .collect();
    (models, from_disk)
}

fn normalize_runtime_defaults_for_caps(
    backend: canban_acp::AcpBackendKind,
    defaults: canban_runtimes::RuntimeDefaults,
    caps: Option<&canban_acp::AcpAgentCapabilities>,
) -> (
    Option<String>,
    Option<String>,
    Option<canban_bots::OrchestratorConfig>,
) {
    let raw_model = defaults
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut effort = defaults
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    if let Some(ref m) = raw_model
        && backend == canban_acp::AcpBackendKind::Agy
        && canban_bots::is_orchestrator_model_id(m)
    {
        let orch = defaults
            .orchestrator
            .and_then(canban_bots::OrchestratorConfig::into_non_empty)
            .or_else(|| canban_bots::legacy_agy_orchestrator_preset(m));
        return (
            Some(canban_bots::ORCHESTRATOR_MODEL_ID.to_owned()),
            None,
            orch,
        );
    }

    let model = raw_model.map(|m| {
        if let Some((base, suffix_eff)) = canban_runtimes::split_agy_effort_suffix(&m)
            && caps.is_some_and(|c| c.models.iter().any(|opt| opt.id.eq_ignore_ascii_case(base)))
        {
            if effort.is_none() {
                effort = Some(suffix_eff.to_owned());
            }
            base.to_owned()
        } else {
            m
        }
    });

    if let (Some(mid), Some(c)) = (model.as_deref(), caps)
        && let Some(matched) = c.models.iter().find(|opt| opt.id.eq_ignore_ascii_case(mid))
    {
        if matched.supported_efforts.is_empty() {
            effort = None;
        } else if let Some(ref eff) = effort {
            let ok = matched
                .supported_efforts
                .iter()
                .any(|s| s.eq_ignore_ascii_case(eff))
                || (eff.eq_ignore_ascii_case("xhigh")
                    && matched
                        .supported_efforts
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case("max")));
            if !ok {
                effort = None;
            }
        }
    }

    (model, effort, None)
}
