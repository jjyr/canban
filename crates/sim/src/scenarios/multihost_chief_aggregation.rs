//! Named DST scenario: `multihost_chief_aggregation`.
//!
//! Exercises host-autonomous multi-host Bot topology (`local` + `remote-a` + `remote-b`):
//! 1. Host-autonomous Primary (`main`) Bots: all 3 connected hosts independently keep their own
//!    enabled `main` bot without conflict or demotion; retired `host.set_primary` is a no-op that
//!    preserves `main.enabled == true`; zero double-aggregation of remote projects into local snapshot.
//! 2. Host-routed custom/specialist Bot CRUD (`bot.create` with `host_id`, `bot.update`,
//!    `bot.memory.*`, `chat.send`) via `MultiHostClient`, plus verification that `project.create`
//!    never creates project bots and `bot.create` rejects retired `scope: "project"`.
//! 3. Cross-host proposal & approval/dispatch routed through `MultiHostClient`.
//! 4. Host disconnect (`host_offline == true` on remote `PendingAction`) & reconnect idempotency.
//! 5. Crash & bounce recovery of a remote host keeping its autonomous `main` bot and specialist bots.
//! 6. Real SQLite v29 -> v30 migration removing legacy `scope = 'project'` bots & dependents and
//!    re-enabling a previously disabled `main` bot while preserving `specialist` bots.
//! 7. Option A multi-host Bot projection (`collect_multihost_bots`, `bot_is_primary_visible`),
//!    all 7 promotion triggers, offline cached bots (`host_offline == true`), strict host-scoped
//!    anti-collision proofs, multi-host unread/needs-you totals, and end-to-end `SimWorld`
//!    `MultiHostClient` routing for `acp.runtimes.list`, `bot.create`, `bot.update`,
//!    `bot.memory.*`, `bot.schedule.*`, and `chat.send`.
use std::collections::BTreeSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use canban_bots::{BotScope, MAIN_BOT_ID, MAIN_THREAD_ID, bot_thread_id};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_transport::{ClientTransport, TcpAuthMode};
use canban_types::{
    AcpSessionRecord, AcpSessionState, Bot, BotSchedule, ChannelAccountStatus,
    ChannelAccountSummary, ChannelBinding, ChannelBindingKind, ChannelPlatform,
    ChannelPolicyConfig, ChatThreadSummary, ExternalChannelMeta, GLOBAL_PROJECT_ID,
    HostConnectionState, HostSummary, PendingAction, PendingActionStatus, Project, ResourceRef,
    Snapshot, SourceTrust, ThreadOwner, qualify_host_id,
};
use canban_ui::{
    chats::state as ui_chat_state,
    presenter::{CommittedWrites, Ui},
    references::{ReferenceFormat, local_candidates_with_format},
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, MountItem, NodeId,
    element::{JsHost, JsIn, JsOwned, JsValue, Local, PropError, Root, TsTypes},
    geometry::size,
    prelude::*,
    time::Clock,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SIM_PORT, SimWorldConfig, run_with_world},
};

fn verify_sqlite_v30_migration(seed: u64) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("canban.sqlite");

    // Initialize a fresh DB then downgrade cleanly to schema v29.
    drop(canban_storage::Store::open(tmp.path())?);
    {
        let mut conn = Connection::open(&db_path)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        canban_storage::migrations::apply(&mut conn, 29)?;

        let policy_json = serde_json::to_string(&canban_bots::PermissionPolicy::default())?;
        let toolsets_json = serde_json::to_string(&vec!["core".to_owned()])?;

        // Ensure `main` bot exists and simulate a previously demoted/disabled `main` bot.
        conn.execute(
            "INSERT OR IGNORE INTO bots(id, slug, name, scope, scope_id, profile_id, acp_agent,\
             model, mode, role_instruction, enabled_toolsets_json, permission_policy_json,\
             briefing_schedule_json, external_bindings_json, enabled, created_at, updated_at)\
             VALUES('main', 'main', 'Mentat', 'global', NULL, 'agy', 'agy', NULL, NULL,\
             'Main bot', ?1, ?2, NULL, '{}', 0, 100, 100)",
            params![toolsets_json, policy_json],
        )?;
        conn.execute("UPDATE bots SET enabled = 0 WHERE id = 'main'", [])?;

        // Seed a legacy `scope = 'project'` bot with dependent memory, thread, message, read
        // cursor, schedule, and pending action.
        let legacy_bot_id = format!("bot:project:legacy-{seed}");
        let legacy_thread_id = bot_thread_id(&legacy_bot_id);
        conn.execute(
            "INSERT INTO bots(id, slug, name, scope, scope_id, profile_id, acp_agent,\
             model, mode, role_instruction, enabled_toolsets_json, permission_policy_json,\
             briefing_schedule_json, external_bindings_json, enabled, created_at, updated_at)\
             VALUES(?1, 'legacy-proj', 'Legacy Project Bot', 'project', 'proj-legacy', 'codex',\
             'codex', NULL, NULL, 'Retired project bot', ?2, ?3, NULL, '{}', 1, 100, 100)",
            params![legacy_bot_id, toolsets_json, policy_json],
        )?;
        conn.execute(
            "INSERT INTO bot_memories(bot_id, content, revision, updated_at)\
             VALUES(?1, 'legacy memory', 1, 100)",
            params![legacy_bot_id],
        )?;
        conn.execute(
            "INSERT INTO chat_threads(id, owner_kind, owner_id, scope_id, bot_id, title, pinned,\
             last_message_at, last_sequence, archived, created_at)\
             VALUES(?1, 'bot', ?2, 'proj-legacy', ?2, 'Legacy Project Bot', 0, 150, 1, 0, 100)",
            params![legacy_thread_id, legacy_bot_id],
        )?;
        conn.execute(
            "INSERT INTO chat_messages(id, thread_id, sequence, client_request_key, sender_kind,\
             sender_id, profile_id, parts_json, status, created_at, updated_at)\
             VALUES('msg-legacy-proj-1', ?1, 1, 'k-legacy', 'user', 'human', NULL,\
             '[{\"type\":\"text\",\"text\":\"legacy\"}]', 'completed', 150, 150)",
            params![legacy_thread_id],
        )?;
        conn.execute(
            "INSERT INTO chat_reads(thread_id, last_read_sequence, updated_at)\
             VALUES(?1, 1, 150)",
            params![legacy_thread_id],
        )?;
        conn.execute(
            "INSERT INTO bot_schedules(id, bot_id, name, cron, timezone, prompt, enabled,\
             next_run_at, last_run_at, last_status, created_at, updated_at)\
             VALUES('bsched-legacy-proj', ?1, 'Legacy Cron', '0 9 * * *', NULL, 'Ping', 1,\
             200, NULL, NULL, 100, 100)",
            params![legacy_bot_id],
        )?;
        conn.execute(
            "INSERT INTO pending_actions(id, host_id, kind, status, thread_id, message_id, bot_id,\
             scope_id, resource_kind, resource_id, acp_session_id, source_trust, title, payload_json,\
             expires_at, created_at, resolved_at, resolved_by, resolution_request_key, resolution_json)\
             VALUES('act-legacy-proj', 'local', 'bot_ask', 'open', ?1, 'msg-legacy-proj-1', ?2,\
             'proj-legacy', NULL, NULL, NULL, 'trusted_owner', 'Legacy Ask', '{}', NULL, 150,\
             NULL, NULL, NULL, NULL)",
            params![legacy_thread_id, legacy_bot_id],
        )?;

        // Seed a non-bot Card thread referencing the legacy project bot's `bot_id`:
        // v30 MUST preserve this Card thread and its messages, clearing only `bot_id` to NULL.
        let card_thread_id = format!("thread:card:keep-{seed}");
        conn.execute(
            "INSERT INTO chat_threads(id, owner_kind, owner_id, scope_id, bot_id, title, pinned,\
             last_message_at, last_sequence, archived, created_at)\
             VALUES(?1, 'card', 'card-keep-1', 'proj-legacy', ?2, 'Keep Card Thread', 0, 160, 1, 0, 100)",
            params![card_thread_id, legacy_bot_id],
        )?;
        conn.execute(
            "INSERT INTO chat_messages(id, thread_id, sequence, client_request_key, sender_kind,\
             sender_id, profile_id, parts_json, status, created_at, updated_at)\
             VALUES('msg-keep-card-1', ?1, 1, 'k-keep-card', 'user', 'human', NULL,\
             '[{\"type\":\"text\",\"text\":\"preserve card thread\"}]', 'completed', 160, 160)",
            params![card_thread_id],
        )?;

        // Seed a `specialist` bot that MUST survive v30 untouched.
        let keep_bot_id = format!("bot-keep-spec-{seed}");
        conn.execute(
            "INSERT INTO bots(id, slug, name, scope, scope_id, profile_id, acp_agent,\
             model, mode, role_instruction, enabled_toolsets_json, permission_policy_json,\
             briefing_schedule_json, external_bindings_json, enabled, created_at, updated_at)\
             VALUES(?1, 'keep-spec', 'Keep Specialist', 'specialist', NULL, 'agy', 'agy',\
             NULL, NULL, 'Keep me', ?2, ?3, NULL, '{}', 1, 100, 100)",
            params![keep_bot_id, toolsets_json, policy_json],
        )?;
        conn.execute(
            "INSERT INTO bot_memories(bot_id, content, revision, updated_at)\
             VALUES(?1, 'preserved memory', 1, 100)",
            params![keep_bot_id],
        )?;

        // Run real v29 -> v30 migration.
        canban_storage::migrations::apply(&mut conn, canban_storage::migrations::CURRENT)?;
    }

    let store = canban_storage::Store::open(tmp.path())?;
    let db = store.db();
    let bots = db.list_bots()?;
    ensure!(
        !bots.iter().any(|b| b.scope == BotScope::Project),
        "v30 migration left retired project bots behind: {bots:?}"
    );
    let main_bot = db
        .get_bot(MAIN_BOT_ID)?
        .context("main bot missing after v30 migration")?;
    ensure!(
        main_bot.enabled,
        "v30 migration must re-enable previously disabled main bot"
    );
    let keep_bot_id = format!("bot-keep-spec-{seed}");
    ensure!(
        db.get_bot(&keep_bot_id)?.is_some(),
        "v30 migration must preserve specialist bots"
    );
    ensure!(
        db.get_bot_memory(&keep_bot_id)?
            .is_some_and(|m| m.content == "preserved memory"),
        "v30 migration must preserve specialist bot memory"
    );
    let legacy_bot_id = format!("bot:project:legacy-{seed}");
    let legacy_thread_id = bot_thread_id(&legacy_bot_id);
    ensure!(
        db.get_bot_memory(&legacy_bot_id)?.is_none(),
        "v30 migration must delete legacy project bot memory"
    );
    ensure!(
        db.get_chat_thread(&legacy_thread_id)?.is_none(),
        "v30 migration must delete legacy project bot thread"
    );
    ensure!(
        db.list_bot_schedules(Some(&legacy_bot_id))?.is_empty(),
        "v30 migration must delete legacy project bot schedules"
    );
    ensure!(
        db.get_pending_action("act-legacy-proj")?.is_none(),
        "v30 migration must delete legacy project bot pending actions"
    );
    let card_thread_id = format!("thread:card:keep-{seed}");
    let kept_card_thread = db
        .get_chat_thread(&card_thread_id)?
        .context("v30 migration must preserve non-bot card threads")?;
    ensure!(
        kept_card_thread.bot_id.is_none(),
        "v30 migration must clear retired project bot_id on preserved card thread"
    );
    let kept_card_msgs = db.list_chat_messages_page(&card_thread_id, None, None, 10)?;
    ensure!(
        kept_card_msgs.len() == 1,
        "v30 migration must preserve messages on non-bot card threads"
    );
    Ok(())
}

