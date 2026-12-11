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
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{BotScope, MAIN_BOT_ID, MAIN_THREAD_ID, bot_thread_id};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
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

pub fn run(seed: u64) -> Result<u64> {
    verify_sqlite_v30_migration(seed)?;

    let mut cfg = SimWorldConfig::desktop_default(seed, "multihost_chief_aggregation");
    cfg.remote_hosts = vec!["remote-a".into(), "remote-b".into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        world.hit("multihost_chief.sqlite_v30_migration_verified");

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

        // Retired `host.set_primary` compatibility RPC must remain a non-destructive no-op that
        // keeps `remote-a`'s `main` bot enabled.
        let retired_resp = world.server_call(
            "remote-a",
            "host.set_primary",
            json!({ "host_id": "local-server", "force": true }),
        )?;
        ensure!(
            retired_resp["retired"].as_bool() == Some(true)
                && retired_resp["is_primary"].as_bool() == Some(true),
            "expected retired host.set_primary compatibility response, got: {retired_resp}"
        );
        let remote_a_main =
            world.server_call("remote-a", "bot.get", json!({ "bot_id": MAIN_BOT_ID }))?;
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
        let remote_a_proj_bots = world.server_call(
            "remote-a",
            "bot.list",
            json!({ "scope": "project", "scope_id": pid_a_raw }),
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

        // Create a Specialist Bot on `remote-a` via `MultiHostClient` `host_id` routing.
        let remote_a_bot = world.client_call(
            "bot.create",
            json!({
                "host_id": "remote-a",
                "name": "Remote A Specialist",
                "slug": "remote-a-spec",
                "scope": "specialist",
                "scope_id": pid_a_raw,
                "permission_mode": "auto",
            }),
            None,
        )?;
        let remote_a_bot_id_raw = remote_a_bot["bot"]["id"]
            .as_str()
            .context("remote-a specialist bot missing")?
            .to_owned();
        let remote_a_bot_id_qual = canban_types::qualify_host_id("remote-a", &remote_a_bot_id_raw);
        let remote_a_thread_id_qual =
            canban_types::qualify_host_id("remote-a", &bot_thread_id(&remote_a_bot_id_raw));

        // Verify the bot landed on `remote-a` and NOT on `local-server`.
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .bots
                .iter()
                .any(|b| b.id == remote_a_bot_id_raw),
            "host-routed bot.create did not persist on remote-a"
        );
        ensure!(
            !world
                .server("local-server")
                .unwrap()
                .snapshot()?
                .bots
                .iter()
                .any(|b| b.id == remote_a_bot_id_raw),
            "remote-a bot must not leak onto local-server"
        );

        // Route `bot.memory.update`, `bot.memory.get`, and `chat.send` via `MultiHostClient` to `remote-a`.
        let routed_mem = format!("REMOTE-A-ROUTED-MEMORY-{seed}");
        world.client_call(
            "bot.memory.update",
            json!({ "bot_id": remote_a_bot_id_qual, "content": routed_mem }),
            None,
        )?;
        let mem_readback = world.client_call(
            "bot.memory.get",
            json!({ "bot_id": remote_a_bot_id_qual }),
            None,
        )?;
        ensure!(
            mem_readback["memory"]["content"].as_str() == Some(routed_mem.as_str()),
            "host-routed bot.memory.get mismatch: {mem_readback}"
        );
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
        let remote_a_msgs = world.server_call(
            "remote-a",
            "chat.messages.list",
            json!({ "thread_id": bot_thread_id(&remote_a_bot_id_raw), "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&remote_a_msgs)?.contains(&routed_msg_text),
            "host-routed chat.send did not land on remote-a: {remote_a_msgs}"
        );
        world.hit("multihost_chief.host_routed_bot_crud");

        // 3. Cross-host proposal & approval/dispatch on `remote-a`.
        let srv_a = world.server("remote-a").unwrap();
        let tok_a = srv_a.mcp_registry().issue_token(
            "sess-remote-a",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(remote_a_bot_id_raw.clone()),
                scope_id: Some(pid_a_raw.clone()),
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "kanban".into()],
                issued_at: srv_a.now_ms() as i64,
                expires_at: srv_a.now_ms() as i64 + 600_000,
            },
        )?;
        let prop_a_resp = srv_a
            .mcp_call_in_process(
                &tok_a,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(1)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_propose_card",
                        "arguments": {
                            "project_id": pid_a_raw,
                            "title": "Cross-Host Dispatched Card",
                            "body": "Proposed on remote-a, dispatched from client.",
                        }
                    }),
                },
            )
            .context("propose_card on remote-a")?;
        let prop_a_json: Value = serde_json::from_str(
            prop_a_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("propose_card text")?,
        )?;
        let act_a_raw = prop_a_json["action"]["id"]
            .as_str()
            .context("act_a id")?
            .to_owned();

        // Wait for the qualified remote action to appear in MultiHostClient's merged snapshot.
        let mut act_a_qual = String::new();
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            if let Some(a) = merged
                .pending_actions
                .iter()
                .find(|a| a.title.contains("Cross-Host Dispatched Card") && a.status.is_open())
            {
                act_a_qual = a.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;

        // Dispatch via `MultiHostClient` (routed to `remote-a`).
        let dispatch_a = world.client_call(
            "action.resolve",
            json!({
                "action_id": act_a_qual,
                "resolution_request_key": format!("mh-dispatch-{seed}"),
                "decision": "dispatch",
            }),
            Some(&pid_a_qual),
        )?;
        ensure!(
            dispatch_a["side_effect"]["dispatched"].as_bool() == Some(true),
            "expected cross-host dispatch to succeed, got: {dispatch_a}"
        );
        let snap_a = world.server("remote-a").unwrap().snapshot()?;
        ensure!(
            snap_a
                .cards
                .iter()
                .any(|c| c.title == "Cross-Host Dispatched Card"),
            "dispatched card missing on remote-a (act_a_raw={act_a_raw})"
        );
        world.hit("multihost_chief.cross_host_dispatch_verified");

        // 3b. Verify `canban_list_hosts` and `canban_remote_call` end-to-end on `local-server`
        //     with a paired `remote-a` peer in `hosts.json` + deterministic `PeerForwarder`.
        {
            let local_srv = world.server("local-server").unwrap();
            let remote_a_srv = world.server("remote-a").unwrap();
            let paired_hosts = canban_types::HostsFile {
                hosts: vec![canban_types::SavedHost {
                    id: "remote-a".to_owned(),
                    name: "Remote A".to_owned(),
                    transport: canban_types::HostTransport::Tcp {
                        addr: "10.0.0.2:7742".to_owned(),
                        server_pubkey: Some("sim-remote-a-pubkey".to_owned()),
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
            let remote_a_clone = remote_a_srv.clone();
            local_srv.set_peer_forwarder(Some(std::sync::Arc::new(
                move |peer, method, params, _req_key| {
                    ensure!(peer.id == "remote-a", "unexpected peer {}", peer.id);
                    remote_a_clone.call(method, params)
                },
            )));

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

            let remote_call_resp = local_srv
                .mcp_call_in_process(
                    &tok_local,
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
                )
                .context("canban_remote_call response missing")?;
            let remote_call_text = remote_call_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("canban_remote_call text missing")?;
            let remote_call_val: Value = serde_json::from_str(remote_call_text)?;
            let executed_text = if remote_call_val.get("status").and_then(Value::as_str)
                == Some("pending_approval")
            {
                let act_id = remote_call_val["action_id"]
                    .as_str()
                    .context("remote_call approval action_id missing")?;
                let resolved = local_srv.call(
                    "action.resolve",
                    json!({
                        "action_id": act_id,
                        "resolution_request_key": format!("mh-remote-call-{seed}"),
                        "decision": "approve",
                    }),
                )?;
                ensure!(
                    resolved["side_effect"]["executed"].as_bool() == Some(true),
                    "approving canban_remote_call must execute on paired peer: {resolved}"
                );
                resolved["side_effect"]["result"].to_string()
            } else {
                remote_call_text.to_owned()
            };
            ensure!(
                executed_text.contains(&remote_a_bot_id_raw),
                "canban_remote_call(bot.list) must return remote-a bots: {executed_text}"
            );
            local_srv.set_peer_forwarder(None);
        }

        // 4. Host disconnect (`host_offline == true`) & reconnect idempotency on `remote-b`.
        let remote_b_bot = world.client_call(
            "bot.create",
            json!({
                "host_id": "remote-b",
                "name": "Remote B Ops",
                "slug": "remote-b-ops",
                "scope": "specialist",
                "permission_mode": "auto",
                "enabled_toolsets": ["core"],
            }),
            None,
        )?;
        let remote_b_bot_id = remote_b_bot["bot"]["id"]
            .as_str()
            .context("remote-b bot id missing")?
            .to_owned();
        let srv_b = world.server("remote-b").unwrap();
        let tok_b = srv_b.mcp_registry().issue_token(
            "sess-remote-b",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(remote_b_bot_id),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into()],
                issued_at: srv_b.now_ms() as i64,
                expires_at: srv_b.now_ms() as i64 + 600_000,
            },
        )?;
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

        let act_b_raw = canban_types::unqualified_entity_id(&act_b_qual).to_owned();
        let req_key_b = format!("mh-reconnect-idemp-{seed}");
        let res_b1 = world.server_call(
            "remote-b",
            "action.resolve",
            json!({
                "action_id": act_b_raw,
                "resolution_request_key": req_key_b,
                "choice": "approve",
            }),
        )?;
        let res_b2 = world.server_call(
            "remote-b",
            "action.resolve",
            json!({
                "action_id": act_b_raw,
                "resolution_request_key": req_key_b,
                "choice": "approve",
            }),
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
        let local_main_msgs = world.server_call(
            "local-server",
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 20 }),
        )?;
        ensure!(
            local_main_msgs["messages"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|m| m.to_string().contains(&local_main_msg))),
            "chat.send to local MAIN_THREAD_ID with remote active_project_id must route to local: {local_main_msgs}"
        );
        let remote_a_main_msgs = world.server_call(
            "remote-a",
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 20 }),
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
            let has_spec = merged.bots.iter().any(|b| {
                canban_types::unqualified_entity_id(&b.id) == remote_a_bot_id_raw
                    && merged.entity_hosts.get(&b.id).map(String::as_str) == Some("remote-a")
            });
            Ok(enabled_mains == 3 && has_spec)
        })?;
        world.hit("multihost_chief.reconnect_autonomous_recovery");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
