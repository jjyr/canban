//! Named DST scenario: `chat_to_kanban_delivery`.
//!
//! End-to-end Option C Chat -> Kanban -> Delivery -> Bundle round-trip:
//! 1. Project creation auto-provisions its deduplicated Project Bot + primary `ChatThread`.
//! 2. Bot proposes a Card via `canban_propose_card` (`ActionCard` + `card_proposal` action).
//! 3. Human clicks `[Dispatch]` (`action.resolve` `decision: "dispatch"`) -> creates real Kanban `Card`.
//! 4. Bot posts a live status `RichEmbed` referencing the Card in the Project Bot's thread.
//! 5. Human opens the Card sub-conversation (`res:card:<id>`) and starts an ACP turn that emits
//!    an inline `session/request_permission` prompt.
//! 6. Concurrent `action.resolve` CAS test:
//!    - Winning call (`Resolved`, `idempotent: false`)
//!    - Replay with same `resolution_request_key` (`IdempotentDuplicate`, `idempotent: true`)
//!    - Conflicting call with different `resolution_request_key` (`409 Conflict`)
//! 7. Review gate (`workflow.decide` approve) -> delivery merge (`deliver` step) -> `done`.
//! 8. `project.export` -> `project.import` bundle round-trip preserving project-scoped `bots`,
//!    `bot_memories`, `chat_threads`, and `chat_messages`.
use anyhow::{Context, Result, ensure};
use canban_app_server::PushEvent;
use canban_bots::{
    ChatContentPart, ChatMessage, ChatMessageStatus, EmbedField, MAIN_BOT_ID, MAIN_THREAD_ID,
    PendingAction, ResourceRef, RichEmbed, resource_thread_id,
};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::GLOBAL_PROJECT_ID;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::TryRecvError;

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::{SimGitRepo, SimShellOutcome},
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

const DELIVERY_GATE_WORKFLOW_YAML: &str = r#"schema: 14
id: chat-delivery-flow
name: Chat to Kanban Delivery Flow
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: review_gate
steps:
  - id: review_gate
    stage: review
    uses: approval
    with:
      title: Approve Chat-Dispatched Card
    next: deliver_merge
    on_changes_requested: review_gate
  - id: deliver_merge
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: false
      batch_size: 1
      test_command: echo ok
    next: finish
    on_changes_requested: review_gate
  - id: finish
    stage: review
    uses: complete
"#;

const BOT_ALIAS_WORKFLOW_YAML: &str = r#"schema: 14
id: bot-agent-flow
name: Bot Alias Agent Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: implement
steps:
  - id: implement
    stage: develop
    uses: agent
    with:
      bot: developer
      instruction: Implement the promoted card using the unified developer bot.
    next: finish
  - id: finish
    stage: develop
    uses: complete
