//! Named DST scenario: `bot_kanban_decoupling`.
//!
//! Proves complete decoupling between Bot/Conversations/Workflows and Kanban Boards/Cards:
//! 1. Zero Projects and zero Cards exist for the entire lifetime of the scenario.
//! 2. Retired `bot.create` is rejected; General (`__global__`) Conversation + live ACP chat turn
//!    works cleanly without any Project or Card.
//! 3. Cardless global `bot.post` + `bot.ask` Workflow YAML (schema 14) with omitted `bot:`
//!    routes cleanly to `MAIN_THREAD_ID` without custom bots:
//!    - `default_choice` timeout across abrupt server crash/bounce (`waiting_bot_ask` -> restart ->
//!      auto-resolved with `default_choice` -> follow-up `bot.post`).
//!    - `on_timeout` step jump (`waiting_bot_ask` -> `fallback_post` `bot.post` -> `completed`).
//!    - Bare timeout expiration (`waiting_bot_ask` -> `PendingActionStatus::Expired` + run `failed`).
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{
    ChatMessage, ChatMessageStatus, MAIN_BOT_ID, MAIN_THREAD_ID, PendingAction, PendingActionStatus,
};
use canban_types::{GLOBAL_PROJECT_ID, unqualified_entity_id};
use serde_json::{Value, json};

