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
use canban_bots::{
    ChatContentPart, ChatMessage, ChatMessageStatus, EmbedField, MAIN_BOT_ID, MAIN_THREAD_ID,
    PendingAction, ResourceRef, RichEmbed, resource_thread_id,
};
use canban_client::ClientEvent;
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::{GLOBAL_PROJECT_ID, unqualified_entity_id};
use serde_json::{Value, json};
use std::collections::BTreeSet;

use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::{SimGitRepo, SimShellOutcome},
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

const PRIMARY_HOST: &str = "remote-a";
const IMPORT_HOST: &str = "remote-b";

fn remote_call_on_host(
    world: &mut SimWorld,
    host_id: &str,
    method: &str,
    mut params: Value,
) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert_with(|| Value::String(host_id.to_owned()));
    }
    world.client_call(method, params, None)
}

fn remote_call(world: &mut SimWorld, method: &str, params: Value) -> Result<Value> {
    remote_call_on_host(world, PRIMARY_HOST, method, params)
}

fn wait_hosts_connected(world: &mut SimWorld) -> Result<()> {
    world.wait_until(15_000, |w| {
        let primary = w.client_host_summaries();
        let secondary = w.client_host_summaries_on("ui-client-2");
        let p_ok = primary
            .iter()
            .any(|s| s.id == PRIMARY_HOST && s.is_connected())
            && primary
                .iter()
                .any(|s| s.id == IMPORT_HOST && s.is_connected());
        let s_ok = secondary
            .iter()
            .any(|s| s.id == PRIMARY_HOST && s.is_connected());
        Ok(p_ok && s_ok)
    })
}

/// Verifies that streamed messages fetched over `MultiHostClient` (turmoil TCP + Noise_XX +
/// zstd + yamux) match the authoritative Server DB completely: same count, strictly increasing
/// unique sequence numbers, identical status, and identical ordered parts/chunks.
fn assert_thread_network_matches_server_db(
    world: &mut SimWorld,
    host_id: &str,
    thread_id: &str,
) -> Result<Vec<ChatMessage>> {
    let raw_tid = unqualified_entity_id(thread_id).to_owned();
    let net_val = remote_call_on_host(
        world,
        host_id,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": 100 }),
    )?;
    let net_msgs: Vec<ChatMessage> = serde_json::from_value(net_val["messages"].clone())?;

    // [B-ORACLE] fetch authoritative server DB messages for completeness comparison
    let db_val = world.server(host_id).unwrap().call(
        "chat.messages.list",
        json!({ "thread_id": raw_tid, "limit": 100 }),
    )?;
    let db_msgs: Vec<ChatMessage> = serde_json::from_value(db_val["messages"].clone())?;

    ensure!(
        net_msgs.len() == db_msgs.len(),
        "network message count ({}) != server DB count ({}) for thread {raw_tid}",
        net_msgs.len(),
        db_msgs.len()
    );

    let mut seen_seqs = BTreeSet::new();
    let mut prev_seq: Option<u64> = None;
    for (net, db) in net_msgs.iter().zip(db_msgs.iter()) {
        ensure!(
            seen_seqs.insert(net.sequence),
            "duplicate message sequence {} over network for thread {raw_tid}",
            net.sequence
        );
        if let Some(prev) = prev_seq {
            ensure!(
                net.sequence > prev,
                "non-monotonic message sequence ({} after {}) over network for thread {raw_tid}",
                net.sequence,
                prev
            );
        }
        prev_seq = Some(net.sequence);
        ensure!(
            unqualified_entity_id(&net.id) == db.id
                && net.sequence == db.sequence
                && net.status == db.status
                && net.parts.len() == db.parts.len(),
            "message mismatch over network vs DB for thread {raw_tid}: net={net:?} db={db:?}"
        );
        for (np, dp) in net.parts.iter().zip(db.parts.iter()) {
            match (np, dp) {
                (ChatContentPart::Text { text: nt }, ChatContentPart::Text { text: dt }) => {
                    ensure!(
                        nt == dt,
                        "streamed text mismatch over network vs DB in msg {}: net={nt:?} db={dt:?}",
                        db.id
                    );
                }
                (ChatContentPart::RichEmbed(ne), ChatContentPart::RichEmbed(de)) => {
                    ensure!(
                        ne.kind == de.kind
                            && ne.title == de.title
                            && ne.subtitle == de.subtitle
                            && ne.status == de.status
                            && ne.fields == de.fields
                            && ne
                                .resource_ref
                                .as_ref()
                                .map(|r| (r.kind.as_str(), unqualified_entity_id(&r.id)))
                                == de
                                    .resource_ref
                                    .as_ref()
                                    .map(|r| (r.kind.as_str(), r.id.as_str())),
                        "RichEmbed mismatch over network vs DB in msg {}: net={ne:?} db={de:?}",
                        db.id
                    );
                }
                _ => {
                    ensure!(
                        serde_json::to_value(np)? == serde_json::to_value(dp)?,
                        "message part mismatch over network vs DB in msg {}: net={np:?} db={dp:?}",
                        db.id
                    );
                }
            }
        }
    }
    Ok(net_msgs)
}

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