fn make_sim_host_summary(
    id: &str,
    name: &str,
    is_local: bool,
    connection: HostConnectionState,
    now_ms: u64,
) -> HostSummary {
    HostSummary {
        id: id.to_owned(),
        name: name.to_owned(),
        is_local,
        transport_label: if is_local { "local" } else { "relay" }.to_owned(),
        endpoint_label: String::new(),
        ssh_target: None,
        server_id: None,
        server_pubkey_fingerprint: None,
        connection,
        active_agents: 0,
        max_agents: 2,
        project_count: 0,
        reconnect_count: 0,
        last_synced_at: Some(now_ms),
        pending_mutations: 0,
        sync_conflicts: 0,
        next_retry_at: None,
    }
}

fn make_sim_bot_thread(
    thread_id: &str,
    bot_id: &str,
    now_ms: u64,
    last_message_at: u64,
    unread_count: u64,
    has_unread_error: bool,
) -> ChatThreadSummary {
    ChatThreadSummary {
        id: thread_id.to_owned(),
        owner: ThreadOwner::Bot {
            bot_id: bot_id.to_owned(),
        },
        scope_id: None,
        bot_id: Some(bot_id.to_owned()),
        title: bot_id.to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at,
        last_sequence: unread_count,
        last_read_sequence: 0,
        unread_count,
        has_unread_error,
        last_error: has_unread_error.then(|| "simulated turn error".to_owned()),
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived: false,
        external_channel: None,
        created_at: now_ms,
    }
}