use crate::{
    acp_fake::SimAcpScriptedTurn,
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

const CARDLESS_BOT_WORKFLOW_YAML: &str = r#"schema: 14
id: cardless-bot-ops
name: Cardless Bot Operations
scope: global
workspace:
  create_worktree: false
  sync_base: false
on:
  ask_default_rule:
    event: schedule
    cron: "0 3 * * *"
    start_at: post_intro
  ask_ontimeout_rule:
    event: schedule
    cron: "0 4 * * *"
    start_at: ask_ontimeout
  ask_expire_rule:
    event: schedule
    cron: "0 5 * * *"
    start_at: ask_expire
steps:
  - id: post_intro
    uses: bot.post
    with:
      title: Triage Started
      message: Starting cardless triage with zero Kanban boards.
    next: ask_default
  - id: ask_default
    uses: bot.ask
    with:
      title: Proceed with default?
      message: Confirm rollout or wait for default_choice timeout.
      timeout_seconds: 5
      default_choice: proceed
      options:
        - id: proceed
          label: Proceed
        - id: abort
          label: Abort
    next: post_after_default
  - id: post_after_default
    uses: bot.post
    with:
      title: Default Choice Applied
      message: Workflow continued after restart timeout with default_choice.
    next: done_step
  - id: ask_ontimeout
    uses: bot.ask
    with:
      title: Escalate on timeout?
      message: Will jump to on_timeout fallback step if unanswered.
      timeout_seconds: 5
      on_timeout: post_timeout_fallback
      options:
        - id: ack
          label: Acknowledge
    next: done_step
  - id: post_timeout_fallback
    uses: bot.post
    with:
      title: Timeout Fallback Executed
      message: Transitioned cleanly via on_timeout branch.
    next: done_step
  - id: ask_expire
    uses: bot.ask
    with:
      title: Unanswered expiry check
      message: No default_choice or on_timeout; must expire cleanly.
      timeout_seconds: 5
      options:
        - id: confirm
          label: Confirm
    next: done_step
  - id: done_step
    uses: complete
"#;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "bot_kanban_decoupling");
    cfg.remote_hosts = vec![REMOTE_HOST.into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        wait_remote_connected(world)?;

        // Assert ZERO Projects and ZERO Cards at start (both server DB and client snapshot).
        // [B-ORACLE] authoritative server state check
        let initial_snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
        ensure!(
            initial_snap.projects.is_empty() && initial_snap.cards.is_empty(),
            "bot_kanban_decoupling must start with zero projects and zero cards"
        );
        let initial_client_snap = world.client_merged_snapshot()?;
        ensure!(
            initial_client_snap.projects.is_empty() && initial_client_snap.cards.is_empty(),
            "client merged snapshot must start with zero projects and zero cards"
        );

        // 1. Verify unified custom `bot.create` (`builtin: false`) succeeds, project-scoped `bot.create`
        //    is still rejected, and `main` (`builtin: true`) cannot be deleted or disabled.
        let custom_created = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Decoupled Specialist",
                "slug": "decoupled-specialist",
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
        let retired_proj = remote_call(
            world,
            "bot.create",
            json!({
                "name": "Retired Project Bot",
                "scope": "project",
                "scope_id": "proj-retired",
            }),
        )
        .expect_err("bot.create with scope=project must be rejected");
        ensure!(
            retired_proj.to_string().contains("retired"),
            "bot.create(scope=project) must return retired error, got: {retired_proj:#}"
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

        // Configure MAIN_BOT_ID with sentinel instruction/memory and `strict` policy to prove
        // bot-less conversations do NOT inherit MAIN_BOT_ID's identity, memory, or strict policy.
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": MAIN_BOT_ID,
                "role_instruction": "SENTINEL_MAIN_BOT_ROLE_DO_NOT_LEAK",
                "permission_mode": "strict",
            }),
        )?;
        remote_call(
            world,
            "bot.memory.update",
            json!({
                "bot_id": MAIN_BOT_ID,
                "content": "SENTINEL_MAIN_BOT_MEMORY_DO_NOT_LEAK",
            }),
        )?;

        let conv = remote_call(
            world,
            "chat.thread.create",
            json!({
                "scope_id": GLOBAL_PROJECT_ID,
                "title": "Cardless General Chat",
            }),
        )?;
        let conv_thread = conv["thread"]["id"]
            .as_str()
            .context("conversation thread id")?
            .to_owned();
        let raw_conv_thread = unqualified_entity_id(&conv_thread).to_owned();
        ensure!(
            conv["thread"]["bot_id"].is_null()
                && conv["thread"]["scope_id"].as_str() == Some(GLOBAL_PROJECT_ID),
            "General conversation must NOT bind to MAIN_BOT_ID (bot_id=null) and must keep scope __global__, got: {conv}"
        );

        // 2. Direct ACP chat turn on the cardless General Conversation.
        // [B-SETUP] attach scripted ACP turn on simulated remote server
        let acp = world.acp(REMOTE_HOST).unwrap();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Cardless general chat reply complete." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let chat_send = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": conv_thread,
                "client_request_key": format!("cardless-chat-{seed}"),
                "text": "Check system status without any board",
            }),
        )?;
        let aid = chat_send["assistant_message_id"]
            .as_str()
            .context("assistant_message_id missing")?
            .to_owned();
        let raw_aid = unqualified_entity_id(&aid).to_owned();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] wait for server DB turn completion before fetching via client RPC
            let srv = w.server(REMOTE_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": raw_conv_thread, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_aid && m.status == ChatMessageStatus::Completed))
        })?;
        // Verify client observes completed reply over Noise_XX + zstd + yamux network transit.
        let net_list = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": conv_thread, "limit": 50 }),
        )?;
        let net_msgs: Vec<ChatMessage> = serde_json::from_value(net_list["messages"].clone())?;
        ensure!(
            net_msgs.iter().any(|m| {
                unqualified_entity_id(&m.id) == raw_aid
                    && m.status == ChatMessageStatus::Completed
                    && m.sender_id == "agent"
            }),
            "client must observe completed cardless assistant message with sender_id='agent' over network"
        );

        // Verify conversation ACP session did NOT leak MAIN_BOT_ID identity/memory,
        // exposes `cross_host` without `schedule`, and evaluates Dispatch under `Balanced`
        // (not MAIN_BOT_ID's `Strict` policy).
        let (conv_prompt_blob, conv_mcp_token) = {
            let state = acp.state().lock().unwrap();
            let sess = state
                .sessions
                .values()
                .find(|s| {
                    s.prompt_history
                        .iter()
                        .any(|p| p.contains("Check system status without any board"))
                })
                .context("conversation ACP session not found")?;
            let blob = format!(
                "{}\n{}",
                serde_json::to_string(&sess.meta).unwrap_or_default(),
                sess.prompt_history.join("\n")
            );
            let token = sess
                .mcp_servers
                .iter()
                .flat_map(|srv| srv.env.iter())
                .find(|env| env.name == "CANBAN_MCP_TOKEN")
                .map(|env| env.value.clone())
                .context("CANBAN_MCP_TOKEN missing in conversation ACP session")?;
            (blob, token)
        };
        ensure!(
            !conv_prompt_blob.contains("SENTINEL_MAIN_BOT_ROLE_DO_NOT_LEAK")
                && !conv_prompt_blob.contains("SENTINEL_MAIN_BOT_MEMORY_DO_NOT_LEAK"),
            "bot-less conversation must NOT inject MAIN_BOT_ID role_instruction or memory, got:\n{conv_prompt_blob}"
        );
        {
            let srv = world.server(REMOTE_HOST).unwrap();
            let claims = srv
                .mcp_registry()
                .verify(&conv_mcp_token)
                .map_err(|e| anyhow::anyhow!("conv MCP token verification failed: {e:?}"))?;
            ensure!(
                claims.bot_id.is_none(),
                "bot-less conversation MCP token must have bot_id=None, got: {:?}",
                claims.bot_id
            );
            let list_resp = srv
                .mcp_call_in_process(
                    &conv_mcp_token,
                    canban_mcp::JsonRpcRequest {
                        jsonrpc: "2.0".to_owned(),
                        id: Some(canban_mcp::JsonRpcId::Number(901)),
                        method: "tools/list".to_owned(),
                        params: json!({}),
                    },
                )
                .context("tools/list response missing")?;
            let tool_names: Vec<&str> = list_resp
                .result
                .as_ref()
                .and_then(|r| r.get("tools"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| t.get("name").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            ensure!(
                tool_names.contains(&"canban_list_hosts")
                    && tool_names.contains(&"canban_create_task")
                    && !tool_names.contains(&"canban_bot_schedule_create"),
                "conversation MCP tools/list must include cross_host+kanban and exclude bot schedule tools, got: {tool_names:?}"
            );
            // Dispatch tool (`canban_post_message`) must auto-approve under TrustedOwner Balanced
            // fallback even though MAIN_BOT_ID is configured as Strict.
            let post_resp = srv
                .mcp_call_in_process(
                    &conv_mcp_token,
                    canban_mcp::JsonRpcRequest {
                        jsonrpc: "2.0".to_owned(),
                        id: Some(canban_mcp::JsonRpcId::Number(902)),
                        method: "tools/call".to_owned(),
                        params: json!({
                            "name": "canban_post_message",
                            "arguments": {
                                "thread_id": raw_conv_thread,
                                "text": "Balanced dispatch check from bot-less conversation",
                            },
                        }),
                    },
                )
                .context("canban_post_message response missing")?;
            let post_text = post_resp
                .result
                .as_ref()
                .and_then(|r| r.get("content"))
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let post_val: Value =
                serde_json::from_str(post_text).unwrap_or_else(|_| json!({ "raw": post_text }));
            ensure!(
                post_val.get("status").and_then(Value::as_str) != Some("pending_approval")
                    && post_resp.error.is_none(),
                "bot-less TrustedOwner conversation must auto-approve Dispatch under Balanced even when MAIN_BOT_ID is Strict, got: {post_resp:?}"
            );
        }
        // Restore MAIN_BOT_ID to Auto for subsequent cardless workflow steps.
        remote_call(
            world,
            "bot.update",
            json!({
                "bot_id": MAIN_BOT_ID,
                "permission_mode": "auto",
            }),
        )?;

        // Verify SQLite v39 -> v40 migration detaches `bot_id='main'` from legacy conversations
        // and migrates legacy `"You are Mentat,..."` instruction without clobbering custom ones.
        {
            let mig_dir = tempfile::tempdir()?;
            drop(canban_storage::Store::open(mig_dir.path())?);
            canban_storage::migrations::migrate(mig_dir.path(), 39)?;
            let conn = rusqlite::Connection::open(mig_dir.path().join("canban.sqlite"))?;
            conn.execute(
                "INSERT OR REPLACE INTO bots (id, slug, name, scope, scope_id, profile_id, acp_agent, model, mode, role_instruction, enabled_toolsets_json, permission_policy_json, briefing_schedule_json, external_bindings_json, enabled, builtin, created_at, updated_at)
                 VALUES ('main', 'main', 'Bot', 'global', NULL, 'agy', 'agy', NULL, NULL, 'You are Mentat, the user''s global engineering assistant.', '[]', '{}', NULL, '{}', 1, 1, 1, 1)",
                [],
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO bots (id, slug, name, scope, scope_id, profile_id, acp_agent, model, mode, role_instruction, enabled_toolsets_json, permission_policy_json, briefing_schedule_json, external_bindings_json, enabled, builtin, created_at, updated_at)
                 VALUES ('custom-1', 'custom-1', 'Custom', 'global', NULL, 'agy', 'agy', NULL, NULL, 'Custom instruction stays', '[]', '{}', NULL, '{}', 1, 0, 1, 1)",
                [],
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO chat_threads (id, owner_kind, owner_id, scope_id, bot_id, title, pinned, last_message_at, last_sequence, archived, created_at)
                 VALUES ('thread:conv-legacy', 'conversation', 'conv-legacy', '__global__', 'main', 'Legacy Conv', 0, 1, 0, 0, 1)",
                [],
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO chat_threads (id, owner_kind, owner_id, scope_id, bot_id, title, pinned, last_message_at, last_sequence, archived, created_at)
                 VALUES ('thread:bot:main', 'bot', 'main', NULL, 'main', 'Bot', 1, 1, 0, 0, 1)",
                [],
            )?;
            drop(conn);
            canban_storage::migrations::migrate(
                mig_dir.path(),
                canban_storage::migrations::CURRENT,
            )?;
            let conn = rusqlite::Connection::open(mig_dir.path().join("canban.sqlite"))?;
            let conv_bot: Option<String> = conn.query_row(
                "SELECT bot_id FROM chat_threads WHERE id = 'thread:conv-legacy'",
                [],
                |r| r.get(0),
            )?;
            let main_thread_bot: Option<String> = conn.query_row(
                "SELECT bot_id FROM chat_threads WHERE id = 'thread:bot:main'",
                [],
                |r| r.get(0),
            )?;
            let main_role: String = conn.query_row(
                "SELECT role_instruction FROM bots WHERE id = 'main'",
                [],
                |r| r.get(0),
            )?;
            let custom_role: String = conn.query_row(
                "SELECT role_instruction FROM bots WHERE id = 'custom-1'",
                [],
                |r| r.get(0),
            )?;
            ensure!(
                conv_bot.is_none()
                    && main_thread_bot.as_deref() == Some("main")
                    && main_role == canban_bots::DEFAULT_MAIN_ROLE_INSTRUCTION
                    && custom_role == "Custom instruction stays",
                "v40 migration mismatch: conv_bot={conv_bot:?} main_thread_bot={main_thread_bot:?} main_role={main_role:?} custom_role={custom_role:?}"
            );
        }
        world.hit("bot_decoupling.cardless_chat_and_memory");

        // 3. Apply the cardless global workflow (`__global`) with `bot.post` + `bot.ask`
        //    (omitting `bot:` so all posts/asks route to `MAIN_THREAD_ID` without custom bots).
        let sources = remote_call(
            world,
            "workflow.sources",
            json!({ "project_id": "__global" }),
        )?;
        let rev = sources["revision"].clone();
        remote_call(
            world,
            "workflow.apply",
            json!({
                "project_id": "__global",
                "revision": rev,
                "sources": [{
                    "filename": "cardless-bot-ops.yaml",
                    "source": CARDLESS_BOT_WORKFLOW_YAML,
                }],
            }),
        )?;

        // Trigger all 3 cardless global workflow rules via `schedule.trigger`.
        for rule_id in ["ask_default_rule", "ask_ontimeout_rule", "ask_expire_rule"] {
            remote_call(
                world,
                "schedule.trigger",
                json!({
                    "project_id": "__global",
                    "workflow_id": "cardless-bot-ops",
                    "rule_id": rule_id,
                }),
            )?;
        }

        // Wait until all 3 cardless workflows enter `waiting_bot_ask` and create open `bot_ask` actions.
        world.wait_until(10_000, |w| {
            // [B-ORACLE] server DB convergence for 3 open bot_ask actions
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            let open_asks = snap
                .pending_actions
                .iter()
                .filter(|a| a.kind == "bot_ask" && a.status.is_open())
                .count();
            Ok(open_asks == 3)
        })?;
        world.wait_until(10_000, |w| {
            let snap = w.client_merged_snapshot()?;
            let open_asks = snap
                .pending_actions
                .iter()
                .filter(|a| a.kind == "bot_ask" && a.status.is_open())
                .count();
            Ok(open_asks == 3)
        })?;

        // Verify `MAIN_THREAD_ID` received `bot.post` ("Starting cardless triage") before pausing at `bot.ask`.
        let default_msgs = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&default_msgs)?.contains("Starting cardless triage"),
            "expected bot.post message in MAIN_THREAD_ID"
        );
        world.hit("bot_decoupling.cardless_bot_post_and_ask_entered");
        oracle.check_step_invariants(world)?;

        // 4. Advance virtual clock past the 5s `timeout_seconds` across an abrupt remote server crash & bounce!
        world.crash_server(REMOTE_HOST)?;
        world.advance(Duration::from_secs(7))?;
        world.bounce_server(REMOTE_HOST)?;
        world.client_clear_retry_backoff(REMOTE_HOST)?;
        world.client_reconnect(Some(REMOTE_HOST))?;
        wait_remote_connected(world)?;

        // On restart, the timer pump MUST immediately process all 3 overdue `waiting_bot_ask` runs.
        world.wait_until(10_000, |w| {
            // [B-ORACLE] server DB convergence after remote restart
            let snap = w.server(REMOTE_HOST).unwrap().snapshot()?;
            let open_asks = snap
                .pending_actions
                .iter()
                .filter(|a| a.kind == "bot_ask" && a.status.is_open())
                .count();
            let active_runs = snap
                .scheduled_runs
                .iter()
                .filter(|r| r.state == "waiting_bot_ask")
                .count();
            Ok(open_asks == 0 && active_runs == 0)
        })?;

        // Verify all 3 timeout outcomes routed to `MAIN_THREAD_ID` over real network RPC!
        let after_main = remote_call(
            world,
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 100 }),
        )?;
        let after_main_str = serde_json::to_string(&after_main)?;
        ensure!(
            after_main_str.contains("Default Choice Applied"),
            "expected default_choice branch to run post_after_default after restart"
        );
        world.hit("bot_decoupling.bot_ask_default_choice_across_restart");

        ensure!(
            after_main_str.contains("Timeout Fallback Executed"),
            "expected on_timeout branch to run post_timeout_fallback"
        );
        world.hit("bot_decoupling.bot_ask_on_timeout_branch");

        let all_actions: Vec<PendingAction> = serde_json::from_value(
            remote_call(world, "action.list", json!({ "limit": 100 }))?["actions"].clone(),
        )?;
        ensure!(
            all_actions
                .iter()
                .any(|a| a.title == "Unanswered expiry check"
                    && a.status == PendingActionStatus::Expired),
            "expected bare bot.ask action to transition to Expired"
        );
        // [B-ORACLE] authoritative server snapshot check + client merged snapshot check
        let final_snap = world.server(REMOTE_HOST).unwrap().snapshot()?;
        ensure!(
            final_snap
                .scheduled_runs
                .iter()
                .any(|r| r.card_id.is_none() && r.state == "failed"),
            "expected bare bot.ask scheduled run to fail cleanly on expiry"
        );
        world.hit("bot_decoupling.bot_ask_expired_cleanly");
        world.hit("workflow.bot_post_ask_main_thread_without_custom_bots");

        // Final check: STILL ZERO Projects and ZERO Cards!
        ensure!(
            final_snap.projects.is_empty() && final_snap.cards.is_empty(),
            "bot_kanban_decoupling must finish with zero projects and zero cards (projects={}, cards={})",
            final_snap.projects.len(),
            final_snap.cards.len()
        );
        let final_client_snap = world.client_merged_snapshot()?;
        ensure!(
            final_client_snap.projects.is_empty() && final_client_snap.cards.is_empty(),
            "client merged snapshot must finish with zero projects and zero cards"
        );
        world.hit("bot_decoupling.zero_projects_and_cards");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
