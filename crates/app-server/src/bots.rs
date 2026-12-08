//! Bot CRUD, BotMemory, Project Bot auto-provisioning, Chief export/import, and Primary Host switching.

use super::*;
use canban_bots::{
    Bot, BotBriefingSchedule, BotMemory, BotScope, CHIEF_BOT_ID, CHIEF_BOT_SLUG, CHIEF_THREAD_ID,
    ChatThread, ChiefExportBundle, DEFAULT_PROJECT_TOOLSETS, PermissionPolicy, ThreadOwner,
    allocate_project_bot_slug, bot_thread_id, is_valid_bot_slug, sanitize_bot_slug,
};

/// Standard built-in engineering role IDs synced into first-class `Specialist` Bots.
const STANDARD_ROLE_BOT_IDS: &[&str] = &["developer", "reviewer", "planner", "merger"];

fn role_bot_display_name(profile: &Profile) -> String {
    if let Some(name) = profile
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_owned();
    }
    let mut chars = profile.id.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => "Specialist".to_owned(),
    }
}

/// Idempotently seeds first-class `Specialist` Bots for enabled identity profiles
/// (including standard engineering roles `developer`, `reviewer`, `planner`, `merger`)
/// when not already present in the `bots` table, preserving any existing user customizations.
pub(crate) fn sync_role_bots_in_tx(db: Db<'_>, config: &Config, now_ms: u64) -> Result<usize> {
    let mut used_slugs = db.list_bot_slugs()?;
    let mut created = 0usize;
    for profile in &config.profiles {
        if !profile.enabled {
            continue;
        }
        let is_standard_role = STANDARD_ROLE_BOT_IDS.contains(&profile.id.as_str());
        if !profile.identity && !is_standard_role {
            continue;
        }
        let slug = sanitize_bot_slug(&profile.id);
        if slug.is_empty() || slug == CHIEF_BOT_SLUG || !is_valid_bot_slug(&slug) {
            continue;
        }
        if db.get_bot(&profile.id)?.is_some() || used_slugs.contains(&slug) {
            continue;
        }
        let bot = Bot {
            id: profile.id.clone(),
            slug: slug.clone(),
            name: role_bot_display_name(profile),
            scope: BotScope::Specialist,
            scope_id: None,
            profile_id: profile.id.clone(),
            role_instruction: profile.role_instruction.clone(),
            enabled_toolsets: DEFAULT_PROJECT_TOOLSETS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            permission_policy: PermissionPolicy::default(),
            briefing_schedule: None,
            external_bindings: Default::default(),
            enabled: true,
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
            scope_id: None,
            bot_id: Some(bot.id.clone()),
            title: bot.name.clone(),
            pinned: false,
            last_message_at: now_ms,
            last_sequence: 0,
            archived: false,
            created_at: now_ms,
        };
        db.save_chat_thread(&thread)?;
        used_slugs.insert(slug);
        created += 1;
    }
    Ok(created)
}