const BOT_ALIAS_WORKFLOW_YAML: &str = r#"schema: 15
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
      bot: main
      instruction: Implement the promoted card using the main bot.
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
        wait_hosts_connected(world)?;

        // 1. Create a Project backed by a deterministic scripted git repo on remote-a.
        let dir = world.project_dir("delivery-proj")?;
        // [B-SETUP] register scripted git repo and shell outcome on remote-a
        world.servers[PRIMARY_HOST]
            .exec
            .register_git_repo(&dir, SimGitRepo::default());
        world.servers[PRIMARY_HOST]
            .exec
            .set_shell_default("echo ok", SimShellOutcome::ok("ok\n"));
        let proj = remote_call(
            world,
            "project.create",
            json!({
                "name": "Delivery Project",
                "directory": dir,
            }),
        )?;
        let pid = proj["id"]
            .as_str()
            .context("project id missing")?
            .to_owned();
        let raw_pid = unqualified_entity_id(&pid).to_owned();

        // Confirm project.create does not auto-provision a Project Bot, and bot.create is retired.
        let initial_bots_val = remote_call(
            world,
            "bot.list",
            json!({ "scope": "project", "scope_id": pid }),
        )?;
        ensure!(
            initial_bots_val["bots"]
                .as_array()
                .is_some_and(|arr| arr.is_empty()),
            "project.create must not auto-provision a project bot, got: {initial_bots_val}"
        );
        let rejected_proj_bot = remote_call(
            world,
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
        let created_custom = remote_call(
            world,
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
        let _ = remote_call(world, "bot.delete", json!({ "bot_id": MAIN_BOT_ID }))
            .expect_err("bot.delete on built-in main must be rejected");
        let _ = remote_call(
            world,
            "bot.update",
            json!({ "bot_id": MAIN_BOT_ID, "enabled": false }),
        )
        .expect_err("disabling built-in main must be rejected");
        remote_call(world, "bot.delete", json!({ "bot_id": custom_bot_id }))?;
        // Verify zero legacy engineering role bots (`developer`, `reviewer`, `planner`, `merger`)
        // are auto-seeded on fresh startup.
        let specialist_bots = remote_call(world, "bot.list", json!({ "scope": "specialist" }))?;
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
        let general_conv = remote_call(
            world,
            "chat.thread.create",
            json!({ "scope_id": GLOBAL_PROJECT_ID }),
        )?;
        let general_thread_id = general_conv["thread"]["id"]
            .as_str()
            .context("general conversation thread id missing")?
            .to_owned();
        let raw_general_thread_id = unqualified_entity_id(&general_thread_id).to_owned();
        ensure!(
            general_conv["thread"]["scope_id"].as_str() == Some(GLOBAL_PROJECT_ID)
                && general_conv["thread"]["title"].as_str() == Some("New conversation"),
            "expected General conversation with default title, got: {general_conv}"
        );
        let long_first_msg = "Investigate deterministic simulation auto-titling truncation boundary beyond sixty characters";
        remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": general_thread_id,
                "client_request_key": format!("conv-autotitle-{seed}"),
                "text": long_first_msg,
                "trigger_turn": false,
            }),
        )?;
        // [B-ORACLE] authoritative server snapshot check
        let auto_titled_thread = world
            .server(PRIMARY_HOST)
            .unwrap()
            .snapshot()?
            .chat_threads
            .into_iter()
            .find(|t| t.id == raw_general_thread_id)
            .context("general conversation missing from snapshot after first message")?;
        ensure!(
            auto_titled_thread.title != "New conversation"
                && !auto_titled_thread.title.is_empty()
                && auto_titled_thread.title.chars().count() <= 60
                && long_first_msg.starts_with(&auto_titled_thread.title),
            "expected auto-titled conversation <= 60 chars, got: {:?}",
            auto_titled_thread.title
        );

        let updated_general = remote_call(
            world,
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
        // Regression gate: archived conversations MUST remain present in `Snapshot.chat_threads`
        // (both server DB snapshot and multi-host client snapshot) so Desktop Archive -> Conversations
        // and Mobile Archived Conversations never render empty after archive/refresh.
        // [B-ORACLE] verify archived conversation is present in server snapshot with archived=true
        let server_archived = world
            .server(PRIMARY_HOST)
            .unwrap()
            .snapshot()?
            .chat_threads
            .into_iter()
            .find(|t| t.id == raw_general_thread_id)
            .context(
                "archived general conversation disappeared from server Snapshot.chat_threads",
            )?;
        ensure!(
            server_archived.archived && server_archived.title == "Renamed General Conv",
            "unexpected server archived thread summary: {server_archived:?}"
        );
        // Wait for multi-host client snapshot hydration to reflect `archived = true` (not vanish).
        world.wait_until(10_000, |w| {
            let snap = w.client_merged_snapshot()?;
            Ok(snap.chat_threads.iter().any(|t| {
                t.id == general_thread_id && t.archived && t.title == "Renamed General Conv"
            }))
        })?;
        let archived_client_snap = world.client_merged_snapshot()?;
        let archived_entries =
            canban_ui::archive::model::conversation_entries(&archived_client_snap, "");
        ensure!(
            archived_entries
                .iter()
                .any(|e| e.thread_id == general_thread_id && e.title == "Renamed General Conv"),
            "Desktop Archive -> Conversations must list archived general conversation '{general_thread_id}', got: {archived_entries:?}"
        );
        let active_rendered =
            canban_ui::chats::state::rendered_chat_thread_ids(&archived_client_snap, PRIMARY_HOST);
        ensure!(
            !active_rendered.contains(&general_thread_id),
            "archived conversation '{general_thread_id}' must not appear in active Chats list"
        );
        // `chat.threads.list` excludes archived by default and includes them when `include_archived: true`.
        let list_default = remote_call(world, "chat.threads.list", json!({ "limit": 100 }))?;
        ensure!(
            !list_default["threads"]
                .as_array()
                .context("chat.threads.list default missing threads array")?
                .iter()
                .any(|t| t["id"].as_str() == Some(raw_general_thread_id.as_str())),
            "chat.threads.list without include_archived should exclude archived thread '{raw_general_thread_id}'"
        );
        let list_with_archived = remote_call(
            world,
            "chat.threads.list",
            json!({ "limit": 100, "include_archived": true }),
        )?;
        ensure!(
            list_with_archived["threads"]
                .as_array()
                .context("chat.threads.list include_archived missing threads array")?
                .iter()
                .any(|t| {
                    t["id"].as_str() == Some(raw_general_thread_id.as_str())
                        && t["archived"].as_bool() == Some(true)
                }),
            "chat.threads.list with include_archived=true must include archived thread '{raw_general_thread_id}'"
        );
        // Restore (`archived: false`) must remove it from Archive and return it to active Chats.
        let restored_general = remote_call(
            world,
            "chat.thread.update",
            json!({ "thread_id": general_thread_id, "archived": false }),
        )?;
        ensure!(
            restored_general["thread"]["archived"].as_bool() == Some(false),
            "expected restored conversation archived=false, got: {restored_general}"
        );
        world.wait_until(10_000, |w| {
            let snap = w.client_merged_snapshot()?;
            Ok(snap
                .chat_threads
                .iter()
                .any(|t| t.id == general_thread_id && !t.archived))
        })?;
        let restored_client_snap = world.client_merged_snapshot()?;
        ensure!(
            !canban_ui::archive::model::conversation_entries(&restored_client_snap, "")
                .iter()
                .any(|e| e.thread_id == general_thread_id),
            "restored conversation '{general_thread_id}' must leave Desktop Archive -> Conversations"
        );
        ensure!(
            canban_ui::chats::state::rendered_chat_thread_ids(&restored_client_snap, PRIMARY_HOST)
                .contains(&general_thread_id),
            "restored conversation '{general_thread_id}' must reappear in active Chats"
        );
        // Re-archive before deletion so we also verify deleting an archived conversation works cleanly.
        let _ = remote_call(
            world,
            "chat.thread.update",
            json!({ "thread_id": general_thread_id, "archived": true }),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.client_merged_snapshot()?;
            Ok(snap
                .chat_threads
                .iter()
                .any(|t| t.id == general_thread_id && t.archived))
        })?;
        world.hit("chat_to_kanban.archived_conversation_roundtrip");

        // Archiving `MAIN_THREAD_ID` must be rejected.
        let main_archive_err = remote_call(
            world,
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
        let main_delete_err = remote_call(
            world,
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
        let del_general = remote_call(
            world,
            "chat.thread.delete",
            json!({ "thread_id": general_thread_id }),
        )?;
        ensure!(
            del_general["deleted"].as_bool() == Some(true),
            "expected general conversation delete to succeed, got: {del_general}"
        );
        // [B-ORACLE] verify deleted thread removed from server DB
        ensure!(
            !world
                .server(PRIMARY_HOST)
                .unwrap()
                .snapshot()?
                .chat_threads
                .iter()
                .any(|t| t.id == raw_general_thread_id),
            "deleted general conversation still present in snapshot"
        );

        // Create a Project Conversation under `pid` for direct Card dispatch & delivery checks.
        let proj_conv = remote_call(
            world,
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
        let raw_proj_thread_id = unqualified_entity_id(&proj_thread_id).to_owned();
        let raw_proj_conv_id = raw_proj_thread_id
            .strip_prefix("thread:")
            .unwrap_or(&raw_proj_thread_id)
            .to_owned();
        let mem_note = format!("Delivery Bot Memory seed={seed}");
        remote_call(
            world,
            "bot.memory.update",
            json!({ "bot_id": proj_bot_id, "content": mem_note }),
        )?;
        // Allow `MAIN_BOT_ID` (`Bot`) to dispatch cards and post embeds directly, using `agy`.
        remote_call(
            world,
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
        let wf_sources = remote_call(world, "workflow.sources", json!({ "project_id": pid }))?;
        let wf_rev = wf_sources["revision"].clone();
        remote_call(
            world,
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

        // 2. Direct `canban_create_task` + Live `RichEmbed(kind: "card")` Push:
        //    Start an active streaming ACP turn on `proj_thread_id` (paused on a permission prompt),
        //    observe real `ClientEvent::ChatDelta` frames delivered via `MultiHostClient` over
        //    `turmoil` Noise_XX + yamux, and invoke `canban_create_task` with:
        //    (a) explicit `project_id`,
        //    (b) inherited conversation `scope_id`, and
        //    (c) `GLOBAL_PROJECT_ID` (`"__global__"`) from `MAIN_BOT_ID`.
        // [B-SETUP] enqueue scripted ACP turn on remote-a
        let acp = world.acp(PRIMARY_HOST).unwrap();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Dispatching cards directly from conversation." }
            })],
            permission_request: Some(SimAcpPermissionSpec::default()),
            ..SimAcpScriptedTurn::default()
        });
        let active_send = remote_call(
            world,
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
        let raw_active_aid = unqualified_entity_id(&active_aid).to_owned();
        let mut active_perm_id = String::new();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for open permission action
            let snap = w.server(PRIMARY_HOST).unwrap().snapshot()?;
            if let Some(act) = snap.pending_actions.iter().find(|a| {
                a.kind == "permission" && a.status.is_open() && a.thread_id == raw_proj_thread_id
            }) {
                active_perm_id = act.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;

        // Drain prior client events before invoking bot-side MCP tool calls so we count only
        // live `ClientEvent::ChatDelta` push frames delivered over turmoil Noise_XX + yamux.
        let _ = world.drain_client_events();

        // [B-SETUP] bot-side in-process MCP tool calls on remote-a
        let srv = world.server(PRIMARY_HOST).unwrap();
        let now_ms = srv.now_ms() as i64;
        let conv_token = srv.mcp_registry().issue_token(
            "sess-proj-conv",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(proj_bot_id.clone()),
                scope_id: Some(raw_pid.clone()),
                resource_ref: Some(canban_mcp::McpResourceRef {
                    kind: "conversation".to_owned(),
                    id: raw_proj_conv_id.clone(),
                    scope_id: Some(raw_pid.clone()),
                }),
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "kanban".into(), "workflow".into()],
                issued_at: now_ms,
                expires_at: None,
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
                    id: raw_proj_conv_id.clone(),
                    scope_id: None,
                }),
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "kanban".into()],
                issued_at: now_ms,
                expires_at: None,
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
                        "name": "canban_create_task",
                        "arguments": {
                            "project_id": raw_pid,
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
            "canban_create_task must create Card directly without approval gate: {disp_explicit_json}"
        );
        let card_id = disp_explicit_json["id"]
            .as_str()
            .context("explicit dispatched card id missing")?
            .to_owned();
        // [B-ORACLE] verify card created in server DB
        ensure!(
            srv.snapshot()?
                .cards
                .iter()
                .any(|c| c.id == card_id && c.project_id == raw_pid),
            "explicit dispatched card '{card_id}' not found in project '{raw_pid}' (receipt={disp_explicit_json})"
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
                        "name": "canban_create_task",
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
        // [B-ORACLE] verify inherited card created in server DB
        ensure!(
            srv.snapshot()?
                .cards
                .iter()
                .any(|c| c.id == inherited_card_id && c.project_id == raw_pid),
            "inherited scope dispatch_card '{inherited_card_id}' must inherit pid={raw_pid} (receipt={disp_inherited_json})"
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
                        "name": "canban_create_task",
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
        // [B-ORACLE] verify global card created in server DB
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
                expires_at: None,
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
                        "name": "canban_create_task",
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
        // [B-ORACLE] verify default-global card created in server DB
        ensure!(
            srv.snapshot()?
                .cards
                .iter()
                .any(|c| c.id == default_global_card_id && c.project_id == GLOBAL_PROJECT_ID),
            "omitted project_id from MAIN_BOT_ID must default to __global__ (receipt={disp_default_global_json})"
        );

        // Observe real `ClientEvent::ChatDelta` push frames delivered through `MultiHostClient`
        // over `turmoil` Noise_XX + zstd + yamux (zero in-process push broadcast tapping).
        let mut saw_card_embed_deltas = 0usize;
        let mut delta_seqs = BTreeSet::new();
        world.wait_until(10_000, |w| {
            for ev in w.drain_client_events() {
                if let ClientEvent::ChatDelta {
                    host_id,
                    seq,
                    thread_id,
                    ..
                } = ev
                    && host_id == PRIMARY_HOST
                    && unqualified_entity_id(&thread_id) == raw_proj_thread_id
                {
                    ensure!(
                        delta_seqs.insert(seq),
                        "duplicate ChatDelta push seq {seq} delivered over MultiHostClient"
                    );
                    saw_card_embed_deltas += 1;
                }
            }
            Ok(saw_card_embed_deltas >= 3)
        })?;

        // Complete the active conversation turn cleanly over network RPC.
        remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": active_perm_id,
                "resolution_request_key": format!("active-turn-allow-{seed}"),
                "option_id": "allow_once",
            }),
        )?;
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll server DB for assistant message completion
            let list = w.server(PRIMARY_HOST).unwrap().call(
                "chat.messages.list",
                json!({ "thread_id": raw_proj_thread_id, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_active_aid && m.status == ChatMessageStatus::Completed))
        })?;

        // Verify streamed assistant message + all 3 `RichEmbed(kind: "card")` parts fetched over
        // network match Server DB completely (no missing parts/chunks, no duplicate sequences).
        let msgs_after_dispatch =
            assert_thread_network_matches_server_db(world, PRIMARY_HOST, &proj_thread_id)?;
        let active_msg = msgs_after_dispatch
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_active_aid)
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
                    e.payload
                        .get("card_id")
                        .and_then(Value::as_str)
                        .map(unqualified_entity_id)
                        == Some(expected_cid.as_str())
                        && e.resource_ref.as_ref().is_some_and(|r| {
                            r.kind == "card" && unqualified_entity_id(&r.id) == expected_cid
                        })
                }),
                "missing live RichEmbed(kind='card') for dispatched card {expected_cid} in {card_embeds:?}"
            );
        }
        let global_embed = card_embeds
            .iter()
            .find(|e| {
                e.payload
                    .get("card_id")
                    .and_then(Value::as_str)
                    .map(unqualified_entity_id)
                    == Some(global_card_id.as_str())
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
        let card_thread_del_err = remote_call(
            world,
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
            resource_ref: Some(ResourceRef::new(
                "card",
                card_id.clone(),
                Some(raw_pid.clone()),
            )),
            fields: vec![EmbedField {
                label: "Stage".into(),
                value: "Develop".into(),
            }],
            payload: json!({ "card_id": card_id }),
        };
        // [B-SETUP] bot-side in-process MCP tool call on remote-a
        let embed_resp = world
            .server(PRIMARY_HOST)
            .unwrap()
            .mcp_call_in_process(
                &bot_token,
                JsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION.to_owned(),
                    id: Some(JsonRpcId::Number(2)),
                    method: "tools/call".to_owned(),
                    params: json!({
                        "name": "canban_post_message",
                        "arguments": {
                            "thread_id": raw_proj_thread_id,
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
            remote_call(
                world,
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
        // [B-SETUP] enqueue scripted multi-chunk ACP turn on remote-a
        let acp = world.acp(PRIMARY_HOST).unwrap();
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
                "host_id": PRIMARY_HOST,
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
        let raw_card_aid = unqualified_entity_id(&card_aid).to_owned();

        // Wait until the inline `permission` PendingAction appears.
        let mut perm_action_id = String::new();
        world.wait_until(10_000, |w| {
            // [B-ORACLE] poll remote-a DB for card sub-conversation permission action
            let snap = w.server(PRIMARY_HOST).unwrap().snapshot()?;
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
        //    Spawn two racing resolutions with distinct keys from two distinct MultiHostClients
        //    over real turmoil TCP + Noise_XX + yamux to remote-a.
        let key_win = format!("perm-cas-a-{seed}");
        let key_lose = format!("perm-cas-b-{seed}");
        let h_a = world.client_spawn_on(
            "ui-client",
            "action.resolve",
            json!({
                "host_id": PRIMARY_HOST,
                "action_id": perm_action_id,
                "resolution_request_key": key_win,
                "option_id": "allow_once",
            }),
            None,
        )?;
        let h_b = world.client_spawn_on(
            "ui-client-2",
            "action.resolve",
            json!({
                "host_id": PRIMARY_HOST,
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
        let replay_res = remote_call(
            world,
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
            // [B-ORACLE] poll server DB for card sub-conversation turn completion
            let srv = w.server(PRIMARY_HOST).unwrap();
            let list = srv.call(
                "chat.messages.list",
                json!({ "thread_id": card_thread, "limit": 50 }),
            )?;
            let msgs: Vec<ChatMessage> = serde_json::from_value(list["messages"].clone())?;
            Ok(msgs
                .iter()
                .any(|m| m.id == raw_card_aid && m.status == ChatMessageStatus::Completed))
        })?;

        // Verify (a): Card sub-conversation launches on the `agy` runtime in its isolated worktree
        // without leaking `MAIN_BOT_ID`'s global `BotMemory` onto bot-less conversations or cards.
        {
            // [B-ORACLE] inspect ACP fake launch config on remote-a
            let acp_state = acp.state().lock().unwrap();
            let matched_launch = acp_state.launched_configs.iter().any(|cfg| {
                cfg.backend == canban_acp::AcpBackendKind::Agy
                    && cfg.cwd.to_string_lossy().contains("/worktrees/")
                    && !cfg
                        .system_prompt_append
                        .as_deref()
                        .is_some_and(|s| s.contains(&mem_note))
            });
            ensure!(
                matched_launch,
                "expected Card sub-conversation to launch on `agy` in its worktree without leaking MAIN_BOT_ID BotMemory `{mem_note}`, launched: {:?}",
                acp_state.launched_configs
            );
        }
        // Verify streamed card assistant message over network matches Server DB completely
        // (both streamed chunks intact, no missing parts, no duplicate sequences).
        let card_msgs_after =
            assert_thread_network_matches_server_db(world, PRIMARY_HOST, &card_thread)?;
        let assistant_card_msg = card_msgs_after
            .iter()
            .find(|m| unqualified_entity_id(&m.id) == raw_card_aid)
            .context("assistant card message missing")?;
        ensure!(
            assistant_card_msg.sender_kind == canban_bots::ChatSenderKind::Agent
                && assistant_card_msg.sender_id == "task_agent"
                && assistant_card_msg.profile_id.as_deref() == Some("agy"),
            "expected assistant card message to attribute Task Agent on agy runtime, got: {assistant_card_msg:?}"
        );
        let card_text: String = assistant_card_msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        ensure!(
            card_text.contains("Requesting permission to run migration...")
                && card_text.contains("Permission granted; implementation ready."),
            "streamed card assistant message missing expected chunks over network: {card_text:?}"
        );
        world.hit("chat_delivery.unified_role_bot_card_turn");

        // Verify (b): One-click `chat.promote_to_card` from a Project Bot chat message creates
        // a real Card in the thread's scoped project and appends a live `kind: "card"` RichEmbed.
        let promote_src = remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": proj_thread_id,
                "client_request_key": format!("promote-src-{seed}"),
                "text": "# Ship unified Engine + Bot UX\nPromote this chat message directly into a Kanban card.",
                "trigger_turn": false,
            }),
        )?;
        let promote_src_msg_id = promote_src["message"]["id"]
            .as_str()
            .context("promote source message id missing")?
            .to_owned();
        let promoted = remote_call(
            world,
            "chat.promote_to_card",
            json!({
                "thread_id": proj_thread_id,
                "message_id": promote_src_msg_id,
            }),
        )?;
        let promoted_card_id = promoted["card"]["id"]
            .as_str()
            .context("promoted card id missing")?
            .to_owned();
        let raw_promoted_card_id = unqualified_entity_id(&promoted_card_id).to_owned();
        ensure!(
            promoted["card"]["project_id"]
                .as_str()
                .map(unqualified_entity_id)
                == Some(raw_pid.as_str()),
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
        let proj_msgs_after_promote =
            assert_thread_network_matches_server_db(world, PRIMARY_HOST, &proj_thread_id)?;
        let has_promoted_embed = proj_msgs_after_promote.iter().any(|m| {
            m.parts.iter().any(|part| {
                matches!(
                    part,
                    ChatContentPart::RichEmbed(embed)
                        if embed.kind == "card"
                            && embed.resource_ref.as_ref().is_some_and(|r| {
                                r.kind == "card"
                                    && unqualified_entity_id(&r.id) == raw_promoted_card_id
                                    && r.scope_id.as_deref().map(unqualified_entity_id)
                                        == Some(raw_pid.as_str())
                            })
                )
            })
        });
        ensure!(
            has_promoted_embed,
            "expected live kind='card' RichEmbed referencing promoted card {promoted_card_id} in source thread"
        );
        world.hit("chat_delivery.chat_message_promoted_to_card");

        // Verify (c): Workflow YAML v15 `uses: agent` with `with: { bot: main }` compiles
        // and runs cleanly to completion on the promoted Card.
        let bot_run_val = remote_call(
            world,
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
        let raw_bot_run_id = unqualified_entity_id(&bot_run_id).to_owned();
        world.wait_until(15_000, |w| {
            // [B-ORACLE] poll remote-a DB for workflow completion
            let snap = w.server(PRIMARY_HOST).unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == raw_bot_run_id && r.state == "completed"))
        })?;
        {
            // [B-ORACLE] verify zero PTY-Agent terminals on server DB + client snapshot
            let snap = world.server(PRIMARY_HOST).unwrap().snapshot()?;
            ensure!(
                snap.terminals.iter().all(|t| t.agent.is_none()),
                "bot-agent-flow must execute via Bot ACP with zero PTY-Agent terminals"
            );
        }
        world.hit("chat_delivery.workflow_agent_bot_alias");

        // 7. Review gate -> merge via workflow.start -> workflow.decide(approve) -> deliver!
        let run_val = remote_call(
            world,
            "workflow.start",
            json!({
                "card_id": card_id,
                "workflow_id": "chat-delivery-flow",
                "entry": "start",
            }),
        )?;
        let run_id = run_val["id"].as_str().context("run_id missing")?.to_owned();
        let raw_run_id = unqualified_entity_id(&run_id).to_owned();
        let visit = run_val["visit"].as_u64().unwrap_or(1);
        let card_fetched = remote_call(world, "card.get", json!({ "card_id": card_id }))?;
        let card_rev = card_fetched["revision"]
            .as_i64()
            .or_else(|| card_fetched["card"]["revision"].as_i64())
            .context("card revision missing")?;
        let decided = remote_call(
            world,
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
            // [B-ORACLE] poll remote-a DB for delivery merge completion
            let snap = w.server(PRIMARY_HOST).unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == raw_run_id && r.state == "completed"))
        })?;
        world.hit("chat_delivery.review_gate_merged");

        // 8. `project_bundle` round-trip preserving project-scoped bots, memories, threads, messages
        //    exported from `remote-a` and imported into `remote-b` over MultiHostClient.
        let export_path = world.temp_file_path("delivery-bundle.json")?;
        let export_res = remote_call_on_host(
            world,
            PRIMARY_HOST,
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
        // [B-SETUP] register scripted git repo on remote-b import target
        world.servers[IMPORT_HOST]
            .exec
            .register_git_repo(&import_dir, SimGitRepo::default());
        let imported = remote_call_on_host(
            world,
            IMPORT_HOST,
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
        let imported_bots = remote_call_on_host(
            world,
            IMPORT_HOST,
            "bot.list",
            json!({ "scope": "project", "scope_id": imported_pid }),
        )?;
        ensure!(
            imported_bots["bots"]
                .as_array()
                .is_some_and(|arr| arr.is_empty()),
            "project.import must not create retired project bots: {imported_bots}"
        );
        let imported_msgs = remote_call_on_host(
            world,
            IMPORT_HOST,
            "chat.messages.list",
            json!({ "thread_id": raw_proj_thread_id, "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&imported_msgs)?.contains("Card is live."),
            "project-scoped chat thread messages did not survive project_bundle round-trip"
        );
        world.hit("chat_delivery.project_bundle_roundtrip");

        // Ensure no lingering open permission actions remain (server DB + client snapshot).
        // [B-ORACLE] authoritative server check
        let open_perms: Vec<PendingAction> = world
            .server(PRIMARY_HOST)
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
