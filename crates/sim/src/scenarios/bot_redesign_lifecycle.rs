//! Named DST scenario: `bot_redesign_lifecycle`.
//!
//! End-to-end deterministic verification of the Canban Bot Redesign (Phases 1–3):
//! 1. SQLite v26 -> v27 `chief -> main` migration:
//!    - Colliding `slug = 'main'` bot deterministically renamed.
//!    - Messages, memory, read cursors, pending actions, and ACP sessions preserved on `main`.
//!    - Unmodified legacy role bots (`developer`, `planner`) cleaned up while customized
//!      role bots (`reviewer`) are preserved.
//! 2. ACP `model`/`mode` live switching (`session/set_model`, `session/set_mode`), clearing
//!    `Some(x) -> None` session rotation, and `-32601` (`FP_ACP_SET_MODEL_UNSUPPORTED` /
//!    `FP_ACP_SET_MODE_UNSUPPORTED`) clean `session/new` fallback.
//! 3. Automatic warm-session invalidation & MCP token revocation on `bot.update` /
//!    `bot.memory.update` (including active-turn deferred eviction) and `bot.enabled = false`
//!    rejection.
//! 4. `PermissionPreset::Strict` vs `PermissionPreset::Auto` + `SourceTrust::UntrustedExternal`
//!    hard wall.
//! 5. `canban_route_to_bot` automatic target wakeup + caller `Subagent` writeback
//!    (`delegated` -> `completed` / `failed` / `interrupted`) + self-route, cycle, depth-cap,
//!    and busy target protection.
//! 6. Deterministic `BotSchedule` cron firing, restart recovery (no missed offline tick replay),
//!    and MCP schedule ownership isolation (non-Main bot cannot read/mutate other bots' schedules).
//! 7. Workflow omitted `bot:` / legacy role alias fallback to Project Bot and
//!    `acp.runtimes.list` / `acp.runtimes.set_default`.
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{
    BotSchedule, ChatContentPart, ChatMessage, ChatMessageStatus, MAIN_BOT_ID, MAIN_BOT_SLUG,
    MAIN_THREAD_ID,
};
use canban_mcp::{
    ERR_UNAUTHORIZED, JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust,
    McpTokenClaims,
};
use canban_types::{FailpointAction, unqualified_entity_id};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::{
    acp_fake::{
        FP_ACP_SET_MODE_UNSUPPORTED, FP_ACP_SET_MODEL_UNSUPPORTED, SimAcpPermissionSpec,
        SimAcpScriptedTurn,
    },
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const REMOTE_HOST: &str = "remote-a";

fn remote_call(world: &mut SimWorld, method: &str, mut params: Value) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert_with(|| Value::String(REMOTE_HOST.to_owned()));
    }
    world.client_call(method, params, None)
}

fn wait_remote_connected(world: &mut SimWorld) -> Result<()> {
    world.wait_until(15_000, |w| {
        Ok(w.client_host_summaries()
            .iter()
            .any(|s| s.id == REMOTE_HOST && s.is_connected()))
    })
}

const WORKFLOW_FALLBACK_YAML: &str = r#"schema: 14
id: bot-fallback-flow
name: Bot Fallback Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: post_omitted
steps:
  - id: post_omitted
    uses: bot.post
    with:
      title: Omitted Bot Step
      message: Posted with omitted bot field to default Project Bot.
    next: post_legacy_role
  - id: post_legacy_role
    uses: bot.post
    with:
      bot: reviewer
      title: Legacy Role Step
      message: Posted with legacy reviewer alias to default Project Bot.
    next: done_step
  - id: done_step
    uses: complete
"#;

fn mcp_tool_call(id: i64, name: &str, arguments: Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Some(JsonRpcId::Number(id)),
        method: "tools/call".to_owned(),
        params: json!({
            "name": name,
            "arguments": arguments,
        }),
    }
}

fn parse_mcp_json(resp: &canban_mcp::JsonRpcResponse) -> Result<Value> {
    if let Some(err) = &resp.error {
        anyhow::bail!("JSON-RPC error {}: {}", err.code, err.message);
    }
    let result = resp.result.as_ref().context("missing JSON-RPC result")?;
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result["content"][0]["text"]
        .as_str()
        .context("missing MCP text content")?;
    if is_error {
        anyhow::bail!("MCP tool error: {text}");
    }
    Ok(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned())))
}

fn wait_for_msg_terminal(
    world: &mut SimWorld,
    thread_id: &str,
    msg_id: &str,
) -> Result<ChatMessage> {
    let raw_tid = unqualified_entity_id(thread_id).to_owned();
    let raw_mid = unqualified_entity_id(msg_id).to_owned();
    world.wait_until(10_000, |w| {
        // [B-ORACLE] poll remote-a DB for message settlement before fetching over network
        let srv = w.server(REMOTE_HOST).unwrap();
        let list = srv.call(
            "chat.messages.list",
            json!({ "thread_id": raw_tid, "limit": 100 }),
        )?;
        let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
        Ok(msgs
            .iter()
            .any(|m| m.id == raw_mid && m.status != ChatMessageStatus::Streaming))
    })?;
    let net_list = remote_call(
        world,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": 100 }),
    )?;
    let net_msgs: Vec<ChatMessage> = serde_json::from_value(net_list["messages"].clone())?;
    net_msgs
        .into_iter()
        .find(|m| {
            unqualified_entity_id(&m.id) == raw_mid && m.status != ChatMessageStatus::Streaming
        })
        .context("terminal message missing over network after wait_until")
}

fn wait_for_open_permission(world: &mut SimWorld, thread_id: &str) -> Result<String> {
    let raw_tid = unqualified_entity_id(thread_id).to_owned();
    let mut action_id = String::new();
    world.wait_until(10_000, |w| {
        // [B-ORACLE] poll remote-a DB for open permission action
        let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
        if let Some(act) = snap
            .pending_actions
            .iter()
            .find(|a| a.kind == "permission" && a.thread_id == raw_tid && a.status.is_open())
        {
            action_id = act.id.clone();
            return Ok(true);
        }
        Ok(false)
    })?;
    Ok(action_id)
}

fn resolve_permission_allow(world: &mut SimWorld, action_id: &str, key: &str) -> Result<()> {
    remote_call(
        world,
        "action.resolve",
        json!({
            "action_id": action_id,
            "resolution_request_key": key,
            "option_id": "allow_once",
        }),
    )?;
    Ok(())
}

fn issue_bot_tok(world: &SimWorld, bot_id: &str, sess: &str) -> Result<String> {
    // [B-SETUP] issue bot-side MCP token on remote-a
    let s = world.server(REMOTE_HOST).unwrap();
    let t = s.now_ms() as i64;
    s.mcp_registry().issue_token(
        sess,
        McpTokenClaims {
            actor_kind: McpActorKind::Bot,
            bot_id: Some(unqualified_entity_id(bot_id).to_owned()),
            scope_id: None,
            resource_ref: None,
            source_trust: McpSourceTrust::TrustedOwner,
            enabled_toolsets: vec!["core".into(), "bot_routing".into(), "schedule".into()],
            issued_at: t,
            expires_at: None,
        },
    )
}

fn provider_session_for_thread(world: &SimWorld, thread_id: &str) -> Result<String> {
    // [B-ORACLE] read active provider_session_id from remote-a snapshot
    let raw_tid = unqualified_entity_id(thread_id);
    let srv = world.server(REMOTE_HOST).unwrap();
    let live_acp_sid = srv
        .live_acp_session_snapshots()
        .into_iter()
        .find(|(t, _, _, _)| t == raw_tid)
        .map(|(_, _, sid, _)| sid);
    let snap = srv.snapshot()?;
    if let Some(ref sid) = live_acp_sid
        && let Some(rec) = snap.acp_sessions.iter().find(|s| s.id == *sid)
        && let Some(psid) = rec.provider_session_id.clone()
    {
        return Ok(psid);
    }
    snap.acp_sessions
        .iter()
        .filter(|s| s.thread_id == raw_tid)
        .max_by_key(|s| (s.updated_at, s.created_at, s.generation))
        .and_then(|s| s.provider_session_id.clone())
        .with_context(|| format!("missing provider_session_id for thread {raw_tid}"))
}

