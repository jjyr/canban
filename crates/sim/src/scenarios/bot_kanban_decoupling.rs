//! Named DST scenario: `bot_kanban_decoupling`.
//!
//! Proves complete decoupling between Bots/Chat/Workflows and Kanban Boards/Cards:
//! 1. Zero Projects and zero Cards exist for the entire lifetime of the scenario.
//! 2. Cardless Specialist Bot creation, `BotMemory` read/update, and live ACP chat turn.
//! 3. Cardless global `bot.post` + `bot.ask` Workflow YAML (schema 14) triggered by `bot.message`:
//!    - `default_choice` timeout across abrupt server crash/bounce (`waiting_bot_ask` -> restart ->
//!      auto-resolved with `default_choice` -> follow-up `bot.post`).
//!    - `on_timeout` step jump (`waiting_bot_ask` -> `fallback_post` `bot.post` -> `completed`).
//!    - Bare timeout expiration (`waiting_bot_ask` -> `PendingActionStatus::Expired` + run `failed`).
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{ChatMessage, ChatMessageStatus, PendingAction, PendingActionStatus};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use serde_json::json;

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

const CARDLESS_BOT_WORKFLOW_YAML: &str = r#"schema: 14
id: cardless-bot-ops
name: Cardless Bot Operations
scope: global
workspace:
  create_worktree: false
  sync_base: false
on:
  ask_default_rule:
    event: bot.message
    match:
      bot: ops-default
    start_at: post_intro
  ask_ontimeout_rule:
    event: bot.message
    match:
      bot: ops-ontimeout
    start_at: ask_ontimeout
  ask_expire_rule:
    event: bot.message
    match:
      bot: ops-expire
    start_at: ask_expire