/// Deterministically provisions a deduplicated Project Bot, its initial `BotMemory`,
/// and its primary `ChatThread` inside an active write transaction.
///
/// Used by `project.create` and backward-compatible `project.import` (pre-v26 bundles).
pub(crate) fn provision_project_bot_in_tx(
    db: Db<'_>,
    project: &Project,
    now_ms: u64,
    id_gen: &dyn canban_types::IdGen,
) -> Result<Bot> {
    let mut used_slugs = db.list_bot_slugs()?;
    let slug = allocate_project_bot_slug(&project.name, &project.id, &mut used_slugs);
    let bot_id = format!("bot-{}", id_gen.next_id());
    let bot = Bot::default_project_bot(&bot_id, &slug, &project.id, &project.name, now_ms);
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
            db.get_bot(id)?
                .or(db.get_bot_by_slug(id)?)
                .with_context(|| format!("Bot not found: {id}"))?
        } else if let Some(slug) = p.get("slug").and_then(Value::as_str) {
            db.get_bot_by_slug(slug)?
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
            "Cannot create additional global Chief bots"
        );
        let scope_id = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let profile_id = p
            .get("profile_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.config().default_agent);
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
        let permission_policy: PermissionPolicy = match p.get("permission_policy") {
            Some(v) if !v.is_null() => serde_json::from_value(v.clone())?,
            _ => PermissionPolicy::default(),
        };
        let briefing_schedule: Option<BotBriefingSchedule> = match p.get("briefing_schedule") {
            Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone())?),
            _ => None,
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
                ensure!(s != CHIEF_BOT_SLUG, "Slug 'chief' is reserved");
                ensure!(!used_slugs.contains(s), "Bot slug '{s}' is already in use");
                s.clone()
            } else {
                let candidate = sanitize_bot_slug(&name);
                if !candidate.is_empty()
                    && candidate != CHIEF_BOT_SLUG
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
                role_instruction: role_instruction.clone(),
                enabled_toolsets: enabled_toolsets.clone(),
                permission_policy: permission_policy.clone(),
                briefing_schedule: briefing_schedule.clone(),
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
        Ok(result)
    }

    pub(super) fn bot_update_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?
            .to_owned();
        let now_ms = self.now_ms();
        let result = self.mutate("bot.update", &p, |db| {
            let mut bot = db
                .get_bot(&bot_id)?
                .with_context(|| format!("Bot not found: {bot_id}"))?;
            if let Some(name) = p.get("name").and_then(Value::as_str).map(str::trim) {
                ensure!(!name.is_empty(), "Bot name cannot be empty");
                bot.name = name.to_owned();
            }
            if let Some(slug) = p
                .get("slug")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
            {
                if bot.is_chief() {
                    ensure!(slug == CHIEF_BOT_SLUG, "Cannot rename Chief bot slug");
                } else {
                    ensure!(is_valid_bot_slug(&slug), "Invalid bot slug '{slug}'");
                    ensure!(slug != CHIEF_BOT_SLUG, "Slug 'chief' is reserved");
                    if slug != bot.slug {
                        let used = db.list_bot_slugs()?;
                        ensure!(!used.contains(&slug), "Bot slug '{slug}' is already in use");
                        bot.slug = slug;
                    }
                }
            }
            if let Some(profile_id) = p
                .get("profile_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                bot.profile_id = profile_id.to_owned();
            }
            if let Some(role) = p.get("role_instruction").and_then(Value::as_str) {
                bot.role_instruction = role.to_owned();
            }
            if let Some(toolsets) = p.get("enabled_toolsets").filter(|v| !v.is_null()) {
                bot.enabled_toolsets = serde_json::from_value(toolsets.clone())?;
            }
            if let Some(policy) = p.get("permission_policy").filter(|v| !v.is_null()) {
                bot.permission_policy = serde_json::from_value(policy.clone())?;
            }
            if let Some(briefing) = p.get("briefing_schedule") {
                if briefing.is_null() {
                    bot.briefing_schedule = None;
                } else {
                    bot.briefing_schedule = Some(serde_json::from_value(briefing.clone())?);
                }
            }
            if let Some(enabled) = p.get("enabled").and_then(Value::as_bool) {
                bot.enabled = enabled;
            }
            bot.updated_at = now_ms;
            db.save_bot(&bot)?;

            // Keep the bot's primary thread title aligned with its name.
            let primary_thread = match db.get_chat_thread_by_owner(&ThreadOwner::Bot {
                bot_id: bot.id.clone(),
            })? {
                Some(th) => Some(th),
                None => db.get_chat_thread(&bot_thread_id(&bot.id))?,
            };
            if let Some(mut thread) = primary_thread
                && thread.title != bot.name
            {
                thread.title = bot.name.clone();
                db.save_chat_thread(&thread)?;
            }
            Ok(json!({ "bot": bot }))
        })?;
        self.emit("chat", None);
        Ok(result)
    }

    pub(super) fn bot_delete_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?
            .to_owned();
        ensure!(bot_id != CHIEF_BOT_ID, "Cannot delete built-in Chief bot");
        let thread_id = bot_thread_id(&bot_id);
        let _ = self.cancel_acp_turn(&thread_id);
        let result = self.mutate("bot.delete", &p, |db| {
            let deleted = db.delete_bot(&bot_id)?;
            Ok(json!({
                "deleted": deleted,
                "bot_id": bot_id,
            }))
        })?;
        self.emit("chat", None);
        Ok(result)
    }

    pub(super) fn bot_memory_get_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?;
        let store = self.store.lock().unwrap();
        let db = store.db();
        ensure!(db.get_bot(bot_id)?.is_some(), "Bot not found: {bot_id}");
        let memory = db.get_bot_memory(bot_id)?.unwrap_or(BotMemory {
            bot_id: bot_id.to_owned(),
            content: String::new(),
            revision: 1,
            updated_at: 0,
        });
        Ok(json!({ "memory": memory }))
    }

    pub(super) fn bot_memory_update_rpc(&self, p: Value) -> Result<Value> {
        let bot_id = p
            .get("bot_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("bot_id is required")?
            .to_owned();
        let content = p
            .get("content")
            .and_then(Value::as_str)
            .context("content is required")?
            .to_owned();
        let expected_revision = p.get("expected_revision").and_then(Value::as_u64);
        let now_ms = self.now_ms();
        let result = self.mutate("bot.memory.update", &p, |db| {
            ensure!(db.get_bot(&bot_id)?.is_some(), "Bot not found: {bot_id}");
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
        self.emit("chat", None);
        Ok(result)
    }

    /// Exports `* Chief`'s portable state (`chief.export`), cancelling any live Chief ACP turn first.
    pub(super) fn chief_export_rpc(&self, _p: Value) -> Result<Value> {
        let _ = self.cancel_acp_turn(CHIEF_THREAD_ID);
        let now_ms = self.now_ms();
        let bundle = self
            .store
            .lock()
            .unwrap()
            .db()
            .export_chief_bundle(now_ms)?;
        Ok(json!({ "bundle": bundle }))
    }

    /// Imports `* Chief`'s portable state (`chief.import`) and activates `* Chief` on this host
    /// (`primary_host_id = None`). Supports `force: true` failover when `bundle` is null/omitted.
    pub(super) fn chief_import_rpc(&self, p: Value) -> Result<Value> {
        let force = p.get("force").and_then(Value::as_bool).unwrap_or(false);
        let raw_bundle = match p.get("bundle") {
            Some(v) if !v.is_null() => Some(v.get("bundle").unwrap_or(v).clone()),
            Some(_) => None,
            None => (!force).then(|| p.clone()),
        };
        let _ = self.cancel_acp_turn(CHIEF_THREAD_ID);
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
            self.store.lock().unwrap().write_topic("chat", |db| {
                let mut chief = db
                    .get_bot(CHIEF_BOT_ID)?
                    .unwrap_or_else(|| Bot::default_chief(now_ms));
                chief.enabled = true;
                chief.updated_at = now_ms;
                db.save_bot(&chief)?;
                Ok(())
            })?;
            0
        };
        self.persist_primary_host_id(None)?;
        self.emit("chat", None);
        Ok(json!({
            "imported": true,
            "primary_host_id": Value::Null,
            "bot_id": CHIEF_BOT_ID,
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
            // Optional Chief bundle supplied during live migration from another host.
            if let Some(bundle_val) = p.get("bundle").filter(|v| !v.is_null()) {
                let bundle: ChiefExportBundle = serde_json::from_value(bundle_val.clone())
                    .context("Invalid ChiefExportBundle in host.set_primary")?;
                let _ = self.cancel_acp_turn(CHIEF_THREAD_ID);
                self.store
                    .lock()
                    .unwrap()
                    .write_topic("chat", |db| db.import_chief_bundle(&bundle))?;
            } else {
                // Ensure local Chief bot exists and is enabled.
                self.store.lock().unwrap().write_topic("chat", |db| {
                    let mut chief = db
                        .get_bot(CHIEF_BOT_ID)?
                        .unwrap_or_else(|| Bot::default_chief(now_ms));
                    chief.enabled = true;
                    chief.updated_at = now_ms;
                    db.save_bot(&chief)?;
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

        // Demote this host so `target_host` is the sole Primary Host running `* Chief`.
        let _ = self.cancel_acp_turn(CHIEF_THREAD_ID);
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
            if let Some(mut chief) = db.get_bot(CHIEF_BOT_ID)? {
                chief.enabled = false;
                chief.updated_at = now_ms;
                db.save_bot(&chief)?;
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
}