/// Part 1: Exercises real SQLite v26 -> v27 migration (`chief -> main`, colliding `slug = 'main'`,
/// message/memory/cursor/action/session preservation, and unmodified vs customized legacy role cleanup).
fn verify_sqlite_v27_migration(seed: u64) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("canban.sqlite");

    // Initialize a fresh DB then downgrade cleanly to schema v26 via the real migration engine.
    drop(canban_storage::Store::open(tmp.path())?);
    {
        let mut conn = Connection::open(&db_path)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        canban_storage::migrations::apply(&mut conn, 26)?;

        // Replace seeded `main` (if v26 used `Bot::default_chief` which now emits `main`) with
        // authentic pre-redesign v26 `chief` rows so v27 migration paths are genuinely exercised.
        conn.execute_batch(
            "DELETE FROM acp_sessions;\
             DELETE FROM pending_actions;\
             DELETE FROM chat_reads;\
             DELETE FROM chat_messages;\
             DELETE FROM chat_threads;\
             DELETE FROM bot_memories;\
             DELETE FROM bots;",
        )?;

        let policy_json = serde_json::to_string(&canban_bots::PermissionPolicy::default())?;
        let toolsets_json = serde_json::to_string(&vec!["core".to_owned()])?;

        // 1a. Legacy built-in `chief` bot + memory + thread + 2 messages + read cursor + action + session.
        conn.execute(
            "INSERT INTO bots(id, slug, name, scope, scope_id, profile_id, role_instruction,\
             enabled_toolsets_json, permission_policy_json, briefing_schedule_json,\
             external_bindings_json, enabled, created_at, updated_at)\
             VALUES('chief', 'chief', 'Chief', 'chief', NULL, 'codex', 'Legacy chief instruction',\
             ?1, ?2, NULL, '{}', 1, 100, 100)",
            params![toolsets_json, policy_json],
        )?;
        conn.execute(
            "INSERT INTO bot_memories(bot_id, content, revision, updated_at)\
             VALUES('chief', ?1, 3, 250)",
            params![format!("Legacy chief memory seed={seed}")],
        )?;
        conn.execute(
            "INSERT INTO chat_threads(id, owner_kind, owner_id, scope_id, bot_id, title, pinned,\
             last_message_at, last_sequence, archived, created_at)\
             VALUES('thread:bot:chief', 'bot', 'chief', NULL, 'chief', 'Chief', 1, 200, 2, 0, 100)",
            [],
        )?;
        conn.execute(
            "INSERT INTO chat_messages(id, thread_id, sequence, client_request_key, sender_kind,\
             sender_id, profile_id, parts_json, status, created_at, updated_at)\
             VALUES('msg-chief-1', 'thread:bot:chief', 1, 'k1', 'user', 'human', NULL,\
             '[{\"type\":\"text\",\"text\":\"Hello chief\"}]', 'completed', 150, 150)",
            [],
        )?;
        conn.execute(
            "INSERT INTO chat_messages(id, thread_id, sequence, client_request_key, sender_kind,\
             sender_id, profile_id, parts_json, status, created_at, updated_at)\
             VALUES('msg-chief-2', 'thread:bot:chief', 2, NULL, 'bot', 'chief', 'codex',\
             '[{\"type\":\"text\",\"text\":\"Chief reply\"}]', 'completed', 200, 200)",
            [],
        )?;
        conn.execute(
            "INSERT INTO chat_reads(thread_id, last_read_sequence, updated_at)\
             VALUES('thread:bot:chief', 1, 160)",
            [],
        )?;
        conn.execute(
            "INSERT INTO pending_actions(id, host_id, kind, status, thread_id, message_id, bot_id,\
             scope_id, resource_kind, resource_id, acp_session_id, source_trust, title, payload_json,\
             expires_at, created_at, resolved_at, resolved_by, resolution_request_key, resolution_json)\
             VALUES('act-chief-1', 'local', 'bot_ask', 'open', 'thread:bot:chief', 'msg-chief-2',\
             'chief', NULL, NULL, NULL, NULL, 'trusted_owner', 'Legacy Ask', '{}', NULL, 200, NULL, NULL, NULL, NULL)",
            [],
        )?;
        conn.execute(
            "INSERT INTO acp_sessions(id, thread_id, profile_id, backend_kind, provider_session_id,\
             cwd, state, owner_kind, owner_id, generation, last_error, created_at, updated_at)\
             VALUES('sess-chief-1', 'thread:bot:chief', 'codex', 'codex', 'prov-chief-1',\
             '/tmp', 'idle', 'bot', 'chief', 1, NULL, 150, 200)",
            [],
        )?;

        // 1b. Colliding custom bot occupying `slug = 'main'`.
        conn.execute(
            "INSERT INTO bots(id, slug, name, scope, scope_id, profile_id, role_instruction,\
             enabled_toolsets_json, permission_policy_json, briefing_schedule_json,\
             external_bindings_json, enabled, created_at, updated_at)\
             VALUES('custom-colliding', 'main', 'Main Helper', 'specialist', NULL, 'pi', 'Custom',\
             ?1, ?2, NULL, '{}', 1, 100, 100)",
            params![toolsets_json, policy_json],
        )?;
        conn.execute(
            "INSERT INTO bot_memories(bot_id, content, revision, updated_at)\
             VALUES('custom-colliding', '', 1, 100)",
            [],
        )?;

        // 1c. Unmodified legacy role bots (`developer`, `planner`) -> MUST be cleaned up.
        for role in ["developer", "planner"] {
            conn.execute(
                "INSERT INTO bots(id, slug, name, scope, scope_id, profile_id, role_instruction,\
                 enabled_toolsets_json, permission_policy_json, briefing_schedule_json,\
                 external_bindings_json, enabled, created_at, updated_at)\
                 VALUES(?1, ?1, ?1, 'specialist', NULL, 'agy', 'Default role',\
                 ?2, ?3, NULL, '{}', 1, 100, 100)",
                params![role, toolsets_json, policy_json],
            )?;
            conn.execute(
                "INSERT INTO bot_memories(bot_id, content, revision, updated_at)\
                 VALUES(?1, '', 1, 100)",
                params![role],
            )?;
            conn.execute(
                "INSERT INTO chat_threads(id, owner_kind, owner_id, scope_id, bot_id, title, pinned,\
                 last_message_at, last_sequence, archived, created_at)\
                 VALUES(?1, 'bot', ?2, NULL, ?2, ?2, 0, 100, 0, 0, 100)",
                params![format!("thread:bot:{role}"), role],
            )?;
        }

        // 1d. Customized legacy role bot (`reviewer`) with updated_at > created_at & non-empty memory -> MUST be preserved.
        conn.execute(
            "INSERT INTO bots(id, slug, name, scope, scope_id, profile_id, role_instruction,\
             enabled_toolsets_json, permission_policy_json, briefing_schedule_json,\
             external_bindings_json, enabled, created_at, updated_at)\
             VALUES('reviewer', 'reviewer', 'Reviewer', 'specialist', NULL, 'codex', 'Custom reviewer',\
             ?1, ?2, NULL, '{}', 1, 100, 500)",
            params![toolsets_json, policy_json],
        )?;
        conn.execute(
            "INSERT INTO bot_memories(bot_id, content, revision, updated_at)\
             VALUES('reviewer', 'Always check SQLite migrations', 2, 500)",
            [],
        )?;
    }

    // Open with real Store::open -> runs migration v27 (`bot_redesign_up`).
    let store = canban_storage::Store::open(tmp.path())?;
    let db = store.db();

    // Verify `chief` -> `main` bot migration + acp_agent backfill (`codex`).
    ensure!(
        db.get_bot("chief")?.is_none(),
        "legacy 'chief' bot row must be removed after v27 migration"
    );
    let main_bot = db
        .get_bot(MAIN_BOT_ID)?
        .context("migrated 'main' bot missing")?;
    ensure!(main_bot.slug == MAIN_BOT_SLUG && main_bot.name == "Bot");
    ensure!(
        main_bot.acp_agent == "codex",
        "expected legacy profile_id='codex' to backfill acp_agent='codex', got '{}'",
        main_bot.acp_agent
    );

    // Verify colliding bot was renamed away from `slug = 'main'`.
    let colliding = db
        .get_bot("custom-colliding")?
        .context("colliding custom bot must be preserved")?;
    ensure!(
        colliding.slug != MAIN_BOT_SLUG && !colliding.slug.is_empty(),
        "colliding bot slug must be renamed away from 'main', got '{}'",
        colliding.slug
    );
    ensure!(
        colliding.acp_agent == "pi",
        "expected profile_id='pi' to backfill acp_agent='pi', got '{}'",
        colliding.acp_agent
    );

    // Verify memory, thread, messages, read cursor, pending action, and ACP session migrated.
    let main_mem = db
        .get_bot_memory(MAIN_BOT_ID)?
        .context("migrated main bot memory missing")?;
    ensure!(main_mem.content == format!("Legacy chief memory seed={seed}"));
    let main_thread = db
        .get_chat_thread(MAIN_THREAD_ID)?
        .context("migrated main thread missing")?;
    ensure!(main_thread.title == "Bot" && main_thread.last_sequence == 2);
    let msgs = db.list_chat_messages_page(MAIN_THREAD_ID, None, None, 50)?;
    ensure!(
        msgs.len() == 2,
        "expected 2 migrated messages, got {}",
        msgs.len()
    );
    ensure!(
        msgs[1].sender_id == MAIN_BOT_ID,
        "migrated bot message sender_id must be 'main', got '{}'",
        msgs[1].sender_id
    );
    let read_cursor = db
        .get_chat_read(MAIN_THREAD_ID)?
        .context("migrated chat_reads cursor missing")?;
    ensure!(read_cursor.last_read_sequence == 1);
    let actions = db.list_pending_actions(None, 50)?;
    ensure!(
        actions.iter().any(|a| a.id == "act-chief-1"
            && a.thread_id == MAIN_THREAD_ID
            && a.bot_id.as_deref() == Some(MAIN_BOT_ID)),
        "pending_actions must migrate chief -> main: {actions:?}"
    );
    let sessions = db.list_acp_sessions(50)?;
    ensure!(
        sessions.iter().any(|s| s.id == "sess-chief-1"
            && s.thread_id == MAIN_THREAD_ID
            && matches!(&s.owner, canban_bots::ThreadOwner::Bot { bot_id } if bot_id == MAIN_BOT_ID)),
        "acp_sessions must migrate chief -> main: {sessions:?}"
    );

    // Verify unmodified legacy role bots removed, customized `reviewer` preserved.
    ensure!(
        db.get_bot("developer")?.is_none() && db.get_bot("planner")?.is_none(),
        "unmodified legacy role bots must be cleaned up by v27 migration"
    );
    let reviewer = db
        .get_bot("reviewer")?
        .context("customized legacy 'reviewer' bot must be preserved")?;
    let reviewer_mem = db
        .get_bot_memory(&reviewer.id)?
        .context("customized reviewer memory missing")?;
    ensure!(reviewer_mem.content == "Always check SQLite migrations");

    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    // Part 1: Standalone real SQLite v26 -> v27 migration check.
    verify_sqlite_v27_migration(seed)?;

    let mut cfg = SimWorldConfig::desktop_default(seed, "bot_redesign_lifecycle");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;
        world.hit("bot_redesign.sqlite_v27_migration_verified");

        // Ensure concurrency budget accommodates multi-hop delegation chain checks (depth 4).
        remote_call(world, "scheduler.configure", json!({ "max_agents": 8 }))?;

        // [B-SETUP] attach scripted ACP transport on remote-a
        let acp = world
            .acp(REMOTE_HOST)
            .context("remote-a SimAcpTransport missing")?;

        // -------------------------------------------------------------------------
        // Part 2: ACP `model`/`mode` live switching, `Some -> None` rotation, & -32601 fallback
        // -------------------------------------------------------------------------
        // Verify unified custom `bot.create` (`builtin: false`) succeeds, `scope: "project"` is
        // rejected, and `main` (`builtin: true`) cannot be deleted or disabled.
        let custom_created = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Redesign Custom Bot",
                "slug": "redesign-custom-bot",
                "scope": "specialist",
            }),
        )?;
        ensure!(
            custom_created["bot"]["builtin"].as_bool() == Some(false),
            "custom bot must have builtin=false: {custom_created}"
        );
        let custom_bot_id = custom_created["bot"]["id"]
            .as_str()
            .context("custom bot id")?
            .to_owned();
        let retired_proj_err = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Retired Project Bot",
                "scope": "project",
            }),
        )
        .expect_err("bot.create with scope=project must be rejected");
        ensure!(
            retired_proj_err.to_string().contains("retired"),
            "unexpected project bot.create error: {retired_proj_err:#}"
        );
        let _ = remote_call(world, "bot.delete", json!({ "bot_id": MAIN_BOT_ID }))
            .expect_err("bot.delete on built-in main must be rejected");
        let _ = remote_call(
            world,
            "bot.update",
            json!({ "bot_id": MAIN_BOT_ID, "enabled": false }),
        )
        .expect_err("disabling built-in main must be rejected");
        remote_call(world, "bot.delete", json!({ "bot_id": custom_bot_id }))?;

        let model_bot_id = MAIN_BOT_ID.to_owned();
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": model_bot_id,
                "acp_agent": "agy",
                "model": "gemini-2.5-pro",
                "mode": "plan",
                "role_instruction": "Initial model bot instruction",
            }),
        )?;
        let model_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Model Switch Conversation",
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
            }),
        )?;
        let model_thread_id = model_conv["thread"]["id"]
            .as_str()
            .context("model_thread_id")?
            .to_owned();

        // Turn 1: establishes warm session `sid_1`.
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        let t1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": model_thread_id,
                "bot_id": model_bot_id,
                "client_request_key": format!("ms-t1-{seed}"),
                "text": "Turn 1 establish warm session",
            }),
        )?;
        let t1_msg = wait_for_msg_terminal(
            world,
            &model_thread_id,
            t1["assistant_message_id"].as_str().context("t1 aid")?,
        )?;
        ensure!(t1_msg.status == ChatMessageStatus::Completed);
        let sid_1 = provider_session_for_thread(world, &model_thread_id)?;

        // Live switch `model` and `mode` on warm session -> must reuse `sid_1` via set_model/set_mode!
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": model_bot_id,
                "model": "gemini-2.5-flash",
                "mode": "act",
            }),
        )?;
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        let t2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": model_thread_id,
                "bot_id": model_bot_id,
                "client_request_key": format!("ms-t2-{seed}"),
                "text": "Turn 2 live model+mode switch",
            }),
        )?;
        let t2_msg = wait_for_msg_terminal(
            world,
            &model_thread_id,
            t2["assistant_message_id"].as_str().context("t2 aid")?,
        )?;
        ensure!(t2_msg.status == ChatMessageStatus::Completed);
        let sid_2 = provider_session_for_thread(world, &model_thread_id)?;
        ensure!(
            sid_2 == sid_1,
            "live model/mode switch should keep warm session {sid_1}, got {sid_2}"
        );
        {
            let rec = acp
                .session_record(&sid_1)
                .context("acp session record missing")?;
            ensure!(
                rec.current_model.as_deref() == Some("gemini-2.5-flash")
                    && rec.current_mode.as_deref() == Some("act"),
                "expected session/set_model + session/set_mode to update warm session, got model={:?} mode={:?}",
                rec.current_model,
                rec.current_mode
            );
        }
        world.hit("bot_redesign.acp_live_model_mode_switch");

        // Clearing `Some(x) -> None` must rotate to a fresh session (`sid_3 != sid_1`).
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": model_bot_id,
                "model": Value::Null,
            }),
        )?;
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        let t3 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": model_thread_id,
                "bot_id": model_bot_id,
                "client_request_key": format!("ms-t3-{seed}"),
                "text": "Turn 3 cleared model forces rotation",
            }),
        )?;
        let t3_msg = wait_for_msg_terminal(
            world,
            &model_thread_id,
            t3["assistant_message_id"].as_str().context("t3 aid")?,
        )?;
        ensure!(t3_msg.status == ChatMessageStatus::Completed);
        let sid_3 = provider_session_for_thread(world, &model_thread_id)?;
        ensure!(
            sid_3 != sid_1,
            "clearing model (Some -> None) must rotate warm session (still {sid_3})"
        );
        world.hit("bot_redesign.acp_clear_model_rotates_session");

        // `-32601` fallback for `session/set_model` (`FP_ACP_SET_MODEL_UNSUPPORTED`).
        remote_call(
            world,
            "bot.update",
            json!({ "bot_id": model_bot_id, "model": "claude-4" }),
        )?;
        // [B-SETUP] arm set_model unsupported failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SET_MODEL_UNSUPPORTED,
            FailpointAction::FailOnce("simulate -32601 on session/set_model".into()),
        );
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        let t4 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": model_thread_id,
                "bot_id": model_bot_id,
                "client_request_key": format!("ms-t4-{seed}"),
                "text": "Turn 4 set_model -32601 fallback",
            }),
        )?;
        let t4_msg = wait_for_msg_terminal(
            world,
            &model_thread_id,
            t4["assistant_message_id"].as_str().context("t4 aid")?,
        )?;
        ensure!(t4_msg.status == ChatMessageStatus::Completed);
        let sid_4 = provider_session_for_thread(world, &model_thread_id)?;
        ensure!(
            sid_4 != sid_3,
            "set_model -32601 must cleanly rotate to fresh session/new (still {sid_4})"
        );

        // `-32601` fallback for `session/set_mode` (`FP_ACP_SET_MODE_UNSUPPORTED`).
        remote_call(
            world,
            "bot.update",
            json!({ "bot_id": model_bot_id, "mode": "review" }),
        )?;
        // [B-SETUP] arm set_mode unsupported failpoint on remote-a
        world.failpoints(REMOTE_HOST).arm(
            FP_ACP_SET_MODE_UNSUPPORTED,
            FailpointAction::FailOnce("simulate -32601 on session/set_mode".into()),
        );
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        let t5 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": model_thread_id,
                "bot_id": model_bot_id,
                "client_request_key": format!("ms-t5-{seed}"),
                "text": "Turn 5 set_mode -32601 fallback",
            }),
        )?;
        let t5_msg = wait_for_msg_terminal(
            world,
            &model_thread_id,
            t5["assistant_message_id"].as_str().context("t5 aid")?,
        )?;
        ensure!(t5_msg.status == ChatMessageStatus::Completed);
        let sid_5 = provider_session_for_thread(world, &model_thread_id)?;
        ensure!(
            sid_5 != sid_4,
            "set_mode -32601 must cleanly rotate to fresh session/new (still {sid_5})"
        );
        world.failpoints(REMOTE_HOST).clear();
        world.hit("bot_redesign.acp_set_model_mode_unsupported_fallback");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // Part 3: Warm-session invalidation, MCP token revocation, deferred eviction, & disabled bot
        // -------------------------------------------------------------------------
        // Extract the MCP token injected into the warm session `sid_5`.
        let old_mcp_token = {
            let rec = acp.session_record(&sid_5).context("sid_5 record missing")?;
            rec.mcp_servers
                .iter()
                .flat_map(|s| s.env.iter())
                .find(|e| e.name == "CANBAN_MCP_TOKEN")
                .map(|e| e.value.clone())
                .context("expected CANBAN_MCP_TOKEN in ACP session mcp_servers")?
        };
        // Idle memory update must immediately invalidate warm session and revoke its MCP token.
        remote_call(
            world,
            "bot.memory.update",
            json!({
                "bot_id": model_bot_id,
                "content": format!("Updated idle memory seed={seed}"),
            }),
        )?;
        // [B-ORACLE] verify revoked MCP token rejected by remote-a MCP registry
        let revoked_resp = world
            .server(REMOTE_HOST)
            .unwrap()
            .mcp_call_in_process(
                &old_mcp_token,
                mcp_tool_call(1, "canban_list_needs_you", json!({})),
            )
            .context("expected revoked token response")?;
        ensure!(
            revoked_resp
                .error
                .as_ref()
                .is_some_and(|e| e.code == ERR_UNAUTHORIZED),
            "bot.memory.update must revoke old warm session MCP token, got: {revoked_resp:?}"
        );

        // Active-turn deferred eviction: start a turn held open on a permission prompt, update
        // `role_instruction` & memory mid-turn, verify the in-flight turn completes cleanly, then
        // verify the subsequent turn rotates to a fresh session carrying the updated config.
        acp.enqueue_turn(SimAcpScriptedTurn {
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        let t6 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": model_thread_id,
                "bot_id": model_bot_id,
                "client_request_key": format!("ms-t6-deferred-{seed}"),
                "text": "Turn 6 active turn during config edit",
            }),
        )?;
        let t6_aid = t6["assistant_message_id"]
            .as_str()
            .context("t6 aid")?
            .to_owned();
        let t6_perm_id = wait_for_open_permission(world, &model_thread_id)?;
        let sid_6 = provider_session_for_thread(world, &model_thread_id)?;
        ensure!(
            sid_6 != sid_5,
            "idle memory update must have rotated warm session before turn 6"
        );

        let deferred_role = format!("Deferred role update seed={seed}");
        let deferred_mem = format!("Deferred memory update seed={seed}");
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": model_bot_id,
                "role_instruction": deferred_role,
            }),
        )?;
        remote_call(
            world,
            "bot.memory.update",
            json!({
                "bot_id": model_bot_id,
                "content": deferred_mem,
            }),
        )?;
        // Resolve the in-flight permission -> Turn 6 MUST finish cleanly without aborting.
        resolve_permission_allow(world, &t6_perm_id, &format!("t6-allow-{seed}"))?;
        let t6_msg = wait_for_msg_terminal(world, &model_thread_id, &t6_aid)?;
        ensure!(
            t6_msg.status == ChatMessageStatus::Completed,
            "in-flight turn must complete cleanly under deferred eviction, got: {:?}",
            t6_msg.status
        );

        // Turn 7 MUST rotate to a fresh session carrying the deferred role & memory.
        acp.enqueue_turn(SimAcpScriptedTurn::default());
        let t7 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": model_thread_id,
                "bot_id": model_bot_id,
                "client_request_key": format!("ms-t7-post-deferred-{seed}"),
                "text": "Turn 7 post-deferred rotation",
            }),
        )?;
        let t7_msg = wait_for_msg_terminal(
            world,
            &model_thread_id,
            t7["assistant_message_id"].as_str().context("t7 aid")?,
        )?;
        ensure!(t7_msg.status == ChatMessageStatus::Completed);
        let sid_7 = provider_session_for_thread(world, &model_thread_id)?;
        ensure!(
            sid_7 != sid_6,
            "deferred eviction must rotate session on next turn (still {sid_7})"
        );
        {
            let acp_state = acp.state().lock().unwrap();
            let last_launch = acp_state
                .launched_configs
                .last()
                .context("expected launched config for turn 7")?;
            let sys_prompt = last_launch.system_prompt_append.as_deref().unwrap_or("");
            ensure!(
                sys_prompt.contains(&deferred_role) && sys_prompt.contains(&deferred_mem),
                "expected post-deferred launch to contain updated role and memory, got: {sys_prompt}"
            );
        }
        world.hit("bot_redesign.warm_session_invalidation_and_deferred_eviction");

        // Main bot disable protection (`enabled = false` rejected).
        let disable_main_err = remote_call(
            world,
            "bot.update",
            json!({ "bot_id": MAIN_BOT_ID, "enabled": false }),
        )
        .expect_err("Main bot must not be disableable");
        ensure!(
            disable_main_err.to_string().contains("Main"),
            "unexpected error disabling Main: {disable_main_err:#}"
        );
        world.hit("bot_redesign.disabled_bot_rejected");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // Part 4: `PermissionPreset::Strict` vs `Auto` + `UntrustedExternal` hard wall
        // -------------------------------------------------------------------------
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": model_bot_id,
                "permission_mode": "strict",
                "enabled_toolsets": ["core", "schedule", "workflow"],
            }),
        )?;
        // [B-SETUP] bot-side MCP tool calls on remote-a
        let srv = world.server(REMOTE_HOST).unwrap();
        let now_ms = srv.now_ms() as i64;
        let strict_tok = srv.mcp_registry().issue_token(
            "sess-preset-trusted",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(model_bot_id.clone()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "schedule".into(), "workflow".into()],
                issued_at: now_ms,
                expires_at: None,
            },
        )?;
        let strict_post = parse_mcp_json(
            &srv.mcp_call_in_process(
                &strict_tok,
                mcp_tool_call(
                    10,
                    "canban_post_message",
                    json!({ "thread_id": MAIN_THREAD_ID, "text": "Strict dispatch probe" }),
                ),
            )
            .context("strict post response")?,
        )?;
        ensure!(
            strict_post["status"].as_str() == Some("pending_approval"),
            "PermissionPreset::Strict must require approval for dispatch, got: {strict_post}"
        );

        // Switch to `PermissionPreset::Auto`: TrustedOwner auto-executes, UntrustedExternal hits hard wall!
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": model_bot_id,
                "permission_mode": "auto",
            }),
        )?;
        // [B-SETUP] bot-side MCP tool calls on remote-a
        let srv = world.server(REMOTE_HOST).unwrap();
        let auto_trusted_tok = srv.mcp_registry().issue_token(
            "sess-preset-auto-trusted",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(model_bot_id.clone()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "schedule".into(), "workflow".into()],
                issued_at: srv.now_ms() as i64,
                expires_at: None,
            },
        )?;
        let expected_auto_post = format!("Auto preset trusted post seed={seed}");
        let auto_post_ok = parse_mcp_json(
            &srv.mcp_call_in_process(
                &auto_trusted_tok,
                mcp_tool_call(
                    11,
                    "canban_post_message",
                    json!({ "thread_id": MAIN_THREAD_ID, "text": expected_auto_post }),
                ),
            )
            .context("auto trusted post response")?,
        )?;
        ensure!(
            auto_post_ok["id"].as_str().is_some(),
            "PermissionPreset::Auto + TrustedOwner must auto-approve post: {auto_post_ok}"
        );

        let auto_untrusted_tok = srv.mcp_registry().issue_token(
            "sess-preset-auto-untrusted",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(model_bot_id.clone()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::UntrustedExternal,
                enabled_toolsets: vec!["core".into(), "schedule".into(), "workflow".into()],
                issued_at: srv.now_ms() as i64,
                expires_at: None,
            },
        )?;
        let untrusted_sched = parse_mcp_json(
            &srv.mcp_call_in_process(
                &auto_untrusted_tok,
                mcp_tool_call(
                    12,
                    "canban_bot_schedule_create",
                    json!({
                        "name": "Untrusted Schedule",
                        "cron": "0 8 * * *",
                        "prompt": "Injected untrusted schedule",
                    }),
                ),
            )
            .context("auto untrusted schedule response")?,
        )?;
        ensure!(
            untrusted_sched["status"].as_str() == Some("pending_approval"),
            "UntrustedExternal MUST hit hard wall even under PermissionPreset::Auto, got: {untrusted_sched}"
        );
        world.hit("bot_redesign.permission_preset_strict_auto_hard_wall");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // Part 5: Retired `canban_route_to_bot` rejection
        // -------------------------------------------------------------------------
        let retired_route_resp = srv
            .mcp_call_in_process(
                &auto_trusted_tok,
                mcp_tool_call(
                    20,
                    "canban_route_to_bot",
                    json!({ "target": MAIN_BOT_SLUG, "message": "Retired route attempt" }),
                ),
            )
            .context("retired route response")?;
        ensure!(
            retired_route_resp.error.is_some()
                || retired_route_resp
                    .result
                    .as_ref()
                    .and_then(|r| r["isError"].as_bool())
                    == Some(true),
            "retired canban_route_to_bot must be rejected, got: {retired_route_resp:?}"
        );
        world.hit("bot_redesign.delegation_wakeup_writeback_and_guards");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // Part 6: Deterministic `BotSchedule` cron firing, restart recovery, & omitted `bot_id` + `scope_id`
        // -------------------------------------------------------------------------
        let sched_created = remote_call(
            world,
            "bot.schedule.create",
            json!({
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "name": "Five Minute Health Check",
                "cron": "*/5 * * * *",
                "prompt": format!("Scheduled health check seed={seed}"),
                "enabled": true,
            }),
        )?;
        ensure!(
            sched_created["schedule"]["bot_id"]
                .as_str()
                .map(unqualified_entity_id)
                == Some(MAIN_BOT_ID)
                && sched_created["schedule"]["scope_id"].as_str()
                    == Some(canban_types::GLOBAL_PROJECT_ID),
            "bot.schedule.create with omitted bot_id + __global__ must default to MAIN_BOT_ID and preserve scope_id: {sched_created}"
        );
        let sched_id = sched_created["schedule"]["id"]
            .as_str()
            .context("schedule id")?
            .to_owned();
        let raw_sched_id = unqualified_entity_id(&sched_id).to_owned();
        let initial_next_run = sched_created["schedule"]["next_run_at"]
            .as_u64()
            .context("initial next_run_at")?;

        // Advance virtual clock just past `initial_next_run` to fire the cron tick deterministically.
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Scheduled health check passed." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        // [B-ORACLE] read remote-a virtual clock to compute exact cron delta
        let now_before = world.server(REMOTE_HOST).unwrap().now_ms();
        let delta_ms = initial_next_run
            .saturating_sub(now_before)
            .saturating_add(1_000);
        world.advance(Duration::from_millis(delta_ms))?;
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for scheduled run trigger
            let list = w
                .server(REMOTE_HOST)
                .unwrap()
                .call("bot.schedule.list", json!({ "bot_id": MAIN_BOT_ID }))?;
            let scheds: Vec<BotSchedule> = serde_json::from_value(list["schedules"].clone())?;
            Ok(scheds.iter().any(|s| {
                s.id == raw_sched_id
                    && s.last_run_at.is_some()
                    && s.last_status.as_deref() == Some("triggered")
            }))
        })?;
        // Wait for the scheduled ACP turn to complete so no turn is active before crash test.
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for scheduled turn completion
            let list = w.server(REMOTE_HOST).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs.iter().any(|m| {
                m.status == ChatMessageStatus::Completed
                    && m.parts.iter().any(|p| match p {
                        ChatContentPart::Text { text } => {
                            text.contains("Scheduled health check passed.")
                        }
                        _ => false,
                    })
            }))
        })?;

        // Restart recovery: crash remote-a, advance 20 minutes offline (multiple missed ticks), bounce & reconnect.
        let last_run_before_crash = {
            let list = remote_call(world, "bot.schedule.list", json!({ "bot_id": MAIN_BOT_ID }))?;
            let scheds: Vec<BotSchedule> = serde_json::from_value(list["schedules"].clone())?;
            scheds
                .iter()
                .find(|s| unqualified_entity_id(&s.id) == raw_sched_id)
                .and_then(|s| s.last_run_at)
                .context("last_run_at before crash")?
        };
        world.crash_server(REMOTE_HOST)?;
        world.servers[REMOTE_HOST].clock.jump_ms(20 * 60 * 1_000);
        world.advance(Duration::from_millis(200))?;
        world.bounce_server(REMOTE_HOST)?;
        world.client_clear_retry_backoff(REMOTE_HOST)?;
        world.client_reconnect(Some(REMOTE_HOST))?;
        wait_remote_connected(world)?;
        // [B-ORACLE] read remote-a virtual clock after bounce
        let now_after_bounce = world.server(REMOTE_HOST).unwrap().now_ms();
        let post_bounce_list =
            remote_call(world, "bot.schedule.list", json!({ "bot_id": MAIN_BOT_ID }))?;
        let post_bounce_scheds: Vec<BotSchedule> =
            serde_json::from_value(post_bounce_list["schedules"].clone())?;
        let recovered_sched = post_bounce_scheds
            .iter()
            .find(|s| unqualified_entity_id(&s.id) == raw_sched_id)
            .context("schedule missing after restart")?;
        ensure!(
            recovered_sched
                .next_run_at
                .is_some_and(|n| n > now_after_bounce),
            "reconcile_startup must advance next_run_at past now_ms without replaying missed ticks: next={:?} now={now_after_bounce}",
            recovered_sched.next_run_at
        );
        ensure!(
            recovered_sched.last_run_at == Some(last_run_before_crash),
            "missed offline ticks must not be replayed on restart"
        );

        // Main bot CAN list its schedules via MCP.
        let tok_main_after = issue_bot_tok(world, MAIN_BOT_ID, "sess-sched-iso-main")?;
        // [B-SETUP] bot-side MCP tool call on remote-a
        let srv_post = world.server(REMOTE_HOST).unwrap();
        let main_sched_list = parse_mcp_json(
            &srv_post
                .mcp_call_in_process(
                    &tok_main_after,
                    mcp_tool_call(34, "canban_bot_schedule_list", json!({})),
                )
                .context("main schedule list resp")?,
        )?;
        ensure!(
            main_sched_list["schedules"]
                .as_array()
                .is_some_and(|arr| arr
                    .iter()
                    .any(|s| s["id"].as_str() == Some(raw_sched_id.as_str()))),
            "Main bot must be able to list schedules via MCP, got: {main_sched_list}"
        );
        world.hit("bot_redesign.bot_schedules_and_mcp_isolation");
        oracle.check_step_invariants(world)?;

        // -------------------------------------------------------------------------
        // Part 7: `acp.runtimes.list` / `set_default`, project-scoped schedule, & Workflow fallback
        // -------------------------------------------------------------------------
        let runtimes = remote_call(world, "acp.runtimes.list", json!({}))?;
        let rt_ids: Vec<&str> = runtimes["runtimes"]
            .as_array()
            .context("runtimes array")?
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        ensure!(
            rt_ids.contains(&"agy") && rt_ids.contains(&"codex") && rt_ids.contains(&"pi"),
            "acp.runtimes.list must expose agy, codex, pi: {rt_ids:?}"
        );
        let set_def = remote_call(
            world,
            "acp.runtimes.set_default",
            json!({ "agent": "codex" }),
        )?;
        ensure!(set_def["default_acp_agent"].as_str() == Some("codex"));
        remote_call(world, "acp.runtimes.set_default", json!({ "agent": "agy" }))?;

        // Create a project, verify project-scoped `bot.schedule.create` with omitted `bot_id`,
        // and verify Workflow omitted `bot:` and legacy `bot: reviewer` route to Card thread.
        let dir = world.project_dir("bot-fallback-proj")?;
        // [B-SETUP] register scripted git repo on remote-a
        world
            .exec_runner(REMOTE_HOST)
            .unwrap()
            .register_git_repo(&dir, crate::exec::SimGitRepo::default());
        let proj = remote_call(
            world,
            "project.create",
            json!({ "name": "Fallback Project", "directory": dir }),
        )?;
        let pid = proj["id"].as_str().context("pid")?.to_owned();
        let raw_pid = unqualified_entity_id(&pid).to_owned();

        let proj_sched = remote_call(
            world,
            "bot.schedule.create",
            json!({
                "scope_id": pid,
                "name": "Project Daily Digest",
                "cron": "0 9 * * *",
                "prompt": "Summarize project progress",
                "enabled": false,
            }),
        )?;
        ensure!(
            proj_sched["schedule"]["bot_id"]
                .as_str()
                .map(unqualified_entity_id)
                == Some(MAIN_BOT_ID)
                && proj_sched["schedule"]["scope_id"]
                    .as_str()
                    .map(unqualified_entity_id)
                    == Some(raw_pid.as_str()),
            "project-scoped bot.schedule.create with omitted bot_id must bind to MAIN_BOT_ID and project scope_id: {proj_sched}"
        );
        world.hit("bot_schedules.omitted_bot_id_and_scope_verified");

        let proj_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "project_id": pid,
                "title": "Fallback Project Conversation",
            }),
        )?;
        let proj_bot_id = MAIN_BOT_ID.to_owned();
        let proj_thread_id = proj_conv["thread"]["id"]
            .as_str()
            .context("proj_thread_id")?
            .to_owned();

        let wf_sources = remote_call(world, "workflow.sources", json!({ "project_id": pid }))?;
        remote_call(
            world,
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": wf_sources["revision"],
                "sources": [{
                    "filename": "bot-fallback-flow.yaml",
                    "source": WORKFLOW_FALLBACK_YAML,
                }],
            }),
        )?;
        let card = remote_call(
            world,
            "card.create",
            json!({
                "project_id": pid,
                "title": "Fallback Workflow Card",
                "body": "Test omitted bot and legacy role fallback.",
                "stage": "backlog",
            }),
        )?;
        let card_id = card["id"].as_str().context("card_id")?.to_owned();
        let raw_card_id = unqualified_entity_id(&card_id).to_owned();
        let card_thread_id = canban_bots::resource_thread_id("card", &raw_card_id);
        let run_val = remote_call(
            world,
            "workflow.start",
            json!({
                "card_id": card_id,
                "workflow_id": "bot-fallback-flow",
                "entry": "start",
            }),
        )?;
        let run_id = run_val["id"].as_str().context("run_id")?.to_owned();
        let raw_run_id = unqualified_entity_id(&run_id).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for workflow completion & fallback messages
            let srv = w.server(REMOTE_HOST).unwrap();
            let snap = srv.snapshot()?;
            if !snap
                .workflow_runs
                .iter()
                .any(|r| r.id == raw_run_id && r.state == "completed")
            {
                return Ok(false);
            }
            let card_msgs = srv.call(
                "chat.messages.list",
                json!({ "thread_id": card_thread_id, "limit": 50 }),
            )?;
            let card_msgs_str = serde_json::to_string(&card_msgs)?;
            Ok(
                card_msgs_str.contains("Posted with omitted bot field to default Project Bot.")
                    && card_msgs_str
                        .contains("Posted with legacy reviewer alias to default Project Bot."),
            )
        })?;
        // Verify client sees workflow fallback messages over network RPC.
        let net_card_msgs = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": card_thread_id, "limit": 50 }),
        )?;
        let net_card_msgs_str = serde_json::to_string(&net_card_msgs)?;
        ensure!(
            net_card_msgs_str.contains("Posted with omitted bot field to default Project Bot.")
                && net_card_msgs_str
                    .contains("Posted with legacy reviewer alias to default Project Bot."),
            "client must observe workflow fallback messages over network"
        );
        world.hit("bot_redesign.workflow_fallback_and_acp_runtimes");

        // -------------------------------------------------------------------------
        // Part 8: Bot Worktree MCP tools, `canban_report_workspace`, security walls,
        //         and `RichEmbed(kind: "worktree")` attachment to active streaming message
        // -------------------------------------------------------------------------
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": proj_bot_id,
                "permission_mode": "auto",
            }),
        )?;

        // Start a streaming ACP turn paused on a permission gate so `proj_bot_id` has an active
        // streaming message in `acp_runtime.active_message_for_bot`.
        acp.enqueue_turn(SimAcpScriptedTurn {
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        let wt_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": proj_thread_id,
                "bot_id": proj_bot_id,
                "client_request_key": "wt-mcp-turn-1",
                "text": "Create a worktree and report status",
            }),
        )?;
        let wt_assistant_id = wt_send["assistant_message_id"]
            .as_str()
            .context("wt_assistant_id")?
            .to_owned();
        let wt_perm_action_id = wait_for_open_permission(world, &proj_thread_id)?;

        // Issue a TrustedOwner token scoped to `raw_pid` with `git` toolset enabled.
        let wt_trusted_tok = {
            // [B-SETUP] issue bot-side MCP token on remote-a
            let s = world.server(REMOTE_HOST).unwrap();
            let t = s.now_ms() as i64;
            s.mcp_registry().issue_token(
                "sess-wt-trusted",
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(proj_bot_id.clone()),
                    scope_id: Some(raw_pid.clone()),
                    resource_ref: None,
                    source_trust: McpSourceTrust::TrustedOwner,
                    enabled_toolsets: vec!["core".into(), "git".into()],
                    issued_at: t,
                    expires_at: None,
                },
            )?
        };

        // 8a. Reject flag-injection / traversal branch names.
        for bad_branch in ["--orphan", "bad..branch", "-f"] {
            // [B-SETUP] bot-side MCP tool call on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            let err = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(
                        40,
                        "canban_worktree_create",
                        json!({ "branch": bad_branch }),
                    ),
                )
                .context("bad branch resp")?,
            )
            .expect_err("invalid branch name must be rejected");
            ensure!(
                err.to_string().contains("Invalid"),
                "expected invalid branch error for '{bad_branch}', got: {err:#}"
            );
        }

        // 8b. `canban_worktree_create` (omitting `project_id` to verify `claims.scope_id` default).
        let created_wt = {
            // [B-SETUP] bot-side MCP tool call on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(
                        41,
                        "canban_worktree_create",
                        json!({ "branch": "feat/mcp-wt-demo" }),
                    ),
                )
                .context("canban_worktree_create resp")?,
            )?
        };
        let wt_id = created_wt["worktree"]["id"]
            .as_str()
            .context("created worktree id")?
            .to_owned();
        let wt_path = created_wt["path"]
            .as_str()
            .context("created worktree path")?
            .to_owned();
        ensure!(
            created_wt["branch"].as_str() == Some("feat/mcp-wt-demo")
                && std::path::Path::new(&wt_path).is_dir(),
            "created worktree must exist on disk: {created_wt}"
        );

        // 8c. `canban_worktree_list` includes the created worktree.
        let listed_wt = {
            // [B-SETUP] bot-side MCP tool call on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(42, "canban_worktree_list", json!({})),
                )
                .context("canban_worktree_list resp")?,
            )?
        };
        ensure!(
            listed_wt["managed_worktrees"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|w| w["id"].as_str() == Some(wt_id.as_str()))),
            "canban_worktree_list must return created managed worktree: {listed_wt}"
        );

        // Modify a file inside the worktree and inspect via `canban_worktree_status`.
        // [B-SETUP] write file in simulated worktree on remote-a
        world
            .exec_runner(REMOTE_HOST)
            .unwrap()
            .write_worktree_file(&wt_path, "mcp_probe.txt", "hello worktree\n")?;
        let wt_status = {
            // [B-SETUP] bot-side MCP tool call on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(
                        43,
                        "canban_worktree_status",
                        json!({ "worktree_id": wt_id }),
                    ),
                )
                .context("canban_worktree_status resp")?,
            )?
        };
        ensure!(
            wt_status["dirty"].as_bool() == Some(true)
                && wt_status["files_changed"].as_u64().unwrap_or(0) >= 1,
            "canban_worktree_status must report dirty + files_changed >= 1: {wt_status}"
        );

        // 8d. `canban_worktree_status` rejects outside-repo paths and accepts valid worktree paths.
        let outside_dir = tempfile::tempdir()?;
        {
            // [B-SETUP] bot-side MCP tool call on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            let err = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(
                        44,
                        "canban_worktree_status",
                        json!({ "path": outside_dir.path().to_string_lossy() }),
                    ),
                )
                .context("outside path status resp")?,
            )
            .expect_err("canban_worktree_status must reject paths outside project git worktrees");
            ensure!(
                err.to_string().contains("does not belong"),
                "expected outside-repo rejection, got: {err:#}"
            );
        }
        let reported_wt = {
            // [B-SETUP] bot-side MCP tool call on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(45, "canban_worktree_status", json!({ "path": wt_path })),
                )
                .context("valid worktree status resp")?,
            )?
        };
        ensure!(
            reported_wt["branch"].as_str() == Some("feat/mcp-wt-demo")
                && reported_wt["files_changed"].as_u64().unwrap_or(0) >= 1,
            "canban_worktree_status must succeed on valid worktree path: {reported_wt}"
        );

        // 8d-bis. Cross-project scope isolation (Project-A bot cannot target Project-B) AND
        //         unscoped Main bot (`Mentat`, `scope_id: None`) can call `canban_report_workspace`
        //         with only `path` (inferring project automatically).
        let other_dir = world.project_dir("bot-scope-other-proj")?;
        // [B-SETUP] register second scripted git repo on remote-a
        world
            .exec_runner(REMOTE_HOST)
            .unwrap()
            .register_git_repo(&other_dir, crate::exec::SimGitRepo::default());
        let other_proj = remote_call(
            world,
            "project.create",
            json!({ "name": "Other Project", "directory": other_dir }),
        )?;
        let other_pid = other_proj["id"].as_str().context("other_pid")?.to_owned();
        let raw_other_pid = unqualified_entity_id(&other_pid).to_owned();
        {
            // [B-SETUP] bot-side MCP tool calls on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            let scope_err = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(
                        450,
                        "canban_worktree_list",
                        json!({ "project_id": raw_other_pid }),
                    ),
                )
                .context("cross-project list resp")?,
            )
            .expect_err("project-scoped bot must not access another project's worktrees");
            ensure!(
                scope_err.to_string().contains("scoped to project"),
                "expected cross-project scope rejection, got: {scope_err:#}"
            );

            let t = srv.now_ms() as i64;
            let main_git_tok = srv.mcp_registry().issue_token(
                "sess-main-git-infer",
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(MAIN_BOT_ID.to_owned()),
                    scope_id: None,
                    resource_ref: None,
                    source_trust: McpSourceTrust::TrustedOwner,
                    enabled_toolsets: vec!["core".into(), "git".into()],
                    issued_at: t,
                    expires_at: None,
                },
            )?;
            let inferred_report = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &main_git_tok,
                    mcp_tool_call(451, "canban_worktree_status", json!({ "path": wt_path })),
                )
                .context("unscoped main status resp")?,
            )?;
            ensure!(
                inferred_report["branch"].as_str() == Some("feat/mcp-wt-demo")
                    && inferred_report["project_id"].as_str() == Some(raw_pid.as_str()),
                "unscoped Main bot must infer project_id from path: {inferred_report}"
            );
        }

        // 8e. `UntrustedExternal` hard wall blocks write tools (`canban_worktree_create`,
        //     `canban_worktree_remove`) while permitting read-only `canban_report_workspace`.
        let wt_untrusted_tok = {
            // [B-SETUP] issue untrusted bot-side MCP token on remote-a
            let s = world.server(REMOTE_HOST).unwrap();
            let t = s.now_ms() as i64;
            s.mcp_registry().issue_token(
                "sess-wt-untrusted",
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(proj_bot_id.clone()),
                    scope_id: Some(raw_pid.clone()),
                    resource_ref: None,
                    source_trust: McpSourceTrust::UntrustedExternal,
                    enabled_toolsets: vec!["core".into(), "git".into()],
                    issued_at: t,
                    expires_at: None,
                },
            )?
        };
        {
            // [B-SETUP] bot-side MCP tool calls on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            let blocked_create = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_untrusted_tok,
                    mcp_tool_call(
                        46,
                        "canban_worktree_create",
                        json!({ "branch": "feat/untrusted-blocked" }),
                    ),
                )
                .context("untrusted create resp")?,
            )?;
            ensure!(
                blocked_create["status"].as_str() == Some("pending_approval"),
                "UntrustedExternal must not auto-approve canban_worktree_create: {blocked_create}"
            );
            let blocked_remove = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_untrusted_tok,
                    mcp_tool_call(
                        47,
                        "canban_worktree_remove",
                        json!({ "worktree_id": wt_id, "force": true }),
                    ),
                )
                .context("untrusted remove resp")?,
            )?;
            ensure!(
                blocked_remove["status"].as_str() == Some("pending_approval"),
                "UntrustedExternal must not auto-approve canban_worktree_remove: {blocked_remove}"
            );
            let allowed_report = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_untrusted_tok,
                    mcp_tool_call(48, "canban_worktree_status", json!({ "path": wt_path })),
                )
                .context("untrusted status resp")?,
            )?;
            ensure!(
                allowed_report["branch"].as_str() == Some("feat/mcp-wt-demo"),
                "UntrustedExternal must still permit read-only canban_worktree_status: {allowed_report}"
            );
        }

        // 8f. `canban_worktree_remove` rejects main repo directory and removes managed worktree.
        {
            // [B-SETUP] bot-side MCP tool calls on remote-a
            let srv = world.server(REMOTE_HOST).unwrap();
            let main_err = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(
                        49,
                        "canban_worktree_remove",
                        json!({ "path": dir, "force": true }),
                    ),
                )
                .context("remove main repo resp")?,
            )
            .expect_err("canban_worktree_remove must refuse to remove main repo directory");
            ensure!(
                main_err.to_string().contains("main repository"),
                "expected main repository refusal, got: {main_err:#}"
            );

            let removed_wt = parse_mcp_json(
                &srv.mcp_call_in_process(
                    &wt_trusted_tok,
                    mcp_tool_call(
                        50,
                        "canban_worktree_remove",
                        json!({ "worktree_id": wt_id, "force": true }),
                    ),
                )
                .context("remove managed wt resp")?,
            )?;
            ensure!(
                removed_wt["removed"].as_bool() == Some(true),
                "canban_worktree_remove must remove managed worktree: {removed_wt}"
            );
        }

        // Complete the paused turn and verify `RichEmbed(kind: "worktree")` is attached (upserted,
        // not duplicated) on the caller Bot's chat message!
        resolve_permission_allow(world, &wt_perm_action_id, "wt-mcp-perm-allow")?;
        let completed_wt_msg = wait_for_msg_terminal(world, &proj_thread_id, &wt_assistant_id)?;
        let wt_embeds: Vec<&canban_bots::RichEmbed> = completed_wt_msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::RichEmbed(e) if e.kind == "worktree" => Some(e),
                _ => None,
            })
            .collect();
        ensure!(
            wt_embeds.len() == 1,
            "expected exactly 1 upserted worktree RichEmbed on caller message, got {}: {:?}",
            wt_embeds.len(),
            completed_wt_msg.parts
        );
        ensure!(
            wt_embeds[0].payload["branch"].as_str() == Some("feat/mcp-wt-demo")
                && wt_embeds[0].payload["worktree_path"].as_str() == Some(wt_path.as_str())
                && wt_embeds[0].payload["files_changed"].as_u64().unwrap_or(0) >= 1,
            "worktree RichEmbed payload mismatch: {:?}",
            wt_embeds[0]
        );
        world.hit("bot_redesign.worktree_mcp_and_rich_embed");

        // -------------------------------------------------------------------------
        // Part 9: Automatic pre/post-turn Git observation (Project Bot milestone vs
        // iterative dirty-only dedup, and Global Bot skip)
        // -------------------------------------------------------------------------
        // 9a. Project Bot milestone (commit without any MCP call) auto-attaches RichEmbed.
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": proj_bot_id,
                "permission_mode": "strict",
            }),
        )?;
        // [B-SETUP] enqueue scripted ACP turn on remote-a
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Committed directly via native git." }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        let obs_send_1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": proj_thread_id,
                "client_request_key": format!("obs-milestone-{seed}"),
                "text": "Commit a change directly.",
                "trigger_turn": true,
            }),
        )?;
        let obs_asst_1 = obs_send_1["assistant_message_id"]
            .as_str()
            .context("obs_asst_1")?
            .to_owned();
        let obs_perm_1 = wait_for_open_permission(world, &proj_thread_id)?;
        // [B-SETUP] simulate git commit in remote-a worktree
        world
            .exec_runner(REMOTE_HOST)
            .unwrap()
            .commit_in_worktree(&dir, "auto observed native commit")?;
        resolve_permission_allow(world, &obs_perm_1, "obs-perm-allow-1")?;
        let obs_msg_1 = wait_for_msg_terminal(world, &proj_thread_id, &obs_asst_1)?;
        let obs_embeds_1: Vec<&canban_bots::RichEmbed> = obs_msg_1
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::RichEmbed(e) if e.kind == "worktree" => Some(e),
                _ => None,
            })
            .collect();
        ensure!(
            obs_embeds_1.len() == 1,
            "Project Bot milestone commit without MCP must auto-attach 1 worktree RichEmbed, got {}: {:?}",
            obs_embeds_1.len(),
            obs_msg_1.parts
        );
        ensure!(
            obs_embeds_1[0].payload["branch"].as_str() == Some("main"),
            "auto-observed embed branch mismatch: {:?}",
            obs_embeds_1[0]
        );

        // 9b. Iterative dirty-only edit on the SAME active worktree/branch skips duplicate card.
        // [B-SETUP] enqueue scripted ACP turn on remote-a
        world.acp(REMOTE_HOST).unwrap().enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Edited file iteratively without committing." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        let obs_send_2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": proj_thread_id,
                "client_request_key": format!("obs-dirty-dedup-{seed}"),
                "text": "Tweak a file without committing.",
                "trigger_turn": true,
            }),
        )?;
        let obs_asst_2 = obs_send_2["assistant_message_id"]
            .as_str()
            .context("obs_asst_2")?
            .to_owned();
        let obs_perm_2 = wait_for_open_permission(world, &proj_thread_id)?;
        // [B-SETUP] simulate dirty file edit in remote-a worktree
        world
            .exec_runner(REMOTE_HOST)
            .unwrap()
            .write_worktree_file(&dir, "iterative_dirty.txt", "dirty tweak")?;
        resolve_permission_allow(world, &obs_perm_2, "obs-perm-allow-2")?;
        let obs_msg_2 = wait_for_msg_terminal(world, &proj_thread_id, &obs_asst_2)?;
        let obs_embeds_2_count = obs_msg_2
            .parts
            .iter()
            .filter(|p| matches!(p, ChatContentPart::RichEmbed(e) if e.kind == "worktree"))
            .count();
        ensure!(
            obs_embeds_2_count == 0,
            "iterative dirty-only edit on the same active branch must NOT duplicate worktree RichEmbed, got {}: {:?}",
            obs_embeds_2_count,
            obs_msg_2.parts
        );

        // 9c. Global Bot (Mentat / main) skips automatic pre/post-turn Git observation.
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": MAIN_BOT_ID,
                "permission_mode": "strict",
            }),
        )?;
        // [B-SETUP] enqueue scripted ACP turn on remote-a
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Global bot reply." }
                })],
                permission_request: Some(SimAcpPermissionSpec::default()),
                ..SimAcpScriptedTurn::default()
            });
        let global_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("obs-global-skip-{seed}"),
                "text": "Summarize repo status.",
                "trigger_turn": true,
            }),
        )?;
        let global_asst = global_send["assistant_message_id"]
            .as_str()
            .context("global_asst")?
            .to_owned();
        let global_perm = wait_for_open_permission(world, MAIN_THREAD_ID)?;
        // [B-SETUP] simulate unrelated commit on remote-a
        world
            .exec_runner(REMOTE_HOST)
            .unwrap()
            .commit_in_worktree(&dir, "unrelated commit during global bot turn")?;
        resolve_permission_allow(world, &global_perm, "obs-global-perm-allow")?;
        let global_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &global_asst)?;
        let global_embeds_count = global_msg
            .parts
            .iter()
            .filter(|p| matches!(p, ChatContentPart::RichEmbed(e) if e.kind == "worktree"))
            .count();
        ensure!(
            global_embeds_count == 0,
            "Global Bot must skip automatic Git observation and attach 0 worktree RichEmbeds, got {}: {:?}",
            global_embeds_count,
            global_msg.parts
        );
        world.hit("bot_redesign.git_observe_milestone_dedup_and_global_skip");

        // -------------------------------------------------------------------------
        // Part 10: ACP `available_commands_update` caching, `bot.commands.list` RPC,
        // cache invalidation on `acp_agent` switch, and Codex `/compact` + `skills/list`
        // -------------------------------------------------------------------------
        let cmd_bot_a_id = MAIN_BOT_ID.to_owned();
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": cmd_bot_a_id,
                "acp_agent": "agy",
                "role_instruction": "Test ACP slash commands and skills",
            }),
        )?;
        let cmd_conv_a = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Command Conv A",
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
            }),
        )?;
        let cmd_bot_a_thread = cmd_conv_a["thread"]["id"]
            .as_str()
            .context("cmd_bot_a_thread")?
            .to_owned();

        // Turn 1 on `MAIN_BOT_ID` (`agy`): `SimAcpTransport` emits `available_commands_update` on `session/new`.
        // [B-SETUP] enqueue scripted ACP turn on remote-a
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn::default());
        let cmd_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": cmd_bot_a_thread,
                "bot_id": cmd_bot_a_id,
                "client_request_key": format!("cmd-bot-a-t1-{seed}"),
                "text": "Discover ACP commands",
                "trigger_turn": true,
            }),
        )?;
        let cmd_asst = cmd_send["assistant_message_id"]
            .as_str()
            .context("cmd_asst")?
            .to_owned();
        let cmd_msg = wait_for_msg_terminal(world, &cmd_bot_a_thread, &cmd_asst)?;
        ensure!(cmd_msg.status == ChatMessageStatus::Completed);

        let cmds_a = remote_call(
            world,
            "bot.commands.list",
            json!({ "bot_id": cmd_bot_a_id }),
        )?;
        ensure!(
            cmds_a["bot_id"].as_str().map(unqualified_entity_id) == Some(cmd_bot_a_id.as_str())
                && cmds_a["acp_agent"].as_str() == Some("agy")
                && cmds_a["source"].as_str() == Some("session"),
            "expected session-backed commands for main bot (agy), got: {cmds_a}"
        );
        let cmds_a_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(cmds_a["commands"].clone())?;
        for expected_name in ["plan", "compact", "goal", "dst", "canban"] {
            ensure!(
                cmds_a_list.iter().any(|c| c.name == expected_name),
                "missing expected ACP command/skill '{expected_name}' in {cmds_a_list:?}"
            );
        }
        ensure!(
            cmds_a_list
                .iter()
                .find(|c| c.name == "plan")
                .and_then(|c| c.input_hint.as_deref())
                == Some("optional goal"),
            "expected input.hint on 'plan' command: {cmds_a_list:?}"
        );

        // Switching `MAIN_BOT_ID` to an uncached runtime ("pi") must clear stale per-bot "agy" commands!
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": cmd_bot_a_id,
                "acp_agent": "pi",
            }),
        )?;
        let cmds_after_switch = remote_call(
            world,
            "bot.commands.list",
            json!({ "bot_id": cmd_bot_a_id }),
        )?;
        ensure!(
            cmds_after_switch["acp_agent"].as_str() == Some("pi")
                && cmds_after_switch["source"].as_str() == Some("empty")
                && cmds_after_switch["commands"]
                    .as_array()
                    .is_some_and(|a| a.is_empty()),
            "switching acp_agent to uncached 'pi' must clear stale per-bot commands, got: {cmds_after_switch}"
        );

        // In-turn `available_commands_update` (with leading `/` and duplicates) updates & deduplicates cleanly.
        // [B-SETUP] enqueue scripted ACP turn on remote-a
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "available_commands_update",
                        "available_commands": [
                            { "name": "/review", "description": "Review current diff", "input_hint": "branch", "kind": "command" },
                            { "name": "review", "description": "Duplicate should be ignored", "kind": "command" },
                            { "name": "/pi-skill", "description": "Pi specific skill", "kind": "skill" }
                        ]
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Pi commands updated." }
                    }),
                ],
                ..SimAcpScriptedTurn::default()
            });
        let pi_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": cmd_bot_a_thread,
                "bot_id": cmd_bot_a_id,
                "client_request_key": format!("cmd-bot-a-pi-{seed}"),
                "text": "Run on pi runtime",
                "trigger_turn": true,
            }),
        )?;
        let pi_asst = pi_send["assistant_message_id"]
            .as_str()
            .context("pi_asst")?
            .to_owned();
        let pi_msg = wait_for_msg_terminal(world, &cmd_bot_a_thread, &pi_asst)?;
        ensure!(pi_msg.status == ChatMessageStatus::Completed);

        let cmds_pi = remote_call(
            world,
            "bot.commands.list",
            json!({ "bot_id": cmd_bot_a_id }),
        )?;
        let cmds_pi_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(cmds_pi["commands"].clone())?;
        ensure!(
            cmds_pi["source"].as_str() == Some("session")
                && cmds_pi_list.len() == 2
                && cmds_pi_list[0].name == "review"
                && cmds_pi_list[0].input_hint.as_deref() == Some("branch")
                && cmds_pi_list[1].name == "pi-skill",
            "in-turn available_commands_update must strip leading '/', dedupe, and cache: {cmds_pi}"
        );

        // Omitting `bot_id` defaults to `main`.
        let cmds_default = remote_call(world, "bot.commands.list", json!({}))?;
        ensure!(
            cmds_default["bot_id"].as_str().map(unqualified_entity_id) == Some(MAIN_BOT_ID)
                && cmds_default["commands"].is_array(),
            "omitted bot_id must default to main: {cmds_default}"
        );
        // Codex runtime: verify `skills/list` discovery (filtering `enabled: false`), plus `/compact`
        // working even on Turn 1 when `[System Context]` preamble is prepended!
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": MAIN_BOT_ID,
                "acp_agent": "codex",
                "role_instruction": "Codex slash command probe",
            }),
        )?;
        let codex_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Codex Cmd Conv",
                "scope_id": canban_types::GLOBAL_PROJECT_ID,
                "acp_agent": "codex",
            }),
        )?;
        let codex_thread_id = codex_conv["thread"]["id"]
            .as_str()
            .context("codex_thread_id")?
            .to_owned();
        let codex_compact_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": codex_thread_id,
                "bot_id": MAIN_BOT_ID,
                "client_request_key": format!("codex-compact-{seed}"),
                "text": "/compact",
                "trigger_turn": true,
            }),
        )?;
        let codex_compact_asst = codex_compact_send["assistant_message_id"]
            .as_str()
            .context("codex_compact_asst")?
            .to_owned();
        let codex_compact_msg =
            wait_for_msg_terminal(world, &codex_thread_id, &codex_compact_asst)?;
        ensure!(
            codex_compact_msg.status == ChatMessageStatus::Completed
                && codex_compact_msg.parts.iter().any(|p| matches!(
                    p,
                    ChatContentPart::Text { text } if text.contains("Compacted conversation context")
                )),
            "Codex /compact on turn 1 (with [System Context] preamble) must invoke thread/compact/start cleanly, got: {:?}",
            codex_compact_msg.parts
        );
        let codex_cmds = remote_call(world, "bot.commands.list", json!({ "bot_id": MAIN_BOT_ID }))?;
        let codex_cmds_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(codex_cmds["commands"].clone())?;
        ensure!(
            codex_cmds["acp_agent"].as_str() == Some("codex")
                && codex_cmds["source"].as_str() == Some("session")
                && codex_cmds_list
                    .iter()
                    .any(|c| c.name == "compact" && c.kind.as_deref() == Some("command"))
                && codex_cmds_list
                    .iter()
                    .any(|c| c.name == "dst" && c.kind.as_deref() == Some("skill"))
                && !codex_cmds_list.iter().any(|c| c.name == "disabled-skill"),
            "Codex skills/list discovery mismatch: {codex_cmds_list:?}"
        );

        // Runtime-first `acp.commands.list` works directly by `acp_agent` and by `thread_id`
        // (including Task Conversations `thread:card:<id>` without a bound `bot_id`), and
        // `chat.thread.update` / `chat.messages.list` work cleanly before the first message.
        let acp_agy_cmds = remote_call(world, "acp.commands.list", json!({ "acp_agent": "agy" }))?;
        let acp_agy_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(acp_agy_cmds["commands"].clone())?;
        ensure!(
            acp_agy_cmds["acp_agent"].as_str() == Some("agy")
                && acp_agy_cmds["source"].as_str() == Some("runtime_cache")
                && acp_agy_list.iter().any(|c| c.name == "plan")
                && acp_agy_list.iter().any(|c| c.name == "dst"),
            "acp.commands.list(acp_agent=agy) must return cached runtime commands independent of main bot runtime: {acp_agy_cmds}"
        );
        let cmd_card_res = remote_call(
            world,
            "card.create",
            json!({
                "project_id": pid,
                "title": "Task Conversation Skills Parity",
                "body": "Verify task thread shares Conversation engine & skills",
            }),
        )?;
        let cmd_card_id = cmd_card_res["id"]
            .as_str()
            .context("cmd_card_id")?
            .to_owned();
        let raw_cmd_card_id = unqualified_entity_id(&cmd_card_id).to_owned();
        let cmd_card_tid = canban_types::resource_thread_id("card", &raw_cmd_card_id);
        let empty_card_msgs = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": cmd_card_tid }),
        )?;
        ensure!(
            empty_card_msgs["messages"]
                .as_array()
                .is_some_and(|a| a.is_empty()),
            "chat.messages.list on unstarted task thread must return empty messages cleanly: {empty_card_msgs}"
        );
        let updated_card_thread = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": cmd_card_tid,
                "acp_agent": "codex",
            }),
        )?;
        ensure!(
            updated_card_thread["thread"]["acp_agent"].as_str() == Some("codex"),
            "chat.thread.update must auto-ensure task thread and persist acp_agent: {updated_card_thread}"
        );
        let task_thread_cmds = remote_call(
            world,
            "acp.commands.list",
            json!({ "thread_id": cmd_card_tid }),
        )?;
        let task_thread_cmds_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(task_thread_cmds["commands"].clone())?;
        ensure!(
            task_thread_cmds["acp_agent"].as_str() == Some("codex")
                && task_thread_cmds["source"].as_str() == Some("runtime_cache")
                && task_thread_cmds_list
                    .iter()
                    .any(|c| c.name == "dst" && c.kind.as_deref() == Some("skill")),
            "acp.commands.list on task thread (no bot_id) must resolve thread.acp_agent skills: {task_thread_cmds}"
        );

        world.hit("bot_redesign.acp_available_commands_and_cache");

        // -------------------------------------------------------------------------
        // Part 10b: ACP-backend-driven project skills discovery, workspace-scoped
        // slash commands, project-first ordering, and cross-project cache isolation
        // -------------------------------------------------------------------------
        let write_skill =
            |root: &std::path::Path, rel_dir: &str, folder: &str, body: &str| -> Result<()> {
                let skill_dir = root.join(rel_dir).join(folder);
                std::fs::create_dir_all(&skill_dir)?;
                std::fs::write(skill_dir.join("SKILL.md"), body)?;
                Ok(())
            };

        let proj_a_path = std::path::PathBuf::from(&dir);
        let proj_b_path = std::path::PathBuf::from(&other_dir);
        write_skill(
            &proj_a_path,
            ".agents/skills",
            "repo-deploy",
            "---\nname: repo-deploy\ndescription: >-\n  Deploy project A safely\n  with preflight checks.\n---\n# Deploy\n",
        )?;
        write_skill(
            &proj_a_path,
            ".agents/skills",
            "dst",
            "---\nname: dst\ndescription: \"Project A DST override\"\n---\n# DST\n",
        )?;
        write_skill(
            &proj_a_path,
            ".gemini/skills",
            "agy-only-skill",
            "---\nname: agy-only-skill\ndescription: Agy specific workspace skill\n---\n",
        )?;
        write_skill(
            &proj_a_path,
            ".codex/skills",
            "codex-only-skill",
            "---\nname: codex-only-skill\ndescription: Codex specific workspace skill\n---\n",
        )?;
        write_skill(
            &proj_a_path,
            ".pi/skills",
            "pi-only-skill",
            "---\nname: pi-only-skill\ndescription: Pi specific workspace skill\n---\n",
        )?;
        // Unrecommended directory for agy/codex/pi must NOT be scanned.
        write_skill(
            &proj_a_path,
            ".claude/skills",
            "unrecommended-skill",
            "---\nname: unrecommended-skill\ndescription: Must not be discovered by agy/codex/pi\n---\n",
        )?;
        write_skill(
            &proj_b_path,
            ".agents/skills",
            "project-b-skill",
            "---\nname: project-b-skill\ndescription: Only exists in Project B\n---\n",
        )?;

        let proj_a_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Project A Skills Conv",
                "scope_id": pid,
                "acp_agent": "agy",
            }),
        )?;
        let proj_a_tid = proj_a_conv["thread"]["id"]
            .as_str()
            .context("proj_a_tid")?
            .to_owned();
        let proj_b_conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "title": "Project B Skills Conv",
                "scope_id": other_pid,
                "acp_agent": "agy",
            }),
        )?;
        let proj_b_tid = proj_b_conv["thread"]["id"]
            .as_str()
            .context("proj_b_tid")?
            .to_owned();

        // 1. Passing BOTH `acp_agent` and `thread_id` (as UI does) must resolve Project A's
        //    cwd and discover only `agy`'s recommended skill dirs, sorted ahead of global commands.
        let agy_proj_a_res = remote_call(
            world,
            "acp.commands.list",
            json!({ "acp_agent": "agy", "thread_id": proj_a_tid }),
        )?;
        let agy_proj_a_cmds: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(agy_proj_a_res["commands"].clone())?;
        ensure!(
            agy_proj_a_cmds.len() >= 4
                && agy_proj_a_cmds[0].name == "dst"
                && agy_proj_a_cmds[0].scope.as_deref() == Some("project")
                && agy_proj_a_cmds[0].description == "Project A DST override"
                && agy_proj_a_cmds[1].name == "repo-deploy"
                && agy_proj_a_cmds[1].scope.as_deref() == Some("project")
                && agy_proj_a_cmds[1].description
                    == "Deploy project A safely with preflight checks."
                && agy_proj_a_cmds[2].name == "agy-only-skill"
                && agy_proj_a_cmds[2].scope.as_deref() == Some("project")
                && agy_proj_a_cmds
                    .iter()
                    .any(|c| c.name == "plan" && c.scope.is_none())
                && !agy_proj_a_cmds.iter().any(|c| c.name == "codex-only-skill")
                && !agy_proj_a_cmds.iter().any(|c| c.name == "pi-only-skill")
                && !agy_proj_a_cmds
                    .iter()
                    .any(|c| c.name == "unrecommended-skill")
                && !agy_proj_a_cmds.iter().any(|c| c.name == "project-b-skill"),
            "agy project-A skills discovery/order mismatch: {agy_proj_a_cmds:?}"
        );

        // 2. Same project thread queried for `codex` and `pi` uses each backend's recommended dirs.
        let codex_proj_a_res = remote_call(
            world,
            "acp.commands.list",
            json!({ "acp_agent": "codex", "thread_id": proj_a_tid }),
        )?;
        let codex_proj_a_cmds: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(codex_proj_a_res["commands"].clone())?;
        ensure!(
            codex_proj_a_cmds
                .iter()
                .any(|c| c.name == "codex-only-skill" && c.scope.as_deref() == Some("project"))
                && codex_proj_a_cmds
                    .iter()
                    .any(|c| c.name == "repo-deploy" && c.scope.as_deref() == Some("project"))
                && !codex_proj_a_cmds.iter().any(|c| c.name == "agy-only-skill")
                && !codex_proj_a_cmds.iter().any(|c| c.name == "pi-only-skill")
                && !codex_proj_a_cmds
                    .iter()
                    .any(|c| c.name == "unrecommended-skill"),
            "codex project-A skills discovery mismatch: {codex_proj_a_cmds:?}"
        );

        let pi_proj_a_res = remote_call(
            world,
            "acp.commands.list",
            json!({ "acp_agent": "pi", "thread_id": proj_a_tid }),
        )?;
        let pi_proj_a_cmds: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(pi_proj_a_res["commands"].clone())?;
        ensure!(
            pi_proj_a_cmds.first().map(|c| c.name.as_str()) == Some("pi-only-skill")
                && pi_proj_a_cmds[0].scope.as_deref() == Some("project")
                && pi_proj_a_cmds
                    .iter()
                    .any(|c| c.name == "repo-deploy" && c.scope.as_deref() == Some("project"))
                && !pi_proj_a_cmds.iter().any(|c| c.name == "agy-only-skill")
                && !pi_proj_a_cmds.iter().any(|c| c.name == "codex-only-skill")
                && !pi_proj_a_cmds
                    .iter()
                    .any(|c| c.name == "unrecommended-skill"),
            "pi project-A skills discovery/precedence mismatch: {pi_proj_a_cmds:?}"
        );

        // 3. Running a live turn in Project A updates ONLY Project A's workspace cache and
        //    must NEVER poison Project B or the global runtime cache.
        // [B-SETUP] enqueue scripted ACP turn on remote-a
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [
                            { "name": "proj-a-live-cmd", "description": "Project A live command", "kind": "command" },
                            { "name": "repo-deploy", "description": "Live hint", "input": { "hint": "env" }, "kind": "skill" }
                        ]
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Project A session commands updated." }
                    }),
                ],
                ..SimAcpScriptedTurn::default()
            });
        let proj_a_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": proj_a_tid,
                "client_request_key": format!("proj-a-skills-t1-{seed}"),
                "text": "Probe project A commands",
                "trigger_turn": true,
            }),
        )?;
        let proj_a_asst = proj_a_send["assistant_message_id"]
            .as_str()
            .context("proj_a_asst")?
            .to_owned();
        let proj_a_msg = wait_for_msg_terminal(world, &proj_a_tid, &proj_a_asst)?;
        ensure!(proj_a_msg.status == ChatMessageStatus::Completed);

        let agy_proj_a_after = remote_call(
            world,
            "acp.commands.list",
            json!({ "acp_agent": "agy", "thread_id": proj_a_tid }),
        )?;
        let agy_proj_a_after_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(agy_proj_a_after["commands"].clone())?;
        ensure!(
            agy_proj_a_after["source"].as_str() == Some("session")
                && agy_proj_a_after_list
                    .iter()
                    .any(|c| c.name == "proj-a-live-cmd")
                && agy_proj_a_after_list
                    .iter()
                    .find(|c| c.name == "repo-deploy")
                    .and_then(|c| c.input_hint.as_deref())
                    == Some("env"),
            "project A workspace session cache must preserve live commands & merge input_hint: {agy_proj_a_after}"
        );

        let agy_proj_b_res = remote_call(
            world,
            "acp.commands.list",
            json!({ "acp_agent": "agy", "thread_id": proj_b_tid }),
        )?;
        let agy_proj_b_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(agy_proj_b_res["commands"].clone())?;
        ensure!(
            agy_proj_b_list.first().map(|c| c.name.as_str()) == Some("project-b-skill")
                && agy_proj_b_list[0].scope.as_deref() == Some("project")
                && !agy_proj_b_list.iter().any(|c| c.name == "proj-a-live-cmd")
                && !agy_proj_b_list.iter().any(|c| c.name == "repo-deploy")
                && agy_proj_b_list.iter().any(|c| c.name == "plan"),
            "project B must be strictly isolated from project A commands: {agy_proj_b_res}"
        );

        let agy_global_after =
            remote_call(world, "acp.commands.list", json!({ "acp_agent": "agy" }))?;
        let agy_global_after_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(agy_global_after["commands"].clone())?;
        ensure!(
            !agy_global_after_list
                .iter()
                .any(|c| c.name == "proj-a-live-cmd"
                    || c.name == "repo-deploy"
                    || c.name == "project-b-skill")
                && agy_global_after_list.iter().any(|c| c.name == "plan"),
            "global agy runtime cache must not be poisoned by project-scoped turns: {agy_global_after}"
        );

        // 4. Unstarted Card thread (no chat_thread row yet) still resolves project A skills.
        let unstarted_card = remote_call(
            world,
            "card.create",
            json!({
                "project_id": pid,
                "title": "Unstarted Card Project Skills",
                "body": "Verify card thread discovers project skills before first chat message",
            }),
        )?;
        let raw_unstarted_card_id =
            unqualified_entity_id(unstarted_card["id"].as_str().context("unstarted_card_id")?);
        let unstarted_card_tid = canban_types::resource_thread_id("card", raw_unstarted_card_id);
        let unstarted_card_cmds = remote_call(
            world,
            "acp.commands.list",
            json!({ "acp_agent": "agy", "thread_id": unstarted_card_tid }),
        )?;
        let unstarted_card_list: Vec<canban_bots::BotCommandInfo> =
            serde_json::from_value(unstarted_card_cmds["commands"].clone())?;
        ensure!(
            unstarted_card_list
                .iter()
                .any(|c| c.name == "repo-deploy" && c.scope.as_deref() == Some("project")),
            "unstarted card thread must discover project skills from project directory: {unstarted_card_cmds}"
        );

        world.hit("bot_redesign.project_skills_discovery_and_isolation");

        // -------------------------------------------------------------------------
        // Part 12: Per-thread model/agent/effort override isolation on Bot primary threads
        //          (`thread:main` / `thread:bot:*`) & cross-agent no-leak check
        // -------------------------------------------------------------------------
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .set_available_models(Some(vec![
                json!({
                    "modelId": "sim-default",
                    "name": "Sim Default",
                    "supportedReasoningEfforts": ["low", "medium", "high"],
                }),
                json!({
                    "modelId": "sim-fast",
                    "name": "Sim Fast",
                    "supportedReasoningEfforts": ["low", "medium", "high"],
                }),
            ]));
        world
            .server(REMOTE_HOST)
            .unwrap()
            .evict_live_session(MAIN_THREAD_ID);
        let main_bot_before = remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": MAIN_BOT_ID,
                "acp_agent": "agy",
                "model": "sim-default",
                "reasoning_effort": "high",
            }),
        )?;
        ensure!(
            main_bot_before["bot"]["acp_agent"].as_str() == Some("agy")
                && main_bot_before["bot"]["model"].as_str() == Some("sim-default")
                && main_bot_before["bot"]["reasoning_effort"].as_str() == Some("high"),
            "failed to configure Main bot defaults: {main_bot_before}"
        );

        // Baseline turn on `thread:main` (shorthand alias for `thread:bot:main`) uses bot defaults.
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Main thread baseline reply." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let base_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": "thread:main",
                "client_request_key": format!("main-override-base-{seed}"),
                "text": "Baseline main turn",
                "trigger_turn": true,
            }),
        )?;
        let base_asst = base_send["assistant_message_id"]
            .as_str()
            .context("base_asst")?
            .to_owned();
        let base_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &base_asst)?;
        ensure!(base_msg.status == ChatMessageStatus::Completed);

        // Override ONLY `thread:main` model & effort via `chat.thread.update`.
        let updated_main_th = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": "thread:main",
                "acp_model": "sim-fast",
                "reasoning_effort": "low",
            }),
        )?;
        ensure!(
            updated_main_th["thread"]["id"]
                .as_str()
                .map(unqualified_entity_id)
                == Some(MAIN_THREAD_ID)
                && updated_main_th["thread"]["acp_model"].as_str() == Some("sim-fast")
                && updated_main_th["thread"]["reasoning_effort"].as_str() == Some("low"),
            "chat.thread.update on thread:main must update thread overrides: {updated_main_th}"
        );
        // Bot's default model/effort MUST remain completely unchanged!
        let bot_after_override = remote_call(world, "bot.get", json!({ "bot_id": MAIN_BOT_ID }))?;
        ensure!(
            bot_after_override["bot"]["model"].as_str() == Some("sim-default")
                && bot_after_override["bot"]["reasoning_effort"].as_str() == Some("high")
                && bot_after_override["bot"]["acp_agent"].as_str() == Some("agy"),
            "chat.thread.update must NEVER mutate bot defaults: {bot_after_override}"
        );

        let req_count_before_fast = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .received_requests
            .len();
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Main thread sim-fast reply." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let fast_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("main-override-fast-{seed}"),
                "text": "Turn with thread override",
                "trigger_turn": true,
            }),
        )?;
        let fast_asst = fast_send["assistant_message_id"]
            .as_str()
            .context("fast_asst")?
            .to_owned();
        let fast_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &fast_asst)?;
        ensure!(fast_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            let set_fast = st.received_requests[req_count_before_fast..]
                .iter()
                .any(|(m, p)| {
                    m == "session/set_model" && p["modelId"].as_str() == Some("sim-fast")
                });
            ensure!(
                set_fast,
                "expected session/set_model(sim-fast) on overridden MAIN_THREAD_ID"
            );
        }

        // Clearing `acp_model: null` restores inheriting `bot.model` ("sim-default").
        let cleared_main_th = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_model": Value::Null,
                "reasoning_effort": Value::Null,
            }),
        )?;
        ensure!(
            cleared_main_th["thread"]["acp_model"].is_null()
                && cleared_main_th["thread"]["reasoning_effort"].is_null(),
            "clearing acp_model/reasoning_effort must reset thread overrides: {cleared_main_th}"
        );
        let req_count_before_restore = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .received_requests
            .len();
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Main thread restored default reply." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let restore_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("main-override-restore-{seed}"),
                "text": "Turn after clearing override",
                "trigger_turn": true,
            }),
        )?;
        let restore_asst = restore_send["assistant_message_id"]
            .as_str()
            .context("restore_asst")?
            .to_owned();
        let restore_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &restore_asst)?;
        ensure!(restore_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            let set_default =
                st.received_requests[req_count_before_restore..]
                    .iter()
                    .any(|(m, p)| {
                        m == "session/set_model" && p["modelId"].as_str() == Some("sim-default")
                    });
            ensure!(
                set_default,
                "clearing thread acp_model must restore bot.model (sim-default)"
            );
        }

        // Cross-agent override: set thread model/effort on agy, then switch thread to `codex`
        // WITHOUT specifying `acp_model` -> stale model/effort must clear AND bot's agy
        // `model = "sim-default"` / `reasoning_effort = "high"` MUST NOT leak onto codex!
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_model": "sim-fast",
                "reasoning_effort": "low",
            }),
        )?;
        let cross_agent_th = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_agent": "codex",
            }),
        )?;
        ensure!(
            cross_agent_th["thread"]["acp_agent"].as_str() == Some("codex")
                && cross_agent_th["thread"]["acp_model"].is_null()
                && cross_agent_th["thread"]["reasoning_effort"].is_null(),
            "switching acp_agent without acp_model must clear stale model & effort: {cross_agent_th}"
        );
        let launch_count_before_codex = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .len();
        let req_count_before_codex = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .received_requests
            .len();
        world.acp(REMOTE_HOST).unwrap().enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Codex cross-agent reply without agy model leak." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let codex_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("main-cross-agent-codex-{seed}"),
                "text": "Turn on codex override",
                "trigger_turn": true,
            }),
        )?;
        let codex_asst = codex_send["assistant_message_id"]
            .as_str()
            .context("codex_asst")?
            .to_owned();
        let codex_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &codex_asst)?;
        ensure!(codex_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            let codex_launch = st.launched_configs[launch_count_before_codex..]
                .iter()
                .find(|c| c.backend == canban_acp::AcpBackendKind::Codex)
                .context("expected Codex AcpLaunchConfig after cross-agent thread override")?;
            ensure!(
                codex_launch.model.is_none() && codex_launch.reasoning_effort.is_none(),
                "cross-agent override to codex must NOT leak bot's agy model/effort: model={:?} effort={:?}",
                codex_launch.model,
                codex_launch.reasoning_effort
            );
            let codex_turn_start = st.received_requests[req_count_before_codex..]
                .iter()
                .find(|(m, _)| m == "turn/start")
                .context("expected codex turn/start request")?;
            ensure!(
                codex_turn_start.1.get("model").is_none()
                    && codex_turn_start.1.get("effort").is_none(),
                "codex turn/start must not receive leaked agy model/effort: {}",
                codex_turn_start.1
            );
        }
        // Explicit `agy -> codex -> agy` (`acp_agent: "agy"`, not `null`) must clear stale codex
        // state and re-inherit `bot.model` ("sim-default") & `bot.reasoning_effort` ("high").
        let explicit_agy_th = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_agent": "agy",
            }),
        )?;
        ensure!(
            explicit_agy_th["thread"]["acp_agent"].as_str() == Some("agy")
                && explicit_agy_th["thread"]["acp_model"].is_null()
                && explicit_agy_th["thread"]["reasoning_effort"].is_null(),
            "explicit switch codex -> agy must clear stale model/effort: {explicit_agy_th}"
        );
        let launch_count_before_reinherit = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .len();
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Explicit agy re-inherit reply." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let reinherit_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("main-explicit-agy-reinherit-{seed}"),
                "text": "Turn after explicit codex -> agy switch",
                "trigger_turn": true,
            }),
        )?;
        let reinherit_asst = reinherit_send["assistant_message_id"]
            .as_str()
            .context("reinherit_asst")?
            .to_owned();
        let reinherit_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &reinherit_asst)?;
        ensure!(reinherit_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            let agy_launch = st.launched_configs[launch_count_before_reinherit..]
                .iter()
                .find(|c| c.backend == canban_acp::AcpBackendKind::Agy)
                .context("expected Agy AcpLaunchConfig after explicit codex -> agy")?;
            ensure!(
                agy_launch.model.as_deref() == Some("sim-default")
                    && agy_launch.reasoning_effort.as_deref() == Some("high"),
                "explicit codex -> agy must re-inherit bot.model & bot.reasoning_effort: model={:?} effort={:?}",
                agy_launch.model,
                agy_launch.reasoning_effort
            );
        }

        // Same-effective-agent update (`acp_agent: "agy"` when already effective `"agy"`)
        // must NOT spuriously set `agent_changed = true` or clear `acp_model`/`reasoning_effort`.
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_agent": Value::Null,
                "acp_model": "sim-fast",
                "reasoning_effort": "low",
            }),
        )?;
        let noop_agent_update = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_agent": "agy",
            }),
        )?;
        ensure!(
            noop_agent_update["thread"]["acp_model"].as_str() == Some("sim-fast")
                && noop_agent_update["thread"]["reasoning_effort"].as_str() == Some("low"),
            "setting acp_agent to same effective engine must preserve acp_model & reasoning_effort: {noop_agent_update}"
        );

        // Active-turn `acp_agent` switch invalidation on native-steer backend (Codex):
        // switching `acp_agent` during an active Codex turn must invalidate the live session so
        // `chat.steer` does NOT native-steer into the old Codex turn and instead cancels/rotates
        // onto `agy`.
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_agent": "codex",
            }),
        )?;
        let req_count_before_active_codex = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .received_requests
            .len();
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Codex slow turn chunk 1..." }
                    }),
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Codex slow turn chunk 2." }
                    }),
                ],
                inter_chunk_delay_ms: 4_000,
                ..SimAcpScriptedTurn::default()
            });
        let active_codex_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("main-active-codex-switch-{seed}"),
                "text": "Start active codex turn before agent switch",
                "trigger_turn": true,
            }),
        )?;
        let active_codex_asst = active_codex_send["assistant_message_id"]
            .as_str()
            .context("active_codex_asst")?
            .to_owned();
        // Wait until Codex `turn/start` is in flight so `live_sessions` is in `RunningPrompt`.
        world.wait_until(10_000, |w| {
            let acp_h = w.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            Ok(st.received_requests[req_count_before_active_codex..]
                .iter()
                .any(|(m, _)| m == "turn/start"))
        })?;
        // Switch `acp_agent` to `agy` while the Codex turn is still active.
        let switched_active_th = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_agent": "agy",
            }),
        )?;
        ensure!(switched_active_th["thread"]["acp_agent"].as_str() == Some("agy"));

        let launch_count_before_steer_agy = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .len();
        let native_steers_before = world.acp(REMOTE_HOST).unwrap().native_steer_count();
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Steered onto Agy after active-turn switch." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let steer_after_switch = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("main-steer-after-agent-switch-{seed}"),
                "text": "Steer onto newly selected agy runtime",
                "trigger_turn": true,
            }),
        )?;
        ensure!(
            steer_after_switch["native_steer"].as_bool() != Some(true)
                && steer_after_switch["cancelled_previous"].as_bool() == Some(true),
            "chat.steer after active-turn acp_agent switch must cancel/rotate instead of native-steering old Codex turn: {steer_after_switch}"
        );
        let steered_agy_asst = steer_after_switch["assistant_message_id"]
            .as_str()
            .context("steered_agy_asst")?
            .to_owned();
        let prev_codex_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &active_codex_asst)?;
        ensure!(
            prev_codex_msg.status == ChatMessageStatus::Interrupted,
            "previous Codex turn must be interrupted on steer after agent switch: {:?}",
            prev_codex_msg.status
        );
        let steered_agy_msg = wait_for_msg_terminal(world, MAIN_THREAD_ID, &steered_agy_asst)?;
        ensure!(steered_agy_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            ensure!(
                acp_h.native_steer_count() == native_steers_before,
                "native turn/steer must not fire on invalidated Codex session"
            );
            let st = acp_h.state().lock().unwrap();
            let rotated_to_agy = st.launched_configs[launch_count_before_steer_agy..]
                .iter()
                .any(|c| c.backend == canban_acp::AcpBackendKind::Agy);
            ensure!(
                rotated_to_agy,
                "steered turn after active-turn acp_agent switch must launch Agy backend"
            );
        }

        // Revert MAIN_THREAD_ID back to inheriting Main bot's default engine (`agy`).
        let reverted_main = remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "acp_agent": Value::Null,
            }),
        )?;
        ensure!(reverted_main["thread"]["acp_agent"].is_null());

        // Empty `bot.acp_agent` & `bot.profile_id` edge case + lazy `thread:bot:<id>`
        // materialization in `chat.messages.list` & `chat.send` + clearing `acp_model: null`
        // when `bot.model` is also `None` (session rotation).
        let empty_agent_bot_resp = remote_call(
            world,
            "bot.create",
            json!({
                "name": "DefaultInheritBot",
                "acp_agent": "agy",
                "model": "sim-default",
                "reasoning_effort": "high",
            }),
        )?;
        let empty_bot_id = unqualified_entity_id(
            empty_agent_bot_resp["bot"]["id"]
                .as_str()
                .context("empty_bot_id")?,
        )
        .to_owned();
        let empty_bot_tid = canban_bots::bot_thread_id(&empty_bot_id);
        // Simulate legacy bot row with empty `acp_agent` and `profile_id` AND missing primary thread row.
        {
            let db_path = world.servers[REMOTE_HOST].home.join("canban.sqlite");
            let conn = Connection::open(&db_path)?;
            conn.execute(
                "UPDATE bots SET acp_agent = '', profile_id = '' WHERE id = ?1",
                params![&empty_bot_id],
            )?;
            conn.execute(
                "DELETE FROM chat_threads WHERE id = ?1",
                params![&empty_bot_tid],
            )?;
        }
        // `chat.messages.list` on missing `thread:bot:<id>` returns synthetic empty thread cleanly.
        let synthetic_bot_msgs = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": &empty_bot_tid, "limit": 20 }),
        )?;
        ensure!(
            synthetic_bot_msgs["thread"]["id"]
                .as_str()
                .map(unqualified_entity_id)
                == Some(empty_bot_tid.as_str())
                && synthetic_bot_msgs["messages"]
                    .as_array()
                    .is_some_and(Vec::is_empty),
            "chat.messages.list must synthesize missing thread:bot:<id>: {synthetic_bot_msgs}"
        );
        // `chat.send` lazily materializes `thread:bot:<id>` without failing.
        let launch_before_lazy_bot = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .len();
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Lazy materialized bot thread reply." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let lazy_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &empty_bot_tid,
                "client_request_key": format!("lazy-bot-thread-send-{seed}"),
                "text": "Materialize bot primary thread",
                "trigger_turn": true,
            }),
        )?;
        let lazy_asst = lazy_send["assistant_message_id"]
            .as_str()
            .context("lazy_asst")?
            .to_owned();
        let lazy_msg = wait_for_msg_terminal(world, &empty_bot_tid, &lazy_asst)?;
        ensure!(lazy_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            let init_launch = st.launched_configs[launch_before_lazy_bot..]
                .iter()
                .find(|c| c.backend == canban_acp::AcpBackendKind::Agy)
                .context("expected initial Agy launch for empty-agent bot")?;
            ensure!(
                init_launch.model.as_deref() == Some("sim-default")
                    && init_launch.reasoning_effort.as_deref() == Some("high"),
                "initial empty-agent bot turn must inherit bot.model/reasoning_effort: model={:?} effort={:?}",
                init_launch.model,
                init_launch.reasoning_effort
            );
        }

        // Under lazy warm-session reuse, toggling `agy -> codex -> agy` via two consecutive
        // `chat.thread.update` calls with NO turn in between MUST reuse the existing warm `agy`
        // session with ZERO rebuild (exact same launch count, spawn count, and
        // `provider_session_id`) AND continue inheriting `bot.model` ("sim-default") &
        // `bot.reasoning_effort` ("high") even when `bot.acp_agent` & `bot.profile_id` are empty!
        let sid_before_empty_toggle = provider_session_for_thread(world, &empty_bot_tid)?;
        let spawns_before_empty_toggle = world.acp(REMOTE_HOST).unwrap().process_spawn_count();
        let launch_before_empty_bot = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .len();
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &empty_bot_tid,
                "acp_agent": "codex",
            }),
        )?;
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &empty_bot_tid,
                "acp_agent": "agy",
            }),
        )?;
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Empty-agent bot explicit agy reply." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let empty_bot_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &empty_bot_tid,
                "client_request_key": format!("empty-agent-bot-reinherit-{seed}"),
                "text": "Verify empty bot.acp_agent reuses warm agy session and inherits bot.model",
                "trigger_turn": true,
            }),
        )?;
        let empty_bot_asst = empty_bot_send["assistant_message_id"]
            .as_str()
            .context("empty_bot_asst")?
            .to_owned();
        let empty_bot_msg = wait_for_msg_terminal(world, &empty_bot_tid, &empty_bot_asst)?;
        ensure!(empty_bot_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            ensure!(
                acp_h.process_spawn_count() == spawns_before_empty_toggle,
                "agy -> codex -> agy with no turn in between must reuse warm agy session with ZERO process spawn (before={}, after={})",
                spawns_before_empty_toggle,
                acp_h.process_spawn_count()
            );
            let st = acp_h.state().lock().unwrap();
            ensure!(
                st.launched_configs.len() == launch_before_empty_bot,
                "agy -> codex -> agy with no turn in between must produce ZERO new ACP launches (before={}, after={})",
                launch_before_empty_bot,
                st.launched_configs.len()
            );
            let sid_after_empty_toggle = provider_session_for_thread(world, &empty_bot_tid)?;
            ensure!(
                sid_after_empty_toggle == sid_before_empty_toggle,
                "agy -> codex -> agy with no turn in between must keep exact same provider_session_id (before={sid_before_empty_toggle}, after={sid_after_empty_toggle})"
            );
            let rec = st
                .sessions
                .get(&sid_before_empty_toggle)
                .context("warm empty-agent bot session record missing")?;
            ensure!(
                rec.current_model.as_deref() == Some("sim-default"),
                "bot with empty acp_agent/profile_id must keep inheriting bot.model ('sim-default') when thread.acp_agent toggles back to agy: {:?}",
                rec.current_model
            );
        }

        // Clearing `acp_model: null` when `bot.model` is ALSO `None` must rotate the warm session.
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": &empty_bot_id,
                "acp_agent": "agy",
                "model": Value::Null,
                "reasoning_effort": Value::Null,
            }),
        )?;
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &empty_bot_tid,
                "acp_model": "sim-fast",
            }),
        )?;
        world
            .acp(REMOTE_HOST)
            .unwrap()
            .enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Warm session with sim-fast." }
                })],
                ..SimAcpScriptedTurn::default()
            });
        let warm_fast_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &empty_bot_tid,
                "client_request_key": format!("bot-null-model-warm-fast-{seed}"),
                "text": "Warm with sim-fast",
                "trigger_turn": true,
            }),
        )?;
        let warm_fast_asst = warm_fast_send["assistant_message_id"]
            .as_str()
            .context("warm_fast_asst")?
            .to_owned();
        let warm_fast_msg = wait_for_msg_terminal(world, &empty_bot_tid, &warm_fast_asst)?;
        ensure!(warm_fast_msg.status == ChatMessageStatus::Completed);

        let spawns_before_null_rotation = world.acp(REMOTE_HOST).unwrap().process_spawn_count();
        let launches_before_null_rotation = world
            .acp(REMOTE_HOST)
            .unwrap()
            .state()
            .lock()
            .unwrap()
            .launched_configs
            .len();
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &empty_bot_tid,
                "acp_model": Value::Null,
            }),
        )?;
        world.acp(REMOTE_HOST).unwrap().enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Rotated session back to provider default." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let rotated_null_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &empty_bot_tid,
                "client_request_key": format!("bot-null-model-rotated-{seed}"),
                "text": "Rotate back to provider default when both thread and bot model are null",
                "trigger_turn": true,
            }),
        )?;
        let rotated_null_asst = rotated_null_send["assistant_message_id"]
            .as_str()
            .context("rotated_null_asst")?
            .to_owned();
        let rotated_null_msg = wait_for_msg_terminal(world, &empty_bot_tid, &rotated_null_asst)?;
        ensure!(rotated_null_msg.status == ChatMessageStatus::Completed);
        {
            let acp_h = world.acp(REMOTE_HOST).unwrap();
            ensure!(
                acp_h.process_spawn_count() > spawns_before_null_rotation,
                "clearing thread acp_model to null when bot.model is also null must rotate warm session"
            );
            let st = acp_h.state().lock().unwrap();
            let rotated_cfg = st.launched_configs[launches_before_null_rotation..]
                .last()
                .context("expected rotated AcpLaunchConfig")?;
            ensure!(
                rotated_cfg.model.is_none(),
                "rotated session after clearing acp_model with bot.model=None must launch with model=None: {:?}",
                rotated_cfg.model
            );
        }

        // Verify bot defaults remained untouched across the entire cross-agent test.
        let bot_final_check = remote_call(world, "bot.get", json!({ "bot_id": MAIN_BOT_ID }))?;
        ensure!(
            bot_final_check["bot"]["acp_agent"].as_str() == Some("agy")
                && bot_final_check["bot"]["model"].as_str() == Some("sim-default")
                && bot_final_check["bot"]["reasoning_effort"].as_str() == Some("high"),
            "bot defaults must remain untouched after thread overrides: {bot_final_check}"
        );

        world.hit("bot_redesign.thread_override_isolation_and_cross_agent_no_leak");

        // -------------------------------------------------------------------------
        // Part 13: Immediate `acp.runtimes.list` (`force_refresh: true`) + live
        //          `"acp_runtimes"` event broadcast (through MultiHostClient) +
        //          Codex `model/list` pagination & effort parsing + partial & full
        //          probe error resilience + Web Gateway async dispatch +
        //          `agent.catalog` (`force_refresh: true`)
        // -------------------------------------------------------------------------
        {
            let exec = world.exec_runner(REMOTE_HOST).unwrap();
            exec.register_executable("agy", "/sim/bin/agy");
            exec.register_executable("codex", "/sim/bin/codex");
        }
        let acp_remote = world.acp(REMOTE_HOST).unwrap();
        acp_remote.set_codex_model_list_page_size(Some(2));
        acp_remote.set_available_models(Some(vec![
            json!({ "modelId": "sim-default", "name": "Sim Default" }),
            json!({ "modelId": "sim-fast", "name": "Sim Fast" }),
        ]));

        // Initial forced refresh populates live models for both `agy` (ACP) and `codex` (model/list).
        let init_refresh =
            remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;
        let find_model_ids = |resp: &Value, rt_id: &str| -> Vec<String> {
            resp["runtimes"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["id"].as_str() == Some(rt_id))
                .and_then(|r| r["capabilities"]["models"].as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|m| m["id"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let agy_v1 = find_model_ids(&init_refresh, "agy");
        let codex_v1 = find_model_ids(&init_refresh, "codex");
        ensure!(
            agy_v1.contains(&"sim-default".to_owned()) && agy_v1.contains(&"sim-fast".to_owned()),
            "initial force_refresh must populate agy models: {init_refresh}"
        );
        ensure!(
            codex_v1.contains(&"sim-default".to_owned())
                && codex_v1.contains(&"sim-fast".to_owned()),
            "initial force_refresh must populate codex models via model/list: {init_refresh}"
        );

        // Simulate a newly released 3rd model (pushed onto Codex page 2 via `nextCursor`!)
        // using `supported_reasoning_levels[].effort` so both pagination and effort parsing
        // are exercised end-to-end.
        acp_remote.set_available_models(Some(vec![
            json!({ "modelId": "sim-default", "name": "Sim Default" }),
            json!({ "modelId": "sim-fast", "name": "Sim Fast" }),
            json!({
                "modelId": "sim-next-gen",
                "name": "Sim Next Gen",
                "supported_reasoning_levels": [
                    { "effort": "medium" },
                    { "effort": "high" }
                ]
            }),
        ]));

        // Non-forced `acp.runtimes.list` continues serving cached capabilities.
        let cached_before = remote_call(world, "acp.runtimes.list", json!({}))?;
        ensure!(
            !find_model_ids(&cached_before, "agy").contains(&"sim-next-gen".to_owned())
                && !find_model_ids(&cached_before, "codex").contains(&"sim-next-gen".to_owned()),
            "non-forced acp.runtimes.list should serve cached models before force_refresh: {cached_before}"
        );

        // Subscribe to BOTH server events AND MultiHostClient push events before force_refresh.
        let ev_rx = world.server(REMOTE_HOST).unwrap().subscribe();
        let mut client_ev_rx = world.client().subscribe();
        let forced_after =
            remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;
        let agy_v2 = find_model_ids(&forced_after, "agy");
        let codex_v2 = find_model_ids(&forced_after, "codex");
        ensure!(
            agy_v2.contains(&"sim-next-gen".to_owned())
                && codex_v2.contains(&"sim-next-gen".to_owned()),
            "force_refresh: true must discover newly released paginated sim-next-gen on agy & codex: {forced_after}"
        );
        // Assert `supported_efforts` on refreshed Codex model (`sim-next-gen`) parsed from
        // `supported_reasoning_levels[].effort`.
        let codex_next_gen = forced_after["runtimes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["id"].as_str() == Some("codex"))
            .and_then(|r| r["capabilities"]["models"].as_array())
            .into_iter()
            .flatten()
            .find(|m| m["id"].as_str() == Some("sim-next-gen"))
            .context("sim-next-gen missing from codex capabilities")?;
        let codex_next_gen_efforts: Vec<String> = codex_next_gen["supportedEfforts"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        ensure!(
            codex_next_gen_efforts == vec!["medium".to_owned(), "high".to_owned()],
            "expected sim-next-gen supportedEfforts=[\"medium\", \"high\"] on codex, got: {codex_next_gen}"
        );

        let mut saw_acp_runtimes_event = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(
                ev,
                canban_types::AppEvent::Changed {
                    topic: "acp_runtimes",
                    ..
                }
            ) {
                saw_acp_runtimes_event = true;
            }
        }
        ensure!(
            saw_acp_runtimes_event,
            "force_refresh: true must emit 'acp_runtimes' event for live client updates"
        );

        // Verify remote `MultiHostClient` push pipeline delivers `"acp_runtimes"` tagged with `REMOTE_HOST`.
        let mut saw_multihost_acp_runtimes = false;
        world.wait_until(5_000, |_| {
            while let Ok(ev) = client_ev_rx.try_recv() {
                if let canban_client::ClientEvent::Host {
                    host_id,
                    event:
                        canban_types::AppEvent::Changed {
                            topic: "acp_runtimes",
                            ..
                        },
                } = ev
                    && host_id == REMOTE_HOST
                {
                    saw_multihost_acp_runtimes = true;
                }
            }
            Ok(saw_multihost_acp_runtimes)
        })?;
        ensure!(
            saw_multihost_acp_runtimes,
            "MultiHostClient must receive 'acp_runtimes' push event tagged with REMOTE_HOST"
        );

        // Subsequent non-forced call now serves the freshly cached `sim-next-gen` model.
        let cached_after = remote_call(world, "acp.runtimes.list", json!({}))?;
        ensure!(
            find_model_ids(&cached_after, "agy").contains(&"sim-next-gen".to_owned())
                && find_model_ids(&cached_after, "codex").contains(&"sim-next-gen".to_owned()),
            "cached capabilities must persist newly discovered models after force_refresh: {cached_after}"
        );

        // Partial failure resilience: fail ONLY `agy` while sibling `codex` discovers a new model.
        acp_remote.set_available_models(Some(vec![
            json!({ "modelId": "sim-default", "name": "Sim Default" }),
            json!({ "modelId": "sim-fast", "name": "Sim Fast" }),
            json!({
                "modelId": "sim-next-gen",
                "name": "Sim Next Gen",
                "supported_reasoning_levels": [
                    { "effort": "medium" },
                    { "effort": "high" }
                ]
            }),
            json!({ "modelId": "sim-partial-fresh", "name": "Sim Partial Fresh" }),
        ]));
        let agy_connect_fp = format!("{}.agy", crate::acp_fake::FP_ACP_EOF_ON_CONNECT);
        acp_remote.failpoints().arm(
            &agy_connect_fp,
            canban_types::FailpointAction::FailAlways(
                "simulated agy-only connect failure".to_owned(),
            ),
        );
        let partial_probe_resp =
            remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;
        acp_remote.failpoints().disarm(&agy_connect_fp);
        let agy_partial_entry = partial_probe_resp["runtimes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["id"].as_str() == Some("agy"))
            .context("agy entry missing on partial probe error")?;
        let codex_partial_entry = partial_probe_resp["runtimes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["id"].as_str() == Some("codex"))
            .context("codex entry missing on partial probe error")?;
        ensure!(
            find_model_ids(&partial_probe_resp, "agy").contains(&"sim-next-gen".to_owned())
                && !find_model_ids(&partial_probe_resp, "agy")
                    .contains(&"sim-partial-fresh".to_owned())
                && agy_partial_entry["probe_error"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
            "failing agy probe must preserve old cache and report probe_error: {partial_probe_resp}"
        );
        ensure!(
            find_model_ids(&partial_probe_resp, "codex").contains(&"sim-partial-fresh".to_owned())
                && codex_partial_entry.get("probe_error").is_none(),
            "healthy sibling codex probe must succeed with fresh models and no probe_error: {partial_probe_resp}"
        );

        // Live Codex `thread/start` + `model/list` default model & reasoningEffort wire path:
        // 1. `thread/start` overrides `model` to `o4-mini` with `reasoningEffort: null` while
        //    `model/list` marks `gpt-5.4` (`defaultReasoningEffort: "medium"`) as `isDefault: true`:
        //    Codex capabilities MUST NOT leak `gpt-5.4`'s `"medium"` onto `o4-mini` and must
        //    derive `o4-mini`'s own `"high"` default effort end-to-end into UI `AcpRuntimesState`.
        acp_remote.set_available_models(Some(vec![
            json!({
                "modelId": "gpt-5.4",
                "name": "GPT-5.4",
                "isDefault": true,
                "supportedReasoningEfforts": ["low", "medium", "high", "xhigh"],
                "defaultReasoningEffort": "medium"
            }),
            json!({
                "modelId": "o4-mini",
                "name": "o4-mini",
                "isDefault": false,
                "supportedReasoningEfforts": ["low", "high"],
                "defaultReasoningEffort": "high"
            }),
        ]));
        acp_remote.set_codex_thread_start_defaults(Some("o4-mini".to_owned()), None);
        let codex_wire_resp =
            remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;
        let ui_codex_wire: canban_ui::chats::state::AcpRuntimesState =
            serde_json::from_value(codex_wire_resp.clone())
                .context("live Codex acp.runtimes.list must deserialize into UI state")?;
        let ui_codex_caps = ui_codex_wire
            .runtime("codex")
            .and_then(|r| r.capabilities.as_ref())
            .context("live UI codex capabilities missing")?;
        ensure!(
            ui_codex_caps.current_model_id.as_deref() == Some("o4-mini")
                && ui_codex_caps.current_effort.as_deref() == Some("high")
                && ui_codex_caps
                    .models
                    .iter()
                    .any(|m| m.id == "gpt-5.4" && m.default_effort.as_deref() == Some("medium"))
                && ui_codex_caps
                    .models
                    .iter()
                    .any(|m| m.id == "o4-mini" && m.default_effort.as_deref() == Some("high")),
            "live Codex thread/start model override must derive o4-mini default_effort='high' without leaking gpt-5.4's 'medium': {ui_codex_caps:?}"
        );
        ensure!(
            canban_ui::chats::state::format_acp_pill_label(
                "codex".to_owned(),
                None,
                None,
                None,
                &ui_codex_wire,
            ) == "codex · o4-mini · High",
            "live Codex default pill label mismatch: {:?}",
            canban_ui::chats::state::format_acp_pill_label(
                "codex".to_owned(),
                None,
                None,
                None,
                &ui_codex_wire,
            )
        );
        // 2. Explicit `thread/start` `model` + `reasoningEffort` overrides model/list default.
        acp_remote
            .set_codex_thread_start_defaults(Some("gpt-5.4".to_owned()), Some("xhigh".to_owned()));
        let codex_wire_explicit =
            remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;
        let ui_codex_explicit: canban_ui::chats::state::AcpRuntimesState =
            serde_json::from_value(codex_wire_explicit)?;
        let ui_codex_explicit_caps = ui_codex_explicit
            .runtime("codex")
            .and_then(|r| r.capabilities.as_ref())
            .context("live UI codex explicit capabilities missing")?;
        ensure!(
            ui_codex_explicit_caps.current_model_id.as_deref() == Some("gpt-5.4")
                && ui_codex_explicit_caps.current_effort.as_deref() == Some("xhigh")
                && canban_ui::chats::state::format_acp_pill_label(
                    "codex".to_owned(),
                    None,
                    None,
                    None,
                    &ui_codex_explicit,
                ) == "codex · gpt-5.4 · XHigh",
            "live Codex thread/start explicit reasoningEffort mismatch: {ui_codex_explicit_caps:?}"
        );
        acp_remote.set_codex_thread_start_defaults(None, None);
        // Restore expected cached models before the full-failure resilience assertion below.
        acp_remote.set_available_models(Some(vec![
            json!({ "modelId": "sim-default", "name": "Sim Default" }),
            json!({ "modelId": "sim-fast", "name": "Sim Fast" }),
            json!({
                "modelId": "sim-next-gen",
                "name": "Sim Next Gen",
                "supported_reasoning_levels": [
                    { "effort": "medium" },
                    { "effort": "high" }
                ]
            }),
            json!({ "modelId": "sim-partial-fresh", "name": "Sim Partial Fresh" }),
        ]));
        let _ = remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;

        // Full failure resilience: fail ALL runtimes during `force_refresh: true`.
        // Must preserve previous cached models, report `probe_error` on both `agy` & `codex`,
        // AND must NOT emit a spurious `"acp_runtimes"` event when zero probes succeeded.
        let ev_rx_all_fail = world.server(REMOTE_HOST).unwrap().subscribe();
        acp_remote.failpoints().arm(
            crate::acp_fake::FP_ACP_EOF_ON_CONNECT,
            canban_types::FailpointAction::FailAlways("simulated connect failure".to_owned()),
        );
        let failed_probe_resp =
            remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;
        acp_remote
            .failpoints()
            .disarm(crate::acp_fake::FP_ACP_EOF_ON_CONNECT);
        let agy_entry_on_err = failed_probe_resp["runtimes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["id"].as_str() == Some("agy"))
            .context("agy entry missing on probe error")?;
        let codex_entry_on_err = failed_probe_resp["runtimes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["id"].as_str() == Some("codex"))
            .context("codex entry missing on probe error")?;
        ensure!(
            find_model_ids(&failed_probe_resp, "agy").contains(&"sim-next-gen".to_owned())
                && agy_entry_on_err["probe_error"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
                && find_model_ids(&failed_probe_resp, "codex")
                    .contains(&"sim-partial-fresh".to_owned())
                && codex_entry_on_err["probe_error"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
            "failed force_refresh probe must preserve cached models and attach probe_error to both agy and codex: {failed_probe_resp}"
        );
        let mut emitted_on_all_fail = false;
        while let Ok(ev) = ev_rx_all_fail.try_recv() {
            if matches!(
                ev,
                canban_types::AppEvent::Changed {
                    topic: "acp_runtimes",
                    ..
                }
            ) {
                emitted_on_all_fail = true;
            }
        }
        ensure!(
            !emitted_on_all_fail,
            "all-failed force_refresh must not emit spurious 'acp_runtimes' event"
        );

        // Verify Web Gateway `GatewayBackend::InProcess::call` dispatches `acp.runtimes.list`
        // (`force_refresh: true`) natively via `AppServer::call_async` on CurrentThread Tokio runtime.
        {
            let srv = world.server(REMOTE_HOST).unwrap();
            let rt_handle = world
                .server_rt_handle(REMOTE_HOST)
                .context("missing REMOTE_HOST runtime handle")?;
            let (tx, mut rx) = tokio::sync::oneshot::channel::<Result<Value>>();
            rt_handle.spawn(async move {
                let gw = canban_web::GatewayBackend::InProcess(srv);
                let res = gw
                    .call(
                        "acp.runtimes.list".to_owned(),
                        json!({ "force_refresh": true }),
                    )
                    .await;
                let _ = tx.send(res);
            });
            let mut gw_resp: Option<Result<Value>> = None;
            world.wait_until(10_000, |_| {
                if let Ok(res) = rx.try_recv() {
                    gw_resp = Some(res);
                    return Ok(true);
                }
                Ok(false)
            })?;
            let gw_val = gw_resp.context("GatewayBackend::InProcess call timed out")??;
            ensure!(
                find_model_ids(&gw_val, "agy").contains(&"sim-partial-fresh".to_owned())
                    && find_model_ids(&gw_val, "codex").contains(&"sim-partial-fresh".to_owned()),
                "GatewayBackend::InProcess::call(acp.runtimes.list, force_refresh: true) must succeed on CurrentThread runtime: {gw_val}"
            );
        }

        // Verify `agent.catalog` accepts `force_refresh: true` cleanly.
        let catalog_forced = remote_call(world, "agent.catalog", json!({ "force_refresh": true }))?;
        ensure!(
            catalog_forced["agents"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "agent.catalog with force_refresh: true must return agents: {catalog_forced}"
        );

        acp_remote.set_codex_model_list_page_size(None);
        acp_remote.set_available_models(None);
        world.hit("bot_redesign.acp_runtimes_force_refresh_and_event");

        // -------------------------------------------------------------------------
        // Part 14: Model / Effort / ACP Agent / AGY Orchestrator switching &
        //          lazy warm-session reuse invariants
        // -------------------------------------------------------------------------
        // 14.1 Discovery: `acp.runtimes.list` (`force_refresh: true`) advertises
        //      `gemini-helium-{low,medium,high,xhigh}` + unknown future model
        //      `gemini-5-krypton-{low,high}` alongside standard AGY models and
        //      orchestrator slugs. Verify both planner and worker selectors include
        //      `gemini-helium` AND `gemini-5-krypton` while excluding orchestrators.
        acp_remote.set_available_models(Some(vec![
            json!({ "modelId": "gemini-4-neon-low", "name": "Gemini Neon (Low)" }),
            json!({ "modelId": "gemini-4-neon-medium", "name": "Gemini Neon (Medium)" }),
            json!({ "modelId": "gemini-4-neon-high", "name": "Gemini Neon (High)" }),
            json!({ "modelId": "gemini-4-neon-xhigh", "name": "Gemini Neon (XHigh)" }),
            json!({ "modelId": "gemini-helium-low", "name": "Gemini Helium (Low)" }),
            json!({ "modelId": "gemini-helium-medium", "name": "Gemini Helium (Medium)" }),
            json!({ "modelId": "gemini-helium-high", "name": "Gemini Helium (High)" }),
            json!({ "modelId": "gemini-helium-xhigh", "name": "Gemini Helium (XHigh)" }),
            json!({ "modelId": "gemini-4-hydrogen-low", "name": "Gemini Hydrogen (Low)" }),
            json!({ "modelId": "gemini-4-hydrogen-medium", "name": "Gemini Hydrogen (Medium)" }),
            json!({ "modelId": "gemini-4-hydrogen-high", "name": "Gemini Hydrogen (High)" }),
            json!({ "modelId": "gemini-4-hydrogen-xhigh", "name": "Gemini Hydrogen (XHigh)" }),
            json!({ "modelId": "gemini-5-krypton-low", "name": "Gemini 5 Krypton (Low)" }),
            json!({ "modelId": "gemini-5-krypton-high", "name": "Gemini 5 Krypton (High)" }),
            json!({ "modelId": "gemini-pro-orchestrator-neon", "name": "Orchestrator (Neon)" }),
            json!({ "modelId": "gemini-pro-orchestrator", "name": "Orchestrator (Carbon)" }),
        ]));
        let orch_discovery_resp =
            remote_call(world, "acp.runtimes.list", json!({ "force_refresh": true }))?;
        let agy_caps_models_val = orch_discovery_resp["runtimes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["id"].as_str() == Some("agy"))
            .and_then(|r| r["capabilities"]["models"].clone().into())
            .context("agy capabilities.models missing after force_refresh")?;
        let probed_acp_models: Vec<canban_acp::AcpModelOption> =
            serde_json::from_value(agy_caps_models_val)
                .context("deserialize agy capabilities.models")?;
        let probed_runtime_models: Vec<canban_runtimes::ModelOption> = probed_acp_models
            .iter()
            .map(|m| canban_runtimes::ModelOption {
                id: m.id.clone(),
                label: m.name.clone(),
                supported_efforts: (!m.supported_efforts.is_empty())
                    .then(|| m.supported_efforts.clone()),
                default_effort: m.default_effort.clone(),
                effort_labels: m.effort_labels.clone(),
            })
            .collect();
        let planner_models =
            canban_runtimes::agy_orchestrator_planner_models(&probed_runtime_models);
        let worker_models = canban_runtimes::agy_orchestrator_worker_models(&probed_runtime_models);
        let planner_ids: Vec<&str> = planner_models.iter().map(|m| m.id.as_str()).collect();
        let worker_ids: Vec<&str> = worker_models.iter().map(|m| m.id.as_str()).collect();
        ensure!(
            planner_ids.contains(&"gemini-helium")
                && planner_ids.contains(&"gemini-5-krypton")
                && worker_ids.contains(&"gemini-helium")
                && worker_ids.contains(&"gemini-5-krypton"),
            "planner & worker selectors must both include gemini-helium and unknown future gemini-5-krypton: planners={planner_ids:?} workers={worker_ids:?}"
        );
        ensure!(
            !planner_ids
                .iter()
                .chain(worker_ids.iter())
                .any(|id| canban_bots::is_orchestrator_model_id(id)
                    || id.to_ascii_lowercase().contains("orchestrator")),
            "planner & worker selectors must exclude orchestrator slugs: planners={planner_ids:?} workers={worker_ids:?}"
        );
        world.hit("bot_redesign.agy_orchestrator_discovery_and_future_models");

        // Create a dedicated bot + thread for deterministic model/agent/orchestrator switching
        // so bot defaults (`agy`, `gemini-4-neon`, `high`) are cleanly controlled.
        let mo_bot_resp = remote_call(
            world,
            "bot.create",
            json!({
                "name": "ModelOrchSwitchBot",
                "acp_agent": "agy",
                "model": "gemini-4-neon",
                "reasoning_effort": "high",
            }),
        )?;
        let mo_bot_id =
            unqualified_entity_id(mo_bot_resp["bot"]["id"].as_str().context("mo_bot_id")?)
                .to_owned();
        let mo_tid = canban_bots::bot_thread_id(&mo_bot_id);

        // 14.2 Model / Effort switch (ZERO rebuild):
        //      Establish warm `agy` session on `gemini-4-neon` (high), then switch
        //      `gemini-4-neon` -> `gemini-helium` (medium) -> `gemini-4-neon` (xhigh) -> `high`.
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm agy neon-high reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t1 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t1-warm-{seed}"),
                "text": "Establish warm agy session",
                "trigger_turn": true,
            }),
        )?;
        let mo_t1_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t1["assistant_message_id"]
                .as_str()
                .context("mo_t1 aid")?,
        )?;
        ensure!(mo_t1_msg.status == ChatMessageStatus::Completed);
        let mo_warm_sid = provider_session_for_thread(world, &mo_tid)?;
        let mo_spawns_base = acp_remote.process_spawn_count();
        let mo_launches_base = acp_remote.state().lock().unwrap().launched_configs.len();

        // Switch to `gemini-helium` + `medium` -> ZERO rebuild, `session/set_model("gemini-helium-medium")`.
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_model": "gemini-helium",
                "reasoning_effort": "medium",
            }),
        )?;
        let reqs_before_helium = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm agy helium-medium reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t2 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t2-helium-{seed}"),
                "text": "Run turn on gemini-helium medium",
                "trigger_turn": true,
            }),
        )?;
        let mo_t2_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t2["assistant_message_id"]
                .as_str()
                .context("mo_t2 aid")?,
        )?;
        ensure!(mo_t2_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == mo_spawns_base
                && acp_remote.state().lock().unwrap().launched_configs.len() == mo_launches_base
                && provider_session_for_thread(world, &mo_tid)? == mo_warm_sid,
            "model/effort switch to gemini-helium/medium must cause ZERO ACP rebuild"
        );
        {
            let st = acp_remote.state().lock().unwrap();
            let called_helium = st.received_requests[reqs_before_helium..]
                .iter()
                .any(|(m, p)| {
                    m == "session/set_model"
                        && p.get("modelId").and_then(Value::as_str) == Some("gemini-helium-medium")
                });
            ensure!(
                called_helium,
                "expected session/set_model('gemini-helium-medium') on warm session, got: {:?}",
                &st.received_requests[reqs_before_helium..]
            );
        }

        // Switch back to `gemini-4-neon` + `xhigh` -> ZERO rebuild, `session/set_model("gemini-4-neon-xhigh")`.
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_model": "gemini-4-neon",
                "reasoning_effort": "xhigh",
            }),
        )?;
        let reqs_before_neon_xhigh = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm agy neon-xhigh reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t3 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t3-neon-xhigh-{seed}"),
                "text": "Run turn on gemini-4-neon xhigh",
                "trigger_turn": true,
            }),
        )?;
        let mo_t3_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t3["assistant_message_id"]
                .as_str()
                .context("mo_t3 aid")?,
        )?;
        ensure!(mo_t3_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == mo_spawns_base
                && acp_remote.state().lock().unwrap().launched_configs.len() == mo_launches_base
                && provider_session_for_thread(world, &mo_tid)? == mo_warm_sid,
            "model/effort switch back to gemini-4-neon/xhigh must cause ZERO ACP rebuild"
        );
        {
            let st = acp_remote.state().lock().unwrap();
            let called_neon_xhigh =
                st.received_requests[reqs_before_neon_xhigh..]
                    .iter()
                    .any(|(m, p)| {
                        m == "session/set_model"
                            && p.get("modelId").and_then(Value::as_str)
                                == Some("gemini-4-neon-xhigh")
                    });
            ensure!(
                called_neon_xhigh,
                "expected session/set_model('gemini-4-neon-xhigh') on warm session"
            );
        }

        // Effort-only switch back to `high` -> ZERO rebuild, `session/set_model("gemini-4-neon-high")`.
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "reasoning_effort": "high",
            }),
        )?;
        let reqs_before_neon_high = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm agy neon-high effort reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t4 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t4-effort-only-{seed}"),
                "text": "Effort-only switch to high",
                "trigger_turn": true,
            }),
        )?;
        let mo_t4_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t4["assistant_message_id"]
                .as_str()
                .context("mo_t4 aid")?,
        )?;
        ensure!(mo_t4_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == mo_spawns_base
                && acp_remote.state().lock().unwrap().launched_configs.len() == mo_launches_base
                && provider_session_for_thread(world, &mo_tid)? == mo_warm_sid,
            "effort-only switch must cause ZERO ACP rebuild"
        );
        {
            let st = acp_remote.state().lock().unwrap();
            let called_neon_high =
                st.received_requests[reqs_before_neon_high..]
                    .iter()
                    .any(|(m, p)| {
                        m == "session/set_model"
                            && p.get("modelId").and_then(Value::as_str)
                                == Some("gemini-4-neon-high")
                    });
            ensure!(
                called_neon_high,
                "expected session/set_model('gemini-4-neon-high') on effort-only switch"
            );
        }
        world.hit("bot_redesign.model_effort_switch_zero_rebuild");

        // 14.3 Model toggle-away & toggle-back (A -> B -> A before next turn -> ZERO rebuild).
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_model": "gemini-helium",
                "reasoning_effort": "low",
            }),
        )?;
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_model": "gemini-4-neon",
                "reasoning_effort": "high",
            }),
        )?;
        let reqs_before_model_toggle = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Model toggle-back reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t5 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t5-model-toggle-back-{seed}"),
                "text": "Turn after model A->B->A toggle-back",
                "trigger_turn": true,
            }),
        )?;
        let mo_t5_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t5["assistant_message_id"]
                .as_str()
                .context("mo_t5 aid")?,
        )?;
        ensure!(mo_t5_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == mo_spawns_base
                && acp_remote.state().lock().unwrap().launched_configs.len() == mo_launches_base
                && provider_session_for_thread(world, &mo_tid)? == mo_warm_sid,
            "model toggle-away & toggle-back must cause ZERO ACP rebuild"
        );
        {
            let st = acp_remote.state().lock().unwrap();
            let spurious_set_model = st.received_requests[reqs_before_model_toggle..]
                .iter()
                .any(|(m, _)| m == "session/set_model");
            ensure!(
                !spurious_set_model,
                "model A->B->A toggle-back to unchanged effective model should not emit spurious session/set_model"
            );
        }

        // 14.4 ACP Agent toggle-away & toggle-back (`agy -> codex -> agy` BEFORE next turn -> ZERO rebuild).
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_agent": "codex",
            }),
        )?;
        ensure!(
            world
                .server(REMOTE_HOST)
                .unwrap()
                .has_live_acp_session(&mo_tid),
            "switching acp_agent to codex must NOT eagerly evict warm agy session before turn"
        );
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_agent": "agy",
            }),
        )?;
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Agent toggle-back reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t6 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t6-agent-toggle-back-{seed}"),
                "text": "Turn after acp_agent agy->codex->agy toggle-back",
                "trigger_turn": true,
            }),
        )?;
        let mo_t6_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t6["assistant_message_id"]
                .as_str()
                .context("mo_t6 aid")?,
        )?;
        ensure!(mo_t6_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == mo_spawns_base
                && acp_remote.state().lock().unwrap().launched_configs.len() == mo_launches_base
                && provider_session_for_thread(world, &mo_tid)? == mo_warm_sid,
            "acp_agent agy->codex->agy toggle-back before turn must reuse warm agy session with ZERO rebuild"
        );
        world.hit("bot_redesign.toggle_back_zero_rebuild");

        // 14.5 ACP Agent switch + turn (LAZY rebuild):
        //      Switch `agy -> codex` and send next turn -> assert lazy eviction of `agy` and
        //      cold spawn of `codex` (fresh session, NEVER `session/load` / `thread/resume`
        //      with old `agy` session id).
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_agent": "codex",
            }),
        )?;
        ensure!(
            world
                .server(REMOTE_HOST)
                .unwrap()
                .has_live_acp_session(&mo_tid)
                && acp_remote.process_spawn_count() == mo_spawns_base,
            "acp_agent switch to codex must keep warm agy live until next turn (lazy eviction)"
        );
        let spawns_before_codex = acp_remote.process_spawn_count();
        let launches_before_codex = acp_remote.state().lock().unwrap().launched_configs.len();
        let reqs_before_codex = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Lazy cold-spawned codex reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t7 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t7-lazy-codex-{seed}"),
                "text": "Trigger lazy eviction of agy and cold spawn of codex",
                "trigger_turn": true,
            }),
        )?;
        let mo_t7_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t7["assistant_message_id"]
                .as_str()
                .context("mo_t7 aid")?,
        )?;
        ensure!(mo_t7_msg.status == ChatMessageStatus::Completed);
        let mo_codex_sid = provider_session_for_thread(world, &mo_tid)?;
        ensure!(
            acp_remote.process_spawn_count() == spawns_before_codex + 1
                && mo_codex_sid != mo_warm_sid,
            "acp_agent switch + turn must lazily spawn fresh codex session: spawns_before={spawns_before_codex} spawns_after={} old_sid={mo_warm_sid} new_sid={mo_codex_sid}",
            acp_remote.process_spawn_count()
        );
        {
            let st = acp_remote.state().lock().unwrap();
            ensure!(
                st.launched_configs.len() == launches_before_codex + 1
                    && st.launched_configs[launches_before_codex].backend
                        == canban_acp::AcpBackendKind::Codex,
                "expected single Codex cold launch on lazy switch, got: {:?}",
                &st.launched_configs[launches_before_codex..]
            );
            let leaked_old_session_load =
                st.received_requests[reqs_before_codex..]
                    .iter()
                    .any(|(m, p)| {
                        (m == "session/load" || m == "thread/resume")
                            && p.to_string().contains(&mo_warm_sid)
                    });
            let started_fresh_codex = st.received_requests[reqs_before_codex..]
                .iter()
                .any(|(m, _)| m == "thread/start" || m == "session/new");
            ensure!(
                !leaked_old_session_load && started_fresh_codex,
                "lazy switch agy->codex must start fresh session (NOT session/load with old agy id), reqs={:?}",
                &st.received_requests[reqs_before_codex..]
            );
        }
        world.hit("bot_redesign.acp_agent_lazy_rebuild");

        // 14.6 AGY Orchestrator special logic:
        //      Switch back to `agy` (`gemini-4-neon` / `high`) to establish warm baseline.
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_agent": "agy",
            }),
        )?;
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm agy pre-orchestrator baseline." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t8 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t8-orch-base-{seed}"),
                "text": "Establish warm agy before orchestrator tests",
                "trigger_turn": true,
            }),
        )?;
        let mo_t8_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t8["assistant_message_id"]
                .as_str()
                .context("mo_t8 aid")?,
        )?;
        ensure!(mo_t8_msg.status == ChatMessageStatus::Completed);
        let orch_base_sid = provider_session_for_thread(world, &mo_tid)?;
        let spawns_orch_base = acp_remote.process_spawn_count();
        let launches_orch_base = acp_remote.state().lock().unwrap().launched_configs.len();

        // 14.6a Normal model -> `orchestrator` with NO explicit planner/worker (`effective_orchestrator == None`):
        //       Assert ZERO rebuild and `session/set_model("gemini-pro-orchestrator-neon")` on warm session!
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_model": "orchestrator",
                "orchestrator": Value::Null,
            }),
        )?;
        let reqs_before_default_orch = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm default orchestrator reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t9 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t9-orch-default-{seed}"),
                "text": "Switch to default orchestrator without planner/worker overrides",
                "trigger_turn": true,
            }),
        )?;
        let mo_t9_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t9["assistant_message_id"]
                .as_str()
                .context("mo_t9 aid")?,
        )?;
        ensure!(mo_t9_msg.status == ChatMessageStatus::Completed);
        let spawns_after_t9 = acp_remote.process_spawn_count();
        let launches_after_t9 = acp_remote.state().lock().unwrap().launched_configs.len();
        let sid_after_t9 = provider_session_for_thread(world, &mo_tid)?;
        ensure!(
            spawns_after_t9 == spawns_orch_base
                && launches_after_t9 == launches_orch_base
                && sid_after_t9 == orch_base_sid,
            "normal -> orchestrator with effective_orchestrator == None must NOT rebuild ACP process (spawns {}->{}, launches {}->{}, sid {}->{}, new_launches={:?})",
            spawns_orch_base,
            spawns_after_t9,
            launches_orch_base,
            launches_after_t9,
            orch_base_sid,
            sid_after_t9,
            &acp_remote.state().lock().unwrap().launched_configs[launches_orch_base..]
        );
        {
            let st = acp_remote.state().lock().unwrap();
            let set_orch_model =
                st.received_requests[reqs_before_default_orch..]
                    .iter()
                    .any(|(m, p)| {
                        m == "session/set_model"
                            && p.get("modelId").and_then(Value::as_str)
                                == Some("gemini-pro-orchestrator-neon")
                    });
            ensure!(
                set_orch_model,
                "expected session/set_model('gemini-pro-orchestrator-neon') on warm session, got: {:?}",
                &st.received_requests[reqs_before_default_orch..]
            );
        }

        // 14.6b `orchestrator` with explicit Planner/Worker (`None -> Some(A)`):
        //       Assert LAZY rebuild on next turn with `pre_args` containing `--settings` + valid
        //       JSON `{"orchestrator":{"planner":"Gemini Neon (High)","executor":"Gemini Helium (High)"}}`
        //       emitted BEFORE `acp --stdio` in `to_command_spec().args`!
        let orch_cfg_a = json!({
            "planner_model": "gemini-4-neon",
            "planner_effort": "high",
            "worker_model": "gemini-helium",
            "worker_effort": "high",
        });
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_model": "orchestrator",
                "orchestrator": orch_cfg_a,
            }),
        )?;
        ensure!(
            world
                .server(REMOTE_HOST)
                .unwrap()
                .has_live_acp_session(&mo_tid)
                && acp_remote.process_spawn_count() == spawns_orch_base,
            "updating orchestrator config must be lazy (no eager eviction before turn)"
        );
        let spawns_before_orch_a = acp_remote.process_spawn_count();
        let launches_before_orch_a = acp_remote.state().lock().unwrap().launched_configs.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Orchestrator Some(A) reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t10 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t10-orch-a-{seed}"),
                "text": "Trigger lazy rebuild for Orchestrator Some(A)",
                "trigger_turn": true,
            }),
        )?;
        let mo_t10_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t10["assistant_message_id"]
                .as_str()
                .context("mo_t10 aid")?,
        )?;
        ensure!(mo_t10_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == spawns_before_orch_a + 1,
            "Orchestrator None -> Some(A) + turn must lazily rebuild ACP process"
        );
        {
            let st = acp_remote.state().lock().unwrap();
            ensure!(st.launched_configs.len() == launches_before_orch_a + 1);
            let cfg_a = &st.launched_configs[launches_before_orch_a];
            ensure!(
                cfg_a.backend == canban_acp::AcpBackendKind::Agy
                    && cfg_a.pre_args.len() == 2
                    && cfg_a.pre_args[0] == "--settings",
                "expected Agy pre_args [\"--settings\", json], got: {cfg_a:?}"
            );
            let parsed_a: Value = serde_json::from_str(&cfg_a.pre_args[1])
                .context("Orchestrator Some(A) pre_args JSON invalid")?;
            ensure!(
                parsed_a
                    == json!({
                        "orchestrator": {
                            "planner": "Gemini Neon (High)",
                            "executor": "Gemini Helium (High)"
                        }
                    }),
                "unexpected Orchestrator Some(A) --settings JSON: {parsed_a}"
            );
            let spec_a = cfg_a.to_command_spec();
            ensure!(
                spec_a.args.len() >= 4
                    && spec_a.args[0] == "--settings"
                    && spec_a.args[1] == cfg_a.pre_args[1]
                    && spec_a.args[2] == "acp"
                    && spec_a.args[3] == "--stdio",
                "--settings JSON must precede `acp --stdio` in to_command_spec().args, got: {:?}",
                spec_a.args
            );
        }
        let spawns_orch_a = acp_remote.process_spawn_count();
        let launches_orch_a = acp_remote.state().lock().unwrap().launched_configs.len();
        let orch_a_sid = provider_session_for_thread(world, &mo_tid)?;

        // 14.6c Orchestrator `Some(A)` -> `Some(B)` -> back to `Some(A)` BEFORE next turn -> ZERO rebuild!
        let orch_cfg_b = json!({
            "planner_model": "gemini-5-krypton",
            "planner_effort": "high",
            "worker_model": "gemini-4-hydrogen",
            "worker_effort": "medium",
        });
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "orchestrator": orch_cfg_b,
            }),
        )?;
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "orchestrator": orch_cfg_a,
            }),
        )?;
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Orchestrator Some(A) toggle-back reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t11 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t11-orch-toggle-back-{seed}"),
                "text": "Turn after Orchestrator Some(A)->Some(B)->Some(A) toggle-back",
                "trigger_turn": true,
            }),
        )?;
        let mo_t11_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t11["assistant_message_id"]
                .as_str()
                .context("mo_t11 aid")?,
        )?;
        ensure!(mo_t11_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == spawns_orch_a
                && acp_remote.state().lock().unwrap().launched_configs.len() == launches_orch_a
                && provider_session_for_thread(world, &mo_tid)? == orch_a_sid,
            "Orchestrator Some(A) -> Some(B) -> Some(A) before next turn must cause ZERO rebuild"
        );

        // 14.6d Orchestrator `Some(A)` -> `Some(B)` + send turn -> LAZY rebuild with updated `pre_args` JSON!
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "orchestrator": orch_cfg_b,
            }),
        )?;
        let spawns_before_orch_b = acp_remote.process_spawn_count();
        let launches_before_orch_b = acp_remote.state().lock().unwrap().launched_configs.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Orchestrator Some(B) reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t12 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t12-orch-b-{seed}"),
                "text": "Trigger lazy rebuild for Orchestrator Some(B)",
                "trigger_turn": true,
            }),
        )?;
        let mo_t12_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t12["assistant_message_id"]
                .as_str()
                .context("mo_t12 aid")?,
        )?;
        ensure!(mo_t12_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.process_spawn_count() == spawns_before_orch_b + 1,
            "Orchestrator Some(A) -> Some(B) + turn must lazily rebuild ACP process"
        );
        {
            let st = acp_remote.state().lock().unwrap();
            ensure!(st.launched_configs.len() == launches_before_orch_b + 1);
            let cfg_b = &st.launched_configs[launches_before_orch_b];
            ensure!(
                cfg_b.backend == canban_acp::AcpBackendKind::Agy
                    && cfg_b.pre_args.len() == 2
                    && cfg_b.pre_args[0] == "--settings",
                "expected Agy pre_args for Some(B), got: {cfg_b:?}"
            );
            let parsed_b: Value = serde_json::from_str(&cfg_b.pre_args[1])
                .context("Orchestrator Some(B) pre_args JSON invalid")?;
            ensure!(
                parsed_b
                    == json!({
                        "orchestrator": {
                            "planner": "Gemini 5 Krypton (High)",
                            "executor": "Gemini Hydrogen (Medium)"
                        }
                    }),
                "unexpected Orchestrator Some(B) --settings JSON: {parsed_b}"
            );
            let spec_b = cfg_b.to_command_spec();
            ensure!(
                spec_b.args.len() >= 4
                    && spec_b.args[0] == "--settings"
                    && spec_b.args[1] == cfg_b.pre_args[1]
                    && spec_b.args[2] == "acp"
                    && spec_b.args[3] == "--stdio",
                "Some(B) --settings JSON must precede `acp --stdio`, got: {:?}",
                spec_b.args
            );
        }
        world.hit("bot_redesign.agy_orchestrator_lazy_rebuild_and_pre_args");

        // 14.7 Active-turn toggle-away & toggle-back:
        //      Reset `mo_tid` back to normal `agy` (`gemini-4-neon` / `high`, no orchestrator)
        //      and establish warm baseline.
        remote_call(
            world,
            "chat.thread.update",
            json!({
                "thread_id": &mo_tid,
                "acp_agent": "agy",
                "acp_model": "gemini-4-neon",
                "reasoning_effort": "high",
                "orchestrator": Value::Null,
            }),
        )?;
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Warm agy active-turn baseline." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let mo_t13 = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t13-active-base-{seed}"),
                "text": "Establish warm agy before active-turn toggle test",
                "trigger_turn": true,
            }),
        )?;
        let mo_t13_msg = wait_for_msg_terminal(
            world,
            &mo_tid,
            mo_t13["assistant_message_id"]
                .as_str()
                .context("mo_t13 aid")?,
        )?;
        ensure!(mo_t13_msg.status == ChatMessageStatus::Completed);
        let act_agy_sid = provider_session_for_thread(world, &mo_tid)?;
        let spawns_act_agy = acp_remote.process_spawn_count();
        let launches_act_agy = acp_remote.state().lock().unwrap().launched_configs.len();

        // 14.7a During an active `agy` turn, toggle `agy -> codex -> agy`:
        //       Verify live session was NOT tainted (`is_invalidated() == false`) and
        //       `chat.steer` reuses the warm `agy` session with ZERO rebuild!
        let reqs_before_act_agy = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Active agy chunk 1..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Active agy chunk 2." }
                }),
            ],
            inter_chunk_delay_ms: 4_000,
            ..SimAcpScriptedTurn::default()
        });
        let act_agy_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t14-act-agy-toggle-back-{seed}"),
                "text": "Start active agy turn for toggle-back",
                "trigger_turn": true,
            }),
        )?;
        let act_agy_asst = act_agy_send["assistant_message_id"]
            .as_str()
            .context("act_agy_asst")?
            .to_owned();
        world.wait_until(10_000, |w| {
            let acp_h = w.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            Ok(st.received_requests[reqs_before_act_agy..]
                .iter()
                .any(|(m, _)| m == "session/prompt"))
        })?;
        remote_call(
            world,
            "chat.thread.update",
            json!({ "thread_id": &mo_tid, "acp_agent": "codex" }),
        )?;
        remote_call(
            world,
            "chat.thread.update",
            json!({ "thread_id": &mo_tid, "acp_agent": "agy" }),
        )?;
        {
            let phase = world
                .server(REMOTE_HOST)
                .unwrap()
                .live_acp_session_phase(&mo_tid)
                .context("expected live agy session during active turn toggle-back")?;
            ensure!(
                !phase.is_invalidated(),
                "active agy session must NOT be tainted (invalidated == false) after agy->codex->agy toggle-back: {phase:?}"
            );
        }
        let cancels_before_act_agy_steer = acp_remote.cancel_count();
        let prompt_steers_before_act_agy_steer = acp_remote.prompt_steer_count();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Steered agy warm reuse reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let act_agy_steer = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t14-steer-agy-reuse-{seed}"),
                "text": "Steer onto untainted warm agy session",
                "trigger_turn": true,
            }),
        )?;
        ensure!(
            act_agy_steer["native_steer"].as_bool() == Some(true)
                && act_agy_steer["cancelled_previous"].as_bool() == Some(false),
            "steer after active-turn agy->codex->agy toggle-back must use non-interrupting Agy native prompt-steer: {act_agy_steer}"
        );
        let act_agy_steer_user_id = unqualified_entity_id(
            act_agy_steer["message"]["id"]
                .as_str()
                .context("act_agy_steer message.id")?,
        )
        .to_owned();
        let _ = &act_agy_asst;
        world.wait_until(10_000, |w| {
            let page = w.server(REMOTE_HOST).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": &mo_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(page["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_reply = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && m.parts.iter().any(|p| {
                        matches!(p, ChatContentPart::Text { text } if text.contains("Steered agy warm reuse reply."))
                    })
            });
            Ok(!any_streaming && has_reply)
        })?;
        {
            let page = world.server(REMOTE_HOST).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": &mo_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(page["messages"].clone())?;
            let steer_msg = msgs
                .iter()
                .find(|m| m.id == act_agy_steer_user_id)
                .context("14.7a steer user message missing")?;
            let reply_msg = msgs
                .iter()
                .find(|m| {
                    m.sender_kind != canban_bots::ChatSenderKind::User
                        && m.status == ChatMessageStatus::Completed
                        && m.parts.iter().any(|p| {
                            matches!(p, ChatContentPart::Text { text } if text.contains("Steered agy warm reuse reply."))
                        })
                })
                .context("14.7a steered reply missing")?;
            ensure!(
                steer_msg.sequence < reply_msg.sequence,
                "14.7a AGY NATIVE STEER CAUSAL ORDER VIOLATION: steer.seq={} >= steered_reply.seq={} (reply_id={:?}, steer_id={:?})",
                steer_msg.sequence,
                reply_msg.sequence,
                reply_msg.id,
                steer_msg.id
            );
        }
        ensure!(
            acp_remote.cancel_count() == cancels_before_act_agy_steer
                && acp_remote.prompt_steer_count() == prompt_steers_before_act_agy_steer + 1
                && acp_remote.process_spawn_count() == spawns_act_agy
                && acp_remote.state().lock().unwrap().launched_configs.len() == launches_act_agy
                && provider_session_for_thread(world, &mo_tid)? == act_agy_sid,
            "steer after active-turn agy->codex->agy toggle-back must reuse warm agy session via native prompt-steer with ZERO cancel and ZERO rebuild"
        );

        // 14.7b During an active `agy` turn, toggle `agy -> codex` (left on `codex`):
        //       Verify session is not eagerly tainted, native steer is declined, and
        //       next steered turn lazily rebuilds on `codex`!
        let reqs_before_act_switch = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Active agy pre-codex chunk 1..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Active agy pre-codex chunk 2." }
                }),
            ],
            inter_chunk_delay_ms: 4_000,
            ..SimAcpScriptedTurn::default()
        });
        let act_switch_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t15-act-agy-to-codex-{seed}"),
                "text": "Start active agy turn then switch to codex",
                "trigger_turn": true,
            }),
        )?;
        let act_switch_asst = act_switch_send["assistant_message_id"]
            .as_str()
            .context("act_switch_asst")?
            .to_owned();
        world.wait_until(10_000, |w| {
            let acp_h = w.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            Ok(st.received_requests[reqs_before_act_switch..]
                .iter()
                .any(|(m, _)| m == "session/prompt"))
        })?;
        remote_call(
            world,
            "chat.thread.update",
            json!({ "thread_id": &mo_tid, "acp_agent": "codex" }),
        )?;
        {
            let phase = world
                .server(REMOTE_HOST)
                .unwrap()
                .live_acp_session_phase(&mo_tid)
                .context("expected live agy session before lazy steer rebuild")?;
            ensure!(
                !phase.is_invalidated(),
                "acp_agent update must not eagerly taint live session: {phase:?}"
            );
        }
        let spawns_before_act_codex = acp_remote.process_spawn_count();
        let launches_before_act_codex = acp_remote.state().lock().unwrap().launched_configs.len();
        let native_steers_before_act_codex = acp_remote.native_steer_count();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Steered lazy codex rebuild reply." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let act_codex_steer = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t15-steer-lazy-codex-{seed}"),
                "text": "Steer onto newly selected codex",
                "trigger_turn": true,
            }),
        )?;
        ensure!(
            act_codex_steer["native_steer"].as_bool() != Some(true)
                && act_codex_steer["cancelled_previous"].as_bool() == Some(true),
            "steer when acp_agent left on codex must decline native steer and cancel/rebuild: {act_codex_steer}"
        );
        let act_codex_steered_asst = act_codex_steer["assistant_message_id"]
            .as_str()
            .context("act_codex_steered_asst")?
            .to_owned();
        let prev_act_switch_msg = wait_for_msg_terminal(world, &mo_tid, &act_switch_asst)?;
        ensure!(prev_act_switch_msg.status == ChatMessageStatus::Interrupted);
        let steered_codex_msg = wait_for_msg_terminal(world, &mo_tid, &act_codex_steered_asst)?;
        ensure!(steered_codex_msg.status == ChatMessageStatus::Completed);
        ensure!(
            acp_remote.native_steer_count() == native_steers_before_act_codex
                && acp_remote.process_spawn_count() == spawns_before_act_codex + 1
                && acp_remote.state().lock().unwrap().launched_configs[launches_before_act_codex]
                    .backend
                    == canban_acp::AcpBackendKind::Codex,
            "steer when left on codex must lazily rebuild on Codex backend"
        );

        // 14.7c Active-turn toggle-back on native-steer backend (`codex -> agy -> codex`):
        //       Verify `is_invalidated() == false` and native `turn/steer` SUCCEEDS with ZERO rebuild!
        let spawns_codex_warm = acp_remote.process_spawn_count();
        let launches_codex_warm = acp_remote.state().lock().unwrap().launched_configs.len();
        let native_steers_before_codex_back = acp_remote.native_steer_count();
        let reqs_before_codex_back = acp_remote.state().lock().unwrap().received_requests.len();
        acp_remote.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Active codex toggle-back chunk 1..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Active codex toggle-back chunk 2." }
                }),
            ],
            inter_chunk_delay_ms: 4_000,
            ..SimAcpScriptedTurn::default()
        });
        let codex_back_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t16-codex-toggle-back-{seed}"),
                "text": "Start active codex turn for toggle-back native steer",
                "trigger_turn": true,
            }),
        )?;
        let codex_back_asst = codex_back_send["assistant_message_id"]
            .as_str()
            .context("codex_back_asst")?
            .to_owned();
        world.wait_until(10_000, |w| {
            let acp_h = w.acp(REMOTE_HOST).unwrap();
            let st = acp_h.state().lock().unwrap();
            Ok(st.received_requests[reqs_before_codex_back..]
                .iter()
                .any(|(m, _)| m == "turn/start"))
        })?;
        remote_call(
            world,
            "chat.thread.update",
            json!({ "thread_id": &mo_tid, "acp_agent": "agy" }),
        )?;
        remote_call(
            world,
            "chat.thread.update",
            json!({ "thread_id": &mo_tid, "acp_agent": "codex" }),
        )?;
        {
            let phase = world
                .server(REMOTE_HOST)
                .unwrap()
                .live_acp_session_phase(&mo_tid)
                .context("expected live codex session during toggle-back")?;
            ensure!(
                !phase.is_invalidated(),
                "active codex session must NOT be tainted after codex->agy->codex toggle-back: {phase:?}"
            );
        }
        let codex_native_steer = remote_call(
            world,
            "chat.steer",
            json!({
                "thread_id": &mo_tid,
                "client_request_key": format!("mo-t16-codex-native-steer-{seed}"),
                "text": "Native steer into untainted active codex turn",
                "trigger_turn": true,
            }),
        )?;
        ensure!(
            codex_native_steer["native_steer"].as_bool() == Some(true),
            "codex->agy->codex active toggle-back must preserve native steer: {codex_native_steer}"
        );
        let codex_steer_user_id = unqualified_entity_id(
            codex_native_steer["message"]["id"]
                .as_str()
                .context("codex_native_steer message.id")?,
        )
        .to_owned();
        let _ = &codex_back_asst;
        world.wait_until(10_000, |w| {
            let page = w.server(REMOTE_HOST).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": &mo_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(page["messages"].clone())?;
            let any_streaming = msgs
                .iter()
                .any(|m| m.status == ChatMessageStatus::Streaming);
            let has_reply = msgs.iter().any(|m| {
                m.sender_kind != canban_bots::ChatSenderKind::User
                    && m.status == ChatMessageStatus::Completed
                    && m.parts.iter().any(|p| {
                        matches!(p, ChatContentPart::Text { text } if text.contains("[steered: Native steer into untainted active codex turn]"))
                    })
            });
            Ok(!any_streaming && has_reply)
        })?;
        {
            let page = world.server(REMOTE_HOST).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": &mo_tid, "limit": 100 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(page["messages"].clone())?;
            let steer_msg = msgs
                .iter()
                .find(|m| m.id == codex_steer_user_id)
                .context("14.7c codex steer user message missing")?;
            let reply_msg = msgs
                .iter()
                .find(|m| {
                    m.sender_kind != canban_bots::ChatSenderKind::User
                        && m.status == ChatMessageStatus::Completed
                        && m.parts.iter().any(|p| {
                            matches!(p, ChatContentPart::Text { text } if text.contains("[steered: Native steer into untainted active codex turn]"))
                        })
                })
                .context("14.7c codex steered reply missing")?;
            ensure!(
                steer_msg.sequence < reply_msg.sequence,
                "14.7c CODEX NATIVE STEER CAUSAL ORDER VIOLATION: steer.seq={} >= steered_reply.seq={} (reply_id={:?}, steer_id={:?})",
                steer_msg.sequence,
                reply_msg.sequence,
                reply_msg.id,
                steer_msg.id
            );
        }
        ensure!(
            acp_remote.native_steer_count() == native_steers_before_codex_back + 1
                && acp_remote.process_spawn_count() == spawns_codex_warm
                && acp_remote.state().lock().unwrap().launched_configs.len() == launches_codex_warm,
            "codex->agy->codex active toggle-back native steer must reuse warm Codex session with ZERO rebuild"
        );
        world.hit("bot_redesign.active_turn_toggle_back_and_lazy_steer");

        acp_remote.set_available_models(None);

        // Final quiescence & universal invariants.
        world.heal_and_quiesce(10_000)?;
        oracle.check_step_invariants(world)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