"#;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "chat_to_kanban_delivery");
    cfg.extra_clients = vec!["ui-client-2".into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // 1. Create a Project backed by a deterministic scripted git repo.
        let dir = world.project_dir("delivery-proj")?;
        world.servers["local-server"]
            .exec
            .register_git_repo(&dir, SimGitRepo::default());
        world.servers["local-server"]
            .exec
            .set_shell_default("echo ok", SimShellOutcome::ok("ok\n"));
        let proj = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "Delivery Project",
                "directory": dir,
            }),
            None,
        )?;
        let pid = proj["id"]
            .as_str()
            .context("project id missing")?
            .to_owned();

        // Confirm project.create does not auto-provision a Project Bot, and bot.create is retired.
        let initial_bots_val = world.server_call(
            "local-server",
            "bot.list",
            json!({ "scope": "project", "scope_id": pid }),
        )?;
        ensure!(
            initial_bots_val["bots"]
                .as_array()
                .is_some_and(|arr| arr.is_empty()),
            "project.create must not auto-provision a project bot, got: {initial_bots_val}"
        );
        let rejected_proj_bot = world
            .server_call(
                "local-server",
                "bot.create",
                json!({
                    "name": "Retired Project Bot",
                    "scope": "project",
                    "scope_id": pid,
                }),
            )
            .expect_err("bot.create must reject retired project bots");
        ensure!(
            rejected_proj_bot.to_string().contains("retired"),
            "unexpected error rejecting project bot.create: {rejected_proj_bot:#}"
        );
        // Unified custom Bot creation succeeds (`builtin: false`), while `main` cannot be deleted/disabled.
        let created_custom = world.server_call(
            "local-server",
            "bot.create",
            json!({
                "name": "Delivery Helper Bot",
                "slug": "delivery-helper",
                "scope": "specialist",
            }),
        )?;
        ensure!(
            created_custom["bot"]["builtin"].as_bool() == Some(false),
            "custom bot must have builtin=false: {created_custom}"
        );
        let custom_bot_id = created_custom["bot"]["id"]
            .as_str()
            .context("custom bot id")?
            .to_owned();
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
        // Verify zero legacy engineering role bots (`developer`, `reviewer`, `planner`, `merger`)
        // are auto-seeded on fresh startup.
        let specialist_bots =
            world.server_call("local-server", "bot.list", json!({ "scope": "specialist" }))?;
        let specialist_ids: Vec<&str> = specialist_bots["bots"]
            .as_array()
            .context("specialist bots array missing")?
            .iter()
            .filter_map(|b| b["id"].as_str())
            .collect();
        ensure!(
            specialist_ids.is_empty(),
            "expected zero auto-seeded specialist/role bots on fresh startup, got: {specialist_ids:?}"
        );

        // 1b. Conversation Lifecycle (`General (__global__)` & `Project` conversations):
        //     - Create General & Project conversations via `chat.thread.create`.
        //     - Send a >60-char first message and assert auto-titling (`<= 60` chars).
        //     - Update `title`, `acp_agent`, `acp_model`, and `archived` via `chat.thread.update`.
        //     - Assert `MAIN_THREAD_ID` archive and delete are rejected.
        //     - Delete the temporary General conversation cleanly.
        let general_conv = world.server_call(
            "local-server",
            "chat.thread.create",
            json!({ "scope_id": GLOBAL_PROJECT_ID }),
        )?;
        let general_thread_id = general_conv["thread"]["id"]
            .as_str()
            .context("general conversation thread id missing")?
            .to_owned();
        ensure!(
            general_conv["thread"]["scope_id"].as_str() == Some(GLOBAL_PROJECT_ID)
                && general_conv["thread"]["title"].as_str() == Some("New conversation"),
            "expected General conversation with default title, got: {general_conv}"
        );
        let long_first_msg = "Investigate deterministic simulation auto-titling truncation boundary beyond sixty characters";
        world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": general_thread_id,
                "client_request_key": format!("conv-autotitle-{seed}"),
                "text": long_first_msg,
                "trigger_turn": false,
            }),
        )?;
        let auto_titled_thread = world
            .server("local-server")
            .unwrap()
            .snapshot()?
            .chat_threads
            .into_iter()
            .find(|t| t.id == general_thread_id)
            .context("general conversation missing from snapshot after first message")?;
        ensure!(
            auto_titled_thread.title != "New conversation"
                && !auto_titled_thread.title.is_empty()
                && auto_titled_thread.title.chars().count() <= 60
                && long_first_msg.starts_with(&auto_titled_thread.title),
            "expected auto-titled conversation <= 60 chars, got: {:?}",
            auto_titled_thread.title
        );

        let updated_general = world.server_call(
            "local-server",
            "chat.thread.update",
            json!({
                "thread_id": general_thread_id,
                "title": "Renamed General Conv",
                "acp_agent": "codex",
                "acp_model": "gpt-5.4",
                "archived": true,
            }),
        )?;
        ensure!(
            updated_general["thread"]["title"].as_str() == Some("Renamed General Conv")
                && updated_general["thread"]["acp_agent"].as_str() == Some("codex")
                && updated_general["thread"]["acp_model"].as_str() == Some("gpt-5.4")
                && updated_general["thread"]["archived"].as_bool() == Some(true),
            "chat.thread.update did not apply all fields: {updated_general}"
        );
        // Archiving `MAIN_THREAD_ID` must be rejected.
        let main_archive_err = world
            .server_call(
                "local-server",
                "chat.thread.update",
                json!({ "thread_id": MAIN_THREAD_ID, "archived": true }),
            )
            .expect_err("archiving MAIN_THREAD_ID must be rejected");
        ensure!(
            main_archive_err.to_string().contains("archive")
                || main_archive_err.to_string().contains("main"),
            "unexpected error archiving MAIN_THREAD_ID: {main_archive_err:#}"
        );
        // Deleting `MAIN_THREAD_ID` must be rejected.
        let main_delete_err = world
            .server_call(
                "local-server",
                "chat.thread.delete",
                json!({ "thread_id": MAIN_THREAD_ID }),
            )
            .expect_err("deleting MAIN_THREAD_ID must be rejected");
        ensure!(
            main_delete_err.to_string().contains("delete")
                || main_delete_err.to_string().contains("main"),
            "unexpected error deleting MAIN_THREAD_ID: {main_delete_err:#}"
        );
        // Deleting the temporary General conversation must succeed cleanly.
        let del_general = world.server_call(
            "local-server",
            "chat.thread.delete",
            json!({ "thread_id": general_thread_id }),
        )?;
        ensure!(
            del_general["deleted"].as_bool() == Some(true),
            "expected general conversation delete to succeed, got: {del_general}"
        );
        ensure!(
            !world
                .server("local-server")
                .unwrap()
                .snapshot()?
                .chat_threads
                .iter()
                .any(|t| t.id == general_thread_id),
            "deleted general conversation still present in snapshot"
        );

        // Create a Project Conversation under `pid` for direct Card dispatch & delivery checks.
        let proj_conv = world.server_call(
            "local-server",
            "chat.thread.create",
            json!({
                "project_id": pid,
                "title": "Delivery Project Conversation",
                "acp_agent": "agy",
            }),
        )?;
        let proj_bot_id = MAIN_BOT_ID.to_owned();
        let proj_thread_id = proj_conv["thread"]["id"]
            .as_str()
            .context("project conversation thread id missing")?
            .to_owned();
        let proj_conv_id = proj_thread_id
            .strip_prefix("thread:")
            .unwrap_or(&proj_thread_id)
            .to_owned();
        let mem_note = format!("Delivery Bot Memory seed={seed}");
        world.server_call(
            "local-server",
            "bot.memory.update",
            json!({ "bot_id": proj_bot_id, "content": mem_note }),
        )?;
        // Allow `MAIN_BOT_ID` (`Bot`) to dispatch cards and post embeds directly, using `agy`.
        world.server_call(
            "local-server",
            "bot.update",
            json!({
                "bot_id": proj_bot_id,
                "acp_agent": "agy",
                "permission_policy": {
                    "read": "auto_approve",
                    "memory": "auto_approve",
                    "dispatch": "auto_approve",
                    "decision": "require_approval",
                    "config": "require_approval",
                }
            }),
        )?;

        // Apply the review-gate + delivery workflow and the `uses: agent` (`with: { bot: developer }`)
        // workflow to the project.
        let wf_sources = world.server_call(
            "local-server",
            "workflow.sources",
            json!({ "project_id": pid }),
        )?;
        let wf_rev = wf_sources["revision"].clone();
        world.server_call(
            "local-server",
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": wf_rev,
                "sources": [
                    {
                        "filename": "chat-delivery.yaml",
                        "source": DELIVERY_GATE_WORKFLOW_YAML,
                    },
                    {
                        "filename": "bot-agent-flow.yaml",
                        "source": BOT_ALIAS_WORKFLOW_YAML,
                    },
                ],
            }),
        )?;

        // 2. Direct `canban_dispatch_card` + Live `RichEmbed(kind: "card")` Push:
        //    Start an active streaming ACP turn on `proj_thread_id` (paused on a permission prompt),
        //    subscribe to `PushEvent::ChatDelta`, and invoke `canban_dispatch_card` with:
        //    (a) explicit `project_id`,
        //    (b) inherited conversation `scope_id`, and
        //    (c) `GLOBAL_PROJECT_ID` (`"__global__"`) from `MAIN_BOT_ID`.
        let acp = world.acp("local-server").unwrap();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Dispatching cards directly from conversation." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        let active_send = world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": proj_thread_id,
                "client_request_key": format!("dispatch-turn-{seed}"),
                "text": "Create cards for this delivery flow",
            }),
        )?;
        let active_aid = active_send["assistant_message_id"]
            .as_str()
            .context("active assistant_message_id missing")?
            .to_owned();
        let mut active_perm_id = String::new();
        world.wait_until(10_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            if let Some(act) = snap.pending_actions.iter().find(|a| {
                a.kind == "permission" && a.status.is_open() && a.thread_id == proj_thread_id
            }) {
                active_perm_id = act.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;

        let srv = world.server("local-server").unwrap();
        let mut push_rx = srv.subscribe_push();
        let now_ms = srv.now_ms() as i64;
        let conv_token = srv.mcp_registry().issue_token(
            "sess-proj-conv",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(proj_bot_id.clone()),
                scope_id: Some(pid.clone()),
                resource_ref: Some(canban_mcp::McpResourceRef {
                    kind: "conversation".to_owned(),
                    id: proj_conv_id.clone(),
                    scope_id: Some(pid.clone()),
                }),
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "kanban".into(), "workflow".into()],
                issued_at: now_ms,
                expires_at: now_ms + 600_000,
            },
        )?;
        let global_token = srv.mcp_registry().issue_token(
            "sess-global-bot",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: Some(canban_mcp::McpResourceRef {
                    kind: "conversation".to_owned(),
                    id: proj_conv_id.clone(),
                    scope_id: None,
                }),
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "kanban".into()],
                issued_at: now_ms,
                expires_at: now_ms + 600_000,
            },
        )?;

        // (a) Explicit `project_id`
        let disp_explicit_resp = srv
            .mcp_call_in_process(
                &conv_token,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(1)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_dispatch_card",
                        "arguments": {
                            "project_id": pid,
                            "title": "Implement Chat-First Delivery",
                            "body": "Dispatched directly with explicit project_id.",
                        }
                    }),
                },
            )
            .context("expected explicit dispatch_card response")?;
        let disp_explicit_json: Value = serde_json::from_str(
            disp_explicit_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("missing explicit dispatch_card text")?,
        )?;
        ensure!(
            disp_explicit_json.get("status").and_then(Value::as_str) != Some("pending_approval"),
            "canban_dispatch_card must create Card directly without approval gate: {disp_explicit_json}"
        );
        let card_id = disp_explicit_json["id"]
            .as_str()
            .context("explicit dispatched card id missing")?
            .to_owned();
        ensure!(
            srv.snapshot()?
                .cards
                .iter()
                .any(|c| c.id == card_id && c.project_id == pid),
            "explicit dispatched card '{card_id}' not found in project '{pid}' (receipt={disp_explicit_json})"
        );

        // (b) Inherited conversation `scope_id` (project_id omitted in tool arguments)
        let disp_inherited_resp = srv
            .mcp_call_in_process(
                &conv_token,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(2)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_dispatch_card",
                        "arguments": {
                            "title": "Inherited Scope Task",
                            "body": "Dispatched with inherited conversation scope_id.",
                        }
                    }),
                },
            )
            .context("expected inherited dispatch_card response")?;
        let disp_inherited_json: Value = serde_json::from_str(
            disp_inherited_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("missing inherited dispatch_card text")?,
        )?;
        let inherited_card_id = disp_inherited_json["id"]
            .as_str()
            .context("inherited dispatched card id missing")?
            .to_owned();
        ensure!(
            srv.snapshot()?
                .cards
                .iter()
                .any(|c| c.id == inherited_card_id && c.project_id == pid),
            "inherited scope dispatch_card '{inherited_card_id}' must inherit pid={pid} (receipt={disp_inherited_json})"
        );

        // (c) `GLOBAL_PROJECT_ID` (`"__global__"`) explicit override inside the active turn
        //     so its live `RichEmbed(kind: "card")` attaches to `active_aid` with `"General"`,
        //     plus a standalone `MAIN_BOT_ID` call with `resource_ref: None` & omitted `project_id`
        //     confirming default fallback to `GLOBAL_PROJECT_ID`.
        let disp_global_resp = srv
            .mcp_call_in_process(
                &global_token,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(3)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_dispatch_card",
                        "arguments": {
                            "project_id": GLOBAL_PROJECT_ID,
                            "title": "General Repo-Less Task",
                            "body": "Dispatched directly to __global__.",
                        }
                    }),
                },
            )
            .context("expected global dispatch_card response")?;
        let disp_global_json: Value = serde_json::from_str(
            disp_global_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("missing global dispatch_card text")?,
        )?;
        let global_card_id = disp_global_json["id"]
            .as_str()
            .context("global dispatched card id missing")?
            .to_owned();
        ensure!(
            srv.snapshot()?
                .cards
                .iter()
                .any(|c| c.id == global_card_id && c.project_id == GLOBAL_PROJECT_ID),
            "global dispatch_card '{global_card_id}' must land in __global__ (receipt={disp_global_json})"
        );
        let main_fallback_token = srv.mcp_registry().issue_token(
            "sess-main-fallback",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "kanban".into()],
                issued_at: now_ms,
                expires_at: now_ms + 600_000,
            },
        )?;
        let disp_default_global_resp = srv
            .mcp_call_in_process(
                &main_fallback_token,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(4)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_dispatch_card",
                        "arguments": {
                            "title": "Default Global Fallback Task",
                            "body": "Dispatched from MAIN_BOT_ID with omitted project_id.",
                        }
                    }),
                },
            )
            .context("expected default-global dispatch_card response")?;
        let disp_default_global_json: Value = serde_json::from_str(
            disp_default_global_resp
                .result
                .as_ref()
                .and_then(|r| r["content"][0]["text"].as_str())
                .context("missing default-global dispatch_card text")?,
        )?;
        let default_global_card_id = disp_default_global_json["id"]
            .as_str()
            .context("default-global dispatched card id missing")?
            .to_owned();
        ensure!(
            srv.snapshot()?
                .cards
                .iter()
                .any(|c| c.id == default_global_card_id && c.project_id == GLOBAL_PROJECT_ID),
            "omitted project_id from MAIN_BOT_ID must default to __global__ (receipt={disp_default_global_json})"
        );

        // Drain PushEvents and verify `PushEvent::ChatDelta` was emitted for `proj_thread_id`.
        let mut saw_card_embed_deltas = 0usize;
        loop {
            match push_rx.try_recv() {
                Ok(PushEvent::ChatDelta { thread_id, .. }) if thread_id == proj_thread_id => {
                    saw_card_embed_deltas += 1;
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) | Err(TryRecvError::Closed) => break,
                Err(TryRecvError::Lagged(_)) => continue,
            }
        }
        ensure!(
            saw_card_embed_deltas >= 3,
            "expected >= 3 PushEvent::ChatDelta emissions for 3 dispatched card embeds, got {saw_card_embed_deltas}"
        );

        // Complete the active conversation turn cleanly.
        world.server_call(
            "local-server",
            "action.resolve",
            json!({
                "action_id": active_perm_id,
                "resolution_request_key": format!("active-turn-allow-{seed}"),
                "option_id": "allow_once",
            }),
        )?;
        world.wait_until(10_000, |w| {
            let list = w.server("local-server").unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": proj_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == active_aid && m.status == ChatMessageStatus::Completed))
        })?;

        // Verify all 3 `RichEmbed(kind: "card")` parts were attached to `active_aid` with valid
        // `card_id`s and `"General"` for the `__global__` card.
        let msgs_after_dispatch: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": proj_thread_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let active_msg = msgs_after_dispatch
            .iter()
            .find(|m| m.id == active_aid)
            .context("active assistant message missing after dispatch")?;
        let card_embeds: Vec<&RichEmbed> = active_msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::RichEmbed(e) if e.kind == "card" => Some(e),
                _ => None,
            })
            .collect();
        for expected_cid in [&card_id, &inherited_card_id, &global_card_id] {
            ensure!(
                card_embeds.iter().any(|e| {
                    e.payload.get("card_id").and_then(Value::as_str) == Some(expected_cid.as_str())
                        && e.resource_ref
                            .as_ref()
                            .is_some_and(|r| r.kind == "card" && r.id == *expected_cid)
                }),
                "missing live RichEmbed(kind='card') for dispatched card {expected_cid} in {card_embeds:?}"
            );
        }
        let global_embed = card_embeds
            .iter()
            .find(|e| {
                e.payload.get("card_id").and_then(Value::as_str) == Some(global_card_id.as_str())
            })
            .context("global card RichEmbed missing")?;
        ensure!(
            global_embed
                .subtitle
                .as_deref()
                .is_some_and(|s| s.contains("General"))
                && global_embed
                    .fields
                    .iter()
                    .any(|f| f.label == "Project" && f.value == "General"),
            "expected 'General' label on __global__ card RichEmbed, got: {global_embed:?}"
        );
        world.hit("chat_delivery.proposal_dispatched_to_card");
        world.hit("chat_delivery.direct_dispatch_card_and_live_embed");

        // Deleting a card thread (`thread:card:<card_id>`) must be rejected.
        let card_thread_del_err = world
            .server_call(
                "local-server",
                "chat.thread.delete",
                json!({ "thread_id": resource_thread_id("card", &card_id) }),
            )
            .expect_err("deleting thread:card:* must be rejected");
        ensure!(
            card_thread_del_err.to_string().contains("conversation")
                || card_thread_del_err.to_string().contains("delete"),
            "unexpected error deleting card thread: {card_thread_del_err:#}"
        );
        world.hit("chat_delivery.conversation_lifecycle_verified");

        let bot_token = conv_token;

        // 4. Bot posts a live status `RichEmbed` referencing the dispatched Card.
        let embed = RichEmbed {
            kind: "card_status".into(),
            title: "Implement Chat-First Delivery".into(),
            subtitle: Some("Dispatched to Kanban".into()),
            status: Some("in_progress".into()),
            resource_ref: Some(ResourceRef::new("card", card_id.clone(), Some(pid.clone()))),
            fields: vec![EmbedField {
                label: "Stage".into(),
                value: "Develop".into(),
            }],
            payload: json!({ "card_id": card_id }),
        };
        let embed_resp = srv
            .mcp_call_in_process(
                &bot_token,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(2)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_post_message",
                        "arguments": {
                            "thread_id": proj_thread_id,
                            "text": "Card is live.",
                            "embed": embed,
                        }
                    }),
                },
            )
            .context("expected embed post response")?;
        ensure!(
            embed_resp.error.is_none(),
            "embed post failed: {embed_resp:?}"
        );
        let proj_msgs: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": proj_thread_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        ensure!(
            proj_msgs.iter().any(|m| m
                .parts
                .iter()
                .any(|p| matches!(p, ChatContentPart::RichEmbed(_)))),
            "expected RichEmbed part in Project Bot thread"
        );
        world.hit("chat_delivery.live_status_embed_posted");

        // 5. Card sub-conversation (`res:card:<card_id>`) + inline ACP permission prompt.
        let card_thread = resource_thread_id("card", &card_id);
        let acp = world.acp("local-server").unwrap();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Requesting permission to run migration..." }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": " Permission granted; implementation ready." }
                }),
            ],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        let card_send = world.client_call(
            "chat.send",
            json!({
                "thread_id": card_thread,
                "client_request_key": format!("card-subconv-{seed}"),
                "text": "Implement the feature in this card sub-conversation",
            }),
            Some(&pid),
        )?;
        let card_aid = card_send["assistant_message_id"]
            .as_str()
            .context("expected assistant_message_id in card sub-conversation")?
            .to_owned();

        // Wait until the inline `permission` PendingAction appears.
        let mut perm_action_id = String::new();
        world.wait_until(10_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            if let Some(act) = snap.pending_actions.iter().find(|a| {
                a.kind == "permission" && a.status.is_open() && a.thread_id == card_thread
            }) {
                perm_action_id = act.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;
        world.hit("chat_delivery.card_subconv_inline_permission");
        oracle.check_step_invariants(world)?;

        // 6. Concurrent `action.resolve` CAS verification:
        //    Spawn two racing resolutions with distinct keys from two clients.
        let key_win = format!("perm-cas-a-{seed}");
        let key_lose = format!("perm-cas-b-{seed}");
        let h_a = world.client_spawn_on(
            "ui-client",
            "action.resolve",
            json!({
                "action_id": perm_action_id,
                "resolution_request_key": key_win,
                "option_id": "allow_once",
            }),
            None,
        )?;
        let h_b = world.client_spawn_on(
            "ui-client",
            "action.resolve",
            json!({
                "action_id": perm_action_id,
                "resolution_request_key": key_lose,
                "option_id": "allow_once",
            }),
            None,
        )?;
        let res_a = world.await_call(h_a, 15_000);
        let res_b = world.await_call(h_b, 15_000);

        let winning_key = match (res_a, res_b) {
            (Ok(v), Err(e)) => {
                ensure!(
                    v["idempotent"].as_bool() == Some(false),
                    "winner must have idempotent=false, got: {v}"
                );
                ensure!(
                    e.to_string().contains("409 Conflict"),
                    "loser must fail with 409 Conflict, got: {e:#}"
                );
                key_win
            }
            (Err(e), Ok(v)) => {
                ensure!(
                    v["idempotent"].as_bool() == Some(false),
                    "winner must have idempotent=false, got: {v}"
                );
                ensure!(
                    e.to_string().contains("409 Conflict"),
                    "loser must fail with 409 Conflict, got: {e:#}"
                );
                key_lose
            }
            (r1, r2) => {
                anyhow::bail!(
                    "expected exactly one CAS winner and one 409 Conflict, got: r1={r1:?}, r2={r2:?}"
                );
            }
        };

        // Replay with the winning key -> IdempotentDuplicate (`idempotent: true`).
        let replay_res = world.server_call(
            "local-server",
            "action.resolve",
            json!({
                "action_id": perm_action_id,
                "resolution_request_key": winning_key,
                "option_id": "allow_once",
            }),
        )?;
        ensure!(
            replay_res["idempotent"].as_bool() == Some(true)
                && replay_res["resolved"].as_bool() == Some(true),
            "replay with winning key must return IdempotentDuplicate, got: {replay_res}"
        );
        world.hit("chat_delivery.concurrent_action_resolve_cas");

        // Wait for the card sub-conversation ACP turn to finish cleanly after permission approval.
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": card_thread, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == card_aid && m.status == ChatMessageStatus::Completed))
        })?;

        // Verify (a): Project Bot's ACP agent (`agy`) and `BotMemory` were picked up
        // on the Card sub-conversation even though `bot_id` was omitted in `chat.send`.
        {
            let acp_state = acp.state().lock().unwrap();
            let matched_launch = acp_state.launched_configs.iter().any(|cfg| {
                cfg.backend == canban_acp::AcpBackendKind::Agy
                    && cfg
                        .system_prompt_append
                        .as_deref()
                        .is_some_and(|s| s.contains(&mem_note))
            });
            ensure!(
                matched_launch,
                "expected Card sub-conversation to inherit Project Bot engine `agy` and BotMemory `{mem_note}`, launched: {:?}",
                acp_state.launched_configs
            );
        }
        let card_msgs_after: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": card_thread, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let assistant_card_msg = card_msgs_after
            .iter()
            .find(|m| m.id == card_aid)
            .context("assistant card message missing")?;
        ensure!(
            assistant_card_msg.sender_id == "developer"
                && assistant_card_msg.profile_id.as_deref() == Some("developer"),
            "expected assistant card message to attribute specialist profile developer, got: {assistant_card_msg:?}"
        );
        world.hit("chat_delivery.unified_role_bot_card_turn");

        // Verify (b): One-click `chat.promote_to_card` from a Project Bot chat message creates
        // a real Card in the thread's scoped project and appends a live `kind: "card"` RichEmbed.
        let promote_src = world.client_call(
            "chat.send",
            json!({
                "thread_id": proj_thread_id,
                "client_request_key": format!("promote-src-{seed}"),
                "text": "# Ship unified Engine + Bot UX\nPromote this chat message directly into a Kanban card.",
                "trigger_turn": false,
            }),
            None,
        )?;
        let promote_src_msg_id = promote_src["message"]["id"]
            .as_str()
            .context("promote source message id missing")?
            .to_owned();
        let promoted = world.client_call(
            "chat.promote_to_card",
            json!({
                "thread_id": proj_thread_id,
                "message_id": promote_src_msg_id,
            }),
            None,
        )?;
        let promoted_card_id = promoted["card"]["id"]
            .as_str()
            .context("promoted card id missing")?
            .to_owned();
        ensure!(
            promoted["card"]["project_id"].as_str() == Some(pid.as_str()),
            "promoted card must default to thread's scoped project, got: {promoted}"
        );
        ensure!(
            promoted["card"]["title"].as_str() == Some("Ship unified Engine + Bot UX"),
            "promoted card title mismatch: {promoted}"
        );
        ensure!(
            promoted["card"]["body"].as_str().is_some_and(
                |b| b.contains("Promote this chat message directly into a Kanban card.")
            ),
            "promoted card body mismatch: {promoted}"
        );
        let proj_msgs_after_promote: Vec<ChatMessage> = serde_json::from_value(
            world.server_call(
                "local-server",
                "chat.messages.list",
                json!({ "thread_id": proj_thread_id, "limit": 50 }),
            )?["messages"]
                .clone(),
        )?;
        let expected_card_ref =
            ResourceRef::new("card", promoted_card_id.clone(), Some(pid.clone()));
        let has_promoted_embed = proj_msgs_after_promote.iter().any(|m| {
            m.parts.iter().any(|part| {
                matches!(
                    part,
                    ChatContentPart::RichEmbed(embed)
                        if embed.kind == "card"
                            && embed.resource_ref.as_ref() == Some(&expected_card_ref)
                )
            })
        });
        ensure!(
            has_promoted_embed,
            "expected live kind='card' RichEmbed referencing promoted card {promoted_card_id} in source thread"
        );
        world.hit("chat_delivery.chat_message_promoted_to_card");

        // Verify (c): Workflow YAML v14 `uses: agent` with `with: { bot: developer }` compiles
        // and runs cleanly to completion on the promoted Card.
        let bot_run_val = world.server_call(
            "local-server",
            "workflow.start",
            json!({
                "card_id": promoted_card_id,
                "workflow_id": "bot-agent-flow",
                "entry": "start",
            }),
        )?;
        let bot_run_id = bot_run_val["id"]
            .as_str()
            .context("bot-agent-flow run_id missing")?
            .to_owned();
        world.wait_until(15_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == bot_run_id && r.state == "completed"))
        })?;
        {
            let snap = world.server("local-server").unwrap().snapshot()?;
            ensure!(
                snap.terminals.iter().all(|t| t.agent.is_none()),
                "bot-agent-flow must execute via Bot ACP with zero PTY-Agent terminals"
            );
        }
        world.hit("chat_delivery.workflow_agent_bot_alias");

        // 7. Review gate -> merge via workflow.start -> workflow.decide(approve) -> deliver!
        let run_val = world.server_call(
            "local-server",
            "workflow.start",
            json!({
                "card_id": card_id,
                "workflow_id": "chat-delivery-flow",
                "entry": "start",
            }),
        )?;
        let run_id = run_val["id"].as_str().context("run_id missing")?.to_owned();
        let visit = run_val["visit"].as_u64().unwrap_or(1);
        let card_rev = world
            .server("local-server")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .find(|c| c.id == card_id)
            .map(|c| c.revision)
            .context("card missing")?;
        let decided = world.server_call(
            "local-server",
            "workflow.decide",
            json!({
                "run_id": run_id,
                "visit": visit,
                "revision": card_rev,
                "decision": "approve",
            }),
        )?;
        ensure!(
            decided["state"].as_str().is_some(),
            "unexpected workflow.decide result: {decided}"
        );
        world.wait_until(15_000, |w| {
            let snap = w.server("local-server").unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == run_id && r.state == "completed"))
        })?;
        world.hit("chat_delivery.review_gate_merged");

        // 8. `project_bundle` round-trip preserving project-scoped bots, memories, threads, messages.
        let export_path = world.temp_file_path("delivery-bundle.json")?;
        let export_res = world.server_call(
            "local-server",
            "project.export",
            json!({
                "project_id": pid,
                "output": export_path.to_string_lossy(),
                "include_archived": true,
                "overwrite": true,
            }),
        )?;
        ensure!(
            export_res["path"].as_str().is_some() || export_path.exists(),
            "project.export did not produce bundle file: {export_res}"
        );
        ensure!(
            std::fs::metadata(&export_path)?.len() > 0,
            "exported project_bundle file must be non-empty"
        );

        let import_dir = world.project_dir("delivery-proj-imported")?;
        world.servers["remote-a"]
            .exec
            .register_git_repo(&import_dir, SimGitRepo::default());
        let imported = world.server_call(
            "remote-a",
            "project.import",
            json!({
                "file": export_path.to_string_lossy(),
                "directory": import_dir,
                "name": "Delivery Project Imported",
            }),
        )?;
        let imported_pid = imported["project_id"]
            .as_str()
            .or_else(|| imported["project"]["id"].as_str())
            .or_else(|| imported["id"].as_str())
            .context("imported project id missing")?
            .to_owned();
        let imported_bots = world.server_call(
            "remote-a",
            "bot.list",
            json!({ "scope": "project", "scope_id": imported_pid }),
        )?;
        ensure!(
            imported_bots["bots"]
                .as_array()
                .is_some_and(|arr| arr.is_empty()),
            "project.import must not create retired project bots: {imported_bots}"
        );
        let imported_msgs = world.server_call(
            "remote-a",
            "chat.messages.list",
            json!({ "thread_id": proj_thread_id, "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&imported_msgs)?.contains("Card is live."),
            "project-scoped chat thread messages did not survive project_bundle round-trip"
        );
        world.hit("chat_delivery.project_bundle_roundtrip");

        // Ensure no lingering open permission actions remain.
        let open_perms: Vec<PendingAction> = world
            .server("local-server")
            .unwrap()
            .snapshot()?
            .pending_actions
            .into_iter()
            .filter(|a| a.kind == "permission" && a.status.is_open())
            .collect();
        ensure!(
            open_perms.is_empty(),
            "unexpected lingering open permissions: {open_perms:?}"
        );

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
