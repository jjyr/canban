//! Bot CRUD, BotMemory, Project Bot auto-provisioning, Chief export/import, and Primary Host switching.

use super::*;
use canban_bots::{
    Bot, BotMemory, BotSchedule, BotScope, ChatThread, ChiefExportBundle, DEFAULT_ACP_AGENT,
    DEFAULT_PROJECT_TOOLSETS, MAIN_BOT_ID, MAIN_BOT_SLUG, MAIN_THREAD_ID, PermissionPolicy,
    PermissionPreset, ThreadOwner, allocate_project_bot_slug, bot_thread_id, is_reserved_bot_slug,
    is_valid_bot_slug, sanitize_bot_slug,
};

/// Canonicalizes legacy `"chief"` bot ID / slug references to `"main"`.
pub(crate) fn canonical_bot_id(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("chief") {
        MAIN_BOT_ID
    } else {
        trimmed
    }
}

/// Canonicalizes legacy `"thread:bot:chief"` thread ID references to `"thread:bot:main"`.
pub(crate) fn canonical_thread_id(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed == "thread:bot:chief" {
        MAIN_THREAD_ID
    } else {
        trimmed
    }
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
        .and_then(canban_profiles::AcpBackendKind::parse)
    {
        return explicit.as_str().to_owned();
    }
    let empty_env = std::collections::BTreeMap::new();
    let configured = canban_profiles::AcpBackendKind::parse(&config.default_agent).or_else(|| {
        config
            .profiles
            .iter()
            .find(|p| p.id == config.default_agent)
            .and_then(canban_profiles::acp_backend_for_profile)
    });
    if let Some(kind) = configured {
        let bin = canban_profiles::acp_binary_for_backend(kind);
        if canban_profiles::find_local_executable_with_runner(bin, &empty_env, exec_runner)
            .is_some()
        {
            return kind.as_str().to_owned();
        }
    }
    for kind in [
        canban_profiles::AcpBackendKind::Agy,
        canban_profiles::AcpBackendKind::Codex,
        canban_profiles::AcpBackendKind::Pi,
    ] {
        let bin = canban_profiles::acp_binary_for_backend(kind);
        if canban_profiles::find_local_executable_with_runner(bin, &empty_env, exec_runner)
            .is_some()
        {
            return kind.as_str().to_owned();
        }
    }
    configured
        .map(|k| k.as_str().to_owned())
        .unwrap_or_else(|| DEFAULT_ACP_AGENT.to_owned())
}

fn normalize_acp_agent_from_input(raw: &str, config: &Config) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(kind) = canban_profiles::AcpBackendKind::parse(trimmed) {
        return Some(kind.as_str().to_owned());
    }
    if let Some(profile) = config.profiles.iter().find(|p| p.id == trimmed)
        && let Some(kind) = canban_profiles::acp_backend_for_profile(profile)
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
        Some(existing) => existing,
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
    if db.get_chat_thread_by_owner(&owner)?.is_none()
        && db.get_chat_thread(MAIN_THREAD_ID)?.is_none()
    {
        let thread = ChatThread {
            id: MAIN_THREAD_ID.to_owned(),
            owner,
            scope_id: None,
            bot_id: Some(MAIN_BOT_ID.to_owned()),
            title: main_bot.name,
            pinned: true,
            last_message_at: now_ms,
            last_sequence: 0,
            archived: false,
            created_at: now_ms,
        };
        db.save_chat_thread(&thread)?;
    }
    Ok(())
}

/// Deterministically provisions a deduplicated Project Bot, its initial `BotMemory`,
/// and its primary `ChatThread` inside an active write transaction.
///
/// Retained for explicit opt-in provisioning; `project.create` no longer auto-creates project bots.
#[allow(dead_code)]
pub(crate) fn provision_project_bot_in_tx(
    db: Db<'_>,
    project: &Project,
    acp_agent: &str,
    now_ms: u64,
    id_gen: &dyn canban_types::IdGen,
) -> Result<Bot> {
    let mut used_slugs = db.list_bot_slugs()?;
    let slug = allocate_project_bot_slug(&project.name, &project.id, &mut used_slugs);
    let bot_id = format!("bot-{}", id_gen.next_id());
    let bot = Bot::default_project_bot(
        &bot_id,
        &slug,
        &project.id,
        &project.name,
        acp_agent,
        now_ms,
    );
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
        scope_id: Some(project.id.clone()),
        bot_id: Some(bot.id.clone()),
        title: bot.name.clone(),
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 0,
        archived: false,
        created_at: now_ms,
    };
    db.save_chat_thread(&thread)?;
    Ok(bot)
}

impl AppServer {
    pub(crate) fn default_acp_agent(&self) -> String {
        let cfg = self.config();
        resolve_default_acp_agent(&cfg, self.exec_runner.as_ref())
    }

