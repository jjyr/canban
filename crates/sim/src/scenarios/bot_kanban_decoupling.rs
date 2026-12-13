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
use canban_types::GLOBAL_PROJECT_ID;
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
    let cfg = SimWorldConfig::desktop_default(seed, "bot_kanban_decoupling");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Assert ZERO Projects and ZERO Cards at start.
        let initial_snap = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            initial_snap.projects.is_empty() && initial_snap.cards.is_empty(),
            "bot_kanban_decoupling must start with zero projects and zero cards"
        );

        // 1. Verify unified custom `bot.create` (`builtin: false`) succeeds, project-scoped `bot.create`
        //    is still rejected, and `main` (`builtin: true`) cannot be deleted or disabled.
        let custom_created = world.server_call(
            "local-server",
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
        let retired_proj = world
            .server_call(
                "local-server",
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
        let _ = world
            .server_call(
                "local-server",
                "bot.delete",
                json!({ "bot_id": MAIN_BOT_ID }),
            )
            .expect_err("bot.delete on built-in main must be rejected");
        let _ = world
            .server_call(
                "local-server",
                "bot.update",
                json!({ "bot_id": MAIN_BOT_ID, "enabled": false }),
            )
            .expect_err("disabling built-in main must be rejected");
        world.server_call(
            "local-server",
            "bot.delete",
            json!({ "bot_id": custom_bot_id }),
        )?;

        let conv = world.server_call(
            "local-server",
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
        ensure!(
            conv["thread"]["bot_id"].as_str() == Some(MAIN_BOT_ID)
                && conv["thread"]["scope_id"].as_str() == Some(GLOBAL_PROJECT_ID),
            "General conversation must bind to MAIN_BOT_ID and __global__, got: {conv}"
        );

        // 2. Direct ACP chat turn on the cardless General Conversation.
        let acp = world.acp("local-server").unwrap();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Cardless general chat reply complete." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        let chat_send = world.client_call(
            "chat.send",
            json!({
                "thread_id": conv_thread,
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
                json!({ "thread_id": conv_thread, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == aid && m.status == ChatMessageStatus::Completed))
        })?;
        world.hit("bot_decoupling.cardless_chat_and_memory");

        // 3. Apply the cardless global workflow (`__global`) with `bot.post` + `bot.ask`
        //    (omitting `bot:` so all posts/asks route to `MAIN_THREAD_ID` without custom bots).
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

        // Trigger all 3 cardless global workflow rules via `schedule.trigger`.
        for rule_id in ["ask_default_rule", "ask_ontimeout_rule", "ask_expire_rule"] {
            world.server_call(
                "local-server",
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
            let snap = w.server("local-server").unwrap().snapshot()?;
            let open_asks = snap
                .pending_actions
                .iter()
                .filter(|a| a.kind == "bot_ask" && a.status.is_open())
                .count();
            Ok(open_asks == 3)
        })?;

        // Verify `MAIN_THREAD_ID` received `bot.post` ("Starting cardless triage") before pausing at `bot.ask`.
        let default_msgs = world.server_call(
            "local-server",
            "chat.messages.list",
            json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&default_msgs)?.contains("Starting cardless triage"),
            "expected bot.post message in MAIN_THREAD_ID"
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
                .scheduled_runs
                .iter()
                .filter(|r| r.state == "waiting_bot_ask")
                .count();
            Ok(open_asks == 0 && active_runs == 0)
        })?;

        // Verify all 3 timeout outcomes routed to `MAIN_THREAD_ID`!
        let after_main = world.server_call(
            "local-server",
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
        world.hit("bot_decoupling.zero_projects_and_cards");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