steps:
  - id: post_intro
    uses: bot.post
    with:
      bot: ops-default
      title: Triage Started
      message: Starting cardless triage with zero Kanban boards.
    next: ask_default
  - id: ask_default
    uses: bot.ask
    with:
      bot: ops-default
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
      bot: ops-default
      title: Default Choice Applied
      message: Workflow continued after restart timeout with default_choice.
    next: done_step
  - id: ask_ontimeout
    uses: bot.ask
    with:
      bot: ops-ontimeout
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
      bot: ops-ontimeout
      title: Timeout Fallback Executed
      message: Transitioned cleanly via on_timeout branch.
    next: done_step
  - id: ask_expire
    uses: bot.ask
    with:
      bot: ops-expire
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
    let cfg = SimWorldConfig::desktop_default(seed, "bot_kanban_decoupling");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Assert ZERO Projects and ZERO Cards at start.
        let initial_snap = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            initial_snap.projects.is_empty() && initial_snap.cards.is_empty(),
            "bot_kanban_decoupling must start with zero projects and zero cards"
        );

        // 1. Create 3 cardless Specialist Bots (`ops-default`, `ops-ontimeout`, `ops-expire`).
        let mut bot_threads = std::collections::BTreeMap::new();
        let mut bot_ids = std::collections::BTreeMap::new();
        for (slug, name) in [
            ("ops-default", "Ops Default Bot"),
            ("ops-ontimeout", "Ops Timeout Bot"),
            ("ops-expire", "Ops Expire Bot"),
        ] {
            let res = world.server_call(
                "local-server",
                "bot.create",
                json!({
                    "name": name,
                    "slug": slug,
                    "scope": "specialist",
                    "role_instruction": format!("Cardless specialist {slug}"),
                }),
            )?;
            let bid = res["bot"]["id"].as_str().context("bot id")?.to_owned();
            let tid = res["thread"]["id"]
                .as_str()
                .context("thread id")?
                .to_owned();
            bot_ids.insert(slug.to_owned(), bid);
            bot_threads.insert(slug.to_owned(), tid);
        }

        // 2. Cardless BotMemory update + direct ACP chat turn on `ops-default`.
        let ops_default_id = bot_ids["ops-default"].clone();
        let ops_default_thread = bot_threads["ops-default"].clone();
        let mem_update = world.server_call(
            "local-server",
            "bot.memory.update",
            json!({
                "bot_id": ops_default_id,
                "content": format!("Cardless memory seed={seed}"),
            }),
        )?;
        let expected_mem = format!("Cardless memory seed={seed}");
        ensure!(mem_update["memory"]["content"].as_str() == Some(expected_mem.as_str()));

        let acp = world.acp("local-server").unwrap();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Cardless specialist chat reply complete." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let chat_send = world.client_call(
            "chat.send",
            json!({
                "thread_id": ops_default_thread,
                "client_request_key": format!("cardless-chat-{seed}"),
                "text": "Check system status without any board",
            }),
            None,
        )?;
        let aid = chat_send["assistant_message_id"]
            .as_str()
            .context("assistant_message_id missing")?
            .to_owned();
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": ops_default_thread, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == aid && m.status == ChatMessageStatus::Completed))
        })?;
        world.hit("bot_decoupling.cardless_chat_and_memory");

        // 3. Apply the cardless global workflow (`__global`) with `bot.post` + `bot.ask`.
        let sources = world.server_call(
            "local-server",
            "workflow.sources",
            json!({ "project_id": "__global" }),
        )?;
        let rev = sources["revision"].clone();
        world.server_call(
            "local-server",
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

        // Allow Chief to auto-dispatch trusted `canban_route_to_bot` messages in this scenario.
        world.server_call(
            "local-server",
            "bot.update",
            json!({
                "bot_id": canban_bots::CHIEF_BOT_ID,
                "permission_policy": {
                    "read": "auto_approve",
                    "memory": "auto_approve",
                    "dispatch": "auto_approve",
                    "decision": "require_approval",
                    "config": "require_approval",
                }
            }),
        )?;

        // Issue a trusted MCP token for `* Chief` so we can route `bot.message` events to each bot.
        let srv = world.server("local-server").unwrap();
        let now_ms = srv.now_ms() as i64;
        let chief_token = srv.mcp_registry().issue_token(
            "sess-chief-decouple",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(canban_bots::CHIEF_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "bot_routing".into()],
                issued_at: now_ms,
                expires_at: now_ms + 600_000,
            },
        )?;

        // Trigger all 3 cardless workflow rules by routing trusted `bot.message` events.
        for (idx, slug) in ["ops-default", "ops-ontimeout", "ops-expire"]
            .iter()
            .enumerate()
        {
            let req = JsonRpcRequest {
                jsonrpc: JSONRPC_VERSION.to_owned(),
                id: Some(JsonRpcId::Number((idx + 1) as i64)),
                method: "tools/call".to_owned(),
                params: json!({
                    "name": "canban_route_to_bot",
                    "arguments": {
                        "target": slug,
                        "message": format!("Trigger cardless workflow for {slug}"),
                    }
                }),
            };
            let resp = srv
                .mcp_call_in_process(&chief_token, req)
                .context("expected route_to_bot response")?;
            ensure!(
                resp.error.is_none(),
                "trusted route_to_bot failed for {slug}: {resp:?}"
            );
        }

        // Wait until all 3 cardless workflows enter `waiting_bot_ask` and create open `bot_ask` actions.
        world.wait_until(10_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            let open_asks = snap
                .pending_actions
                .iter()
                .filter(|a| a.kind == "bot_ask" && a.status.is_open())
                .count();
            Ok(open_asks == 3)
        })?;

        // Verify `ops-default` received its `bot.post` ("Triage Started") before pausing at `bot.ask`.
        let default_msgs = world.server_call(
            "local-server",
            "chat.messages.list",
            json!({ "thread_id": bot_threads["ops-default"], "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&default_msgs)?.contains("Starting cardless triage"),
            "expected bot.post message in ops-default thread"
        );
        world.hit("bot_decoupling.cardless_bot_post_and_ask_entered");
        oracle.check_step_invariants(world)?;

        // 4. Advance virtual clock past the 5s `timeout_seconds` across an abrupt server crash & bounce!
        world.crash_server("local-server")?;
        world.advance(Duration::from_secs(7))?;
        world.bounce_server("local-server")?;

        // On restart, the timer pump MUST immediately process all 3 overdue `waiting_bot_ask` runs.
        world.wait_until(10_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            let open_asks = snap
                .pending_actions
                .iter()
                .filter(|a| a.kind == "bot_ask" && a.status.is_open())
                .count();
            let active_runs = snap
                .workflow_runs
                .iter()
                .filter(|r| r.state == "waiting_bot_ask")
                .count();
            Ok(open_asks == 0 && active_runs == 0)
        })?;

        // Verify all 3 timeout outcomes!
        let after_default = world.server_call(
            "local-server",
            "chat.messages.list",
            json!({ "thread_id": bot_threads["ops-default"], "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&after_default)?.contains("Default Choice Applied"),
            "expected default_choice branch to run post_after_default after restart"
        );
        world.hit("bot_decoupling.bot_ask_default_choice_across_restart");

        let after_ontimeout = world.server_call(
            "local-server",
            "chat.messages.list",
            json!({ "thread_id": bot_threads["ops-ontimeout"], "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&after_ontimeout)?.contains("Timeout Fallback Executed"),
            "expected on_timeout branch to run post_timeout_fallback"
        );
        world.hit("bot_decoupling.bot_ask_on_timeout_branch");

        let all_actions: Vec<PendingAction> = serde_json::from_value(
            world.server_call("local-server", "action.list", json!({ "limit": 100 }))?["actions"]
                .clone(),
        )?;
        ensure!(
            all_actions
                .iter()
                .any(|a| a.title == "Unanswered expiry check"
                    && a.status == PendingActionStatus::Expired),
            "expected bare bot.ask action to transition to Expired"
        );
        let final_snap = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            final_snap
                .workflow_runs
                .iter()
                .any(|r| r.card_id.is_none() && r.state == "failed"),
            "expected bare bot.ask workflow run to fail cleanly on expiry"
        );
        world.hit("bot_decoupling.bot_ask_expired_cleanly");

        // Final check: STILL ZERO Projects and ZERO Cards!
        ensure!(
            final_snap.projects.is_empty() && final_snap.cards.is_empty(),
            "bot_kanban_decoupling must finish with zero projects and zero cards (projects={}, cards={})",
            final_snap.projects.len(),
            final_snap.cards.len()
        );
        world.hit("bot_decoupling.zero_projects_and_cards");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