fn make_sim_external_thread(
    thread_id: &str,
    bound_bot_id: &str,
    chat_title: &str,
    now_ms: u64,
    unread_count: u64,
    archived: bool,
) -> ChatThreadSummary {
    ChatThreadSummary {
        id: thread_id.to_owned(),
        owner: ThreadOwner::Resource(ResourceRef::new("channel", thread_id.to_owned(), None)),
        scope_id: None,
        bot_id: Some(bound_bot_id.to_owned()),
        title: chat_title.to_owned(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: unread_count,
        last_read_sequence: 0,
        unread_count,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        active_acp_state: None,
        active_orchestration: None,
        archived,
        external_channel: Some(ExternalChannelMeta {
            platform: "telegram".to_owned(),
            account_handle: Some("@opsbot".to_owned()),
            chat_title: Some(chat_title.to_owned()),
            trigger_mode: "mention".to_owned(),
            bound_bot_id: bound_bot_id.to_owned(),
        }),
        created_at: now_ms,
    }
}

fn make_sim_pending_action(
    id: &str,
    host_id: &str,
    kind: &str,
    thread_id: &str,
    bot_id: Option<&str>,
    status: PendingActionStatus,
    now_ms: u64,
) -> PendingAction {
    PendingAction {
        id: id.to_owned(),
        host_id: host_id.to_owned(),
        kind: kind.to_owned(),
        status,
        thread_id: thread_id.to_owned(),
        message_id: None,
        bot_id: bot_id.map(str::to_owned),
        scope_id: None,
        resource_ref: None,
        acp_session_id: None,
        source_trust: SourceTrust::default(),
        title: format!("Action {id}"),
        payload: Value::Null,
        expires_at: None,
        created_at: now_ms,
        resolved_at: None,
        resolved_by: None,
        resolution_request_key: None,
        resolution: None,
        host_offline: false,
    }
}

/// Pure, deterministic verification of Option A multi-host Bot projection, folding/promotion
/// triggers, offline cached bots, strict host-scoped anti-collision invariants, and multi-host
/// unread / needs-you totals.
fn verify_multihost_bot_projection_and_isolation(seed: u64) -> Result<()> {
    let now_ms = 1_700_000_000_000u64 + seed;
    let connected = || HostConnectionState::Connected {
        rtt_ms: 15,
        api_version: 1,
        version: String::new(),
        platform: String::new(),
    };

    // 1. Single-host baseline: `is_multi_host == false`, all bots primary, `other_host_bots` empty.
    let mut single_custom = Bot::default_main(now_ms, "codex");
    single_custom.id = "bot-local-custom".to_owned();
    single_custom.slug = "local-custom".to_owned();
    single_custom.name = "Local Custom".to_owned();
    single_custom.builtin = false;

    let local_host = make_sim_host_summary("local", "This Mac", true, connected(), now_ms);
    let mut single_snap = Snapshot {
        bots: vec![Bot::default_main(now_ms, "agy"), single_custom],
        ..Default::default()
    };
    single_snap
        .host_summaries
        .insert("local".to_owned(), local_host.clone());
    let single_proj =
        ui_chat_state::collect_multihost_bots(&single_snap, std::slice::from_ref(&local_host), "");
    ensure!(
        !single_proj.is_multi_host
            && single_proj.operating_host == "local"
            && single_proj.primary.len() == 2
            && single_proj.other_host_bots.is_empty()
            && single_proj.primary[0].is_main
            && single_proj.primary[0].is_operating_host
            && single_proj.primary[1].bot_id == "bot-local-custom",
        "single-host projection mismatch: {single_proj:?}"
    );

    // 2. Multi-host baseline (`local` + `remote-a` "devpc" + `remote-b` "gpu-box").
    let hosts = vec![
        make_sim_host_summary("remote-b", "gpu-box", false, connected(), now_ms),
        local_host.clone(),
        make_sim_host_summary("remote-a", "devpc", false, connected(), now_ms),
    ];
    let remote_a_main_id = qualify_host_id("remote-a", MAIN_BOT_ID);
    let remote_b_main_id = qualify_host_id("remote-b", MAIN_BOT_ID);
    let remote_a_main_tid = qualify_host_id("remote-a", MAIN_THREAD_ID);
    let remote_b_main_tid = qualify_host_id("remote-b", MAIN_THREAD_ID);

    let mut local_main = Bot::default_main(now_ms, "agy");
    local_main.name = "Mentat".to_owned();

    let mut remote_a_main = Bot::default_main(now_ms, "codex");
    remote_a_main.id = remote_a_main_id.clone();
    remote_a_main.name = "Mentat".to_owned();

    let mut remote_b_main = Bot::default_main(now_ms, "pi");
    remote_b_main.id = remote_b_main_id.clone();
    remote_b_main.name = "CHIEF".to_owned();

    let mut base_snap = Snapshot {
        bots: vec![local_main, remote_a_main, remote_b_main],
        chat_threads: vec![
            make_sim_bot_thread(MAIN_THREAD_ID, MAIN_BOT_ID, now_ms, 0, 0, false),
            make_sim_bot_thread(&remote_a_main_tid, &remote_a_main_id, now_ms, 0, 0, false),
            make_sim_bot_thread(&remote_b_main_tid, &remote_b_main_id, now_ms, 0, 0, false),
        ],
        ..Default::default()
    };
    for h in &hosts {
        base_snap.host_summaries.insert(h.id.clone(), h.clone());
    }
    base_snap
        .entity_hosts
        .insert(MAIN_BOT_ID.to_owned(), "local".to_owned());
    base_snap
        .entity_hosts
        .insert(MAIN_THREAD_ID.to_owned(), "local".to_owned());
    base_snap
        .entity_hosts
        .insert(remote_a_main_id.clone(), "remote-a".to_owned());
    base_snap
        .entity_hosts
        .insert(remote_a_main_tid.clone(), "remote-a".to_owned());
    base_snap
        .entity_hosts
        .insert(remote_b_main_id.clone(), "remote-b".to_owned());
    base_snap
        .entity_hosts
        .insert(remote_b_main_tid.clone(), "remote-b".to_owned());

    let idle_proj = ui_chat_state::collect_multihost_bots(&base_snap, &hosts, "");
    ensure!(
        idle_proj.is_multi_host
            && idle_proj.operating_host == "local"
            && idle_proj.primary.len() == 1
            && idle_proj.primary[0].host_id == "local"
            && idle_proj.primary[0].is_main,
        "idle multi-host projection must show only operating-host main bot in primary: {idle_proj:?}"
    );
    let collapsed_hosts: Vec<&str> = idle_proj
        .other_host_bots
        .iter()
        .map(|b| b.host_id.as_str())
        .collect();
    ensure!(
        collapsed_hosts == vec!["remote-a", "remote-b"],
        "idle remote Main bots must collapse sorted by machine name (devpc before gpu-box), got {collapsed_hosts:?}"
    );
    ensure!(
        idle_proj.other_host_bots[0].host_name == "devpc"
            && idle_proj.other_host_bots[1].host_name == "gpu-box"
            && !idle_proj.other_host_bots[0].primary
            && !idle_proj.other_host_bots[0].host_offline,
        "collapsed remote Main bot metadata mismatch: {:?}",
        idle_proj.other_host_bots
    );

    // 3. Custom bot on remote host ALWAYS appears in primary even while its host's Main stays collapsed.
    {
        let mut s = base_snap.clone();
        let mut remote_custom = Bot::default_main(now_ms, "codex");
        remote_custom.id = "bot-remote-a-spec".to_owned();
        remote_custom.slug = "remote-a-spec".to_owned();
        remote_custom.name = "Remote Reviewer".to_owned();
        remote_custom.builtin = false;
        s.entity_hosts
            .insert(remote_custom.id.clone(), "remote-a".to_owned());
        s.bots.push(remote_custom);
        let proj = ui_chat_state::collect_multihost_bots(&s, &hosts, "");
        ensure!(
            proj.primary.len() == 2
                && proj.primary[0].host_id == "local"
                && proj.primary[1].bot_id == "bot-remote-a-spec"
                && proj.primary[1].host_id == "remote-a"
                && proj.primary[1].host_name == "devpc"
                && proj.primary[1].primary
                && proj.other_host_bots.len() == 2,
            "custom remote bot must always appear in primary without promoting idle remote main: {proj:?}"
        );
    }

    // 4. Exhaustive promotion triggers on `remote-a` Main bot (each proven in isolation, with
    //    `remote-b` staying collapsed and negative controls verified).
    let assert_only_remote_a_promoted = |label: &str,
                                         snap: &Snapshot,
                                         selected: &str|
     -> Result<()> {
        let proj = ui_chat_state::collect_multihost_bots(snap, &hosts, selected);
        let prim_ids: Vec<&str> = proj.primary.iter().map(|b| b.bot_id.as_str()).collect();
        let other_ids: Vec<&str> = proj
            .other_host_bots
            .iter()
            .map(|b| b.bot_id.as_str())
            .collect();
        ensure!(
            prim_ids == vec![MAIN_BOT_ID, remote_a_main_id.as_str()]
                && other_ids == vec![remote_b_main_id.as_str()],
            "[{label}] expected remote-a promoted & remote-b collapsed: primary={prim_ids:?}, other={other_ids:?}"
        );
        Ok(())
    };
    let assert_none_promoted = |label: &str, snap: &Snapshot, selected: &str| -> Result<()> {
        let proj = ui_chat_state::collect_multihost_bots(snap, &hosts, selected);
        let prim_ids: Vec<&str> = proj.primary.iter().map(|b| b.bot_id.as_str()).collect();
        ensure!(
            prim_ids == vec![MAIN_BOT_ID] && proj.other_host_bots.len() == 2,
            "[{label}] expected zero remote promotions: primary={prim_ids:?}, other={:?}",
            proj.other_host_bots
        );
        Ok(())
    };

    // 4a. Custom name promotes; default names ("Bot", "Main", "Mentat", "Chief") do NOT.
    for default_name in ["Bot", "MAIN", "mentat", "Chief", ""] {
        let mut s = base_snap.clone();
        s.bots[1].name = default_name.to_owned();
        ensure!(
            !ui_chat_state::bot_has_custom_name(&s.bots[1]),
            "default name '{default_name}' must not count as custom"
        );
        assert_none_promoted(&format!("default_name:{default_name}"), &s, "")?;
    }
    {
        let mut s = base_snap.clone();
        s.bots[1].name = "DevPC Ops".to_owned();
        ensure!(ui_chat_state::bot_has_custom_name(&s.bots[1]));
        assert_only_remote_a_promoted("custom_name", &s, "")?;
    }

    // 4b. Enabled ChannelBinding on same host promotes; disabled binding does NOT.
    {
        let mut s = base_snap.clone();
        let mut binding = ChannelBinding {
            id: "bind-ra-1".to_owned(),
            account_id: "acc-ra-1".to_owned(),
            bot_id: MAIN_BOT_ID.to_owned(),
            kind: ChannelBindingKind::Group,
            chat_id: Some("-1001".to_owned()),
            topic_id: None,
            chat_title: Some("DevPC Alerts".to_owned()),
            policy_override: None,
            enabled: false,
            created_at: now_ms,
            updated_at: now_ms,
        };
        s.entity_hosts
            .insert(binding.id.clone(), "remote-a".to_owned());
        s.channel_bindings.push(binding.clone());
        assert_none_promoted("disabled_channel_binding", &s, "")?;
        binding.enabled = true;
        s.channel_bindings[0] = binding;
        assert_only_remote_a_promoted("enabled_channel_binding", &s, "")?;
    }

    // 4c. Enabled ChannelAccountSummary (`default_bot_id`) on same host promotes; disabled does NOT.
    {
        let mut s = base_snap.clone();
        let mut acc = ChannelAccountSummary {
            id: "acc-ra-default".to_owned(),
            platform: ChannelPlatform::Telegram,
            name: "Remote A Bot".to_owned(),
            bot_username: Some("ra_bot".to_owned()),
            bot_user_id: None,
            token_hint: None,
            app_id: None,
            app_token_hint: None,
            app_secret_hint: None,
            default_bot_id: MAIN_BOT_ID.to_owned(),
            policy: ChannelPolicyConfig::default(),
            status: ChannelAccountStatus::Connected,
            last_error: None,
            enabled: false,
            created_at: now_ms,
            updated_at: now_ms,
        };
        s.entity_hosts.insert(acc.id.clone(), "remote-a".to_owned());
        s.channel_accounts.push(acc.clone());
        assert_none_promoted("disabled_channel_account", &s, "")?;
        acc.enabled = true;
        s.channel_accounts[0] = acc;
        assert_only_remote_a_promoted("enabled_channel_account", &s, "")?;
    }

    // 4d. Non-archived external group thread on same host (with unqualified `bound_bot_id: "main"`,
    //     matching `merge_remote_snapshot`) promotes; archived external thread does NOT.
    {
        let mut s = base_snap.clone();
        let ext_archived = make_sim_external_thread(
            "thread:channel:tg-ra-1",
            MAIN_BOT_ID,
            "DevPC Group",
            now_ms,
            0,
            true,
        );
        s.entity_hosts
            .insert(ext_archived.id.clone(), "remote-a".to_owned());
        s.chat_threads.push(ext_archived);
        assert_none_promoted("archived_external_thread", &s, "")?;
        s.chat_threads.last_mut().unwrap().archived = false;
        assert_only_remote_a_promoted("active_external_thread", &s, "")?;
    }

    // 4e. Enabled BotSchedule on same host promotes; disabled schedule does NOT.
    {
        let mut s = base_snap.clone();
        let mut sched = BotSchedule {
            id: "bsched-ra-1".to_owned(),
            bot_id: remote_a_main_id.clone(),
            scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
            name: "Nightly Audit".to_owned(),
            cron: "0 2 * * *".to_owned(),
            timezone: None,
            prompt: "Run audit".to_owned(),
            enabled: false,
            next_run_at: Some(now_ms + 60_000),
            last_run_at: None,
            last_status: None,
            created_at: now_ms,
            updated_at: now_ms,
        };
        s.entity_hosts
            .insert(sched.id.clone(), "remote-a".to_owned());
        s.bot_schedules.push(sched.clone());
        assert_none_promoted("disabled_bot_schedule", &s, "")?;
        sched.enabled = true;
        s.bot_schedules[0] = sched;
        assert_only_remote_a_promoted("enabled_bot_schedule", &s, "")?;
    }

    // 4f. Main thread message / unread / error / active ACP session each promote independently.
    {
        let mut s = base_snap.clone();
        s.chat_threads[1].last_message_at = now_ms;
        assert_only_remote_a_promoted("last_message_at", &s, "")?;
    }
    {
        let mut s = base_snap.clone();
        s.chat_threads[1].unread_count = 2;
        assert_only_remote_a_promoted("unread_count", &s, "")?;
    }
    {
        let mut s = base_snap.clone();
        s.chat_threads[1].has_unread_error = true;
        assert_only_remote_a_promoted("has_unread_error", &s, "")?;
    }
    {
        let mut s = base_snap.clone();
        s.acp_sessions.push(AcpSessionRecord {
            id: "acp-ra-1".to_owned(),
            thread_id: remote_a_main_tid.clone(),
            profile_id: "codex".to_owned(),
            backend_kind: "codex".to_owned(),
            provider_session_id: None,
            cwd: "/tmp".to_owned(),
            state: AcpSessionState::Running,
            owner: ThreadOwner::Bot {
                bot_id: remote_a_main_id.clone(),
            },
            generation: 1,
            last_error: None,
            created_at: now_ms,
            updated_at: now_ms,
        });
        assert_only_remote_a_promoted("active_acp_session", &s, "")?;
    }

    // 4g. Open PendingAction on same host promotes; resolved action does NOT.
    {
        let mut s = base_snap.clone();
        let mut act = make_sim_pending_action(
            "act-ra-1",
            "remote-a",
            "bot_ask",
            &remote_a_main_tid,
            Some(&remote_a_main_id),
            PendingActionStatus::Resolved,
            now_ms,
        );
        s.entity_hosts.insert(act.id.clone(), "remote-a".to_owned());
        s.pending_actions.push(act.clone());
        assert_none_promoted("resolved_pending_action", &s, "")?;
        act.status = PendingActionStatus::Open;
        s.pending_actions[0] = act;
        assert_only_remote_a_promoted("open_pending_action", &s, "")?;
    }

    // 4h. Currently `selected_thread` promotes remote-a without promoting remote-b.
    assert_only_remote_a_promoted("selected_thread", &base_snap, &remote_a_main_tid)?;

    // 5. Offline remote host cached bots still surface with `host_offline == true`.
    {
        let mut s = base_snap.clone();
        let offline_host = make_sim_host_summary(
            "remote-b",
            "gpu-box",
            false,
            HostConnectionState::Offline {
                error: "unreachable".to_owned(),
                cached_at: Some(now_ms),
            },
            now_ms,
        );
        s.host_summaries
            .insert("remote-b".to_owned(), offline_host.clone());
        let mut offline_custom = Bot::default_main(now_ms, "pi");
        offline_custom.id = "bot-remote-b-cached".to_owned();
        offline_custom.slug = "remote-b-cached".to_owned();
        offline_custom.name = "GPU Trainer".to_owned();
        offline_custom.builtin = false;
        s.entity_hosts
            .insert(offline_custom.id.clone(), "remote-b".to_owned());
        s.bots.push(offline_custom);
        let mut hosts_offline = hosts.clone();
        hosts_offline[0] = offline_host;

        let proj = ui_chat_state::collect_multihost_bots(&s, &hosts_offline, "");
        let cached_custom = proj
            .primary
            .iter()
            .find(|b| b.bot_id == "bot-remote-b-cached")
            .context("offline remote custom bot missing from primary")?;
        ensure!(
            cached_custom.host_offline && cached_custom.host_name == "gpu-box",
            "offline remote custom bot must have host_offline=true: {cached_custom:?}"
        );
        let cached_main = proj
            .other_host_bots
            .iter()
            .find(|b| b.bot_id == remote_b_main_id)
            .context("offline remote idle main bot missing from other_host_bots")?;
        ensure!(
            cached_main.host_offline,
            "offline remote idle main bot must have host_offline=true: {cached_main:?}"
        );
        let online_remote_a = proj
            .other_host_bots
            .iter()
            .find(|b| b.bot_id == remote_a_main_id)
            .context("online remote-a main bot missing")?;
        ensure!(
            !online_remote_a.host_offline,
            "online remote-a bot must remain host_offline=false"
        );

        // Quick Open indexes remote bots with host attribution when multi-host.
        let qo = canban_ui::quick_open::candidates(&s);
        ensure!(
            qo.iter()
                .any(|c| c.title.contains("GPU Trainer") && c.detail.contains("gpu-box")),
            "quick_open must include cached remote bots with host detail"
        );
    }

    // 6. Strict host isolation (anti-collision proofs across local <-> remote-a).
    ensure!(
        ui_chat_state::find_main_thread_id_for_host(&base_snap, "local") == MAIN_THREAD_ID
            && ui_chat_state::find_main_thread_id_for_host(&base_snap, "remote-a")
                == remote_a_main_tid,
        "find_main_thread_id_for_host mismatch"
    );
    // Selection isolation: selecting local main NEVER selects remote-a main (and vice versa).
    ensure!(
        ui_chat_state::thread_matches_bot(
            &base_snap,
            MAIN_THREAD_ID,
            MAIN_THREAD_ID,
            "local",
            true
        ) && !ui_chat_state::thread_matches_bot(
            &base_snap,
            MAIN_THREAD_ID,
            &remote_a_main_tid,
            "remote-a",
            true
        ) && ui_chat_state::thread_matches_bot(
            &base_snap,
            &remote_a_main_tid,
            &remote_a_main_tid,
            "remote-a",
            true
        ) && !ui_chat_state::thread_matches_bot(
            &base_snap,
            &remote_a_main_tid,
            MAIN_THREAD_ID,
            "local",
            true
        ),
        "thread_matches_bot leaked selection across hosts!"
    );

    // Channel badges, external group threads, bot schedules, and pending actions on `remote-a`
    // `"main"` NEVER leak onto `local` `"main"` (and vice versa).
    let mut iso_snap = base_snap.clone();
    let local_ext = make_sim_external_thread(
        "thread:channel:tg-local-iso",
        MAIN_BOT_ID,
        "Local Group",
        now_ms,
        0,
        false,
    );
    let ra_ext = make_sim_external_thread(
        "thread:channel:tg-ra-iso",
        MAIN_BOT_ID,
        "Remote A Group",
        now_ms,
        0,
        false,
    );
    iso_snap
        .entity_hosts
        .insert(local_ext.id.clone(), "local".to_owned());
    iso_snap
        .entity_hosts
        .insert(ra_ext.id.clone(), "remote-a".to_owned());

    let ra_binding = ChannelBinding {
        id: "bind-ra-iso".to_owned(),
        account_id: "acc-ra-iso".to_owned(),
        bot_id: MAIN_BOT_ID.to_owned(),
        kind: ChannelBindingKind::Group,
        chat_id: Some("-2001".to_owned()),
        topic_id: None,
        chat_title: Some("Remote A Group".to_owned()),
        policy_override: None,
        enabled: true,
        created_at: now_ms,
        updated_at: now_ms,
    };
    iso_snap
        .entity_hosts
        .insert(ra_binding.id.clone(), "remote-a".to_owned());

    let ra_account = ChannelAccountSummary {
        id: "acc-ra-iso".to_owned(),
        platform: ChannelPlatform::Telegram,
        name: "Remote A TG".to_owned(),
        bot_username: Some("ra_tg".to_owned()),
        bot_user_id: None,
        token_hint: None,
        app_id: None,
        app_token_hint: None,
        app_secret_hint: None,
        default_bot_id: MAIN_BOT_ID.to_owned(),
        policy: ChannelPolicyConfig::default(),
        status: ChannelAccountStatus::Connected,
        last_error: None,
        enabled: true,
        created_at: now_ms,
        updated_at: now_ms,
    };
    iso_snap
        .entity_hosts
        .insert(ra_account.id.clone(), "remote-a".to_owned());

    let local_sched = BotSchedule {
        id: "bsched-local-iso".to_owned(),
        bot_id: MAIN_BOT_ID.to_owned(),
        scope_id: Some(GLOBAL_PROJECT_ID.to_owned()),
        name: "Local Cron".to_owned(),
        cron: "0 9 * * *".to_owned(),
        timezone: None,
        prompt: "Local ping".to_owned(),
        enabled: true,
        next_run_at: Some(now_ms + 60_000),
        last_run_at: None,
        last_status: None,
        created_at: now_ms,
        updated_at: now_ms,
    };
    iso_snap
        .entity_hosts
        .insert(local_sched.id.clone(), "local".to_owned());

    let ra_pairing_act = make_sim_pending_action(
        "act-ra-pairing",
        "remote-a",
        "channel_pairing",
        "",
        None,
        PendingActionStatus::Open,
        now_ms,
    );
    let local_act = make_sim_pending_action(
        "act-local-main",
        "local",
        "bot_ask",
        MAIN_THREAD_ID,
        Some(MAIN_BOT_ID),
        PendingActionStatus::Open,
        now_ms,
    );
    iso_snap
        .entity_hosts
        .insert(ra_pairing_act.id.clone(), "remote-a".to_owned());
    iso_snap
        .entity_hosts
        .insert(local_act.id.clone(), "local".to_owned());

    ensure!(
        ui_chat_state::external_thread_matches_bot(&iso_snap, &ra_ext, "remote-a", MAIN_BOT_ID)
            && !ui_chat_state::external_thread_matches_bot(
                &iso_snap,
                &ra_ext,
                "local",
                MAIN_BOT_ID
            )
            && ui_chat_state::external_thread_matches_bot(
                &iso_snap,
                &local_ext,
                "local",
                MAIN_BOT_ID
            )
            && !ui_chat_state::external_thread_matches_bot(
                &iso_snap,
                &local_ext,
                "remote-a",
                MAIN_BOT_ID
            ),
        "external_thread_matches_bot leaked across hosts!"
    );
    ensure!(
        ui_chat_state::channel_binding_matches_bot(&iso_snap, &ra_binding, "remote-a", MAIN_BOT_ID)
            && !ui_chat_state::channel_binding_matches_bot(
                &iso_snap,
                &ra_binding,
                "local",
                MAIN_BOT_ID
            )
            && ui_chat_state::channel_account_matches_bot(
                &iso_snap,
                &ra_account,
                "remote-a",
                MAIN_BOT_ID
            )
            && !ui_chat_state::channel_account_matches_bot(
                &iso_snap,
                &ra_account,
                "local",
                MAIN_BOT_ID
            ),
        "channel binding/account leaked across hosts!"
    );
    ensure!(
        ui_chat_state::bot_schedule_matches_bot(&iso_snap, &local_sched, "local", MAIN_BOT_ID)
            && !ui_chat_state::bot_schedule_matches_bot(
                &iso_snap,
                &local_sched,
                "remote-a",
                MAIN_BOT_ID
            ),
        "bot_schedule_matches_bot leaked across hosts!"
    );
    ensure!(
        ui_chat_state::pending_action_matches_bot(
            &iso_snap,
            &ra_pairing_act,
            "remote-a",
            MAIN_BOT_ID,
            &remote_a_main_tid,
            true
        ) && !ui_chat_state::pending_action_matches_bot(
            &iso_snap,
            &ra_pairing_act,
            "local",
            MAIN_BOT_ID,
            MAIN_THREAD_ID,
            true
        ) && ui_chat_state::pending_action_matches_bot(
            &iso_snap,
            &local_act,
            "local",
            MAIN_BOT_ID,
            MAIN_THREAD_ID,
            true
        ) && !ui_chat_state::pending_action_matches_bot(
            &iso_snap,
            &local_act,
            "remote-a",
            MAIN_BOT_ID,
            &remote_a_main_tid,
            true
        ),
        "pending_action_matches_bot leaked across hosts!"
    );

    // Local activity (external thread + schedule + pending action) must NEVER promote idle remote Main bots.
    {
        let mut local_busy = base_snap.clone();
        local_busy
            .entity_hosts
            .insert(local_ext.id.clone(), "local".to_owned());
        local_busy.chat_threads.push(local_ext);
        local_busy
            .entity_hosts
            .insert(local_sched.id.clone(), "local".to_owned());
        local_busy.bot_schedules.push(local_sched);
        local_busy
            .entity_hosts
            .insert(local_act.id.clone(), "local".to_owned());
        local_busy.pending_actions.push(local_act);
        assert_none_promoted("local_activity_must_not_promote_remote", &local_busy, "")?;
    }

    // 7. Multi-host unread and needs-you counts include remote bots without double-counting,
    //    while excluding orphan/archived threads.
    {
        let mut csnap = base_snap.clone();
        let mut ra_custom = Bot::default_main(now_ms, "codex");
        ra_custom.id = "bot-ra-counts".to_owned();
        ra_custom.slug = "ra-counts".to_owned();
        ra_custom.name = "RA Counts".to_owned();
        ra_custom.builtin = false;
        let ra_custom_tid = bot_thread_id(&ra_custom.id);
        csnap
            .entity_hosts
            .insert(ra_custom.id.clone(), "remote-a".to_owned());
        csnap
            .entity_hosts
            .insert(ra_custom_tid.clone(), "remote-a".to_owned());
        csnap.bots.push(ra_custom.clone());

        csnap.chat_threads[0].unread_count = 2; // local main
        csnap.chat_threads[1].unread_count = 3; // remote-a main
        csnap.chat_threads.push(make_sim_bot_thread(
            &ra_custom_tid,
            &ra_custom.id,
            now_ms,
            now_ms,
            4,
            false,
        ));
        let ra_ext_count = make_sim_external_thread(
            "thread:channel:tg-ra-count",
            MAIN_BOT_ID,
            "RA Count Group",
            now_ms,
            5,
            false,
        );
        csnap
            .entity_hosts
            .insert(ra_ext_count.id.clone(), "remote-a".to_owned());
        csnap.chat_threads.push(ra_ext_count.clone());

        // Orphan deleted bot thread + archived external thread must contribute 0.
        csnap.chat_threads.push(make_sim_bot_thread(
            "thread:bot:deleted-orphan",
            "deleted-orphan",
            now_ms,
            now_ms,
            11,
            false,
        ));
        let archived_ext = make_sim_external_thread(
            "thread:channel:tg-ra-archived",
            MAIN_BOT_ID,
            "Archived Group",
            now_ms,
            13,
            true,
        );
        csnap
            .entity_hosts
            .insert(archived_ext.id.clone(), "remote-a".to_owned());
        csnap.chat_threads.push(archived_ext);

        csnap.pending_actions.extend([
            make_sim_pending_action(
                "act-cnt-local-main",
                "local",
                "bot_ask",
                MAIN_THREAD_ID,
                Some(MAIN_BOT_ID),
                PendingActionStatus::Open,
                now_ms,
            ),
            make_sim_pending_action(
                "act-cnt-ra-main",
                "remote-a",
                "bot_ask",
                &remote_a_main_tid,
                Some(&remote_a_main_id),
                PendingActionStatus::Open,
                now_ms,
            ),
            make_sim_pending_action(
                "act-cnt-ra-custom",
                "remote-a",
                "bot_ask",
                &ra_custom_tid,
                Some(&ra_custom.id),
                PendingActionStatus::Open,
                now_ms,
            ),
            make_sim_pending_action(
                "act-cnt-ra-ext",
                "remote-a",
                "bot_ask",
                &ra_ext_count.id,
                Some(MAIN_BOT_ID),
                PendingActionStatus::Open,
                now_ms,
            ),
            // Orphan + resolved actions must contribute 0.
            make_sim_pending_action(
                "act-cnt-orphan",
                "local",
                "bot_ask",
                "thread:bot:deleted-orphan",
                Some("deleted-orphan"),
                PendingActionStatus::Open,
                now_ms,
            ),
            make_sim_pending_action(
                "act-cnt-resolved",
                "remote-a",
                "bot_ask",
                &remote_a_main_tid,
                Some(&remote_a_main_id),
                PendingActionStatus::Resolved,
                now_ms,
            ),
        ]);

        let unread_total = ui_chat_state::visible_chats_unread_count_all_hosts(&csnap);
        let needs_total = ui_chat_state::needs_you_count_all_hosts(&csnap);
        ensure!(
            unread_total == 14 && ui_chat_state::visible_chats_unread_count(&csnap) == 14,
            "multi-host unread total must equal 2+3+4+5=14 without double-counting or orphans, got {unread_total}"
        );
        ensure!(
            needs_total == 4 && ui_chat_state::needs_you_count(&csnap) == 4,
            "multi-host needs_you total must equal 4 without double-counting or orphans, got {needs_total}"
        );
    }

    Ok(())
}

#[derive(Default)]
struct RedTeamUiProbeState {
    rpc_hosts: Vec<String>,
    remote_a_default: String,
    remote_b_loaded_before_fetch: bool,
    remote_b_default_after_fetch: String,
    remote_a_default_after_failover: String,
    hydrated_bot_id: String,
    hydrated_thread_id: String,
    local_bot_preserved: bool,
    remote_bot_present: bool,
    overlay_local_preserved: bool,
    overlay_remote_present: bool,
}

#[derive(Clone, Default)]
struct RedTeamUiProbeDriver {
    inner: Arc<Mutex<RedTeamUiProbeState>>,
}

impl PartialEq for RedTeamUiProbeDriver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Local for RedTeamUiProbeDriver {}

impl JsValue for RedTeamUiProbeDriver {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }
    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only DST probe".into()))
    }
    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only DST probe".into()))
    }
}

