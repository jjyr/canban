use crate::Db;
use anyhow::{Context, Result, ensure};
use canban_bots::{
    AcpSessionRecord, AcpSessionState, Bot, BotMemory, BotSchedule, BotScope, ChatContentPart,
    ChatMessage, ChatMessageStatus, ChatReadCursor, ChatSenderKind, ChatThread, ChatThreadSummary,
    DEFAULT_ACP_AGENT, ExternalChannelMeta, ExternalSenderMeta, MAIN_BOT_ID, OrchestratorConfig,
    PendingAction, PendingActionStatus, PermissionPolicy, ResourceRef, SourceTrust, ThreadOwner,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Bounded page returned by [`Db::list_recent_user_prompts`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentUserPromptsPage {
    pub prompts: Vec<canban_types::RecentUserPrompt>,
    pub has_more: bool,
    pub truncated_by_bytes: bool,
}

fn truncate_prompt_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

/// Outcome of an atomic CAS `resolve_pending_action` call.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolvePendingActionOutcome {
    /// Transitioned `open -> resolved` on this call; caller executes the side effect once.
    Resolved(PendingAction),
    /// Already resolved with the exact same `resolution_request_key`; idempotent no-op.
    IdempotentDuplicate(PendingAction),
    /// Already resolved/expired/superseded/cancelled under a different key (`409 Conflict`).
    Conflict(PendingAction),
    /// No `pending_actions` row exists for the supplied ID.
    NotFound,
}

fn bot_from_row(row: &Row<'_>) -> rusqlite::Result<Bot> {
    let scope_str: String = row.get(3)?;
    let profile_id: String = row.get(5)?;
    let acp_agent_raw: String = row.get(6)?;
    let acp_agent = if acp_agent_raw.trim().is_empty() {
        DEFAULT_ACP_AGENT.to_owned()
    } else {
        acp_agent_raw
    };
    let orchestrator_raw: Option<String> = row.get(10)?;
    let toolsets_raw: String = row.get(12)?;
    let policy_raw: String = row.get(13)?;
    let external_raw: String = row.get(14)?;
    let enabled_i: i64 = row.get(15)?;
    let builtin_i: i64 = row.get(16)?;
    let created_at: i64 = row.get(17)?;
    let updated_at: i64 = row.get(18)?;

    let orchestrator: Option<OrchestratorConfig> = orchestrator_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<OrchestratorConfig>(s).ok())
        .and_then(OrchestratorConfig::into_non_empty);
    let enabled_toolsets: Vec<String> = serde_json::from_str(&toolsets_raw).unwrap_or_default();
    let permission_policy: PermissionPolicy = serde_json::from_str(&policy_raw).unwrap_or_default();
    let external_bindings: BTreeMap<String, Value> =
        serde_json::from_str(&external_raw).unwrap_or_default();

    let id: String = row.get(0)?;
    let builtin = builtin_i != 0 || id == MAIN_BOT_ID;
    Ok(Bot {
        id,
        slug: row.get(1)?,
        name: row.get(2)?,
        scope: BotScope::from_str_lossy(&scope_str),
        scope_id: row.get(4)?,
        profile_id,
        acp_agent,
        model: row.get(7)?,
        mode: row.get(8)?,
        reasoning_effort: row.get(9)?,
        orchestrator,
        role_instruction: row.get(11)?,
        enabled_toolsets,
        permission_policy,
        external_bindings,
        enabled: enabled_i != 0,
        builtin,
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

fn bot_schedule_from_row(row: &Row<'_>) -> rusqlite::Result<BotSchedule> {
    let enabled_i: i64 = row.get(7)?;
    let next_run_at: Option<i64> = row.get(8)?;
    let last_run_at: Option<i64> = row.get(9)?;
    let created_at: i64 = row.get(11)?;
    let updated_at: i64 = row.get(12)?;
    Ok(BotSchedule {
        id: row.get(0)?,
        bot_id: row.get(1)?,
        scope_id: row.get(2)?,
        name: row.get(3)?,
        cron: row.get(4)?,
        timezone: row.get(5)?,
        prompt: row.get(6)?,
        enabled: enabled_i != 0,
        next_run_at: next_run_at.map(|v| v.max(0) as u64),
        last_run_at: last_run_at.map(|v| v.max(0) as u64),
        last_status: row.get(10)?,
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

fn memory_from_row(row: &Row<'_>) -> rusqlite::Result<BotMemory> {
    let revision: i64 = row.get(2)?;
    let updated_at: i64 = row.get(3)?;
    Ok(BotMemory {
        bot_id: row.get(0)?,
        content: row.get(1)?,
        revision: revision.max(1) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

fn thread_from_row(row: &Row<'_>) -> rusqlite::Result<ChatThread> {
    let owner_kind: String = row.get(1)?;
    let owner_id: String = row.get(2)?;
    let scope_id: Option<String> = row.get(3)?;
    let orchestrator_raw: Option<String> = row.get(9)?;
    let pinned_i: i64 = row.get(10)?;
    let last_message_at: i64 = row.get(11)?;
    let last_sequence: i64 = row.get(12)?;
    let archived_i: i64 = row.get(13)?;
    let external_channel_raw: Option<String> = row.get(14)?;
    let created_at: i64 = row.get(15)?;
    let selected_worktree_path: Option<String> = row.get(16)?;
    let orchestrator: Option<OrchestratorConfig> = orchestrator_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<OrchestratorConfig>(s).ok())
        .and_then(OrchestratorConfig::into_non_empty);
    let external_channel: Option<ExternalChannelMeta> = external_channel_raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    Ok(ChatThread {
        id: row.get(0)?,
        owner: ThreadOwner::from_parts(&owner_kind, &owner_id, scope_id.clone()),
        scope_id,
        bot_id: row.get(4)?,
        title: row.get(5)?,
        acp_agent: row.get(6)?,
        acp_model: row.get(7)?,
        reasoning_effort: row.get(8)?,
        orchestrator,
        pinned: pinned_i != 0,
        last_message_at: last_message_at.max(0) as u64,
        last_sequence: last_sequence.max(0) as u64,
        archived: archived_i != 0,
        external_channel,
        selected_worktree_path: selected_worktree_path
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        created_at: created_at.max(0) as u64,
    })
}

/// Bounded, cursor-paginated chat message page returned by [`Db::list_chat_messages_page_bounded`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatMessagesPage {
    pub messages: Vec<ChatMessage>,
    pub has_more_before: bool,
    pub oldest_sequence: Option<u64>,
    pub truncated_by_bytes: bool,
}

fn estimate_message_row_bytes(row: &Row<'_>) -> rusqlite::Result<usize> {
    let parts_len: i64 = row.get(12)?;
    let ext_len: i64 = row.get(13)?;
    Ok(parts_len.max(0) as usize + ext_len.max(0) as usize + 256)
}

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<ChatMessage> {
    let sequence: i64 = row.get(2)?;
    let sender_kind: String = row.get(4)?;
    let parts_raw: String = row.get(7)?;
    let status: String = row.get(8)?;
    let external_sender_raw: Option<String> = row.get(9)?;
    let created_at: i64 = row.get(10)?;
    let updated_at: i64 = row.get(11)?;
    let parts: Vec<ChatContentPart> = serde_json::from_str(&parts_raw).unwrap_or_default();
    let external_sender: Option<ExternalSenderMeta> = external_sender_raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    Ok(ChatMessage {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        sequence: sequence.max(0) as u64,
        client_request_key: row.get(3)?,
        sender_kind: ChatSenderKind::from_str_lossy(&sender_kind),
        sender_id: row.get(5)?,
        profile_id: row.get(6)?,
        external_sender,
        parts,
        status: ChatMessageStatus::from_str_lossy(&status),
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

fn read_cursor_from_row(row: &Row<'_>) -> rusqlite::Result<ChatReadCursor> {
    let last_read_sequence: i64 = row.get(1)?;
    let updated_at: i64 = row.get(2)?;
    Ok(ChatReadCursor {
        thread_id: row.get(0)?,
        last_read_sequence: last_read_sequence.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

fn pending_action_from_row(row: &Row<'_>) -> rusqlite::Result<PendingAction> {
    let status_str: String = row.get(3)?;
    let scope_id: Option<String> = row.get(7)?;
    let resource_kind: Option<String> = row.get(8)?;
    let resource_id: Option<String> = row.get(9)?;
    let source_trust_str: String = row.get(11)?;
    let payload_raw: String = row.get(13)?;
    let expires_at: Option<i64> = row.get(14)?;
    let created_at: i64 = row.get(15)?;
    let resolved_at: Option<i64> = row.get(16)?;
    let resolution_raw: Option<String> = row.get(19)?;

    let resource_ref = match (resource_kind, resource_id) {
        (Some(kind), Some(id)) if !kind.is_empty() && !id.is_empty() => Some(ResourceRef {
            kind,
            id,
            scope_id: scope_id.clone(),
        }),
        _ => None,
    };
    let payload: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
    let resolution: Option<Value> = resolution_raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());

    Ok(PendingAction {
        id: row.get(0)?,
        host_id: row.get(1)?,
        kind: row.get(2)?,
        status: PendingActionStatus::from_str_lossy(&status_str),
        thread_id: row.get(4)?,
        message_id: row.get(5)?,
        bot_id: row.get(6)?,
        scope_id,
        resource_ref,
        acp_session_id: row.get(10)?,
        source_trust: SourceTrust::from_str_lossy(&source_trust_str),
        title: row.get(12)?,
        payload,
        expires_at: expires_at.map(|v| v.max(0) as u64),
        created_at: created_at.max(0) as u64,
        resolved_at: resolved_at.map(|v| v.max(0) as u64),
        resolved_by: row.get(17)?,
        resolution_request_key: row.get(18)?,
        resolution,
        host_offline: false,
    })
}

fn acp_session_from_row(row: &Row<'_>) -> rusqlite::Result<AcpSessionRecord> {
    let state_str: String = row.get(6)?;
    let owner_kind: String = row.get(7)?;
    let owner_id: String = row.get(8)?;
    let generation: i64 = row.get(9)?;
    let created_at: i64 = row.get(11)?;
    let updated_at: i64 = row.get(12)?;
    Ok(AcpSessionRecord {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        profile_id: row.get(2)?,
        backend_kind: row.get(3)?,
        provider_session_id: row.get(4)?,
        cwd: row.get(5)?,
        state: AcpSessionState::from_str_lossy(&state_str),
        owner: ThreadOwner::from_parts(&owner_kind, &owner_id, None),
        generation: generation.max(1) as u64,
        last_error: row.get(10)?,
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

const BOT_COLS: &str = "id, slug, name, scope, scope_id, profile_id, acp_agent, model, mode, \
    reasoning_effort, orchestrator_json, role_instruction, enabled_toolsets_json, permission_policy_json, \
    external_bindings_json, enabled, builtin, created_at, updated_at";

const BOT_SCHEDULE_COLS: &str = "id, bot_id, scope_id, name, cron, timezone, prompt, enabled, \
    next_run_at, last_run_at, last_status, created_at, updated_at";

const THREAD_COLS: &str = "id, owner_kind, owner_id, scope_id, bot_id, title, acp_agent, acp_model, \
    reasoning_effort, orchestrator_json, pinned, last_message_at, last_sequence, archived, external_channel_json, created_at, selected_worktree_path";

const MESSAGE_COLS: &str = "id, thread_id, sequence, client_request_key, sender_kind, \
    sender_id, profile_id, parts_json, status, external_sender_json, created_at, updated_at";

const PENDING_ACTION_COLS: &str = "id, host_id, kind, status, thread_id, message_id, \
    bot_id, scope_id, resource_kind, resource_id, acp_session_id, source_trust, title, \
    payload_json, expires_at, created_at, resolved_at, resolved_by, resolution_request_key, \
    resolution_json";

const ACP_SESSION_COLS: &str = "id, thread_id, profile_id, backend_kind, \
    provider_session_id, cwd, state, owner_kind, owner_id, generation, last_error, \
    created_at, updated_at";

pub(crate) fn delete_project_bot_rows(conn: &Connection, project_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM pending_actions WHERE scope_id = ?1 \
         OR bot_id IN (SELECT id FROM bots WHERE scope = 'project' AND scope_id = ?1) \
         OR thread_id IN (SELECT id FROM chat_threads WHERE scope_id = ?1 \
            OR bot_id IN (SELECT id FROM bots WHERE scope = 'project' AND scope_id = ?1))",
        [project_id],
    )?;
    conn.execute(
        "DELETE FROM bot_schedules WHERE scope_id = ?1 \
         OR bot_id IN (SELECT id FROM bots WHERE scope = 'project' AND scope_id = ?1)",
        [project_id],
    )?;
    conn.execute(
        "DELETE FROM chat_threads WHERE scope_id = ?1 \
         OR bot_id IN (SELECT id FROM bots WHERE scope = 'project' AND scope_id = ?1)",
        [project_id],
    )?;
    conn.execute(
        "DELETE FROM bots WHERE scope = 'project' AND scope_id = ?1",
        [project_id],
    )?;
    Ok(())
}

impl Db<'_> {
    // --- Bots ---

    pub fn list_bots(&self) -> Result<Vec<Bot>> {
        let mut q = self.conn.prepare(&format!(
            "SELECT {BOT_COLS} FROM bots \
             ORDER BY CASE WHEN id = 'main' THEN 0 ELSE 1 END, scope ASC, name ASC, id ASC"
        ))?;
        let rows = q.query_map([], bot_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_bot(&self, id: &str) -> Result<Option<Bot>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {BOT_COLS} FROM bots WHERE id = ?1"),
                [id],
                bot_from_row,
            )
            .optional()?)
    }

    pub fn get_bot_by_slug(&self, slug: &str) -> Result<Option<Bot>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {BOT_COLS} FROM bots WHERE slug = ?1"),
                [slug],
                bot_from_row,
            )
            .optional()?)
    }

    pub fn list_bot_slugs(&self) -> Result<BTreeSet<String>> {
        let mut q = self.conn.prepare("SELECT slug FROM bots")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<BTreeSet<_>>>()?)
    }

    pub fn save_bot(&self, bot: &Bot) -> Result<()> {
        let orchestrator_json = bot
            .orchestrator
            .as_ref()
            .and_then(|cfg| cfg.clone().into_non_empty())
            .map(|cfg| serde_json::to_string(&cfg))
            .transpose()?;
        let toolsets_json = serde_json::to_string(&bot.enabled_toolsets)?;
        let policy_json = serde_json::to_string(&bot.permission_policy)?;
        let external_json = serde_json::to_string(&bot.external_bindings)?;
        let acp_agent = if bot.acp_agent.trim().is_empty() {
            DEFAULT_ACP_AGENT
        } else {
            bot.acp_agent.trim()
        };
        let profile_id = if bot.profile_id.trim().is_empty() {
            acp_agent
        } else {
            bot.profile_id.trim()
        };
        self.conn.execute(
            "INSERT INTO bots(\
                id, slug, name, scope, scope_id, profile_id, acp_agent, model, mode,\
                reasoning_effort, orchestrator_json, role_instruction, enabled_toolsets_json, permission_policy_json,\
                external_bindings_json, enabled, builtin, created_at, updated_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19) \
             ON CONFLICT(id) DO UPDATE SET \
                slug=excluded.slug,\
                name=excluded.name,\
                scope=excluded.scope,\
                scope_id=excluded.scope_id,\
                profile_id=excluded.profile_id,\
                acp_agent=excluded.acp_agent,\
                model=excluded.model,\
                mode=excluded.mode,\
                reasoning_effort=excluded.reasoning_effort,\
                orchestrator_json=excluded.orchestrator_json,\
                role_instruction=excluded.role_instruction,\
                enabled_toolsets_json=excluded.enabled_toolsets_json,\
                permission_policy_json=excluded.permission_policy_json,\
                external_bindings_json=excluded.external_bindings_json,\
                enabled=excluded.enabled,\
                builtin=excluded.builtin,\
                updated_at=excluded.updated_at",
            params![
                bot.id,
                bot.slug,
                bot.name,
                bot.scope.as_str(),
                bot.scope_id,
                profile_id,
                acp_agent,
                bot.model,
                bot.mode,
                bot.reasoning_effort,
                orchestrator_json,
                bot.role_instruction,
                toolsets_json,
                policy_json,
                external_json,
                i64::from(bot.enabled),
                i64::from(bot.builtin || bot.id == MAIN_BOT_ID),
                bot.created_at as i64,
                bot.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn delete_bot(&self, id: &str) -> Result<bool> {
        ensure!(id != MAIN_BOT_ID, "Cannot delete built-in Main bot");
        if let Some(bot) = self.get_bot(id)? {
            ensure!(!bot.builtin, "Cannot delete built-in bot");
        }
        self.conn.execute(
            "DELETE FROM pending_actions \
             WHERE bot_id = ?1 \
                OR thread_id IN (\
                    SELECT id FROM chat_threads \
                    WHERE (owner_kind = 'bot' AND owner_id = ?1) \
                       OR (owner_kind = 'channel' AND (\
                           bot_id = ?1 \
                           OR json_extract(external_channel_json, '$.bound_bot_id') = ?1\
                       ))\
                )",
            [id],
        )?;
        self.conn.execute(
            "DELETE FROM chat_threads \
             WHERE (owner_kind = 'bot' AND owner_id = ?1) \
                OR (owner_kind = 'channel' AND (\
                    bot_id = ?1 \
                    OR json_extract(external_channel_json, '$.bound_bot_id') = ?1\
                ))",
            [id],
        )?;
        let changed = self.conn.execute("DELETE FROM bots WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    // --- Bot Schedules ---

    pub fn list_bot_schedules(&self, bot_id: Option<&str>) -> Result<Vec<BotSchedule>> {
        if let Some(bid) = bot_id {
            let mut q = self.conn.prepare(&format!(
                "SELECT {BOT_SCHEDULE_COLS} FROM bot_schedules \
                 WHERE bot_id = ?1 ORDER BY created_at ASC, id ASC"
            ))?;
            let rows = q.query_map([bid], bot_schedule_from_row)?;
            return Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let mut q = self.conn.prepare(&format!(
            "SELECT {BOT_SCHEDULE_COLS} FROM bot_schedules \
             ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = q.query_map([], bot_schedule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_due_bot_schedules(&self, now_ms: u64) -> Result<Vec<BotSchedule>> {
        let mut q = self.conn.prepare(&format!(
            "SELECT {BOT_SCHEDULE_COLS} FROM bot_schedules \
             WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?1 \
             ORDER BY next_run_at ASC, id ASC"
        ))?;
        let rows = q.query_map([now_ms as i64], bot_schedule_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_bot_schedule(&self, id: &str) -> Result<Option<BotSchedule>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {BOT_SCHEDULE_COLS} FROM bot_schedules WHERE id = ?1"),
                [id],
                bot_schedule_from_row,
            )
            .optional()?)
    }

    pub fn save_bot_schedule(&self, schedule: &BotSchedule) -> Result<()> {
        self.conn.execute(
            "INSERT INTO bot_schedules(\
                id, bot_id, scope_id, name, cron, timezone, prompt, enabled,\
                next_run_at, last_run_at, last_status, created_at, updated_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
             ON CONFLICT(id) DO UPDATE SET \
                bot_id=excluded.bot_id,\
                scope_id=excluded.scope_id,\
                name=excluded.name,\
                cron=excluded.cron,\
                timezone=excluded.timezone,\
                prompt=excluded.prompt,\
                enabled=excluded.enabled,\
                next_run_at=excluded.next_run_at,\
                last_run_at=excluded.last_run_at,\
                last_status=excluded.last_status,\
                updated_at=excluded.updated_at",
            params![
                schedule.id,
                schedule.bot_id,
                schedule.scope_id,
                schedule.name,
                schedule.cron,
                schedule.timezone,
                schedule.prompt,
                i64::from(schedule.enabled),
                schedule.next_run_at.map(|v| v as i64),
                schedule.last_run_at.map(|v| v as i64),
                schedule.last_status,
                schedule.created_at as i64,
                schedule.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn delete_bot_schedule(&self, id: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM bot_schedules WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    // --- Bot Memories ---

    pub fn get_bot_memory(&self, bot_id: &str) -> Result<Option<BotMemory>> {
        Ok(self
            .conn
            .query_row(
                "SELECT bot_id, content, revision, updated_at FROM bot_memories WHERE bot_id = ?1",
                [bot_id],
                memory_from_row,
            )
            .optional()?)
    }

    pub fn save_bot_memory(&self, memory: &BotMemory) -> Result<()> {
        self.conn.execute(
            "INSERT INTO bot_memories(bot_id, content, revision, updated_at) \
             VALUES(?1, ?2, ?3, ?4) \
             ON CONFLICT(bot_id) DO UPDATE SET \
                content=excluded.content,\
                revision=excluded.revision,\
                updated_at=excluded.updated_at",
            params![
                memory.bot_id,
                memory.content,
                memory.revision.max(1) as i64,
                memory.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_bot_memory(
        &self,
        bot_id: &str,
        content: &str,
        updated_at: u64,
    ) -> Result<BotMemory> {
        self.conn.execute(
            "INSERT INTO bot_memories(bot_id, content, revision, updated_at) \
             VALUES(?1, ?2, 1, ?3) \
             ON CONFLICT(bot_id) DO UPDATE SET \
                content=excluded.content,\
                revision=bot_memories.revision + 1,\
                updated_at=excluded.updated_at",
            params![bot_id, content, updated_at as i64],
        )?;
        self.get_bot_memory(bot_id)?
            .context("bot_memories row missing immediately after upsert")
    }

    // --- Chat Threads ---

    pub fn list_chat_threads(&self, include_archived: bool) -> Result<Vec<ChatThread>> {
        let sql = if include_archived {
            format!(
                "SELECT {THREAD_COLS} FROM chat_threads \
                 ORDER BY pinned DESC, last_message_at DESC, id ASC"
            )
        } else {
            format!(
                "SELECT {THREAD_COLS} FROM chat_threads WHERE archived = 0 \
                 ORDER BY pinned DESC, last_message_at DESC, id ASC"
            )
        };
        let mut q = self.conn.prepare(&sql)?;
        let rows = q.query_map([], thread_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_chat_thread_summaries(&self, limit: usize) -> Result<Vec<ChatThreadSummary>> {
        self.list_chat_thread_summaries_by_archived(false, limit)
    }

    pub fn list_chat_thread_summaries_with_archived(
        &self,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<ChatThreadSummary>> {
        if include_archived {
            self.list_snapshot_chat_thread_summaries(limit, limit)
        } else {
            self.list_chat_thread_summaries(limit)
        }
    }

    pub fn list_snapshot_chat_thread_summaries(
        &self,
        active_limit: usize,
        archived_limit: usize,
    ) -> Result<Vec<ChatThreadSummary>> {
        let mut out = if active_limit > 0 {
            self.list_chat_thread_summaries_by_archived(false, active_limit)?
        } else {
            Vec::new()
        };
        if archived_limit > 0 {
            out.extend(self.list_chat_thread_summaries_by_archived(true, archived_limit)?);
        }
        Ok(out)
    }

    fn list_chat_thread_summaries_by_archived(
        &self,
        archived: bool,
        limit: usize,
    ) -> Result<Vec<ChatThreadSummary>> {
        let capped = limit.clamp(1, 2000) as i64;
        let sql = if archived {
            "SELECT t.id, t.owner_kind, t.owner_id, t.scope_id, t.bot_id, t.title, \
                    t.acp_agent, t.acp_model, t.reasoning_effort, t.orchestrator_json, t.pinned, \
                    t.last_message_at, t.last_sequence, t.archived, t.external_channel_json, t.created_at, t.selected_worktree_path, \
                    COALESCE(r.last_read_sequence, 0) AS last_read_sequence, \
                    (SELECT m.parts_json FROM chat_messages m \
                     WHERE m.thread_id = t.id ORDER BY m.sequence DESC LIMIT 1) AS last_parts, \
                    (SELECT s.state FROM acp_sessions s \
                     WHERE s.thread_id = t.id \
                       AND s.state IN ('starting', 'running', 'waiting_permission') \
                     ORDER BY s.updated_at DESC LIMIT 1) AS active_acp_state, \
                    (SELECT COUNT(*) FROM chat_messages m \
                     WHERE m.thread_id = t.id \
                       AND m.sequence > COALESCE(r.last_read_sequence, 0) \
                       AND m.status = 'completed' \
                       AND m.sender_kind != 'user') AS unread_reply_count, \
                    (SELECT m.parts_json FROM chat_messages m \
                     WHERE m.thread_id = t.id \
                       AND m.sequence > COALESCE(r.last_read_sequence, 0) \
                       AND m.status = 'failed' \
                     ORDER BY m.sequence DESC LIMIT 1) AS unread_error_parts, \
                    (SELECT s.last_error FROM acp_sessions s \
                     WHERE s.thread_id = t.id \
                       AND s.state = 'failed' \
                       AND s.last_error IS NOT NULL \
                       AND TRIM(s.last_error) != '' \
                     ORDER BY s.updated_at DESC LIMIT 1) AS failed_session_error \
             FROM chat_threads t \
             LEFT JOIN chat_reads r ON r.thread_id = t.id \
             WHERE t.archived = 1 \
             ORDER BY t.last_message_at DESC, t.created_at DESC, t.id ASC \
             LIMIT ?1"
        } else {
            "SELECT t.id, t.owner_kind, t.owner_id, t.scope_id, t.bot_id, t.title, \
                    t.acp_agent, t.acp_model, t.reasoning_effort, t.orchestrator_json, t.pinned, \
                    t.last_message_at, t.last_sequence, t.archived, t.external_channel_json, t.created_at, t.selected_worktree_path, \
                    COALESCE(r.last_read_sequence, 0) AS last_read_sequence, \
                    (SELECT m.parts_json FROM chat_messages m \
                     WHERE m.thread_id = t.id ORDER BY m.sequence DESC LIMIT 1) AS last_parts, \
                    (SELECT s.state FROM acp_sessions s \
                     WHERE s.thread_id = t.id \
                       AND s.state IN ('starting', 'running', 'waiting_permission') \
                     ORDER BY s.updated_at DESC LIMIT 1) AS active_acp_state, \
                    (SELECT COUNT(*) FROM chat_messages m \
                     WHERE m.thread_id = t.id \
                       AND m.sequence > COALESCE(r.last_read_sequence, 0) \
                       AND m.status = 'completed' \
                       AND m.sender_kind != 'user') AS unread_reply_count, \
                    (SELECT m.parts_json FROM chat_messages m \
                     WHERE m.thread_id = t.id \
                       AND m.sequence > COALESCE(r.last_read_sequence, 0) \
                       AND m.status = 'failed' \
                     ORDER BY m.sequence DESC LIMIT 1) AS unread_error_parts, \
                    (SELECT s.last_error FROM acp_sessions s \
                     WHERE s.thread_id = t.id \
                       AND s.state = 'failed' \
                       AND s.last_error IS NOT NULL \
                       AND TRIM(s.last_error) != '' \
                     ORDER BY s.updated_at DESC LIMIT 1) AS failed_session_error \
             FROM chat_threads t \
             LEFT JOIN chat_reads r ON r.thread_id = t.id \
             WHERE t.archived = 0 \
             ORDER BY t.pinned DESC, t.last_message_at DESC, t.id ASC \
             LIMIT ?1"
        };
        let mut q = self.conn.prepare(sql)?;
        let rows = q.query_map([capped], |row| {
            let thread = thread_from_row(row)?;
            let last_read_seq: i64 = row.get(17)?;
            let last_read_sequence = last_read_seq.max(0) as u64;
            let last_parts_raw: Option<String> = row.get(18)?;
            let active_state_raw: Option<String> = row.get(19)?;
            let unread_reply_count_raw: i64 = row.get(20)?;
            let unread_error_parts_raw: Option<String> = row.get(21)?;
            let failed_session_error_raw: Option<String> = row.get(22)?;

            let parse_preview = |raw: String| -> Option<String> {
                let parts: Vec<ChatContentPart> = serde_json::from_str(&raw).ok()?;
                let synthetic = ChatMessage {
                    id: String::new(),
                    thread_id: thread.id.clone(),
                    sequence: thread.last_sequence,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::Bot,
                    sender_id: String::new(),
                    profile_id: None,
                    external_sender: None,
                    parts,
                    status: ChatMessageStatus::Completed,
                    created_at: thread.last_message_at,
                    updated_at: thread.last_message_at,
                };
                synthetic.preview_text(140)
            };

            let last_preview = last_parts_raw.and_then(&parse_preview);
            let active_acp_state = active_state_raw
                .as_deref()
                .map(AcpSessionState::from_str_lossy);
            let has_unread_error = unread_error_parts_raw.is_some();
            let last_error = if has_unread_error {
                failed_session_error_raw
                    .as_deref()
                    .and_then(|err| canban_types::truncate_single_line(err, 140))
                    .or_else(|| unread_error_parts_raw.and_then(&parse_preview))
            } else {
                None
            };

            Ok(ChatThreadSummary {
                id: thread.id,
                owner: thread.owner,
                scope_id: thread.scope_id,
                bot_id: thread.bot_id,
                title: thread.title,
                acp_agent: thread.acp_agent,
                acp_model: thread.acp_model,
                reasoning_effort: thread.reasoning_effort,
                orchestrator: thread.orchestrator,
                selected_worktree_path: thread.selected_worktree_path,
                pinned: thread.pinned,
                last_message_at: thread.last_message_at,
                last_sequence: thread.last_sequence,
                last_read_sequence,
                unread_count: unread_reply_count_raw.max(0) as u64,
                has_unread_error,
                last_error,
                last_preview,
                active_acp_state,
                active_orchestration: None,
                archived: thread.archived,
                external_channel: thread.external_channel,
                created_at: thread.created_at,
            })
        })?;
        let mut summaries = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        for summary in &mut summaries {
            summary.active_orchestration = self.thread_orchestration_badge(&summary.id)?;
        }
        Ok(summaries)
    }

    pub fn get_chat_thread(&self, id: &str) -> Result<Option<ChatThread>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {THREAD_COLS} FROM chat_threads WHERE id = ?1"),
                [id],
                thread_from_row,
            )
            .optional()?)
    }

    pub fn get_chat_thread_by_owner(&self, owner: &ThreadOwner) -> Result<Option<ChatThread>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {THREAD_COLS} FROM chat_threads \
                     WHERE owner_kind = ?1 AND owner_id = ?2"
                ),
                params![owner.owner_kind(), owner.owner_id()],
                thread_from_row,
            )
            .optional()?)
    }

    pub fn save_chat_thread(&self, thread: &ChatThread) -> Result<()> {
        let orchestrator_json = thread
            .orchestrator
            .as_ref()
            .and_then(|cfg| cfg.clone().into_non_empty())
            .map(|cfg| serde_json::to_string(&cfg))
            .transpose()?;
        let external_channel_json = thread
            .external_channel
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let selected_worktree_path = thread
            .selected_worktree_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        self.conn.execute(
            "INSERT INTO chat_threads(\
                id, owner_kind, owner_id, scope_id, bot_id, title, acp_agent, acp_model, reasoning_effort, orchestrator_json, pinned,\
                last_message_at, last_sequence, archived, external_channel_json, created_at, selected_worktree_path\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) \
             ON CONFLICT(id) DO UPDATE SET \
                owner_kind=excluded.owner_kind,\
                owner_id=excluded.owner_id,\
                scope_id=excluded.scope_id,\
                bot_id=excluded.bot_id,\
                title=excluded.title,\
                acp_agent=excluded.acp_agent,\
                acp_model=excluded.acp_model,\
                reasoning_effort=excluded.reasoning_effort,\
                orchestrator_json=excluded.orchestrator_json,\
                pinned=excluded.pinned,\
                last_message_at=MAX(chat_threads.last_message_at, excluded.last_message_at),\
                last_sequence=MAX(chat_threads.last_sequence, excluded.last_sequence),\
                archived=excluded.archived,\
                external_channel_json=COALESCE(excluded.external_channel_json, chat_threads.external_channel_json),\
                selected_worktree_path=excluded.selected_worktree_path",
            params![
                thread.id,
                thread.owner.owner_kind(),
                thread.owner.owner_id(),
                thread
                    .scope_id
                    .as_deref()
                    .or_else(|| thread.owner.scope_id()),
                thread.bot_id,
                thread.title,
                thread.acp_agent,
                thread.acp_model,
                thread.reasoning_effort,
                orchestrator_json,
                i64::from(thread.pinned),
                thread.last_message_at as i64,
                thread.last_sequence as i64,
                i64::from(thread.archived),
                external_channel_json,
                thread.created_at as i64,
                selected_worktree_path,
            ],
        )?;
        Ok(())
    }

    pub fn clear_selected_worktree_path(&self, removed_path: &str) -> Result<usize> {
        let trimmed = removed_path.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        let norm = if trimmed.len() > 1 {
            trimmed.trim_end_matches('/')
        } else {
            trimmed
        };
        let with_slash = format!("{norm}/");
        let changed = self.conn.execute(
            "UPDATE chat_threads SET selected_worktree_path = NULL \
             WHERE selected_worktree_path = ?1 OR selected_worktree_path = ?2",
            params![norm, with_slash],
        )?;
        Ok(changed)
    }

    pub fn delete_chat_thread(&self, id: &str) -> Result<bool> {
        self.conn
            .execute("DELETE FROM pending_actions WHERE thread_id = ?1", [id])?;
        self.conn
            .execute("DELETE FROM queued_workflows WHERE thread_id = ?1", [id])?;
        let changed = self
            .conn
            .execute("DELETE FROM chat_threads WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    // --- Chat Messages ---

    pub fn get_chat_message(&self, id: &str) -> Result<Option<ChatMessage>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {MESSAGE_COLS} FROM chat_messages WHERE id = ?1"),
                [id],
                message_from_row,
            )
            .optional()?)
    }

    pub fn get_chat_message_by_request_key(
        &self,
        thread_id: &str,
        client_request_key: &str,
    ) -> Result<Option<ChatMessage>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLS} FROM chat_messages \
                     WHERE thread_id = ?1 AND client_request_key = ?2"
                ),
                params![thread_id, client_request_key],
                message_from_row,
            )
            .optional()?)
    }

    /// Append a `ChatMessage` idempotently on `(thread_id, client_request_key)`.
    /// Returns `(message, created)`: `created == false` when an existing message matched `client_request_key`.
    pub fn append_chat_message(&self, msg: &ChatMessage) -> Result<(ChatMessage, bool)> {
        if let Some(req_key) = msg.client_request_key.as_deref()
            && let Some(existing) = self.get_chat_message_by_request_key(&msg.thread_id, req_key)?
        {
            canban_types::dst_assert!(
                existing.thread_id == msg.thread_id
                    && existing.client_request_key.as_deref() == Some(req_key),
                "storage chat idempotency invariant violated: key {req_key} matched mismatched message {} (thread {} vs {})",
                existing.id,
                existing.thread_id,
                msg.thread_id
            );
            return Ok((existing, false));
        }

        let current_seq: i64 = self
            .conn
            .query_row(
                "SELECT last_sequence FROM chat_threads WHERE id = ?1",
                [&msg.thread_id],
                |r| r.get(0),
            )
            .with_context(|| format!("chat thread `{}` not found", msg.thread_id))?;
        let next_seq = if msg.sequence > 0 {
            msg.sequence
        } else {
            current_seq.max(0) as u64 + 1
        };

        let mut inserted = msg.clone();
        inserted.sequence = next_seq;
        let parts_json = serde_json::to_string(&inserted.parts)?;
        let external_sender_json = inserted
            .external_sender
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        self.conn.execute(
            "INSERT INTO chat_messages(\
                id, thread_id, sequence, client_request_key, sender_kind, sender_id,\
                profile_id, parts_json, status, external_sender_json, created_at, updated_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                inserted.id,
                inserted.thread_id,
                inserted.sequence as i64,
                inserted.client_request_key,
                inserted.sender_kind.as_str(),
                inserted.sender_id,
                inserted.profile_id,
                parts_json,
                inserted.status.as_str(),
                external_sender_json,
                inserted.created_at as i64,
                inserted.updated_at as i64,
            ],
        )?;
        self.conn.execute(
            "UPDATE chat_threads \
             SET last_sequence = MAX(last_sequence, ?2), \
                 last_message_at = MAX(last_message_at, ?3) \
             WHERE id = ?1",
            params![
                inserted.thread_id,
                inserted.sequence as i64,
                inserted.created_at as i64,
            ],
        )?;
        canban_types::dst_assert!(
            !inserted.id.is_empty()
                && inserted.sequence >= 1
                && (msg.sequence > 0 || inserted.sequence > current_seq.max(0) as u64),
            "storage chat sequence monotonicity invariant violated: thread {} inserted seq={} <= prev={}",
            inserted.thread_id,
            inserted.sequence,
            current_seq
        );
        Ok((inserted, true))
    }

    pub fn update_chat_message(&self, msg: &ChatMessage) -> Result<()> {
        let parts_json = serde_json::to_string(&msg.parts)?;
        self.conn.execute(
            "UPDATE chat_messages \
             SET parts_json = ?2, status = ?3, updated_at = ?4 \
             WHERE id = ?1",
            params![
                msg.id,
                parts_json,
                msg.status.as_str(),
                msg.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    /// Cursor-paginated message listing for a thread, always returned in ascending `sequence` order.
    pub fn list_chat_messages_page(
        &self,
        thread_id: &str,
        before_sequence: Option<u64>,
        after_sequence: Option<u64>,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        Ok(self
            .list_chat_messages_page_bounded(
                thread_id,
                before_sequence,
                after_sequence,
                limit,
                None,
            )?
            .messages)
    }

    /// Cursor- and byte-budget-paginated message listing for a thread, always returned in
    /// ascending `sequence` order.
    ///
    /// When `max_bytes` is `Some(budget)`, rows are accumulated up to `budget` estimated JSON
    /// wire bytes while always including at least one message if any exist (so a single large
    /// message never produces an empty page). Rows beyond the byte budget are never JSON-decoded.
    pub fn list_chat_messages_page_bounded(
        &self,
        thread_id: &str,
        before_sequence: Option<u64>,
        after_sequence: Option<u64>,
        limit: usize,
        max_bytes: Option<usize>,
    ) -> Result<ChatMessagesPage> {
        let capped = limit.clamp(1, 500);
        let probe_limit = (capped + 1) as i64;
        let budget = max_bytes.map(|b| b.max(1024));

        if let Some(after) = after_sequence {
            let mut q = self.conn.prepare(&format!(
                "SELECT {MESSAGE_COLS}, LENGTH(CAST(parts_json AS BLOB)), \
                 COALESCE(LENGTH(CAST(external_sender_json AS BLOB)), 0) \
                 FROM chat_messages \
                 WHERE thread_id = ?1 AND sequence > ?2 \
                 ORDER BY sequence ASC LIMIT ?3"
            ))?;
            let mut rows = q.query(params![thread_id, after as i64, probe_limit])?;
            let mut list = Vec::new();
            let mut acc_bytes = 0usize;
            let mut truncated_by_bytes = false;
            while let Some(row) = rows.next()? {
                if list.len() >= capped {
                    break;
                }
                let est = estimate_message_row_bytes(row)?;
                if let Some(max_b) = budget
                    && !list.is_empty()
                    && acc_bytes.saturating_add(est) > max_b
                {
                    truncated_by_bytes = true;
                    break;
                }
                list.push(message_from_row(row)?);
                acc_bytes = acc_bytes.saturating_add(est);
            }
            let oldest_sequence = list.first().map(|m| m.sequence);
            return Ok(ChatMessagesPage {
                messages: list,
                has_more_before: false,
                oldest_sequence,
                truncated_by_bytes,
            });
        }

        let mut list = Vec::new();
        let mut acc_bytes = 0usize;
        let mut has_more_before = false;
        let mut truncated_by_bytes = false;

        if let Some(before) = before_sequence {
            let mut q = self.conn.prepare(&format!(
                "SELECT {MESSAGE_COLS}, LENGTH(CAST(parts_json AS BLOB)), \
                 COALESCE(LENGTH(CAST(external_sender_json AS BLOB)), 0) \
                 FROM chat_messages \
                 WHERE thread_id = ?1 AND sequence < ?2 \
                 ORDER BY sequence DESC LIMIT ?3"
            ))?;
            let mut rows = q.query(params![thread_id, before as i64, probe_limit])?;
            while let Some(row) = rows.next()? {
                if list.len() >= capped {
                    has_more_before = true;
                    break;
                }
                let est = estimate_message_row_bytes(row)?;
                if let Some(max_b) = budget
                    && !list.is_empty()
                    && acc_bytes.saturating_add(est) > max_b
                {
                    truncated_by_bytes = true;
                    has_more_before = true;
                    break;
                }
                list.push(message_from_row(row)?);
                acc_bytes = acc_bytes.saturating_add(est);
            }
        } else {
            let mut q = self.conn.prepare(&format!(
                "SELECT {MESSAGE_COLS}, LENGTH(CAST(parts_json AS BLOB)), \
                 COALESCE(LENGTH(CAST(external_sender_json AS BLOB)), 0) \
                 FROM chat_messages \
                 WHERE thread_id = ?1 \
                 ORDER BY sequence DESC LIMIT ?2"
            ))?;
            let mut rows = q.query(params![thread_id, probe_limit])?;
            while let Some(row) = rows.next()? {
                if list.len() >= capped {
                    has_more_before = true;
                    break;
                }
                let est = estimate_message_row_bytes(row)?;
                if let Some(max_b) = budget
                    && !list.is_empty()
                    && acc_bytes.saturating_add(est) > max_b
                {
                    truncated_by_bytes = true;
                    has_more_before = true;
                    break;
                }
                list.push(message_from_row(row)?);
                acc_bytes = acc_bytes.saturating_add(est);
            }
        }

        list.reverse();
        let oldest_sequence = list.first().map(|m| m.sequence);
        Ok(ChatMessagesPage {
            messages: list,
            has_more_before,
            oldest_sequence,
            truncated_by_bytes,
        })
    }

    pub fn list_recent_chat_messages(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> Result<Vec<ChatMessage>> {
        self.list_chat_messages_page(thread_id, None, None, limit)
    }

    /// Lists recent human-authored (`sender_kind = 'user'`) plain-text prompts across threads,
    /// optionally scoped to a single `project_id`, with deterministic ordering, per-prompt
    /// character truncation, and a total UTF-8 byte ceiling.
    pub fn list_recent_user_prompts(
        &self,
        project_id: Option<&str>,
        limit: usize,
        max_chars_per_prompt: usize,
        max_total_bytes: usize,
    ) -> Result<RecentUserPromptsPage> {
        let capped_limit = limit.clamp(1, canban_types::MAX_USER_PROMPTS_LIMIT);
        let capped_chars = max_chars_per_prompt.clamp(32, canban_types::MAX_USER_PROMPT_MAX_CHARS);
        let byte_budget = max_total_bytes.clamp(1024, canban_types::MAX_USER_PROMPTS_TOTAL_BYTES);
        // Probe extra rows so empty/non-text user messages do not starve the requested limit.
        let sql_limit = (capped_limit.saturating_mul(4)).max(capped_limit + 1) as i64;

        let mut prompts = Vec::new();
        let mut total_bytes = 0usize;
        let mut has_more = false;
        let mut truncated_by_bytes = false;

        let mut handle_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<bool> {
            let thread_id: String = row.get(0)?;
            let raw_scope_id: Option<String> = row.get(1)?;
            let created_at: i64 = row.get(2)?;
            let parts_json: String = row.get(3)?;

            let parts: Vec<canban_bots::ChatContentPart> =
                serde_json::from_str(&parts_json).unwrap_or_default();
            let mut text_segments = Vec::new();
            for part in parts {
                if let canban_bots::ChatContentPart::Text { text } = part {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        text_segments.push(trimmed.to_owned());
                    }
                }
            }
            if text_segments.is_empty() {
                return Ok(true);
            }
            let joined = text_segments.join("\n");
            let text = truncate_prompt_chars(&joined, capped_chars);

            if prompts.len() >= capped_limit {
                has_more = true;
                return Ok(false);
            }

            let project_id_val = raw_scope_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s != "__global");
            let entry_bytes = thread_id
                .len()
                .saturating_add(project_id_val.as_deref().map_or(0, str::len))
                .saturating_add(text.len())
                .saturating_add(48);
            if !prompts.is_empty() && total_bytes.saturating_add(entry_bytes) > byte_budget {
                truncated_by_bytes = true;
                has_more = true;
                return Ok(false);
            }

            total_bytes = total_bytes.saturating_add(entry_bytes);
            prompts.push(canban_types::RecentUserPrompt {
                thread_id,
                project_id: project_id_val,
                created_at: created_at.max(0) as u64,
                text,
            });
            Ok(true)
        };

        if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
            let mut q = self.conn.prepare(
                "SELECT m.thread_id, t.scope_id, m.created_at, m.parts_json \
                 FROM chat_messages m \
                 JOIN chat_threads t ON t.id = m.thread_id \
                 WHERE m.sender_kind = 'user' AND t.scope_id = ?1 \
                 ORDER BY m.created_at DESC, m.id DESC \
                 LIMIT ?2",
            )?;
            let mut rows = q.query(params![pid, sql_limit])?;
            while let Some(row) = rows.next()? {
                if !handle_row(row)? {
                    break;
                }
            }
        } else {
            let mut q = self.conn.prepare(
                "SELECT m.thread_id, t.scope_id, m.created_at, m.parts_json \
                 FROM chat_messages m \
                 JOIN chat_threads t ON t.id = m.thread_id \
                 WHERE m.sender_kind = 'user' \
                 ORDER BY m.created_at DESC, m.id DESC \
                 LIMIT ?1",
            )?;
            let mut rows = q.query(params![sql_limit])?;
            while let Some(row) = rows.next()? {
                if !handle_row(row)? {
                    break;
                }
            }
        }

        Ok(RecentUserPromptsPage {
            prompts,
            has_more,
            truncated_by_bytes,
        })
    }

    pub fn mark_streaming_messages_interrupted(&self, now_ms: u64) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE chat_messages SET status = 'interrupted', updated_at = ?1 \
             WHERE status = 'streaming'",
            [now_ms as i64],
        )?;
        Ok(changed)
    }

    /// Reconciles any in-flight delegated `ChatContentPart::Subagent` parts (`id` starting with
    /// `"delegate-"` and `status == "delegated"`) left unfinished across a daemon crash/restart.
    pub fn mark_inflight_delegations_interrupted(&self, now_ms: u64) -> Result<usize> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {MESSAGE_COLS} FROM chat_messages \
             WHERE parts_json LIKE '%\"subagent\"%' AND parts_json LIKE '%\"delegated\"%'"
        ))?;
        let rows = stmt.query_map([], message_from_row)?;
        let msgs: Vec<ChatMessage> = rows.collect::<std::result::Result<_, _>>()?;
        let mut updated_count = 0usize;
        for mut msg in msgs {
            let mut touched = false;
            for part in &mut msg.parts {
                if let ChatContentPart::Subagent {
                    id,
                    status,
                    error,
                    started_at,
                    finished_at,
                    pending_action_id,
                    ..
                } = part
                    && id.starts_with("delegate-")
                    && status == "delegated"
                    && finished_at.is_none()
                {
                    *status = "interrupted".to_owned();
                    if error.is_none() {
                        *error = Some("Interrupted by daemon restart".to_owned());
                    }
                    *finished_at = Some(started_at.map_or(now_ms, |s| now_ms.max(s)));
                    *pending_action_id = None;
                    touched = true;
                }
            }
            if touched {
                msg.updated_at = now_ms;
                self.update_chat_message(&msg)?;
                updated_count += 1;
            }
        }
        Ok(updated_count)
    }

    // --- Chat Read Cursors ---

    pub fn get_chat_read(&self, thread_id: &str) -> Result<Option<ChatReadCursor>> {
        Ok(self
            .conn
            .query_row(
                "SELECT thread_id, last_read_sequence, updated_at \
                 FROM chat_reads WHERE thread_id = ?1",
                [thread_id],
                read_cursor_from_row,
            )
            .optional()?)
    }

    /// Highest message sequence in `thread_id` that is no longer `streaming`.
    /// Prevents `chat.mark_read` from prematurely marking an in-flight thinking placeholder as read.
    pub fn max_settled_chat_sequence(&self, thread_id: &str) -> Result<u64> {
        let seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM chat_messages \
             WHERE thread_id = ?1 AND status != 'streaming'",
            [thread_id],
            |r| r.get(0),
        )?;
        Ok(seq.max(0) as u64)
    }

    pub fn mark_chat_read(
        &self,
        thread_id: &str,
        sequence: u64,
        updated_at: u64,
    ) -> Result<ChatReadCursor> {
        self.conn.execute(
            "INSERT INTO chat_reads(thread_id, last_read_sequence, updated_at) \
             VALUES(?1, ?2, ?3) \
             ON CONFLICT(thread_id) DO UPDATE SET \
                last_read_sequence = MAX(chat_reads.last_read_sequence, excluded.last_read_sequence),\
                updated_at = excluded.updated_at",
            params![thread_id, sequence as i64, updated_at as i64],
        )?;
        self.get_chat_read(thread_id)?
            .context("chat_reads row missing immediately after upsert")
    }

    // --- Pending Actions ---

    pub fn list_pending_actions(
        &self,
        status_filter: Option<PendingActionStatus>,
        limit: usize,
    ) -> Result<Vec<PendingAction>> {
        let capped = limit.clamp(1, 2000) as i64;
        if let Some(status) = status_filter {
            let mut q = self.conn.prepare(&format!(
                "SELECT {PENDING_ACTION_COLS} FROM pending_actions \
                 WHERE status = ?1 \
                   AND (status != 'open' OR NOT EXISTS (\
                       SELECT 1 FROM chat_threads t \
                       WHERE t.id = pending_actions.thread_id AND t.archived = 1\
                   )) \
                 ORDER BY created_at DESC, id ASC LIMIT ?2"
            ))?;
            let rows = q.query_map(params![status.as_str(), capped], pending_action_from_row)?;
            return Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let mut q = self.conn.prepare(&format!(
            "SELECT {PENDING_ACTION_COLS} FROM pending_actions \
             WHERE status != 'open' OR NOT EXISTS (\
                 SELECT 1 FROM chat_threads t \
                 WHERE t.id = pending_actions.thread_id AND t.archived = 1\
             ) \
             ORDER BY created_at DESC, id ASC LIMIT ?1"
        ))?;
        let rows = q.query_map([capped], pending_action_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_pending_action(&self, id: &str) -> Result<Option<PendingAction>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {PENDING_ACTION_COLS} FROM pending_actions WHERE id = ?1"),
                [id],
                pending_action_from_row,
            )
            .optional()?)
    }

    pub fn save_pending_action(&self, action: &PendingAction) -> Result<()> {
        let payload_json = serde_json::to_string(&action.payload)?;
        let resolution_json = action
            .resolution
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let (resource_kind, resource_id) = match &action.resource_ref {
            Some(r) => (Some(r.kind.as_str()), Some(r.id.as_str())),
            None => (None, None),
        };
        let scope_id = action.scope_id.as_deref().or_else(|| {
            action
                .resource_ref
                .as_ref()
                .and_then(|r| r.scope_id.as_deref())
        });

        self.conn.execute(
            "INSERT INTO pending_actions(\
                id, host_id, kind, status, thread_id, message_id, bot_id, scope_id,\
                resource_kind, resource_id, acp_session_id, source_trust, title,\
                payload_json, expires_at, created_at, resolved_at, resolved_by,\
                resolution_request_key, resolution_json\
             ) VALUES(\
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,\
                ?15, ?16, ?17, ?18, ?19, ?20\
             ) ON CONFLICT(id) DO UPDATE SET \
                host_id=excluded.host_id,\
                kind=excluded.kind,\
                status=excluded.status,\
                thread_id=excluded.thread_id,\
                message_id=excluded.message_id,\
                bot_id=excluded.bot_id,\
                scope_id=excluded.scope_id,\
                resource_kind=excluded.resource_kind,\
                resource_id=excluded.resource_id,\
                acp_session_id=excluded.acp_session_id,\
                source_trust=excluded.source_trust,\
                title=excluded.title,\
                payload_json=excluded.payload_json,\
                expires_at=excluded.expires_at,\
                resolved_at=excluded.resolved_at,\
                resolved_by=excluded.resolved_by,\
                resolution_request_key=excluded.resolution_request_key,\
                resolution_json=excluded.resolution_json",
            params![
                action.id,
                action.host_id,
                action.kind,
                action.status.as_str(),
                action.thread_id,
                action.message_id,
                action.bot_id,
                scope_id,
                resource_kind,
                resource_id,
                action.acp_session_id,
                action.source_trust.as_str(),
                action.title,
                payload_json,
                action.expires_at.map(|v| v as i64),
                action.created_at as i64,
                action.resolved_at.map(|v| v as i64),
                action.resolved_by,
                action.resolution_request_key,
                resolution_json,
            ],
        )?;
        Ok(())
    }

    /// Atomic compare-and-swap resolution (`status = 'open' -> 'resolved'`).
    /// Must be called inside a write transaction (`Store::write` / `write_topic`).
    pub fn resolve_pending_action(
        &self,
        id: &str,
        resolved_at: u64,
        resolved_by: &str,
        request_key: &str,
        resolution: &Value,
    ) -> Result<ResolvePendingActionOutcome> {
        let resolution_json = serde_json::to_string(resolution)?;
        let changed = self.conn.execute(
            "UPDATE pending_actions \
             SET status = 'resolved', \
                 resolved_at = ?2, \
                 resolved_by = ?3, \
                 resolution_request_key = ?4, \
                 resolution_json = ?5 \
             WHERE id = ?1 AND status = 'open'",
            params![
                id,
                resolved_at as i64,
                resolved_by,
                request_key,
                resolution_json,
            ],
        )?;
        if changed == 1 {
            let updated = self
                .get_pending_action(id)?
                .context("pending_action disappeared after CAS update")?;
            return Ok(ResolvePendingActionOutcome::Resolved(updated));
        }
        let Some(existing) = self.get_pending_action(id)? else {
            return Ok(ResolvePendingActionOutcome::NotFound);
        };
        if existing.status == PendingActionStatus::Resolved
            && !request_key.is_empty()
            && existing.resolution_request_key.as_deref() == Some(request_key)
        {
            return Ok(ResolvePendingActionOutcome::IdempotentDuplicate(existing));
        }
        Ok(ResolvePendingActionOutcome::Conflict(existing))
    }

    pub fn list_overdue_pending_actions(&self, now_ms: u64) -> Result<Vec<PendingAction>> {
        let mut q = self.conn.prepare(&format!(
            "SELECT {PENDING_ACTION_COLS} FROM pending_actions \
             WHERE status = 'open' AND expires_at IS NOT NULL AND expires_at <= ?1 \
             ORDER BY expires_at ASC, id ASC"
        ))?;
        let rows = q.query_map([now_ms as i64], pending_action_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn expire_pending_action(&self, id: &str, now_ms: u64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE pending_actions SET status = 'expired', resolved_at = ?2 \
             WHERE id = ?1 AND status = 'open'",
            params![id, now_ms as i64],
        )?;
        Ok(changed > 0)
    }

    pub fn close_open_pending_actions_for_thread(
        &self,
        thread_id: &str,
        now_ms: u64,
    ) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE pending_actions SET status = 'cancelled', resolved_at = ?2 \
             WHERE thread_id = ?1 AND status = 'open'",
            params![thread_id, now_ms as i64],
        )?;
        Ok(changed)
    }

    pub fn close_open_pending_actions_for_resource(
        &self,
        resource_kind: &str,
        resource_id: &str,
        now_ms: u64,
    ) -> Result<Vec<PendingAction>> {
        let mut q = self.conn.prepare(&format!(
            "SELECT {PENDING_ACTION_COLS} FROM pending_actions \
             WHERE resource_kind = ?1 AND resource_id = ?2 AND status = 'open' \
             ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = q.query_map(params![resource_kind, resource_id], pending_action_from_row)?;
        let mut open: Vec<PendingAction> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if !open.is_empty() {
            self.conn.execute(
                "UPDATE pending_actions SET status = 'cancelled', resolved_at = ?3 \
                 WHERE resource_kind = ?1 AND resource_id = ?2 AND status = 'open'",
                params![resource_kind, resource_id, now_ms as i64],
            )?;
            for action in &mut open {
                action.status = PendingActionStatus::Cancelled;
                action.resolved_at = Some(now_ms);
            }
        }
        Ok(open)
    }

    pub fn supersede_orphaned_permission_actions(&self, now_ms: u64) -> Result<usize> {
        let mut q = self.conn.prepare(
            "SELECT id, thread_id, message_id FROM pending_actions \
             WHERE status = 'open' AND kind = 'permission' \
               AND (acp_session_id IS NULL OR acp_session_id NOT IN (\
                   SELECT id FROM acp_sessions \
                   WHERE state IN ('starting', 'running', 'waiting_permission')\
               )) \
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let orphaned: Vec<(String, String, Option<String>)> =
            rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if orphaned.is_empty() {
            return Ok(0);
        }
        let changed = self.conn.execute(
            "UPDATE pending_actions SET status = 'superseded', resolved_at = ?1 \
             WHERE status = 'open' AND kind = 'permission' \
               AND (acp_session_id IS NULL OR acp_session_id NOT IN (\
                   SELECT id FROM acp_sessions \
                   WHERE state IN ('starting', 'running', 'waiting_permission')\
               ))",
            [now_ms as i64],
        )?;
        let mut by_msg: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        let mut by_thread_fallback: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for (action_id, thread_id, msg_id) in orphaned {
            if let Some(msg_id) = msg_id {
                by_msg.entry(msg_id).or_default().push(action_id);
            } else {
                by_thread_fallback
                    .entry(thread_id)
                    .or_default()
                    .push(action_id);
            }
        }
        for (msg_id, action_ids) in by_msg {
            if let Some(mut msg) = self.get_chat_message(&msg_id)? {
                let mut touched = false;
                for part in &mut msg.parts {
                    if let ChatContentPart::ActionCard(card) = part
                        && action_ids.iter().any(|id| id == &card.action_id)
                        && card.status == "open"
                    {
                        card.status = "superseded".to_owned();
                        touched = true;
                    }
                }
                if touched {
                    msg.updated_at = now_ms;
                    self.update_chat_message(&msg)?;
                }
            }
        }
        for (thread_id, action_ids) in by_thread_fallback {
            for mut msg in self.list_recent_chat_messages(&thread_id, 50)? {
                let mut touched = false;
                for part in &mut msg.parts {
                    if let ChatContentPart::ActionCard(card) = part
                        && action_ids.iter().any(|id| id == &card.action_id)
                        && card.status == "open"
                    {
                        card.status = "superseded".to_owned();
                        touched = true;
                    }
                }
                if touched {
                    msg.updated_at = now_ms;
                    self.update_chat_message(&msg)?;
                }
            }
        }
        Ok(changed)
    }

    // --- ACP Sessions ---

    pub fn list_acp_sessions(&self, limit: usize) -> Result<Vec<AcpSessionRecord>> {
        let capped = limit.clamp(1, 2000) as i64;
        let mut q = self.conn.prepare(&format!(
            "SELECT {ACP_SESSION_COLS} FROM acp_sessions \
             ORDER BY updated_at DESC, id ASC LIMIT ?1"
        ))?;
        let rows = q.query_map([capped], acp_session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_acp_session(&self, id: &str) -> Result<Option<AcpSessionRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {ACP_SESSION_COLS} FROM acp_sessions WHERE id = ?1"),
                [id],
                acp_session_from_row,
            )
            .optional()?)
    }

    pub fn latest_acp_session_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Option<AcpSessionRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {ACP_SESSION_COLS} FROM acp_sessions \
                     WHERE thread_id = ?1 \
                     ORDER BY generation DESC, updated_at DESC, id DESC LIMIT 1"
                ),
                [thread_id],
                acp_session_from_row,
            )
            .optional()?)
    }

    pub fn save_acp_session(&self, session: &AcpSessionRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO acp_sessions(\
                id, thread_id, profile_id, backend_kind, provider_session_id, cwd,\
                state, owner_kind, owner_id, generation, last_error, created_at, updated_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
             ON CONFLICT(id) DO UPDATE SET \
                profile_id=excluded.profile_id,\
                backend_kind=excluded.backend_kind,\
                provider_session_id=excluded.provider_session_id,\
                cwd=excluded.cwd,\
                state=excluded.state,\
                owner_kind=excluded.owner_kind,\
                owner_id=excluded.owner_id,\
                generation=excluded.generation,\
                last_error=excluded.last_error,\
                updated_at=excluded.updated_at",
            params![
                session.id,
                session.thread_id,
                session.profile_id,
                session.backend_kind,
                session.provider_session_id,
                session.cwd,
                session.state.as_str(),
                session.owner.owner_kind(),
                session.owner.owner_id(),
                session.generation.max(1) as i64,
                session.last_error,
                session.created_at as i64,
                session.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn mark_active_acp_sessions_interrupted(&self, now_ms: u64) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE acp_sessions SET state = 'interrupted', updated_at = ?1 \
             WHERE state IN ('starting', 'running', 'waiting_permission')",
            [now_ms as i64],
        )?;
        Ok(changed)
    }

    pub fn mark_active_acp_sessions_interrupted_for_thread(
        &self,
        thread_id: &str,
        now_ms: u64,
    ) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE acp_sessions SET state = 'interrupted', updated_at = ?2 \
             WHERE thread_id = ?1 AND state IN ('starting', 'running', 'waiting_permission')",
            params![thread_id, now_ms as i64],
        )?;
        Ok(changed)
    }
}