    pub(super) fn persist_primary_host_id(&self, next_primary: Option<String>) -> Result<()> {
        let mut active = self.config.write().unwrap();
        let path = self.home.join("config/agents.json");
        let mut raw: Value = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path)?)?
        } else {
            serde_json::to_value(&*active)?
        };
        if let Some(obj) = raw.as_object_mut() {
            match &next_primary {
                Some(host) => {
                    obj.insert("primary_host_id".to_owned(), json!(host));
                }
                None => {
                    obj.remove("primary_host_id");
                }
            }
        }
        canban_context::atomic_with_durability(
            &path,
            &serde_json::to_vec_pretty(&raw)?,
            self.fs_durability,
        )?;
        active.primary_host_id = next_primary;
        drop(active);
        self.emit("configuration", None);
        Ok(())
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
        let name = strp(&p, "name")?.trim().to_owned();
        ensure!(!name.is_empty(), "Bot name is required");
        let scope = p
            .get("scope")
            .and_then(Value::as_str)
            .map(BotScope::from_str_lossy)
            .unwrap_or(BotScope::Specialist);
        ensure!(
            scope != BotScope::Global,
            "Cannot create additional global Main bots"
        );
        let scope_id = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let cfg = self.config();
        let default_agent = resolve_default_acp_agent(&cfg, self.exec_runner.as_ref());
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
        let profile_id = p
            .get("profile_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| acp_agent.clone());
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
        let role_instruction = p
            .get("role_instruction")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let enabled_toolsets: Vec<String> = match p.get("enabled_toolsets") {
            Some(v) if !v.is_null() => serde_json::from_value(v.clone())?,
            _ => DEFAULT_PROJECT_TOOLSETS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };
        let permission_policy: PermissionPolicy =
            if let Some(raw_mode) = p.get("permission_mode").and_then(Value::as_str) {
                let preset = PermissionPreset::parse(raw_mode).with_context(|| {
                    format!("Invalid permission_mode '{raw_mode}'; expected 'strict' or 'auto'")
                })?;
                PermissionPolicy::from_preset(preset)
            } else {
                match p.get("permission_policy") {
                    Some(v) if !v.is_null() => serde_json::from_value(v.clone())?,
                    _ => PermissionPolicy::strict(),
                }
            };
        let enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let initial_memory = p
            .get("memory")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let explicit_slug = p
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let now_ms = self.now_ms();
        let result = self.mutate("bot.create", &p, |db| {
            let mut used_slugs = db.list_bot_slugs()?;
            let bot_id = format!("bot-{}", self.next_id());
            let slug = if let Some(ref s) = explicit_slug {
                ensure!(
                    is_valid_bot_slug(s),
                    "Invalid bot slug '{s}': must be 1..=64 chars of [a-z0-9-]"
                );
                ensure!(!is_reserved_bot_slug(s), "Slug '{s}' is reserved");
                ensure!(!used_slugs.contains(s), "Bot slug '{s}' is already in use");
                s.clone()
            } else {
                let candidate = sanitize_bot_slug(&name);
                if !candidate.is_empty()
                    && !is_reserved_bot_slug(&candidate)
                    && !used_slugs.contains(&candidate)
                {
                    candidate
                } else {
                    allocate_project_bot_slug(&name, &bot_id, &mut used_slugs)
                }
            };

            let bot = Bot {
                id: bot_id.clone(),
                slug,
                name: name.clone(),
                scope,
                scope_id: scope_id.clone(),
                profile_id: profile_id.clone(),
                acp_agent: acp_agent.clone(),
                model: model.clone(),
                mode: mode.clone(),
                role_instruction: role_instruction.clone(),
                enabled_toolsets: enabled_toolsets.clone(),
                permission_policy: permission_policy.clone(),
                external_bindings: Default::default(),
                enabled,
                created_at: now_ms,
                updated_at: now_ms,
            };
            db.save_bot(&bot)?;
            let memory = BotMemory {
                bot_id: bot.id.clone(),
                content: initial_memory.clone(),
                revision: 1,
                updated_at: now_ms,
            };
            db.save_bot_memory(&memory)?;
            let thread = ChatThread {
                id: bot_thread_id(&bot.id),
                owner: ThreadOwner::Bot {
                    bot_id: bot.id.clone(),
                },
                scope_id: bot.scope_id.clone(),
                bot_id: Some(bot.id.clone()),
                title: bot.name.clone(),
                pinned: false,
                last_message_at: now_ms,
                last_sequence: 0,
                archived: false,
                created_at: now_ms,
            };
            db.save_chat_thread(&thread)?;
            Ok(json!({
                "bot": bot,
                "memory": memory,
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
                if bot.is_main() {
                    ensure!(enabled, "Cannot disable built-in Main bot");
                }
                bot.enabled = enabled;
            }
            bot.updated_at = now_ms;
            db.save_bot(&bot)?;

            became_disabled = orig_enabled && !bot.enabled;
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
                        "agy" => "Antigravity (agy)",
                        "codex" => "Codex (codex)",
                        "pi" => "Pi (pi)",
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

    /// Exports `Main`'s portable state (`chief.export`), cancelling any live Main ACP turn first.
    pub(super) fn chief_export_rpc(&self, _p: Value) -> Result<Value> {
        let _ = self.cancel_acp_turn(MAIN_THREAD_ID);
        let now_ms = self.now_ms();
        let bundle = self
            .store
            .lock()
            .unwrap()
            .db()
            .export_chief_bundle(now_ms)?;
        Ok(json!({ "bundle": bundle }))
    }

    /// Imports `Main`'s portable state (`chief.import`) and activates `Main` on this host
    /// (`primary_host_id = None`). Supports `force: true` failover when `bundle` is null/omitted.
    pub(super) fn chief_import_rpc(&self, p: Value) -> Result<Value> {
        let force = p.get("force").and_then(Value::as_bool).unwrap_or(false);
        let raw_bundle = match p.get("bundle") {
            Some(v) if !v.is_null() => Some(v.get("bundle").unwrap_or(v).clone()),
            Some(_) => None,
            None => (!force).then(|| p.clone()),
        };
        let _ = self.cancel_acp_turn(MAIN_THREAD_ID);
        let messages_count = if let Some(bundle_val) = raw_bundle {
            let bundle: ChiefExportBundle =
                serde_json::from_value(bundle_val).context("Invalid ChiefExportBundle payload")?;
            let count = bundle.messages.len();
            self.store
                .lock()
                .unwrap()
                .write_topic("chat", |db| db.import_chief_bundle(&bundle))?;
            count
        } else {
            ensure!(
                force,
                "ChiefExportBundle payload is required unless force=true"
            );
            let now_ms = self.now_ms();
            let default_agent = self.default_acp_agent();
            self.store.lock().unwrap().write_topic("chat", |db| {
                let mut main_bot = db
                    .get_bot(MAIN_BOT_ID)?
                    .unwrap_or_else(|| Bot::default_main(now_ms, &default_agent));
                main_bot.enabled = true;
                main_bot.updated_at = now_ms;
                db.save_bot(&main_bot)?;
                Ok(())
            })?;
            0
        };
        self.persist_primary_host_id(None)?;
        self.emit("chat", None);
        Ok(json!({
            "imported": true,
            "primary_host_id": Value::Null,
            "bot_id": MAIN_BOT_ID,
            "messages_count": messages_count,
            "force": force,
        }))
    }

    /// Sets the designated Primary Host (`host.set_primary`), supporting both graceful migration
    /// and `force: true` failover promotion/demotion.
    pub(super) fn host_set_primary_rpc(&self, p: Value) -> Result<Value> {
        let target_host = p
            .get("host_id")
            .or_else(|| p.get("host"))
            .or_else(|| p.get("primary_host_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("host_id is required")?;
        let force = p.get("force").and_then(Value::as_bool).unwrap_or(false);
        let is_local = target_host == "local" || target_host == self.identity;
        let now_ms = self.now_ms();

        if is_local {
            // Optional Main bundle supplied during live migration from another host.
            if let Some(bundle_val) = p.get("bundle").filter(|v| !v.is_null()) {
                let bundle: ChiefExportBundle = serde_json::from_value(bundle_val.clone())
                    .context("Invalid ChiefExportBundle in host.set_primary")?;
                let _ = self.cancel_acp_turn(MAIN_THREAD_ID);
                self.store
                    .lock()
                    .unwrap()
                    .write_topic("chat", |db| db.import_chief_bundle(&bundle))?;
            } else {
                // Ensure local Main bot exists and is enabled.
                let default_agent = self.default_acp_agent();
                self.store.lock().unwrap().write_topic("chat", |db| {
                    let mut main_bot = db
                        .get_bot(MAIN_BOT_ID)?
                        .unwrap_or_else(|| Bot::default_main(now_ms, &default_agent));
                    main_bot.enabled = true;
                    main_bot.updated_at = now_ms;
                    db.save_bot(&main_bot)?;
                    Ok(())
                })?;
            }
            self.persist_primary_host_id(None)?;
            self.emit("chat", None);
            return Ok(json!({
                "primary_host_id": Value::Null,
                "is_primary": true,
                "force": force,
                "server_id": self.identity,
            }));
        }

        // Demote this host so `target_host` is the sole Primary Host running `Main`.
        let _ = self.cancel_acp_turn(MAIN_THREAD_ID);
        let exported_bundle = if !force {
            Some(
                self.store
                    .lock()
                    .unwrap()
                    .db()
                    .export_chief_bundle(now_ms)?,
            )
        } else {
            None
        };
        self.store.lock().unwrap().write_topic("chat", |db| {
            if let Some(mut main_bot) = db.get_bot(MAIN_BOT_ID)? {
                main_bot.enabled = false;
                main_bot.updated_at = now_ms;
                db.save_bot(&main_bot)?;
            }
            Ok(())
        })?;
        self.persist_primary_host_id(Some(target_host.to_owned()))?;
        self.emit("chat", None);
        Ok(json!({
            "primary_host_id": target_host,
            "is_primary": false,
            "force": force,
            "server_id": self.identity,
            "exported_bundle": exported_bundle,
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
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("default_acp_agent".to_owned(), json!(&next_agent));
        }
        canban_context::atomic_with_durability(
            &path,
            &serde_json::to_vec_pretty(&raw)?,
            self.fs_durability,
        )?;
        active.default_acp_agent = Some(next_agent);
        drop(active);
        self.emit("configuration", None);
        Ok(())
    }

    pub(super) fn bot_schedule_list_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(canonical_bot_id)
            .filter(|s| !s.is_empty());
        let schedules = self.store.lock().unwrap().db().list_bot_schedules(bot_id)?;
        Ok(json!({ "schedules": schedules }))
    }

    pub(super) fn bot_schedule_create_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = canonical_bot_id(strp(&p, "bot_id")?).to_owned();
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
            let sched = BotSchedule {
                id: format!("bsched-{}", self.next_id()),
                bot_id: bot.id,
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

    pub(super) fn acp_runtimes_list_rpc(&self, _p: Value) -> Result<Value> {
        let empty_env = std::collections::BTreeMap::new();
        let default_agent = self.default_acp_agent();
        let cached_caps = self.acp_agent_capabilities();
        let catalog = canban_profiles::builtin_catalog();
        let specs = [
            (canban_profiles::AcpBackendKind::Agy, "Antigravity (agy)"),
            (canban_profiles::AcpBackendKind::Codex, "Codex (codex)"),
            (canban_profiles::AcpBackendKind::Pi, "Pi (pi)"),
        ];
        let runtimes: Vec<Value> = specs
            .into_iter()
            .map(|(kind, label)| {
                let id = kind.as_str();
                let bin = canban_profiles::acp_binary_for_backend(kind);
                let found_path = canban_profiles::find_local_executable_with_runner(
                    bin,
                    &empty_env,
                    self.exec_runner.as_ref(),
                );
                let installed = found_path.is_some();
                let mut caps = cached_caps.get(id).cloned();
                if installed
                    && caps.as_ref().is_none_or(|c| c.models.is_empty())
                    && !self.acp_runtime.is_custom_transport()
                {
                    self.maybe_spawn_background_commands_probe(id);
                }
                // Populate catalog fallback models/efforts for Codex when `thread/start` does not
                // return a dynamic model list.
                if kind == canban_profiles::AcpBackendKind::Codex
                    && installed
                    && caps.as_ref().is_none_or(|c| c.models.is_empty())
                {
                    let mut fallback = caps.unwrap_or_default();
                    if let Some(meta) = catalog.iter().find(|m| m.id == "codex") {
                        fallback.models = meta
                            .default_models
                            .iter()
                            .map(|m| canban_acp::AcpModelOption {
                                id: m.id.clone(),
                                name: m.label.clone(),
                                description: None,
                            })
                            .collect();
                    }
                    if fallback.modes.is_empty() {
                        fallback.modes = ["low", "medium", "high", "xhigh"]
                            .into_iter()
                            .map(|lvl| canban_acp::AcpModeOption {
                                id: lvl.to_owned(),
                                name: format!("Effort: {lvl}"),
                                description: None,
                            })
                            .collect();
                    }
                    caps = Some(fallback);
                }
                json!({
                    "id": id,
                    "name": label,
                    "binary": bin,
                    "installed": installed,
                    "path": found_path.map(|p| p.to_string_lossy().into_owned()),
                    "is_default": default_agent == id,
                    "capabilities": caps,
                })
            })
            .collect();
        Ok(json!({
            "default_acp_agent": default_agent,
            "runtimes": runtimes,
        }))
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
        let kind = canban_profiles::AcpBackendKind::parse(raw).with_context(|| {
            format!("Unsupported ACP runtime '{raw}'; expected agy, codex, or pi")
        })?;
        let agent = kind.as_str().to_owned();
        self.persist_default_acp_agent(agent.clone())?;
        Ok(json!({ "default_acp_agent": agent }))
    }
}