#[derive(Clone, PartialEq, Props)]
struct RedTeamUiProbeProps {
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    driver: Prop<RedTeamUiProbeDriver>,
}

const RT_PROBE_LOAD_A: &str = "rt-probe-load-a";
const RT_PROBE_FAILOVER_B: &str = "rt-probe-failover-b";
const RT_PROBE_CHECK_B: &str = "rt-probe-check-b";
const RT_PROBE_COLLIDE_CREATE: &str = "rt-probe-collide-create";

#[component]
fn RedTeamUiProbe(props: RedTeamUiProbeProps) -> impl IntoElement {
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let rpc_driver = driver.inner.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(777),
        move |method, params, _project| {
            let rpc_driver = rpc_driver.clone();
            async move {
                if method == "acp.runtimes.list" {
                    let host = params["host_id"].as_str().unwrap_or("").to_owned();
                    rpc_driver.lock().unwrap().rpc_hosts.push(host.clone());
                    let default_agent = if host == "remote-a" { "codex" } else { "agy" };
                    return Ok(json!({
                        "default_acp_agent": default_agent,
                        "runtimes": [{
                            "id": default_agent,
                            "name": default_agent,
                            "installed": true,
                            "capabilities": { "models": [] }
                        }],
                    }));
                }
                Ok(json!({}))
            }
        },
    );

    let connected = HostConnectionState::Connected {
        rtt_ms: 12,
        api_version: 1,
        version: String::new(),
        platform: String::new(),
    };
    let host_a = make_sim_host_summary("remote-a", "Host A", false, connected.clone(), now_ms);
    let host_b = make_sim_host_summary("remote-b", "Host B", false, connected, now_ms);
    let mut initial = Snapshot::default();
    initial
        .host_summaries
        .insert("remote-a".to_owned(), host_a.clone());
    initial
        .host_summaries
        .insert("remote-b".to_owned(), host_b.clone());
    batch(move || {
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(vec![host_a, host_b]);
        ui.snapshot.set(initial);
    });

    let d_failover = driver.inner.clone();
    let d_check_b = driver.inner.clone();
    let d_collide = driver.inner.clone();

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(RT_PROBE_LOAD_A)
                .on_press(move |_: &()| {
                    ui_chat_state::ensure_acp_runtimes_for_host(ui, "remote-a");
                }),
        )
        .child(
            view()
                .absolute()
                .label(RT_PROBE_FAILOVER_B)
                .on_press(move |_: &()| {
                    let ra = ui_chat_state::acp_runtimes_for_host_untracked(ui, "remote-a");
                    let offline_a = make_sim_host_summary(
                        "remote-a",
                        "Host A",
                        false,
                        HostConnectionState::Offline {
                            error: "disconnected".to_owned(),
                            cached_at: Some(now_ms),
                        },
                        now_ms,
                    );
                    let online_b = make_sim_host_summary(
                        "remote-b",
                        "Host B",
                        false,
                        HostConnectionState::Connected {
                            rtt_ms: 15,
                            api_version: 1,
                            version: String::new(),
                            platform: String::new(),
                        },
                        now_ms,
                    );
                    let mut next_snap = ui.snapshot.get_untracked();
                    next_snap
                        .host_summaries
                        .insert("remote-a".to_owned(), offline_a.clone());
                    next_snap
                        .host_summaries
                        .insert("remote-b".to_owned(), online_b.clone());
                    batch(move || {
                        ui.apply_hosts(vec![offline_a, online_b]);
                        ui.snapshot.set(next_snap);
                    });
                    let before_b = ui_chat_state::acp_runtimes_for_host_untracked(ui, "remote-b");
                    {
                        let mut st = d_failover.lock().unwrap();
                        st.remote_a_default = ra.default_acp_agent;
                        st.remote_b_loaded_before_fetch = before_b.loaded;
                    }
                    ui_chat_state::ensure_acp_runtimes_for_host(ui, "remote-b");
                }),
        )
        .child(
            view()
                .absolute()
                .label(RT_PROBE_CHECK_B)
                .on_press(move |_: &()| {
                    let rb = ui_chat_state::acp_runtimes_for_host_untracked(ui, "remote-b");
                    let ra = ui_chat_state::acp_runtimes_for_host_untracked(ui, "remote-a");
                    let mut st = d_check_b.lock().unwrap();
                    st.remote_b_default_after_fetch = rb.default_acp_agent;
                    st.remote_a_default_after_failover = ra.default_acp_agent;
                }),
        )
        .child(
            view()
                .absolute()
                .label(RT_PROBE_COLLIDE_CREATE)
                .on_press(move |_: &()| {
                    let mut local_bot = Bot::default_main(now_ms, "agy");
                    local_bot.id = "bot-shared-1".to_owned();
                    local_bot.slug = "shared-1".to_owned();
                    local_bot.name = "Local Shared Bot".to_owned();
                    local_bot.builtin = false;
                    let local_tid = bot_thread_id(&local_bot.id);
                    let mut base = Snapshot {
                        bots: vec![Bot::default_main(now_ms, "agy"), local_bot],
                        chat_threads: vec![make_sim_bot_thread(
                            &local_tid,
                            "bot-shared-1",
                            now_ms,
                            now_ms,
                            0,
                            false,
                        )],
                        ..Default::default()
                    };
                    base.entity_hosts
                        .insert("bot-shared-1".to_owned(), "local".to_owned());
                    base.entity_hosts.insert(local_tid, "local".to_owned());
                    ui.snapshot.set(base.clone());

                    let mut remote_bot = Bot::default_main(now_ms, "codex");
                    remote_bot.id = "bot-shared-1".to_owned();
                    remote_bot.slug = "shared-1".to_owned();
                    remote_bot.name = "Remote Colliding Bot".to_owned();
                    remote_bot.builtin = false;
                    let remote_thread = make_sim_bot_thread(
                        "thread:bot:bot-shared-1",
                        "bot-shared-1",
                        now_ms,
                        now_ms,
                        0,
                        false,
                    );
                    let colliding_val = json!({
                        "bot": remote_bot,
                        "thread": remote_thread,
                    });

                    // Verify `qualify_created_bot_value` + `CommittedWrites::overlay` never clobbers local.
                    let (qualified_val, _, _) =
                        ui_chat_state::qualify_created_bot_value(ui, &colliding_val, "remote-a");
                    let mut cw = CommittedWrites::default();
                    cw.record("bot.create", &qualified_val, "remote-a");
                    let mut overlaid = base;
                    cw.overlay(&mut overlaid);

                    let (bid, tid) = ui_chat_state::hydrate_and_record_created_bot(
                        ui,
                        &colliding_val,
                        "remote-a",
                    );
                    let after = ui.snapshot.get_untracked();
                    let expected_bid = qualify_host_id("remote-a", "bot-shared-1");

                    let mut st = d_collide.lock().unwrap();
                    st.hydrated_bot_id = bid;
                    st.hydrated_thread_id = tid;
                    st.local_bot_preserved = after.bots.iter().any(|b| {
                        b.id == "bot-shared-1"
                            && b.name == "Local Shared Bot"
                            && after.host_of(&b.id) == "local"
                    });
                    st.remote_bot_present = after.bots.iter().any(|b| {
                        b.id == expected_bid
                            && b.name == "Remote Colliding Bot"
                            && after.host_of(&b.id) == "remote-a"
                    });
                    st.overlay_local_preserved = overlaid.bots.iter().any(|b| {
                        b.id == "bot-shared-1"
                            && b.name == "Local Shared Bot"
                            && overlaid.host_of(&b.id) == "local"
                    });
                    st.overlay_remote_present = overlaid.bots.iter().any(|b| {
                        b.id == expected_bid
                            && b.name == "Remote Colliding Bot"
                            && overlaid.host_of(&b.id) == "remote-a"
                    });
                }),
        )
}

/// Covers the Red-Team gaps:
/// 1. `@` mention host scoping in `crates/ui/src/references.rs::local_candidates_with_format`.
/// 2. Remote-only (no `"local"`) operating-host failover in `acp_runtimes_for_host` / `ensure_acp_runtimes_for_host`.
/// 3. Colliding-ID remote `bot.create` qualification + `hydrate_and_record_created_bot` + `CommittedWrites::overlay`.
fn verify_red_team_multihost_regressions(seed: u64) -> Result<()> {
    let now_ms = 1_700_000_100_000u64 + seed;
    let connected = || HostConnectionState::Connected {
        rtt_ms: 12,
        api_version: 1,
        version: String::new(),
        platform: String::new(),
    };

    // 1. `@` mention host scoping in `references.rs::local_candidates_with_format`.
    {
        let mut local_custom = Bot::default_main(now_ms, "agy");
        local_custom.id = "bot-local-only".to_owned();
        local_custom.slug = "local-only".to_owned();
        local_custom.name = "Local Only Bot".to_owned();
        local_custom.builtin = false;

        let mut ra_main = Bot::default_main(now_ms, "codex");
        ra_main.id = qualify_host_id("remote-a", MAIN_BOT_ID);
        ra_main.name = "DevPC Main".to_owned();

        let mut ra_custom = Bot::default_main(now_ms, "codex");
        ra_custom.id = "bot-ra-only".to_owned();
        ra_custom.slug = "ra-only".to_owned();
        ra_custom.name = "DevPC Only Bot".to_owned();
        ra_custom.builtin = false;

        let local_proj: Project = serde_json::from_value(json!({
            "id": "proj-local",
            "name": "Local Repo",
            "directory": "/tmp/local-repo",
            "workflow": canban_types::Workflow::default(),
            "created_at": now_ms,
        }))?;
        let ra_proj_id = qualify_host_id("remote-a", "proj-ra");
        let ra_proj: Project = serde_json::from_value(json!({
            "id": ra_proj_id,
            "name": "DevPC Repo",
            "directory": "/tmp/devpc-repo",
            "workflow": canban_types::Workflow::default(),
            "created_at": now_ms,
        }))?;

        let mut snap = Snapshot {
            projects: vec![local_proj, ra_proj],
            bots: vec![
                Bot::default_main(now_ms, "agy"),
                local_custom,
                ra_main.clone(),
                ra_custom.clone(),
            ],
            ..Default::default()
        };
        snap.host_summaries.insert(
            "local".to_owned(),
            make_sim_host_summary("local", "This Mac", true, connected(), now_ms),
        );
        snap.host_summaries.insert(
            "remote-a".to_owned(),
            make_sim_host_summary("remote-a", "devpc", false, connected(), now_ms),
        );
        snap.entity_hosts
            .insert("proj-local".to_owned(), "local".to_owned());
        snap.entity_hosts
            .insert(ra_proj_id.clone(), "remote-a".to_owned());
        snap.entity_hosts
            .insert(MAIN_BOT_ID.to_owned(), "local".to_owned());
        snap.entity_hosts
            .insert("bot-local-only".to_owned(), "local".to_owned());
        snap.entity_hosts
            .insert(ra_main.id.clone(), "remote-a".to_owned());
        snap.entity_hosts
            .insert(ra_custom.id.clone(), "remote-a".to_owned());

        let range = nsh_base::editor::EditorRange::new(
            nsh_base::editor::EditorPosition::new(0, 0),
            nsh_base::editor::EditorPosition::new(0, 1),
        );
        let empty_tags = BTreeSet::new();
        let local_items = local_candidates_with_format(
            &snap,
            &[],
            &empty_tags,
            "proj-local",
            '@',
            "",
            range,
            ReferenceFormat::Markdown,
        );
        let ra_items = local_candidates_with_format(
            &snap,
            &[],
            &empty_tags,
            &ra_proj_id,
            '@',
            "",
            range,
            ReferenceFormat::Markdown,
        );
        let default_items = local_candidates_with_format(
            &snap,
            &[],
            &empty_tags,
            "",
            '@',
            "",
            range,
            ReferenceFormat::Markdown,
        );

        let has_slug = |items: &[nsh_base::editor::EditorCompletionItem], slug: &str| {
            items.iter().any(|item| {
                item.insert_text
                    .as_deref()
                    .is_some_and(|t| t.contains(slug))
                    || item.label.contains(slug)
            })
        };
        ensure!(
            has_slug(&local_items, "local-only") && !has_slug(&local_items, "ra-only"),
            "local project @ mentions must include local-only and exclude ra-only: {local_items:?}"
        );
        ensure!(
            has_slug(&ra_items, "ra-only") && !has_slug(&ra_items, "local-only"),
            "remote-a project @ mentions must include ra-only and exclude local-only: {ra_items:?}"
        );
        ensure!(
            has_slug(&default_items, "local-only") && !has_slug(&default_items, "ra-only"),
            "empty target @ mentions must scope to operating host (local): {default_items:?}"
        );
    }

    // 2 & 3. Remote-only operating-host failover + colliding remote `bot.create` overlay.
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(800.), px(600.)));
    core.set_components(nsh_base::registry());
    let driver = RedTeamUiProbeDriver::default();
    let probe_driver = driver.clone();
    core.mount_root(&Root::new::<RedTeamUiProbe>(move || RedTeamUiProbeProps {
        now_ms: now_ms.into(),
        driver: probe_driver.clone().into(),
    }));

    let mut labels: std::collections::HashMap<NodeId, String> = std::collections::HashMap::new();
    let pump = |core: &mut Core<ApproxTextEngine>,
                labels: &mut std::collections::HashMap<NodeId, String>| {
        for _ in 0..16 {
            clock.advance_to(clock.now() + Duration::from_millis(16));
            core.run_frame(clock.now());
            core.run_component_tasks();
            if let Some(batch) = core.commit() {
                for item in batch.items {
                    match item {
                        MountItem::ViewProps { id, props } => {
                            labels.remove(&id);
                            if let Some(l) = &props.accessibility.label {
                                labels.insert(id, l.to_string());
                            }
                        }
                        MountItem::AccessibilityLabel { id, label } => {
                            labels.remove(&id);
                            if let Some(l) = label {
                                labels.insert(id, l.to_string());
                            }
                        }
                        MountItem::Delete { id } => {
                            labels.remove(&id);
                        }
                        _ => {}
                    }
                }
            }
        }
    };
    let press_label = |core: &mut Core<ApproxTextEngine>,
                       labels: &std::collections::HashMap<NodeId, String>,
                       target: &str|
     -> Result<()> {
        let node = labels
            .iter()
            .find_map(|(&id, lbl)| (lbl == target).then_some(id))
            .with_context(|| format!("missing probe node '{target}'"))?;
        ensure!(
            core.component_event(node, EventKind::Press, &EventPayload::None),
            "probe node '{target}' rejected Press"
        );
        Ok(())
    };

    pump(&mut core, &mut labels);
    press_label(&mut core, &labels, RT_PROBE_LOAD_A)?;
    pump(&mut core, &mut labels);
    press_label(&mut core, &labels, RT_PROBE_FAILOVER_B)?;
    pump(&mut core, &mut labels);
    press_label(&mut core, &labels, RT_PROBE_CHECK_B)?;
    pump(&mut core, &mut labels);
    press_label(&mut core, &labels, RT_PROBE_COLLIDE_CREATE)?;
    pump(&mut core, &mut labels);

    let st = driver.inner.lock().unwrap();
    ensure!(
        st.remote_a_default == "codex",
        "expected remote-a initial default_acp_agent='codex', got {:?}",
        st.remote_a_default
    );
    ensure!(
        !st.remote_b_loaded_before_fetch,
        "after operating-host failover to remote-b, remote-b must NOT inherit stale remote-a loaded runtimes"
    );
    ensure!(
        st.rpc_hosts == vec!["remote-a".to_owned(), "remote-b".to_owned()],
        "failover to remote-b must dispatch acp.runtimes.list for remote-b, got rpc_hosts={:?}",
        st.rpc_hosts
    );
    ensure!(
        st.remote_b_default_after_fetch == "agy" && st.remote_a_default_after_failover == "codex",
        "per-host ACP runtime caches diverged after failover: remote-b={:?}, remote-a={:?}",
        st.remote_b_default_after_fetch,
        st.remote_a_default_after_failover
    );
    ensure!(
        st.hydrated_bot_id == qualify_host_id("remote-a", "bot-shared-1")
            && st.hydrated_thread_id == qualify_host_id("remote-a", "thread:bot:bot-shared-1"),
        "colliding remote bot.create must qualify IDs: bot={:?}, thread={:?}",
        st.hydrated_bot_id,
        st.hydrated_thread_id
    );
    ensure!(
        st.local_bot_preserved
            && st.remote_bot_present
            && st.overlay_local_preserved
            && st.overlay_remote_present,
        "colliding remote bot.create clobbered local bot or failed overlay: local_preserved={} remote_present={} overlay_local={} overlay_remote={}",
        st.local_bot_preserved,
        st.remote_bot_present,
        st.overlay_local_preserved,
        st.overlay_remote_present
    );

    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    verify_sqlite_v30_migration(seed)?;
    verify_multihost_bot_projection_and_isolation(seed)?;
    verify_red_team_multihost_regressions(seed)?;

    let mut cfg = SimWorldConfig::desktop_default(seed, "multihost_chief_aggregation");
    cfg.remote_hosts = vec!["remote-a".into(), "remote-b".into()];
    cfg.framed_local_transport = true;
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        world.hit("multihost_chief.sqlite_v30_migration_verified");
        world.hit("multihost_chief.bot_projection_folding_and_promotion");
        world.hit("multihost_chief.bot_host_isolation_and_counts");
        world.hit("multihost_chief.red_team_failover_refs_and_collision_verified");

        // Wait for all 3 hosts (local + remote-a + remote-b) to connect.
        world.heal_and_quiesce(15_000)?;

        // 1. All 3 hosts independently keep their own enabled `main` bot without conflict/demotion.
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            let enabled_mains = merged
                .bots
                .iter()
                .filter(|b| canban_types::unqualified_entity_id(&b.id) == MAIN_BOT_ID && b.enabled)
                .count();
            Ok(enabled_mains == 3)
        })?;
        // Verify UI `strip_host_prefix` / `is_main_bot_id` unwraps real `host::<host_id>::main` IDs
        // produced by `qualify_host_id` so remote `Mentat` bots are never misclassified as custom bots.
        let qualified_remote_main = canban_types::qualify_host_id("remote-a", MAIN_BOT_ID);
        ensure!(
            canban_ui::chats::state::strip_host_prefix(&qualified_remote_main) == MAIN_BOT_ID
                && canban_ui::chats::state::is_main_bot_id(&qualified_remote_main),
            "UI is_main_bot_id must recognize qualified remote main bot ID '{qualified_remote_main}'"
        );

        // Retired `host.set_primary` compatibility RPC must remain a non-destructive no-op that
        // keeps `remote-a`'s `main` bot enabled.
        let retired_resp = world.client_call(
            "host.set_primary",
            json!({ "host_id": "remote-a", "force": true }),
            None,
        )?;
        ensure!(
            retired_resp["retired"].as_bool() == Some(true)
                && retired_resp["is_primary"].as_bool() == Some(true),
            "expected retired host.set_primary compatibility response, got: {retired_resp}"
        );
        let remote_a_main = world.client_call(
            "bot.get",
            json!({ "host_id": "remote-a", "bot_id": MAIN_BOT_ID }),
            None,
        )?;
        ensure!(
            remote_a_main["bot"]["enabled"].as_bool() == Some(true),
            "remote-a main bot must stay enabled after retired host.set_primary"
        );
        world.hit("multihost_chief.host_autonomous_main_bots");
        oracle.check_step_invariants(world)?;

        // 2. Host-routed Bot CRUD via `MultiHostClient` + retired `scope: "project"` rejection.
        let dir_a = world.project_dir("mh-proj-a")?;
        let proj_a = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Remote A Repo", "directory": dir_a }),
            None,
        )?;
        let pid_a_qual = proj_a["id"].as_str().context("proj_a id")?.to_owned();
        let pid_a_raw = canban_types::unqualified_entity_id(&pid_a_qual).to_owned();

        // Confirm `local-server` snapshot does NOT re-embed `remote-a`'s project (zero double-aggregation).
        let local_snap = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            !local_snap.projects.iter().any(|p| p.id == pid_a_raw),
            "local host snapshot must never re-embed remote host projects"
        );

        // Confirm `project.create` never auto-provisions a project bot and `bot.create` rejects `scope: "project"`.
        let remote_a_proj_bots = world.client_call(
            "bot.list",
            json!({ "host_id": "remote-a", "scope": "project", "scope_id": pid_a_raw }),
            None,
        )?;
        ensure!(
            remote_a_proj_bots["bots"]
                .as_array()
                .is_some_and(|arr| arr.is_empty()),
            "project.create must never create project bots: {remote_a_proj_bots}"
        );
        let rejected_proj_bot = world
            .client_call(
                "bot.create",
                json!({
                    "host_id": "remote-a",
                    "name": "Retired Project Bot",
                    "scope": "project",
                    "scope_id": pid_a_raw,
                }),
                None,
            )
            .expect_err("bot.create with scope=project must be rejected");
        ensure!(
            rejected_proj_bot.to_string().contains("retired")
                || rejected_proj_bot.to_string().contains("Project"),
            "unexpected error rejecting scope=project: {rejected_proj_bot:#}"
        );

        // Create a Project Conversation on `remote-a` via `MultiHostClient` `host_id` routing.
        let remote_a_conv = world.client_call(
            "chat.thread.create",
            json!({
                "host_id": "remote-a",
                "project_id": pid_a_raw,
                "title": "Remote A Conversation",
            }),
            None,
        )?;
        let remote_a_thread_id_raw = remote_a_conv["thread"]["id"]
            .as_str()
            .context("remote-a conversation thread id missing")?
            .to_owned();
        let remote_a_thread_id_qual =
            canban_types::qualify_host_id("remote-a", &remote_a_thread_id_raw);

        // Verify the conversation landed on `remote-a` and NOT on `local-server`.
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .chat_threads
                .iter()
                .any(|t| t.id == remote_a_thread_id_raw
                    && t.scope_id.as_deref() == Some(pid_a_raw.as_str())),
            "host-routed chat.thread.create did not persist on remote-a"
        );
        ensure!(
            !world
                .server("local-server")
                .unwrap()
                .snapshot()?
                .chat_threads
                .iter()
                .any(|t| t.id == remote_a_thread_id_raw),
            "remote-a conversation must not leak onto local-server"
        );

        // Route `chat.thread.update` and `chat.send` via `MultiHostClient` to `remote-a`.
        let renamed_conv_title = format!("Remote A Conv Updated {seed}");
        world.client_call(
            "chat.thread.update",
            json!({
                "thread_id": remote_a_thread_id_qual,
                "title": renamed_conv_title,
            }),
            None,
        )?;
        let routed_msg_text = format!("Host-routed chat message seed={seed}");
        world.client_call(
            "chat.send",
            json!({
                "thread_id": remote_a_thread_id_qual,
                "client_request_key": format!("mh-routed-chat-{seed}"),
                "text": routed_msg_text,
                "trigger_turn": false,
            }),
            None,
        )?;
        let remote_a_msgs = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "remote-a", "thread_id": remote_a_thread_id_qual, "limit": 50 }),
            None,
        )?;
        ensure!(
            serde_json::to_string(&remote_a_msgs)?.contains(&routed_msg_text),
            "host-routed chat.send did not land on remote-a: {remote_a_msgs}"
        );
        world.hit("multihost_chief.host_routed_bot_crud");

        // 2b. End-to-end multi-host `acp.runtimes.list`, `bot.create`, `bot.update`,
        //     `bot.memory.*`, `bot.schedule.*`, and `chat.send` via `MultiHostClient`.
        // Prove `acp.runtimes.list` with explicit `host_id` actually hits the target remote host
        // by registering distinct installed executables & default ACP agents on `local-server`
        // ("agy") vs `remote-a` ("codex").
        world
            .exec_runner("local-server")
            .unwrap()
            .register_executable("agy", "/sim/bin/agy");
        world
            .exec_runner("remote-a")
            .unwrap()
            .register_executable("codex", "/sim/bin/codex");
        world.client_call(
            "acp.runtimes.set_default",
            json!({ "host_id": "local", "agent": "agy" }),
            None,
        )?;
        world.client_call(
            "acp.runtimes.set_default",
            json!({ "host_id": "remote-a", "agent": "codex" }),
            None,
        )?;
        let local_rt = world.client_call(
            "acp.runtimes.list",
            json!({ "host_id": "local" }),
            Some(&pid_a_qual),
        )?;
        let remote_a_rt =
            world.client_call("acp.runtimes.list", json!({ "host_id": "remote-a" }), None)?;
        let rt_installed = |resp: &Value, id: &str| {
            resp["runtimes"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|r| r["id"].as_str() == Some(id) && r["installed"].as_bool() == Some(true))
            })
        };
        ensure!(
            local_rt["default_acp_agent"].as_str() == Some("agy")
                && rt_installed(&local_rt, "agy")
                && !rt_installed(&local_rt, "codex")
                && remote_a_rt["default_acp_agent"].as_str() == Some("codex")
                && rt_installed(&remote_a_rt, "codex")
                && !rt_installed(&remote_a_rt, "agy"),
            "explicit host_id acp.runtimes.list misrouted: local={local_rt}, remote-a={remote_a_rt}"
        );

        // `bot.create` with explicit `host_id: "remote-a"` creates the custom bot on `remote-a`,
        // surfaces it in `merged.bots` owned by `remote-a`, and projects it as `primary`.
        let created_remote_bot = world.client_call(
            "bot.create",
            json!({
                "host_id": "remote-a",
                "name": "Remote Ops Specialist",
                "acp_agent": "codex",
                "role_instruction": "Operate remote-a workloads",
            }),
            None,
        )?;
        let remote_bot_id = created_remote_bot["bot"]["id"]
            .as_str()
            .context("remote bot.create missing bot.id")?
            .to_owned();
        let remote_bot_tid = created_remote_bot["thread"]["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| bot_thread_id(&remote_bot_id));
        let remote_bot_raw_id = canban_types::unqualified_entity_id(&remote_bot_id).to_owned();

        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .bots
                .iter()
                .any(|b| b.id == remote_bot_raw_id && b.name == "Remote Ops Specialist"),
            "host-routed bot.create did not persist on remote-a"
        );
        ensure!(
            !world
                .server("local-server")
                .unwrap()
                .snapshot()?
                .bots
                .iter()
                .any(|b| b.id == remote_bot_raw_id),
            "remote-a bot.create leaked onto local-server"
        );
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged
                .bots
                .iter()
                .any(|b| b.id == remote_bot_id && merged.host_of(&b.id) == "remote-a")
                && merged
                    .chat_threads
                    .iter()
                    .any(|t| t.id == remote_bot_tid && merged.host_of(&t.id) == "remote-a"))
        })?;
        {
            let merged = world.client_merged_snapshot()?;
            let hosts = world.client_host_summaries();
            let proj = ui_chat_state::collect_multihost_bots(&merged, &hosts, "");
            ensure!(
                proj.is_multi_host
                    && proj.primary.iter().any(|b| b.bot_id == remote_bot_id
                        && b.host_id == "remote-a"
                        && !b.is_main)
                    && proj
                        .other_host_bots
                        .iter()
                        .any(|b| b.host_id == "remote-b" && b.is_main),
                "live merged snapshot projection mismatch after remote bot.create: {proj:?}"
            );
        }

        // Route `bot.update`, `bot.memory.update` / `bot.memory.get`, `bot.schedule.*`, and
        // `chat.send` cleanly to `remote-a` via `MultiHostClient`.
        world.client_call(
            "bot.update",
            json!({
                "host_id": "remote-a",
                "bot_id": remote_bot_id,
                "name": "Remote Ops Specialist v2",
            }),
            None,
        )?;
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .bots
                .iter()
                .any(|b| b.id == remote_bot_raw_id && b.name == "Remote Ops Specialist v2"),
            "host-routed bot.update did not persist on remote-a"
        );

        let remote_mem_text = format!("Remote specialist memory seed={seed}");
        world.client_call(
            "bot.memory.update",
            json!({
                "host_id": "remote-a",
                "bot_id": remote_bot_id,
                "content": remote_mem_text,
            }),
            None,
        )?;
        let fetched_mem = world.client_call(
            "bot.memory.get",
            json!({
                "host_id": "remote-a",
                "bot_id": remote_bot_id,
            }),
            None,
        )?;
        ensure!(
            fetched_mem["memory"]["content"].as_str() == Some(remote_mem_text.as_str()),
            "host-routed bot.memory.get returned wrong content: {fetched_mem}"
        );

        let created_sched = world.client_call(
            "bot.schedule.create",
            json!({
                "host_id": "remote-a",
                "bot_id": remote_bot_id,
                "scope_id": GLOBAL_PROJECT_ID,
                "name": "Remote Specialist Cron",
                "cron": "0 4 * * *",
                "prompt": "Check remote-a health",
                "enabled": true,
            }),
            None,
        )?;
        let remote_sched_id = created_sched["schedule"]["id"]
            .as_str()
            .context("remote bot.schedule.create missing schedule.id")?
            .to_owned();
        let remote_sched_raw_id = canban_types::unqualified_entity_id(&remote_sched_id).to_owned();
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .bot_schedules
                .iter()
                .any(|s| s.id == remote_sched_raw_id && s.enabled)
                && !world
                    .server("local-server")
                    .unwrap()
                    .snapshot()?
                    .bot_schedules
                    .iter()
                    .any(|s| s.id == remote_sched_raw_id),
            "host-routed bot.schedule.create did not isolate to remote-a"
        );
        world.client_call(
            "bot.schedule.update",
            json!({
                "host_id": "remote-a",
                "id": remote_sched_id,
                "enabled": false,
            }),
            None,
        )?;
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .bot_schedules
                .iter()
                .any(|s| s.id == remote_sched_raw_id && !s.enabled),
            "host-routed bot.schedule.update did not disable schedule on remote-a"
        );
        world.client_call(
            "bot.schedule.delete",
            json!({
                "host_id": "remote-a",
                "id": remote_sched_id,
            }),
            None,
        )?;
        ensure!(
            !world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .bot_schedules
                .iter()
                .any(|s| s.id == remote_sched_raw_id),
            "host-routed bot.schedule.delete did not delete schedule on remote-a"
        );

        let remote_bot_msg = format!("Remote custom bot chat message seed={seed}");
        world.client_call(
            "chat.send",
            json!({
                "host_id": "remote-a",
                "thread_id": remote_bot_tid,
                "client_request_key": format!("mh-remote-bot-msg-{seed}"),
                "text": remote_bot_msg,
                "trigger_turn": false,
            }),
            None,
        )?;
        let remote_bot_msgs = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "remote-a", "thread_id": remote_bot_tid, "limit": 20 }),
            None,
        )?;
        ensure!(
            serde_json::to_string(&remote_bot_msgs)?.contains(&remote_bot_msg),
            "host-routed chat.send to remote bot thread did not land on remote-a: {remote_bot_msgs}"
        );

        // Also route `bot.update` and `chat.send` to `remote-a`'s colliding `main` bot/thread:
        // must update ONLY `remote-a` (leaving `local`'s `main` untouched) and promote `remote-a`'s
        // `main` bot into `primary` while `remote-b`'s idle `main` bot stays collapsed.
        let remote_a_main_tid_qual = qualify_host_id("remote-a", MAIN_THREAD_ID);
        let local_main_name_before = world
            .server("local-server")
            .unwrap()
            .snapshot()?
            .bots
            .iter()
            .find(|b| b.id == MAIN_BOT_ID)
            .map(|b| b.name.clone())
            .context("local main bot missing")?;
        world.client_call(
            "bot.update",
            json!({
                "host_id": "remote-a",
                "bot_id": qualify_host_id("remote-a", MAIN_BOT_ID),
                "name": "DevPC Main Ops",
            }),
            None,
        )?;
        let remote_a_main_msg = format!("Remote-a main bot message seed={seed}");
        world.client_call(
            "chat.send",
            json!({
                "host_id": "remote-a",
                "thread_id": remote_a_main_tid_qual,
                "client_request_key": format!("mh-remote-a-main-msg-{seed}"),
                "text": remote_a_main_msg,
                "trigger_turn": false,
            }),
            None,
        )?;
        ensure!(
            world
                .server("local-server")
                .unwrap()
                .snapshot()?
                .bots
                .iter()
                .find(|b| b.id == MAIN_BOT_ID)
                .is_some_and(|b| b.name == local_main_name_before),
            "remote-a main bot.update leaked onto local-server main bot"
        );
        let remote_a_main_msgs_check = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "remote-a", "thread_id": remote_a_main_tid_qual, "limit": 20 }),
            None,
        )?;
        let local_main_msgs_check = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "local", "thread_id": MAIN_THREAD_ID, "limit": 20 }),
            None,
        )?;
        ensure!(
            serde_json::to_string(&remote_a_main_msgs_check)?.contains(&remote_a_main_msg)
                && !serde_json::to_string(&local_main_msgs_check)?.contains(&remote_a_main_msg),
            "chat.send to qualified remote-a main thread misrouted"
        );
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            let hosts = w.client_host_summaries();
            let proj = ui_chat_state::collect_multihost_bots(&merged, &hosts, "");
            Ok(proj.primary.iter().any(|b| {
                b.host_id == "remote-a" && b.is_main && b.display_name == "DevPC Main Ops"
            }) && proj
                .other_host_bots
                .iter()
                .any(|b| b.host_id == "remote-b" && b.is_main))
        })?;
        world.hit("multihost_chief.host_routed_acp_runtimes_and_bot_ops");

        // 3. Cross-host direct `canban_dispatch_card` on `remote-a` via `MAIN_BOT_ID`.
        world.client_call(
            "bot.update",
            json!({
                "host_id": "remote-a",
                "bot_id": qualify_host_id("remote-a", MAIN_BOT_ID),
                "permission_mode": "auto",
            }),
            None,
        )?;
        let srv_a = world.server("remote-a").unwrap();
        let tok_a = srv_a.mcp_registry().issue_token(
            "sess-remote-a",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: Some(pid_a_raw.clone()),
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "kanban".into()],
                issued_at: srv_a.now_ms() as i64,
                expires_at: srv_a.now_ms() as i64 + 600_000,
            },
        )?;
        // [B-INTERNAL] Server-internal MCP tool invocation for `canban_dispatch_card`.
        let disp_a_resp = srv_a
            .mcp_call_in_process(
                &tok_a,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(1)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_dispatch_card",
                        "arguments": {
                            "project_id": pid_a_raw,
                            "title": "Cross-Host Dispatched Card",
                            "body": "Dispatched directly on remote-a via MAIN_BOT_ID.",
                        }
                    }),
                },
            )
            .context("canban_dispatch_card on remote-a")?;
        ensure!(
            disp_a_resp.error.is_none(),
            "canban_dispatch_card on remote-a failed: {disp_a_resp:?}"
        );
        let snap_a = world.server("remote-a").unwrap().snapshot()?;
        ensure!(
            snap_a
                .cards
                .iter()
                .any(|c| c.title == "Cross-Host Dispatched Card"),
            "dispatched card missing on remote-a"
        );
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged
                .cards
                .iter()
                .any(|c| c.title == "Cross-Host Dispatched Card"))
        })?;
        world.hit("multihost_chief.cross_host_dispatch_verified");

        // 3b. Verify `canban_list_hosts` and `canban_remote_call` end-to-end on `local-server`
        //     with a paired `remote-a` peer in `hosts.json` + real Noise_XX + zstd + yamux
        //     `PeerForwarder` over `turmoil::net::TcpStream` (`local-server` -> `remote-a:SIM_PORT`).
        {
            let local_srv = world.server("local-server").unwrap();
            let remote_a_srv = world.server("remote-a").unwrap();
            let remote_a_pubkey = remote_a_srv.server_pubkey();
            let peer_kp = world.ephemeral_keypair("peer-forwarder-local-to-remote-a")?;
            let peer_noise_rng = world.noise_rng("peer-forwarder-local-to-remote-a");
            remote_a_srv.authorize_device_pubkey("local-server-peer", &peer_kp.public_b64())?;
            let peer_addr = format!("remote-a:{SIM_PORT}");
            let paired_hosts = canban_types::HostsFile {
                hosts: vec![canban_types::SavedHost {
                    id: "remote-a".to_owned(),
                    name: "Remote A".to_owned(),
                    transport: canban_types::HostTransport::Tcp {
                        addr: peer_addr.clone(),
                        server_pubkey: Some(remote_a_pubkey.clone()),
                        tailscale_auth: false,
                    },
                    ssh_target: None,
                    server_id: None,
                    enabled: true,
                    added_at: 1,
                }],
            };
            std::fs::create_dir_all(local_srv.home.join("config"))?;
            std::fs::write(
                local_srv.home.join("config/hosts.json"),
                serde_json::to_vec_pretty(&paired_hosts)?,
            )?;

            // Dial `remote-a:SIM_PORT` from `local-server`'s Turmoil runtime over real
            // `turmoil::net::TcpStream` + Noise_XX + zstd + yamux.
            let local_rt = world.servers["local-server"]
                .rt_handle
                .lock()
                .unwrap()
                .clone()
                .context("local-server Tokio runtime handle missing")?;
            let (conn_tx, mut conn_rx) = tokio::sync::oneshot::channel();
            {
                let addr_dial = peer_addr.clone();
                let pk_dial = remote_a_pubkey.clone();
                let kp_dial = Arc::clone(&peer_kp);
                let rng_dial = Arc::clone(&peer_noise_rng);
                local_rt.spawn(async move {
                    let res = async {
                        let stream = turmoil::net::TcpStream::connect(addr_dial.as_str())
                            .await
                            .with_context(|| format!("turmoil peer connect {addr_dial}"))?;
                        let transport = ClientTransport::connect_stream_async(
                            stream,
                            addr_dial,
                            Some(pk_dial),
                            TcpAuthMode::Key,
                            "local-server-peer".into(),
                            kp_dial.as_ref(),
                            rng_dial.as_ref(),
                        )
                        .await?;
                        Ok::<_, anyhow::Error>(Arc::new(transport))
                    }
                    .await;
                    let _ = conn_tx.send(res);
                });
            }
            let conn_start = world.elapsed_ms();
            let peer_transport = loop {
                match conn_rx.try_recv() {
                    Ok(res) => break res?,
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                        if world.elapsed_ms().saturating_sub(conn_start) >= 15_000 {
                            bail!("timed out dialing peer transport local-server -> {peer_addr}");
                        }
                        world.step_once()?;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        bail!("peer transport connect task cancelled");
                    }
                }
            };

            // Synchronization primitives ensuring deterministic step count when driving
            // synchronous `PeerForwarder` over the simulated Turmoil network.
            let spawned_flag = Arc::new(AtomicBool::new(false));
            let reply_sent_flag = Arc::new(AtomicBool::new(false));
            let (stage_tx, stage_rx) = std::sync::mpsc::channel::<()>();

            {
                let peer_tx = Arc::clone(&peer_transport);
                let forward_rt = local_rt.clone();
                let spawned_cb = Arc::clone(&spawned_flag);
                let reply_sent_cb = Arc::clone(&reply_sent_flag);
                let stage_cb = stage_tx.clone();
                local_srv.set_peer_forwarder(Some(Arc::new(
                    move |peer, method, params, _req_key| {
                        ensure!(peer.id == "remote-a", "unexpected peer {}", peer.id);
                        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
                        let tx = Arc::clone(&peer_tx);
                        let m = method.to_owned();
                        let reply_flag = Arc::clone(&reply_sent_cb);
                        forward_rt.spawn(async move {
                            let res = tx.call_async(&m, &params).await;
                            let _ = reply_tx.send(res);
                            reply_flag.store(true, Ordering::SeqCst);
                        });
                        spawned_cb.store(true, Ordering::SeqCst);
                        let _ = stage_cb.send(());
                        reply_rx
                            .recv_timeout(Duration::from_secs(30))
                            .map_err(|e| anyhow::anyhow!("peer forward {method} timed out: {e}"))?
                    },
                )));
            }

            let tok_local = local_srv.mcp_registry().issue_token(
                "sess-local-main",
                McpTokenClaims {
                    actor_kind: McpActorKind::Bot,
                    bot_id: Some(MAIN_BOT_ID.to_owned()),
                    scope_id: None,
                    resource_ref: None,
                    source_trust: McpSourceTrust::TrustedOwner,
                    enabled_toolsets: vec!["core".into(), "cross_host".into()],
                    issued_at: local_srv.now_ms() as i64,
                    expires_at: local_srv.now_ms() as i64 + 600_000,
                },
            )?;
            // [B-INTERNAL] Server-internal MCP tool invocation for `canban_list_hosts`.
            let list_hosts_resp = local_srv
                .mcp_call_in_process(
                    &tok_local,
                    JsonRpcRequest {
                        jsonrpc: JSONRPC_VERSION.to_owned(),
                        id: Some(JsonRpcId::Number(101)),
                        method: "tools/call".to_owned(),
                        params: json!({ "name": "canban_list_hosts", "arguments": {} }),
                    },
                )
                .context("canban_list_hosts response missing")?;
            let list_hosts_text = list_hosts_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("canban_list_hosts text missing")?;
            ensure!(
                list_hosts_text.contains("remote-a"),
                "canban_list_hosts must include paired peer remote-a: {list_hosts_text}"
            );

            let wire_before = peer_transport
                .transport_wire_stats()
                .context("peer transport wire stats missing before forward")?;
            let (mcp_tx, mcp_rx) = std::sync::mpsc::channel();
            let srv_for_mcp = Arc::clone(&local_srv);
            let tok_for_mcp = tok_local.clone();
            let stage_done = stage_tx.clone();
            let mcp_join = std::thread::spawn(move || {
                // [B-INTERNAL] Server-internal MCP tool invocation whose `PeerForwarder`
                // traverses real `turmoil::net::TcpStream` + Noise_XX + zstd + yamux.
                let res = srv_for_mcp.mcp_call_in_process(
                    &tok_for_mcp,
                    JsonRpcRequest {
                        jsonrpc: JSONRPC_VERSION.to_owned(),
                        id: Some(JsonRpcId::Number(102)),
                        method: "tools/call".to_owned(),
                        params: json!({
                            "name": "canban_remote_call",
                            "arguments": {
                                "host_id": "remote-a",
                                "method": "bot.list",
                                "params": {},
                            }
                        }),
                    },
                );
                let _ = mcp_tx.send(res);
                let _ = stage_done.send(());
            });
            // Wait deterministically until `PeerForwarder` has queued the async RPC on `local_rt`
            // (or the MCP call returned early on error) before stepping `turmoil::Sim`.
            stage_rx
                .recv_timeout(Duration::from_secs(10))
                .context("waiting for PeerForwarder spawn barrier")?;
            let fwd_start = world.elapsed_ms();
            if spawned_flag.load(Ordering::SeqCst) {
                while !reply_sent_flag.load(Ordering::SeqCst) {
                    if world.elapsed_ms().saturating_sub(fwd_start) >= 15_000 {
                        bail!("timed out pumping turmoil peer forward to remote-a");
                    }
                    world.step_once()?;
                }
            }
            let remote_call_resp = mcp_rx
                .recv_timeout(Duration::from_secs(10))
                .context("canban_remote_call worker channel closed")?
                .context("canban_remote_call response missing")?;
            mcp_join
                .join()
                .map_err(|_| anyhow::anyhow!("canban_remote_call worker thread panicked"))?;

            let wire_after = peer_transport
                .transport_wire_stats()
                .context("peer transport wire stats missing after forward")?;
            ensure!(
                wire_after.wire_bytes > wire_before.wire_bytes
                    && wire_after.total_frames > wire_before.total_frames,
                "PeerForwarder must send/receive real Noise+yamux frames over turmoil TCP: before={wire_before:?} after={wire_after:?}"
            );

            let remote_call_text = remote_call_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("canban_remote_call text missing")?;
            let remote_call_val: Value = serde_json::from_str(remote_call_text)?;
            ensure!(
                remote_call_val.get("status").and_then(Value::as_str) != Some("pending_approval"),
                "canban_remote_call to an already-paired peer must execute directly without approval: {remote_call_text}"
            );
            ensure!(
                remote_call_text.contains(MAIN_BOT_ID),
                "canban_remote_call(bot.list) must return remote-a bots: {remote_call_text}"
            );
            local_srv.set_peer_forwarder(None);
        }

        // 4. Host disconnect (`host_offline == true`) & reconnect idempotency on `remote-b`.
        world.client_call(
            "bot.update",
            json!({
                "host_id": "remote-b",
                "bot_id": qualify_host_id("remote-b", MAIN_BOT_ID),
                "permission_mode": "auto",
            }),
            None,
        )?;
        let srv_b = world.server("remote-b").unwrap();
        let tok_b = srv_b.mcp_registry().issue_token(
            "sess-remote-b",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into()],
                issued_at: srv_b.now_ms() as i64,
                expires_at: srv_b.now_ms() as i64 + 600_000,
            },
        )?;
        // [B-INTERNAL] Server-internal MCP tool invocation for `canban_ask_user`.
        let ask_b_resp = srv_b
            .mcp_call_in_process(
                &tok_b,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(1)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_ask_user",
                        "arguments": {
                            "title": "Remote B Offline Check",
                            "body": "Must mark host_offline while remote-b is partitioned.",
                        }
                    }),
                },
            )
            .context("ask_user on remote-b")?;
        ensure!(ask_b_resp.error.is_none());

        let mut act_b_qual = String::new();
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            if let Some(a) = merged
                .pending_actions
                .iter()
                .find(|a| a.title == "Remote B Offline Check" && a.status.is_open())
            {
                act_b_qual = a.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;

        // Partition `ui-client` <-> `remote-b` and advance past the 45s heartbeat timeout.
        world.partition("ui-client", "remote-b");
        world.advance(Duration::from_secs(50))?;
        world.wait_until(15_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged
                .pending_actions
                .iter()
                .any(|a| a.id == act_b_qual && a.host_offline))
        })?;
        // Verify offline remote host's cached bot still surfaces with `host_offline == true`.
        {
            let merged = world.client_merged_snapshot()?;
            let hosts = world.client_host_summaries();
            let proj = ui_chat_state::collect_multihost_bots(&merged, &hosts, "");
            let rb_bot = proj
                .primary
                .iter()
                .chain(proj.other_host_bots.iter())
                .find(|b| b.host_id == "remote-b" && b.is_main)
                .context("cached remote-b main bot missing while remote-b is offline")?;
            ensure!(
                rb_bot.host_offline && rb_bot.primary,
                "offline remote-b main bot with open PendingAction must be primary with host_offline=true: {rb_bot:?}"
            );
        }
        world.hit("multihost_chief.host_offline_marked");

        // Heal partition -> `host_offline` clears and idempotent resolution succeeds.
        world.repair("ui-client", "remote-b");
        world.heal_and_quiesce(20_000)?;
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged
                .pending_actions
                .iter()
                .any(|a| a.id == act_b_qual && !a.host_offline))
        })?;
        {
            let merged = world.client_merged_snapshot()?;
            let hosts = world.client_host_summaries();
            let proj = ui_chat_state::collect_multihost_bots(&merged, &hosts, "");
            let rb_bot = proj
                .primary
                .iter()
                .chain(proj.other_host_bots.iter())
                .find(|b| b.host_id == "remote-b" && b.is_main)
                .context("remote-b main bot missing after heal")?;
            ensure!(
                !rb_bot.host_offline,
                "remote-b bot host_offline must clear after reconnect: {rb_bot:?}"
            );
        }

        let req_key_b = format!("mh-reconnect-idemp-{seed}");
        let res_b1 = world.client_call(
            "action.resolve",
            json!({
                "host_id": "remote-b",
                "action_id": act_b_qual,
                "resolution_request_key": req_key_b,
                "choice": "approve",
            }),
            None,
        )?;
        let res_b2 = world.client_call(
            "action.resolve",
            json!({
                "host_id": "remote-b",
                "action_id": act_b_qual,
                "resolution_request_key": req_key_b,
                "choice": "approve",
            }),
            None,
        )?;
        ensure!(
            res_b1["idempotent"].as_bool() == Some(false)
                && res_b2["idempotent"].as_bool() == Some(true),
            "expected first resolve idempotent=false and replay idempotent=true: r1={res_b1}, r2={res_b2}"
        );
        world.hit("multihost_chief.reconnect_idempotent_resolve");

        // 5. Crash & bounce `remote-a`: local & remote-b keep working independently, and when
        //    `remote-a` returns, all 3 hosts still have enabled autonomous `main` bots and
        //    `remote-a`'s specialist bot + messages survive intact.
        //    Also verify `MultiHostClient` routes local `MAIN_THREAD_ID` to `local` even when
        //    `active_project_id` is a qualified remote project (`pid_a_qual`).
        let local_main_msg = format!("Local autonomous main message seed={seed}");
        world.client_call(
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "client_request_key": format!("local-main-msg-{seed}"),
                "text": local_main_msg,
                "trigger_turn": false,
            }),
            Some(&pid_a_qual),
        )?;
        let local_main_msgs = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "local", "thread_id": MAIN_THREAD_ID, "limit": 20 }),
            None,
        )?;
        ensure!(
            local_main_msgs["messages"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|m| m.to_string().contains(&local_main_msg))),
            "chat.send to local MAIN_THREAD_ID with remote active_project_id must route to local: {local_main_msgs}"
        );
        let remote_a_main_msgs = world.client_call(
            "chat.messages.list",
            json!({ "host_id": "remote-a", "thread_id": remote_a_main_tid_qual, "limit": 20 }),
            None,
        )?;
        ensure!(
            !remote_a_main_msgs["messages"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|m| m.to_string().contains(&local_main_msg))),
            "chat.send to local MAIN_THREAD_ID must NOT misroute to remote-a: {remote_a_main_msgs}"
        );
        world.crash_server("remote-a")?;
        world.advance(Duration::from_millis(500))?;
        world.wait_until(15_000, |w| {
            Ok(w.client_host_summaries()
                .iter()
                .any(|s| s.id == "remote-a" && s.is_offline()))
        })?;
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(20_000)?;
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            let enabled_mains = merged
                .bots
                .iter()
                .filter(|b| canban_types::unqualified_entity_id(&b.id) == MAIN_BOT_ID && b.enabled)
                .count();
            let has_conv = merged.chat_threads.iter().any(|t| {
                canban_types::unqualified_entity_id(&t.id) == remote_a_thread_id_raw
                    && merged.entity_hosts.get(&t.id).map(String::as_str) == Some("remote-a")
            });
            Ok(enabled_mains == 3 && has_conv)
        })?;
        world.hit("multihost_chief.reconnect_autonomous_recovery");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
