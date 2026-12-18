//! Full Remote-Machine OS Reboot DST (`remote_host_reboot`).
//!
//! Exercises realistic full remote OS reboots (`SimWorld::reboot_host*`: abrupt `SIGKILL` of
//! `AppServer`, dropping all TCP/Noise/WebUI listeners, killing all live ACP child processes,
//! wiping the `herdr` PTY daemon with a fresh `core_id` and 0 surviving PTYs, and tearing swarm
//! sidecars while persistent SQLite & git worktrees survive across configurable downtime windows):
//!
//! - **Phase 1 (Mid-ACP Stream + Permission Prompt + Downtime Outbox + 3 ACP Survival Modes)**:
//!   - Slow multi-chunk ACP turn with `SimAcpPermissionSpec` on `remote-a` observed across
//!     Desktop (`ui-client`), Mobile (`mobile-client`), and WebUI (`web-client` -> `remote-a:SIM_WEB_PORT`).
//!   - `reboot_host_begin("remote-a", Preserve)` -> enqueue follow-up `chat.send` from Desktop
//!     outbox + task update from WebUI outbox during 15s downtime -> `reboot_host_complete` ->
//!     `quiesce_natural`.
//!   - Asserts interrupted streaming message preserved & converged across Desktop/Mobile/WebUI
//!     (zero stuck `Streaming`), orphaned permission `PendingAction` is `Superseded` AND inline
//!     `ActionCard` is `"superseded"`, queued Desktop outbox drains exactly once via `session/load`
//!     (`load_count >= 1`), and WebUI session survives without re-auth with post-reboot WS frames
//!     delivered cleanly after `push_seq` reset.
//!   - Repeats reboot with `AcpDiskSessionSurvival::DropSessions` (`-32002` -> `session/new` +
//!     compacted context fallback) AND `AcpDiskSessionSurvival::RejectLoadUnsupported`
//!     (`-32601` -> `session/new` fallback).
//! - **Phase 2 (Mid-PTY `herdr` + Workflow `script`/`agent`/`approval` + `MergeBatch`)**:
//!   - Interactive PTY (`terminal.create`), `waiting_script` WorkflowRun, `waiting_agent`
//!     WorkflowRun, `waiting_approval` WorkflowRun, and active ACP-backed `MergeBatch` (`running`)
//!     all live on `remote-a`.
//!   - Full `reboot_host("remote-a", reset_herdr: true, downtime_ms: 12_000)` -> asserts `herdr`
//!     `core_id` changed & 0 surviving pre-reboot PTYs, interactive PTY is `replaced`/`finished`
//!     and new `terminal.create` works on new `core_id`, `waiting_script` exited cleanly,
//!     `waiting_agent` transitioned to `failed` + retries cleanly via `card.continue`,
//!     `waiting_approval` survived and completes on `workflow.decide`, and `MergeBatch`
//!     automatically resumed from `queued` and finishes cleanly with zero duplicate ACP prompt and
//!     `active_count_at == 0`.
//! - **Phase 3 (Mid-Subagent/Swarm + `BotSchedule` + External Channel + Full Parity)**:
//!   - Active subagent + `agy` swarm (`tear_swarm_sidecar: true`) + `BotSchedule` whose
//!     `next_run_at` falls inside 65s downtime + Telegram channel-triggered ACP turn interrupted by
//!     reboot.
//!   - Asserts orchestration reconciled (`cancelled`/`stopped`, `pending_action_id == None`),
//!     `BotSchedule` advances past boot without missed-cron storm, Telegram receives exactly one
//!     restart-interruption notice (and zero duplicates on a second reboot), full Task/Conversation/
//!     Bot content parity across Desktop + Mobile + WebUI, and `WireDedupAudit::assert_all_clean()`.
//!
//! ALL user-facing RPCs traverse real `MultiHostClient` / cross-host `turmoil` HTTP/WS (zero
//! `server_call` bypasses).
use crate::{
    acp_fake::{SimAcpPermissionSpec, SimAcpScriptedTurn},
    exec::{SimGitRepo, SimShellOutcome},
    oracle::{InvariantOracle, assert_host_converged, assert_webui_snapshot_converged},
    oracle_bots::assert_chat_messages_content_complete,
    scenarios::finalize_digest,
    webui_sim::{SimWebWsClient, SimWsInbound},
    world::{
        AcpDiskSessionSurvival, PRIMARY_CLIENT, RebootHostOptions, ScriptExecutionMode, SimWorld,
        SimWorldConfig, run_with_world,
    },
};
use anyhow::{Context, Result, ensure};
use canban_bot_connector::InboundEvent;
use canban_bots::{
    AgentRunStatus, ChannelPlatform, ChatContentPart, ChatMessage, ChatMessageStatus, MAIN_BOT_ID,
    MAIN_THREAD_ID, MAX_MESSAGES_PER_THREAD, PendingActionStatus, SwarmStatus,
};
use canban_types::{GLOBAL_PROJECT_ID, unqualified_entity_id};
use canban_ui::web_sync::WebSyncEngine;
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path, time::Duration};

const TARGET_HOST: &str = "remote-a";
const MOBILE_CLIENT: &str = "mobile-client";

const REBOOT_SCRIPT_WORKFLOW_YAML: &str = r#"schema: 12
id: reboot-script-flow
name: Reboot Script Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: run_script
steps:
  - id: run_script
    uses: script
    with:
      run: echo reboot-script-step
    next: finish
  - id: finish
    uses: complete
"#;

const REBOOT_AGENT_APPROVAL_WORKFLOW_YAML: &str = r#"schema: 12
id: reboot-agent-approval
name: Reboot Agent Approval Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: work
steps:
  - id: work
    uses: agent
    with:
      profile: codex
      instruction: Execute reboot test agent work
    next: gate
  - id: gate
    uses: approval
    with:
      title: Reboot Approval Gate
    next: finish
  - id: finish
    uses: complete
"#;

const REBOOT_DELIVERY_WORKFLOW_YAML: &str = r#"schema: 12
id: reboot-delivery
name: Reboot Delivery Flow
workspace:
  create_worktree: true
  sync_base: false
on:
  start:
    event: manual
    start_at: impl_work
steps:
  - id: impl_work
    stage: develop
    uses: agent
    with:
      profile: codex
      instruction: Implement worktree change for reboot merge batch test
    next: ship
  - id: ship
    stage: review
    uses: deliver
    with:
      target_branch: main
      strategy: rebase
      sync_upstream: false
      batch_size: 1
      test_command: sim-reboot-test
      max_conflict_attempts: 2
    next: finish
  - id: finish
    stage: review
    uses: complete
"#;

fn desktop_remote_call(world: &mut SimWorld, method: &str, mut params: Value) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert_with(|| json!(TARGET_HOST));
    }
    world.client_call(method, params, None)
}

fn mobile_remote_call(world: &mut SimWorld, method: &str, mut params: Value) -> Result<Value> {
    if let Some(obj) = params.as_object_mut() {
        obj.entry("host_id".to_owned())
            .or_insert_with(|| json!(TARGET_HOST));
    }
    world.client_call_on(MOBILE_CLIENT, method, params, None)
}

fn make_slow_permission_turn(prefix: &str, tool_call_id: &str) -> SimAcpScriptedTurn {
    SimAcpScriptedTurn {
        updates: vec![
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("{prefix} chunk-1 ") }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "chunk-2 " }
            }),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "chunk-3-after-perm" }
            }),
        ],
        permission_request: Some(SimAcpPermissionSpec {
            tool_call: json!({
                "toolCallId": tool_call_id,
                "title": "Run reboot-interrupted tool",
                "kind": "execute",
            }),
            ..SimAcpPermissionSpec::default()
        }),
        stop_reason: "end_turn".to_owned(),
        inter_chunk_delay_ms: 120,
        ..SimAcpScriptedTurn::default()
    }
}

fn make_simple_turn(text: &str) -> SimAcpScriptedTurn {
    SimAcpScriptedTurn {
        updates: vec![json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        })],
        stop_reason: "end_turn".to_owned(),
        ..SimAcpScriptedTurn::default()
    }
}

fn make_telegram_inbound(
    account_id: &str,
    update_id: i64,
    chat_id: &str,
    sender_id: &str,
    text: &str,
    timestamp_ms: u64,
) -> InboundEvent {
    InboundEvent {
        account_id: account_id.to_owned(),
        platform: ChannelPlatform::Telegram,
        update_id,
        chat_id: chat_id.to_owned(),
        topic_id: None,
        chat_title: None,
        is_group: false,
        message_id: format!("tg-msg-{update_id}"),
        sender_user_id: sender_id.to_owned(),
        sender_username: Some("owner".to_owned()),
        sender_display_name: "Owner".to_owned(),
        sender_is_bot: false,
        bot_hop_count: 0,
        mentions_bot: false,
        reply_to_bot: false,
        text: text.to_owned(),
        received_at_ms: timestamp_ms,
    }
}

fn list_thread_messages_desktop(world: &mut SimWorld, thread_id: &str) -> Result<Vec<ChatMessage>> {
    let val = desktop_remote_call(
        world,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD }),
    )?;
    Ok(serde_json::from_value(
        val.get("messages").cloned().unwrap_or_else(|| json!([])),
    )?)
}

fn list_thread_messages_mobile(world: &mut SimWorld, thread_id: &str) -> Result<Vec<ChatMessage>> {
    let val = mobile_remote_call(
        world,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD }),
    )?;
    Ok(serde_json::from_value(
        val.get("messages").cloned().unwrap_or_else(|| json!([])),
    )?)
}

fn list_thread_messages_web(
    world: &mut SimWorld,
    token: &str,
    thread_id: &str,
) -> Result<Vec<ChatMessage>> {
    let val = world.web_rpc(
        TARGET_HOST,
        token,
        "chat.messages.list",
        json!({ "thread_id": thread_id, "limit": MAX_MESSAGES_PER_THREAD }),
    )?;
    Ok(serde_json::from_value(
        val.get("messages").cloned().unwrap_or_else(|| json!([])),
    )?)
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "remote_host_reboot");
    cfg.remote_hosts = vec![TARGET_HOST.into()];
    cfg.framed_local_transport = true;
    cfg.script_execution_mode = ScriptExecutionMode::Herdr;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Add Mobile client (`mobile-client`) connected to `remote-a`.
        world.add_client(MOBILE_CLIENT, false)?;
        world.heal_and_quiesce(15_000)?;

        // Pair a real authenticated WebUI session directly against `remote-a:SIM_WEB_PORT`
        // (Desktop `web.pair.create` + cross-host `turmoil` `POST /api/auth/pair`).
        let (web_session_id, web_token) =
            world.web_pair_via_desktop(TARGET_HOST, &format!("RebootWeb-{seed}"))?;
        let mut web_ws = SimWebWsClient::connect(world, TARGET_HOST, &web_token)?;
        let mut web_engine = WebSyncEngine::new();
        web_engine.reset_for_session(Some(web_session_id.clone()));

        // Configure `max_agents = 4` on `remote-a` via Desktop RPC so concurrent workflow/merge/
        // chat turns in Phase 2/3 can run simultaneously before reboot.
        let _ = desktop_remote_call(world, "scheduler.configure", json!({ "max_agents": 4 }))?;

        // Create a global card on `remote-a` via Desktop so WebUI can queue a task update during
        // the reboot downtime window.
        let p1_card_resp = desktop_remote_call(
            world,
            "card.create",
            json!({
                "project_id": GLOBAL_PROJECT_ID,
                "title": format!("Pre-reboot card {seed}"),
                "body": "Created before remote host reboot",
                "request_key": format!("reboot-p1-card-create-{seed}"),
            }),
        )?;
        let p1_card_id = p1_card_resp["id"]
            .as_str()
            .or_else(|| p1_card_resp["card"]["id"].as_str())
            .context("p1 card.create missing id")?
            .to_owned();
        let p1_raw_card_id = unqualified_entity_id(&p1_card_id).to_owned();
        let p1_card_rev = p1_card_resp["revision"]
            .as_u64()
            .or_else(|| p1_card_resp["card"]["revision"].as_u64())
            .unwrap_or(1);

        // Seed `web_engine` with initial `app.state` over real turmoil HTTP so WebUI has the
        // pre-reboot card snapshot and `state_hash` before offline outbox queueing.
        let init_web_state_params = json!({ "view": "mobile" });
        let init_web_state = world.web_rpc(
            TARGET_HOST,
            &web_token,
            "app.state",
            init_web_state_params.clone(),
        )?;
        web_engine.record_online_read(
            "app.state",
            &init_web_state_params,
            &init_web_state,
            world.now_ms(),
        );
        let init_snap: canban_types::Snapshot =
            serde_json::from_value(init_web_state["snapshot"].clone())
                .context("deserialize initial mobile snapshot")?;
        web_engine.update_server_snapshot(init_snap);

        // =====================================================================
        // Phase 1: Mid-ACP Stream + Permission Prompt + Downtime Outbox +
        //          3 ACP Survival Modes (Preserve, DropSessions, RejectLoadUnsupported)
        // =====================================================================
        let acp = world
            .acp(TARGET_HOST)
            .context("remote-a SimAcpTransport missing")?;
        acp.enqueue_turn(make_slow_permission_turn(
            "PHASE1_PARTIAL",
            "tc-reboot-p1-1",
        ));

        let send1 = desktop_remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "text": format!("Start slow permission turn before reboot {seed}"),
                "client_request_key": format!("reboot-p1-send-1-{seed}"),
            }),
        )?;
        let p1_asst_id = send1["assistant_message_id"]
            .as_str()
            .context("Phase 1 chat.send missing assistant_message_id")?
            .to_owned();

        // Wait until partial Text chunk AND open permission PendingAction are visible on `remote-a`.
        world.wait_until(15_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            let has_perm = snap
                .pending_actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission");
            if !has_perm {
                return Ok(false);
            }
            let msgs = w
                .server(TARGET_HOST)
                .unwrap()
                .call(
                    "chat.messages.list",
                    json!({ "thread_id": MAIN_THREAD_ID, "limit": 50 }),
                )?;
            let parsed: Vec<ChatMessage> = serde_json::from_value(
                msgs.get("messages").cloned().unwrap_or_else(|| json!([])),
            )?;
            Ok(parsed.iter().any(|m| {
                m.id == p1_asst_id
                    && m.parts.iter().any(|p| {
                        matches!(p, ChatContentPart::Text { text } if text.contains("PHASE1_PARTIAL"))
                    })
            }))
        })?;

        // Observe partial text + open permission across Desktop, Mobile, AND WebUI!
        let pre_desktop_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
        let pre_mobile_msgs = list_thread_messages_mobile(world, MAIN_THREAD_ID)?;
        let pre_web_msgs = list_thread_messages_web(world, &web_token, MAIN_THREAD_ID)?;
        for (label, msgs) in [
            ("desktop", &pre_desktop_msgs),
            ("mobile", &pre_mobile_msgs),
            ("webui", &pre_web_msgs),
        ] {
            let asst = msgs
                .iter()
                .find(|m| m.id == p1_asst_id)
                .with_context(|| format!("{label} missing streaming assistant msg {p1_asst_id}"))?;
            ensure!(
                asst.parts.iter().any(|p| {
                    matches!(p, ChatContentPart::Text { text } if text.contains("PHASE1_PARTIAL"))
                }),
                "{label} did not observe partial pre-reboot text: {asst:?}"
            );
            ensure!(
                asst.parts
                    .iter()
                    .any(|p| matches!(p, ChatContentPart::ActionCard(c) if c.status == "open")),
                "{label} did not observe open permission ActionCard before reboot: {asst:?}"
            );
        }

        // Drain pre-reboot WS frames into `web_engine` so it tracks pre-reboot `push_seq`.
        while let Some(SimWsInbound::Frame { frame, .. }) = web_ws.try_recv() {
            let _ = web_engine.parse_ws_event_frame(&frame, world.now_ms());
        }

        let (pre_reboot_perm_action_id, pre_reboot_acp_sid) = {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let pa = snap
                .pending_actions
                .iter()
                .find(|a| a.status.is_open() && a.kind == "permission")
                .context("open permission action missing before reboot")?;
            let sid = snap
                .acp_sessions
                .iter()
                .find(|s| s.thread_id == MAIN_THREAD_ID && s.state.is_active())
                .and_then(|s| s.provider_session_id.clone())
                .context("active ACP provider_session_id missing before reboot")?;
            (pa.id.clone(), sid)
        };

        // Begin full remote host reboot (`Preserve` mode) with 15s downtime!
        let p1_reboot_opts = RebootHostOptions {
            downtime_ms: 15_000,
            reset_herdr: true,
            acp_disk_sessions: AcpDiskSessionSurvival::Preserve,
            tear_swarm_sidecar: false,
        };
        world.reboot_host_begin(TARGET_HOST, &p1_reboot_opts)?;
        world.advance(Duration::from_millis(5_000))?;

        // During downtime: enqueue follow-up `chat.send` from Desktop outbox.
        let followup_key = format!("reboot-p1-downtime-followup-{seed}");
        let offline_send = desktop_remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "text": format!("Downtime outbox follow-up after reboot {seed}"),
                "client_request_key": followup_key,
            }),
        )?;
        ensure!(
            offline_send["offline_queued"].as_bool() == Some(true),
            "expected Desktop chat.send during remote reboot downtime to queue offline: {offline_send}"
        );

        // During downtime: enqueue task update (`card.update`) from WebUI outbox!
        let web_updated_title = format!("WebUI downtime updated card {seed}");
        let web_offline_receipt = web_engine
            .try_enqueue_offline(
                "card.update",
                &json!({
                    "card_id": p1_raw_card_id,
                    "revision": p1_card_rev,
                    "title": web_updated_title,
                    "request_key": format!("reboot-p1-web-card-update-{seed}"),
                }),
                world.now_ms(),
            )
            .context("WebUI card.update must queue offline during downtime")??;
        ensure!(
            web_offline_receipt["offline_queued"].as_bool() == Some(true),
            "expected WebUI offline_queued receipt: {web_offline_receipt}"
        );

        // Finish remaining 10s downtime (total 15s), enqueue post-reboot ACP response, and boot!
        world.advance(Duration::from_millis(10_000))?;
        acp.enqueue_turn(make_simple_turn("PHASE1_PRESERVE_FOLLOWUP_OK"));
        world.reboot_host_complete(TARGET_HOST)?;
        world.quiesce_natural(30_000)?;

        // Verify WebUI session survived WITHOUT re-auth and replay WebUI offline outbox over real
        // `turmoil` HTTP (`world.web_rpc`)!
        let mut drained_web = 0usize;
        while web_engine.has_queued_ops() {
            let now = world.now_ms();
            let replay = web_engine
                .next_ready_replay(now)
                .context("expected ready WebUI outbox replay after reboot")?;
            let resp = world.web_rpc(
                TARGET_HOST,
                &web_token,
                replay.method,
                replay.params.clone(),
            )?;
            web_engine.record_replay_ok(&replay.mutation_id, &resp, now);
            drained_web += 1;
        }
        ensure!(
            drained_web >= 1,
            "expected WebUI outbox to drain >= 1 queued task update after reboot, got {drained_web}"
        );

        // Reconnect WebUI WS with the SAME pre-reboot `web_token` (no re-auth!) and verify
        // post-reboot WS frames with reset `push_seq` are NOT dropped by `WebSyncEngine`.
        web_ws.close();
        web_ws = SimWebWsClient::connect(world, TARGET_HOST, &web_token)?;
        let post_ws_card = world.web_rpc(
            TARGET_HOST,
            &web_token,
            "card.create",
            json!({
                "project_id": GLOBAL_PROJECT_ID,
                "title": format!("Post-reboot WS probe {seed}"),
                "request_key": format!("reboot-p1-ws-probe-{seed}"),
            }),
        )?;
        ensure!(
            post_ws_card["id"].is_string() || post_ws_card["card"]["id"].is_string(),
            "post-reboot web_rpc with existing session token failed: {post_ws_card}"
        );
        world.advance(Duration::from_millis(400))?;
        let mut saw_post_reboot_ws_frame = false;
        while let Some(SimWsInbound::Frame { frame, .. }) = web_ws.try_recv() {
            if web_engine
                .parse_ws_event_frame(&frame, world.now_ms())
                .is_some()
            {
                saw_post_reboot_ws_frame = true;
            }
        }
        ensure!(
            saw_post_reboot_ws_frame,
            "WebUI WS did not accept post-reboot event frames after server push_seq reset"
        );

        // Wait for Desktop follow-up turn to finish cleanly via `session/load`.
        world.quiesce_natural(20_000)?;

        // Verify Phase 1 assertions:
        // 1. Interrupted streaming message preserved & converged across Desktop/Mobile/WebUI (zero Streaming).
        let post_desktop_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
        let post_mobile_msgs = list_thread_messages_mobile(world, MAIN_THREAD_ID)?;
        let post_web_msgs = list_thread_messages_web(world, &web_token, MAIN_THREAD_ID)?;
        for (label, msgs) in [
            ("desktop", &post_desktop_msgs),
            ("mobile", &post_mobile_msgs),
            ("webui", &post_web_msgs),
        ] {
            ensure!(
                !msgs
                    .iter()
                    .any(|m| m.status == ChatMessageStatus::Streaming),
                "{label} still has a Streaming message after reboot recovery!"
            );
            let interrupted = msgs
                .iter()
                .find(|m| m.id == p1_asst_id)
                .with_context(|| format!("{label} lost interrupted message {p1_asst_id}"))?;
            ensure!(
                interrupted.parts.iter().any(|p| {
                    matches!(p, ChatContentPart::Text { text } if text.contains("PHASE1_PARTIAL"))
                }),
                "{label} lost pre-reboot partial text on {p1_asst_id}: {interrupted:?}"
            );
            // Orphaned permission ActionCard MUST be `"superseded"`, NOT `"open"`.
            let card = interrupted
                .parts
                .iter()
                .find_map(|p| match p {
                    ChatContentPart::ActionCard(c) if c.action_id == pre_reboot_perm_action_id => {
                        Some(c)
                    }
                    _ => None,
                })
                .with_context(|| {
                    format!("{label} missing permission ActionCard {pre_reboot_perm_action_id}")
                })?;
            ensure!(
                card.status == "superseded",
                "{label} inline ActionCard {} has status='{}' (expected 'superseded')",
                card.action_id,
                card.status
            );
            // Follow-up reply arrived exactly once.
            let followup_hits = msgs
                .iter()
                .filter(|m| {
                    m.parts.iter().any(|p| {
                        matches!(p, ChatContentPart::Text { text } if text.contains("PHASE1_PRESERVE_FOLLOWUP_OK"))
                    })
                })
                .count();
            ensure!(
                followup_hits == 1,
                "{label} expected exactly 1 post-reboot follow-up reply, got {followup_hits}"
            );
        }

        // 2. Orphaned permission PendingAction is `Superseded`.
        let all_actions_val = desktop_remote_call(world, "action.list", json!({ "limit": 200 }))?;
        let all_actions: Vec<canban_bots::PendingAction> = serde_json::from_value(
            all_actions_val
                .get("actions")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )?;
        let perm_action = all_actions
            .iter()
            .find(|a| a.id == pre_reboot_perm_action_id)
            .context("pre-reboot permission PendingAction missing after reboot")?;
        ensure!(
            perm_action.status == PendingActionStatus::Superseded,
            "expected orphaned permission PendingAction to be Superseded, got {:?}",
            perm_action.status
        );

        // 3. Queued Desktop outbox drained via `session/load` (`load_count >= 1`).
        let preserved_rec = acp
            .session_record(&pre_reboot_acp_sid)
            .context("pre-reboot ACP session record missing in Preserve mode")?;
        ensure!(
            preserved_rec.load_count >= 1,
            "expected post-reboot follow-up to resume via session/load (load_count >= 1), got {}",
            preserved_rec.load_count
        );

        // 4. Queued WebUI task update applied cleanly.
        {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let updated = snap
                .cards
                .iter()
                .find(|c| c.id == p1_raw_card_id)
                .context("p1 card missing after reboot")?;
            ensure!(
                updated.title == web_updated_title,
                "WebUI downtime outbox card.update did not apply: got '{}'",
                updated.title
            );
        }
        world.hit("remote_host_reboot.phase1_preserve_verified");

        // --- Phase 1b: Repeat reboot with `DropSessions` (-32002 -> session/new + context fallback) ---
        acp.enqueue_turn(make_slow_permission_turn(
            "PHASE1_DROP_PARTIAL",
            "tc-reboot-p1-drop",
        ));
        let _ = desktop_remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "text": format!("Turn before DropSessions reboot {seed}"),
                "client_request_key": format!("reboot-p1-drop-pre-{seed}"),
            }),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap
                .pending_actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission"))
        })?;
        world.reboot_host(
            TARGET_HOST,
            RebootHostOptions {
                downtime_ms: 5_000,
                reset_herdr: true,
                acp_disk_sessions: AcpDiskSessionSurvival::DropSessions,
                tear_swarm_sidecar: false,
            },
        )?;
        world.quiesce_natural(20_000)?;

        let prompts_before_drop_followup = acp.prompt_telemetry().len();
        acp.enqueue_turn(make_simple_turn("PHASE1_DROP_FALLBACK_OK"));
        let _ = desktop_remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "text": format!("Follow-up after DropSessions reboot {seed}"),
                "client_request_key": format!("reboot-p1-drop-post-{seed}"),
            }),
        )?;
        world.quiesce_natural(20_000)?;
        let telemetry_after_drop = acp.prompt_telemetry();
        ensure!(
            telemetry_after_drop.len() > prompts_before_drop_followup,
            "expected follow-up prompt after DropSessions reboot"
        );
        let drop_rec = telemetry_after_drop.last().unwrap();
        ensure!(
            drop_rec.acp_session_id != pre_reboot_acp_sid && drop_rec.turn_index == 0,
            "DropSessions (-32002) must fall back to a fresh session/new (turn_index=0), got id='{}' turn_index={}",
            drop_rec.acp_session_id,
            drop_rec.turn_index
        );
        ensure!(
            drop_rec.system_prompt_bytes > 0
                || drop_rec
                    .prompt_blocks
                    .iter()
                    .any(|b| b.contains("PHASE1_PARTIAL") || b.contains("Context")),
            "DropSessions (-32002) fallback turn missing compacted/system context: sys_bytes={} blocks={:?}",
            drop_rec.system_prompt_bytes,
            drop_rec.prompt_blocks
        );
        let drop_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
        ensure!(
            drop_msgs.iter().any(|m| {
                m.parts.iter().any(|p| {
                    matches!(p, ChatContentPart::Text { text } if text.contains("PHASE1_DROP_FALLBACK_OK"))
                })
            }),
            "DropSessions fallback reply missing"
        );
        let drop_sid = drop_rec.acp_session_id.clone();
        world.hit("remote_host_reboot.phase1_drop_sessions_verified");

        // --- Phase 1c: Repeat reboot with `RejectLoadUnsupported` (-32601 -> session/new fallback) ---
        acp.enqueue_turn(make_slow_permission_turn(
            "PHASE1_UNSUP_PARTIAL",
            "tc-reboot-p1-unsup",
        ));
        let _ = desktop_remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "text": format!("Turn before RejectLoadUnsupported reboot {seed}"),
                "client_request_key": format!("reboot-p1-unsup-pre-{seed}"),
            }),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap
                .pending_actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission"))
        })?;
        world.reboot_host(
            TARGET_HOST,
            RebootHostOptions {
                downtime_ms: 5_000,
                reset_herdr: true,
                acp_disk_sessions: AcpDiskSessionSurvival::RejectLoadUnsupported,
                tear_swarm_sidecar: false,
            },
        )?;
        world.quiesce_natural(20_000)?;

        acp.enqueue_turn(make_simple_turn("PHASE1_UNSUP_FALLBACK_OK"));
        let _ = desktop_remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "text": format!("Follow-up after RejectLoadUnsupported reboot {seed}"),
                "client_request_key": format!("reboot-p1-unsup-post-{seed}"),
            }),
        )?;
        world.quiesce_natural(20_000)?;
        let telemetry_after_unsup = acp.prompt_telemetry();
        let unsup_rec = telemetry_after_unsup.last().unwrap();
        ensure!(
            unsup_rec.acp_session_id != drop_sid && unsup_rec.turn_index == 0,
            "RejectLoadUnsupported (-32601) must fall back to a fresh session/new (turn_index=0), got id='{}' turn_index={}",
            unsup_rec.acp_session_id,
            unsup_rec.turn_index
        );
        ensure!(
            unsup_rec.system_prompt_bytes > 0
                || unsup_rec
                    .prompt_blocks
                    .iter()
                    .any(|b| b.contains("PHASE1_DROP_FALLBACK_OK") || b.contains("Context")),
            "RejectLoadUnsupported (-32601) fallback turn missing compacted/system context: sys_bytes={} blocks={:?}",
            unsup_rec.system_prompt_bytes,
            unsup_rec.prompt_blocks
        );
        let unsup_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
        ensure!(
            unsup_msgs.iter().any(|m| {
                m.parts.iter().any(|p| {
                    matches!(p, ChatContentPart::Text { text } if text.contains("PHASE1_UNSUP_FALLBACK_OK"))
                })
            }),
            "RejectLoadUnsupported fallback reply missing"
        );
        // Restore Preserve mode on ACP fake for Phase 2/3.
        acp.on_host_reboot(AcpDiskSessionSurvival::Preserve);
        oracle.check_quiescent_invariants(world)?;
        world.hit("remote_host_reboot.phase1_reject_load_unsupported_verified");

        // =====================================================================
        // Phase 2: Mid-PTY `herdr` + Workflow `script`/`agent`/`approval` + `MergeBatch`
        // =====================================================================
        let repo_path = world.project_dir(&format!("reboot-repo-{seed}"))?;
        let exec = world
            .exec_runner(TARGET_HOST)
            .context("remote-a SimExec missing")?;
        exec.register_git_repo(&repo_path, SimGitRepo::default());
        // Fail attempt 1 of `sim-reboot-test` so `MergeBatch` enters `running` with `@merger`!
        exec.enqueue_shell_outcomes(
            "sim-reboot-test",
            [
                SimShellOutcome::fail(1, "", "simulated test failure before reboot\n"),
                SimShellOutcome::ok("all tests passed after reboot\n"),
            ],
        );
        exec.set_shell_default(
            "sim-reboot-test",
            SimShellOutcome::ok("all tests passed after reboot\n"),
        );

        let proj_resp = desktop_remote_call(
            world,
            "project.create",
            json!({
                "name": format!("Reboot Phase2 Repo {seed}"),
                "directory": repo_path,
                "target_branch": "main",
                "request_key": format!("reboot-p2-proj-{seed}"),
            }),
        )?;
        let pid = proj_resp["id"]
            .as_str()
            .or_else(|| proj_resp["project"]["id"].as_str())
            .context("project.create missing id")?
            .to_owned();

        // Install all three workflows on this project via Desktop `workflow.sources` + `workflow.apply`.
        let wf_sources =
            world.client_call("workflow.sources", json!({ "project_id": pid }), Some(&pid))?;
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid,
                "revision": wf_sources["revision"],
                "sources": [
                    { "filename": "reboot-script-flow.yaml", "source": REBOOT_SCRIPT_WORKFLOW_YAML },
                    { "filename": "reboot-agent-approval.yaml", "source": REBOOT_AGENT_APPROVAL_WORKFLOW_YAML },
                    { "filename": "reboot-delivery.yaml", "source": REBOOT_DELIVERY_WORKFLOW_YAML },
                ],
                "request_key": format!("reboot-p2-wf-apply-{seed}"),
            }),
            Some(&pid),
        )?;

        // 1. Interactive PTY (`terminal.create`).
        let core_id_before_p2 = world.herdr(TARGET_HOST).unwrap().core_id();
        let term_resp = world.client_call(
            "terminal.create",
            json!({
                "project_id": pid,
                "name": "Reboot Shell",
                "request_key": format!("reboot-p2-term-1-{seed}"),
            }),
            Some(&pid),
        )?;
        let pre_term_id = unqualified_entity_id(
            term_resp["id"]
                .as_str()
                .or_else(|| term_resp["terminal"]["id"].as_str())
                .context("terminal.create missing id")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap.terminals.iter().any(|t| {
                t.id == pre_term_id
                    && t.runtime
                        .as_ref()
                        .is_some_and(|r| r.connection == "connected")
            }))
        })?;

        // 1b. Active `ConfigurationSession` (`configuration.open` via Desktop RPC) — directly
        //     tests GAP 3 (must transition to `"failed"`, never `"unknown"`, with zero slot leak).
        let cfg_open_resp = world.client_call(
            "configuration.open",
            json!({
                "host_id": TARGET_HOST,
                "project_id": pid,
            }),
            Some(&pid),
        )?;
        let cfg_session_id = unqualified_entity_id(
            cfg_open_resp["terminal_id"]
                .as_str()
                .or_else(|| cfg_open_resp["id"].as_str())
                .context("configuration.open missing terminal_id")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap.configuration_sessions.iter().any(|s| {
                s.id == cfg_session_id
                    && matches!(s.state.as_str(), "starting" | "running" | "working")
            }))
        })?;

        // 2. `waiting_script` WorkflowRun (via `ScriptExecutionMode::Herdr`).
        let script_card_resp = world.client_call(
            "card.create",
            json!({
                "project_id": pid,
                "title": format!("Script Card {seed}"),
                "request_key": format!("reboot-p2-card-script-{seed}"),
            }),
            Some(&pid),
        )?;
        let script_cid = script_card_resp["id"]
            .as_str()
            .or_else(|| script_card_resp["card"]["id"].as_str())
            .context("script card missing id")?
            .to_owned();
        let raw_script_cid = unqualified_entity_id(&script_cid).to_owned();
        let _ = world.client_call(
            "workflow.start",
            json!({
                "project_id": pid,
                "workflow_id": "reboot-script-flow",
                "entry": "start",
                "card_id": script_cid,
                "request_key": format!("reboot-p2-start-script-{seed}"),
            }),
            Some(&pid),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_script_cid.as_str()) && r.state == "waiting_script"
            }))
        })?;

        // 3. `waiting_approval` WorkflowRun (start agent -> completes immediately -> lands in `waiting_approval`).
        acp.enqueue_turn(make_simple_turn("Approval card agent work complete."));
        let appr_card_resp = world.client_call(
            "card.create",
            json!({
                "project_id": pid,
                "title": format!("Approval Card {seed}"),
                "request_key": format!("reboot-p2-card-appr-{seed}"),
            }),
            Some(&pid),
        )?;
        let appr_cid = appr_card_resp["id"]
            .as_str()
            .or_else(|| appr_card_resp["card"]["id"].as_str())
            .context("approval card missing id")?
            .to_owned();
        let raw_appr_cid = unqualified_entity_id(&appr_cid).to_owned();
        let _ = world.client_call(
            "workflow.start",
            json!({
                "project_id": pid,
                "workflow_id": "reboot-agent-approval",
                "entry": "start",
                "card_id": appr_cid,
                "request_key": format!("reboot-p2-start-appr-{seed}"),
            }),
            Some(&pid),
        )?;
        world.wait_until(15_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_appr_cid.as_str()) && r.state == "waiting_approval"
            }))
        })?;

        // 4. `waiting_agent` WorkflowRun (held open via permission prompt so it's live at reboot).
        acp.enqueue_turn(make_slow_permission_turn(
            "WF_AGENT_WORK",
            "tc-reboot-p2-agent",
        ));
        let agent_card_resp = world.client_call(
            "card.create",
            json!({
                "project_id": pid,
                "title": format!("Agent Card {seed}"),
                "request_key": format!("reboot-p2-card-agent-{seed}"),
            }),
            Some(&pid),
        )?;
        let agent_cid = agent_card_resp["id"]
            .as_str()
            .or_else(|| agent_card_resp["card"]["id"].as_str())
            .context("agent card missing id")?
            .to_owned();
        let raw_agent_cid = unqualified_entity_id(&agent_cid).to_owned();
        let _ = world.client_call(
            "workflow.start",
            json!({
                "project_id": pid,
                "workflow_id": "reboot-agent-approval",
                "entry": "start",
                "card_id": agent_cid,
                "request_key": format!("reboot-p2-start-agent-{seed}"),
            }),
            Some(&pid),
        )?;
        world.wait_until(15_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_agent_cid.as_str()) && r.state == "waiting_agent"
            }) && snap
                .pending_actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission"))
        })?;

        // 5. Active ACP-backed `MergeBatch` (`running`) on `remote-a`.
        acp.enqueue_turn(make_slow_permission_turn(
            "DELIVERY_IMPL",
            "tc-reboot-p2-deliver-impl",
        ));
        acp.set_hold_merge_queue_turns(true);
        let deliv_card_resp = world.client_call(
            "card.create",
            json!({
                "project_id": pid,
                "title": format!("MergeBatch Card {seed}"),
                "request_key": format!("reboot-p2-card-deliv-{seed}"),
            }),
            Some(&pid),
        )?;
        let deliv_cid = deliv_card_resp["id"]
            .as_str()
            .or_else(|| deliv_card_resp["card"]["id"].as_str())
            .context("delivery card missing id")?
            .to_owned();
        let raw_deliv_cid = unqualified_entity_id(&deliv_cid).to_owned();
        let _ = world.client_call(
            "workflow.start",
            json!({
                "project_id": pid,
                "workflow_id": "reboot-delivery",
                "entry": "start",
                "card_id": deliv_cid,
                "request_key": format!("reboot-p2-start-deliv-{seed}"),
            }),
            Some(&pid),
        )?;
        // Wait for delivery card worktree & its permission prompt, commit a change, and release it
        // so it enters `ship` (`deliver`) -> `sim-reboot-test` fails -> `MergeBatch` enters `running`!
        let mut deliv_wt = String::new();
        let mut deliv_perm_id = String::new();
        world.wait_until(15_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            let card = snap.cards.iter().find(|c| c.id == raw_deliv_cid);
            let wt = card
                .and_then(|c| c.worktree.as_deref())
                .filter(|p| Path::new(p).is_dir());
            let perm = snap.pending_actions.iter().find(|a| {
                a.status.is_open()
                    && a.kind == "permission"
                    && a.payload
                        .get("tool_call")
                        .and_then(|tc| tc.get("toolCallId"))
                        .and_then(|v| v.as_str())
                        == Some("tc-reboot-p2-deliver-impl")
            });
            if let (Some(wt_path), Some(pa)) = (wt, perm) {
                deliv_wt = wt_path.to_owned();
                deliv_perm_id = pa.id.clone();
                return Ok(true);
            }
            Ok(false)
        })?;
        exec.commit_in_worktree(&deliv_wt, "feat: reboot merge batch commit")?;
        let _ = desktop_remote_call(
            world,
            "action.resolve",
            json!({
                "action_id": deliv_perm_id,
                "option_id": "allow_once",
                "resolution_request_key": format!("reboot-p2-deliv-impl-allow-{seed}"),
            }),
        )?;

        // Wait until `MergeBatch` is actively `running` on `test_failure`!
        let wait_mb = world.wait_until(20_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap
                .merge_batches
                .iter()
                .any(|b| b.failure_kind.as_deref() == Some("test_failure") && b.state == "running"))
        });
        if let Err(err) = wait_mb {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            anyhow::bail!(
                "{err:#} | wf_runs={:?} | merge_batches={:?} | pending_actions={:?}",
                snap.workflow_runs
                    .iter()
                    .map(|r| (&r.id, &r.card_id, &r.state, &r.step, &r.error))
                    .collect::<Vec<_>>(),
                snap.merge_batches,
                snap.pending_actions
            );
        }
        let batch_id = {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            snap.merge_batches
                .iter()
                .find(|b| b.state == "running")
                .context("running MergeBatch missing before Phase 2 reboot")?
                .id
                .clone()
        };
        let prompts_before_p2_reboot = acp.prompt_telemetry().len();

        // Execute full Phase 2 remote host reboot (12s downtime, `reset_herdr: true`)!
        world.reboot_host(
            TARGET_HOST,
            RebootHostOptions {
                downtime_ms: 12_000,
                reset_herdr: true,
                acp_disk_sessions: AcpDiskSessionSurvival::Preserve,
                tear_swarm_sidecar: false,
            },
        )?;

        // Release merge queue hold so the automatically resumed `MergeBatch` can complete its ACP
        // turn cleanly after reboot!
        acp.set_hold_merge_queue_turns(false);
        world.quiesce_natural(30_000)?;

        // Verify `herdr` core_id changed & 0 surviving pre-reboot PTYs.
        let core_id_after_p2 = world.herdr(TARGET_HOST).unwrap().core_id();
        ensure!(
            core_id_after_p2 != core_id_before_p2,
            "herdr core_id did not change across full host reboot: still '{core_id_after_p2}'"
        );
        ensure!(
            world
                .herdr(TARGET_HOST)
                .unwrap()
                .terminal_addresses()
                .is_empty(),
            "expected 0 surviving pre-reboot PTYs in herdr after full host reboot"
        );

        // Verify interactive PTY is `replaced` & `finished`, and a new `terminal.create` works!
        {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let old_term = snap
                .terminals
                .iter()
                .find(|t| t.id == pre_term_id)
                .context("pre-reboot interactive terminal missing from snapshot")?;
            let rt = old_term
                .runtime
                .as_ref()
                .context("pre-reboot interactive terminal missing runtime")?;
            ensure!(
                rt.connection == "replaced" && rt.state == "finished",
                "expected pre-reboot PTY to be replaced/finished, got connection='{}' state='{}'",
                rt.connection,
                rt.state
            );
        }
        let new_term_resp = world.client_call(
            "terminal.create",
            json!({
                "project_id": pid,
                "name": "Post-Reboot Shell",
                "request_key": format!("reboot-p2-term-2-{seed}"),
            }),
            Some(&pid),
        )?;
        let post_term_id = unqualified_entity_id(
            new_term_resp["id"]
                .as_str()
                .or_else(|| new_term_resp["terminal"]["id"].as_str())
                .context("post-reboot terminal.create missing id")?,
        )
        .to_owned();
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap.terminals.iter().any(|t| {
                t.id == post_term_id
                    && t.runtime.as_ref().is_some_and(|r| {
                        r.connection == "connected"
                            && r.core_id.as_deref() == Some(core_id_after_p2.as_str())
                    })
            }))
        })?;

        // Verify `ConfigurationSession` transitioned cleanly to `"failed"` (not `"unknown"` / `"running"`).
        {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let cfg_sess = snap
                .configuration_sessions
                .iter()
                .find(|s| s.id == cfg_session_id)
                .context("pre-reboot ConfigurationSession missing from snapshot")?;
            ensure!(
                cfg_sess.state == "failed",
                "expected pre-reboot ConfigurationSession '{}' to transition to 'failed' (GAP 3), got '{}'",
                cfg_sess.id,
                cfg_sess.state
            );
        }

        // Verify `waiting_script` detected the Herdr Core identity change, recorded `outcome == "failed"`
        // + error, and transitioned out of `waiting_script` into `waiting_approval` for human recovery.
        {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let script_wf = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_script_cid.as_str()))
                .context("script workflow_run missing after reboot")?;
            let step_outcome = script_wf
                .outputs
                .get("run_script")
                .and_then(|o| o.get("outcome"))
                .and_then(|v| v.as_str());
            ensure!(
                script_wf.state == "waiting_approval"
                    && step_outcome == Some("failed")
                    && script_wf
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("failed")),
                "waiting_script WorkflowRun must exit with failed outcome into waiting_approval after herdr reboot, got state='{}' outcome={step_outcome:?} error={:?}",
                script_wf.state,
                script_wf.error
            );
        }

        // Verify `waiting_agent` transitioned to `failed` and retries cleanly via `card.continue`!
        let (agent_card_rev, agent_wf_state) = {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let wf = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_agent_cid.as_str()))
                .context("agent workflow_run missing after reboot")?;
            let rev = snap
                .cards
                .iter()
                .find(|c| c.id == raw_agent_cid)
                .context("agent card missing")?
                .revision;
            (rev, wf.state.clone())
        };
        ensure!(
            agent_wf_state == "failed",
            "expected interrupted waiting_agent WorkflowRun to transition to 'failed', got '{agent_wf_state}'"
        );
        acp.enqueue_turn(make_simple_turn("Retried agent step succeeded."));
        let _ = world.client_call(
            "card.continue",
            json!({
                "card_id": agent_cid,
                "revision": agent_card_rev,
                "request_key": format!("reboot-p2-agent-continue-{seed}"),
            }),
            Some(&pid),
        )?;
        world.wait_until(15_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(raw_agent_cid.as_str())
                    && r.state == "waiting_approval"
            }))
        })?;

        // Verify `waiting_approval` survived reboot and completes on `workflow.decide`!
        let (appr_wf_id, appr_wf_visit, appr_card_rev) = {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let wf = snap
                .workflow_runs
                .iter()
                .find(|r| r.card_id.as_deref() == Some(raw_appr_cid.as_str()))
                .context("approval workflow_run missing after reboot")?;
            ensure!(
                wf.state == "waiting_approval",
                "waiting_approval WorkflowRun did not survive reboot: state='{}'",
                wf.state
            );
            let rev = snap
                .cards
                .iter()
                .find(|c| c.id == raw_appr_cid)
                .context("approval card missing")?
                .revision;
            (wf.id.clone(), wf.visit, rev)
        };
        let _ = world.client_call(
            "workflow.decide",
            json!({
                "run_id": appr_wf_id,
                "visit": appr_wf_visit,
                "revision": appr_card_rev,
                "decision": "approve",
                "request_key": format!("reboot-p2-appr-decide-{seed}"),
            }),
            Some(&pid),
        )?;
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap
                .workflow_runs
                .iter()
                .any(|r| r.id == appr_wf_id && r.state == "completed"))
        })?;

        // Verify `MergeBatch` automatically resumed from `queued` -> `@merger` ran once -> report
        // `batch.report(completed)` -> passing tests -> merged & `active_count_at == 0`!
        let post_p2_prompts = acp.prompt_telemetry();
        let resumed_batch_prompts = post_p2_prompts[prompts_before_p2_reboot..]
            .iter()
            .filter(|p| {
                p.prompt_blocks
                    .iter()
                    .any(|b| b.contains("Server restarted while resolving merge batch"))
            })
            .count();
        ensure!(
            resumed_batch_prompts == 1,
            "expected MergeBatch to automatically resume with exactly 1 restart prompt, got {resumed_batch_prompts}"
        );

        let batch_state = {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            snap.merge_batches
                .iter()
                .find(|b| b.id == batch_id)
                .map(|b| b.state.clone())
                .unwrap_or_default()
        };
        if batch_state == "running" {
            let _ = world.client_call(
                "batch.report",
                json!({
                    "batch_id": batch_id,
                    "state": "completed",
                    "message": "Fixed test after reboot",
                    "request_key": format!("reboot-p2-batch-done-{seed}"),
                }),
                Some(&pid),
            )?;
        }
        world.wait_until(20_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap
                .merge_batches
                .iter()
                .any(|b| b.id == batch_id && b.state == "completed"))
        })?;
        world.quiesce_natural(15_000)?;
        {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let now_ms = world.server(TARGET_HOST).unwrap().now_ms();
            let active_slots = canban_scheduler::active_count_at(&snap, now_ms);
            ensure!(
                active_slots == 0,
                "Phase 2 max_agents slot leak after MergeBatch completion: active_count_at={active_slots}"
            );
        }
        oracle.check_quiescent_invariants(world)?;
        world.hit("remote_host_reboot.phase2_herdr_workflow_mergebatch_verified");

        // =====================================================================
        // Phase 3: Mid-Subagent/Swarm + `BotSchedule` + External Channel + Full Parity
        // =====================================================================
        acp.state().lock().unwrap().scripted_turns.clear();
        // 3a. Create a `BotSchedule` (`* * * * *`) whose `next_run_at` falls inside 65s downtime!
        let sched_resp = desktop_remote_call(
            world,
            "bot.schedule.create",
            json!({
                "name": format!("Reboot Cron {seed}"),
                "cron": "* * * * *",
                "timezone": "UTC",
                "prompt": "Scheduled heartbeat check",
                "scope_id": GLOBAL_PROJECT_ID,
                "request_key": format!("reboot-p3-sched-create-{seed}"),
            }),
        )?;
        let sched_id = unqualified_entity_id(
            sched_resp["schedule"]["id"]
                .as_str()
                .context("bot.schedule.create missing schedule.id")?,
        )
        .to_owned();

        // 3b. Create a Telegram channel account on `remote-a` and trigger an inbound ACP turn
        //     that stays in-flight across the reboot!
        let channel = world
            .channel_transport(TARGET_HOST)
            .context("remote-a SimChannelTransport missing")?;
        let tg_acc_resp = desktop_remote_call(
            world,
            "channel.account.create",
            json!({
                "platform": "telegram",
                "name": "Reboot Telegram",
                "token": "7999111:AAH-sim-reboot-telegram-token",
                "default_bot_id": MAIN_BOT_ID,
                "policy": {
                    "dm_policy": "open",
                    "dm_scope": "per_peer",
                    "group_policy": "open",
                    "group_sender_policy": "everyone_untrusted",
                    "group_trigger": "always",
                    "owner_user_ids": ["owner-reboot"],
                    "allowlisted_user_ids": [],
                    "ambient_buffer_limit": 10,
                    "max_bot_hops": 2,
                },
            }),
        )?;
        let tg_account_id = unqualified_entity_id(
            tg_acc_resp["account"]["id"]
                .as_str()
                .context("channel.account.create missing account.id")?,
        )
        .to_owned();

        // 3c. Seed an active subagent + `agy` swarm on `MAIN_THREAD_ID`, and also trigger a slow
        //     Telegram-backed ACP turn!
        let swarm_source = world
            .swarm_source(TARGET_HOST)
            .context("remote-a SimSwarmSource missing")?;
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "subagent-reboot-1",
                    "title": "Agent",
                    "kind": "other",
                    "status": "in_progress",
                    "rawInput": {
                        "description": "Reboot subagent worker",
                        "subagent_type": "general-purpose",
                    }
                }),
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Coordinating swarm before reboot..." }
                }),
            ],
            permission_request: Some(SimAcpPermissionSpec {
                tool_call: json!({
                    "toolCallId": "tc-reboot-p3-swarm",
                    "title": "Subagent permission before reboot",
                    "kind": "execute",
                }),
                ..SimAcpPermissionSpec::default()
            }),
            stop_reason: "end_turn".to_owned(),
            inter_chunk_delay_ms: 80,
            ..SimAcpScriptedTurn::default()
        });
        let _ = desktop_remote_call(
            world,
            "chat.send",
            json!({
                "thread_id": MAIN_THREAD_ID,
                "text": format!("Spawn subagent and swarm before Phase 3 reboot {seed}"),
                "client_request_key": format!("reboot-p3-swarm-send-{seed}"),
            }),
        )?;
        world.wait_until(15_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            Ok(snap
                .pending_actions
                .iter()
                .any(|a| a.status.is_open() && a.kind == "permission"))
        })?;

        let p3_provider_sid = {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            snap.acp_sessions
                .iter()
                .find(|s| s.thread_id == MAIN_THREAD_ID && s.state.is_active())
                .and_then(|s| s.provider_session_id.clone())
                .context("Phase 3 active ACP provider_session_id missing")?
        };
        swarm_source.upsert_swarm(
            "agy",
            &p3_provider_sid,
            format!("swarm-reboot-{seed}"),
            "Phase 3 Reboot Swarm",
            SwarmStatus::Active,
            vec![],
        );
        swarm_source.upsert_member(
            "agy",
            &p3_provider_sid,
            canban_runtimes::ObservedSwarmMember {
                name: "worker-reboot-1".to_owned(),
                role: Some("implementer".to_owned()),
                status: AgentRunStatus::Running,
                child_session_id: Some(format!("child-reboot-{seed}")),
                latest_activity: Some("Running build".to_owned()),
                ..Default::default()
            },
        );

        // Explicitly assert pre-reboot orchestration (subagent + permission badge) is ingested
        // BEFORE reboot so post-reboot reconciliation assertions can NEVER pass vacuously!
        world.wait_until(10_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            let main_th = snap.chat_threads.iter().find(|t| t.id == MAIN_THREAD_ID);
            Ok(main_th
                .and_then(|t| t.active_orchestration.as_ref())
                .is_some_and(|b| b.active_subagents >= 1))
        })?;
        let pre_p3_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
        ensure!(
            pre_p3_msgs.iter().any(|m| {
                m.parts.iter().any(|p| {
                    matches!(
                        p,
                        ChatContentPart::Subagent { status, .. }
                            if matches!(
                                status.as_str(),
                                "running" | "pending_init" | "waiting" | "waiting_permission"
                            )
                    )
                })
            }),
            "expected an active inline Subagent part on MAIN_THREAD_ID BEFORE Phase 3 reboot"
        );

        // Push inbound Telegram message and wait for its slow ACP turn to start!
        acp.enqueue_turn(make_slow_permission_turn(
            "TG_REBOOT_TURN",
            "tc-reboot-p3-tg",
        ));
        let tg_now = world.server(TARGET_HOST).unwrap().now_ms();
        channel.push_inbound(make_telegram_inbound(
            &tg_account_id,
            9001,
            "dm-owner-reboot",
            "owner-reboot",
            "Please check production status before reboot",
            tg_now,
        ));
        let _ = world.server(TARGET_HOST).unwrap().poll_channels_once()?;
        world.wait_until(15_000, |w| {
            let snap = w.server(TARGET_HOST).unwrap().snapshot()?;
            let tg_thread = snap
                .chat_threads
                .iter()
                .find(|t| t.id.contains("channel:") || t.id.contains(&tg_account_id));
            let Some(th) = tg_thread else {
                return Ok(false);
            };
            Ok(snap
                .acp_sessions
                .iter()
                .any(|s| s.thread_id == th.id && s.state.is_active()))
        })?;

        // Full Phase 3 remote host reboot with 65s downtime (> 1 min cron interval) and
        // `tear_swarm_sidecar: true`!
        let before_p3_reboot_ms = world.server(TARGET_HOST).unwrap().now_ms();
        world.reboot_host(
            TARGET_HOST,
            RebootHostOptions {
                downtime_ms: 65_000,
                reset_herdr: true,
                acp_disk_sessions: AcpDiskSessionSurvival::Preserve,
                tear_swarm_sidecar: true,
            },
        )?;
        let after_p3_boot_ms = world.server(TARGET_HOST).unwrap().now_ms();
        world.quiesce_natural(30_000)?;

        // 1. Assert orchestration reconciled (`active_orchestration` cleared, no open permission,
        //    and inline Subagent part transitioned to terminal with `pending_action_id == None`).
        {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let main_th = snap
                .chat_threads
                .iter()
                .find(|t| t.id == MAIN_THREAD_ID)
                .context("MAIN_THREAD_ID missing after Phase 3 reboot")?;
            ensure!(
                main_th.active_orchestration.is_none(),
                "expected active_orchestration to be cleared after reboot, got {:?}",
                main_th.active_orchestration
            );
            ensure!(
                !snap
                    .pending_actions
                    .iter()
                    .any(|a| a.status.is_open() && a.kind == "permission"),
                "expected 0 open permission actions after Phase 3 reboot"
            );
        }
        {
            let post_p3_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
            let mut saw_reconciled_subagent = false;
            for m in &post_p3_msgs {
                for p in &m.parts {
                    if let ChatContentPart::Subagent {
                        status,
                        pending_action_id,
                        ..
                    } = p
                    {
                        ensure!(
                            matches!(
                                status.as_str(),
                                "cancelled" | "stopped" | "failed" | "completed"
                            ),
                            "inline Subagent part remained non-terminal ('{status}') after reboot"
                        );
                        ensure!(
                            pending_action_id.is_none(),
                            "inline Subagent part retained stale pending_action_id={pending_action_id:?} after reboot"
                        );
                        saw_reconciled_subagent = true;
                    }
                }
            }
            ensure!(
                saw_reconciled_subagent,
                "expected reconciled inline Subagent part on MAIN_THREAD_ID after Phase 3 reboot"
            );
        }

        // 2. Assert `BotSchedule` advanced `next_run_at` past boot without a missed-cron storm!
        {
            let snap = world.server(TARGET_HOST).unwrap().snapshot()?;
            let sched = snap
                .bot_schedules
                .iter()
                .find(|s| s.id == sched_id)
                .context("BotSchedule missing after Phase 3 reboot")?;
            let next_run = sched
                .next_run_at
                .context("enabled BotSchedule missing next_run_at after reboot")?;
            ensure!(
                next_run >= after_p3_boot_ms && next_run > before_p3_reboot_ms + 60_000,
                "BotSchedule next_run_at ({next_run}) did not advance cleanly past 65s downtime boot ({after_p3_boot_ms})"
            );
            let post_p3_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
            let schedule_trigger_count = post_p3_msgs
                .iter()
                .filter(|m| m.sender_id.starts_with("schedule:"))
                .count();
            ensure!(
                schedule_trigger_count <= 1,
                "BotSchedule missed-cron storm detected after 65s downtime: {schedule_trigger_count} schedule triggers"
            );
        }

        // 3. Assert Telegram received EXACTLY ONE restart-interruption notice!
        let _ = world.server(TARGET_HOST).unwrap().poll_channels_once()?;
        world.wait_until(10_000, |_| {
            let sent = channel.recorded_for(&tg_account_id);
            Ok(sent
                .iter()
                .any(|m| m.text.contains("interrupted by a server restart")))
        })?;
        let notice_count_after_first = channel
            .recorded_for(&tg_account_id)
            .iter()
            .filter(|m| m.text.contains("interrupted by a server restart"))
            .count();
        ensure!(
            notice_count_after_first == 1,
            "expected exactly 1 Telegram restart-interruption notice after reboot, got {notice_count_after_first}"
        );

        // Second quick reboot MUST NOT duplicate the Telegram restart-interruption notice!
        world.reboot_host(
            TARGET_HOST,
            RebootHostOptions {
                downtime_ms: 2_000,
                reset_herdr: true,
                acp_disk_sessions: AcpDiskSessionSurvival::Preserve,
                tear_swarm_sidecar: false,
            },
        )?;
        world.quiesce_natural(20_000)?;
        let _ = world.server(TARGET_HOST).unwrap().poll_channels_once()?;
        let notice_count_after_second = channel
            .recorded_for(&tg_account_id)
            .iter()
            .filter(|m| m.text.contains("interrupted by a server restart"))
            .count();
        ensure!(
            notice_count_after_second == 1,
            "expected NO duplicate Telegram restart-interruption notice on second reboot, got {notice_count_after_second}"
        );

        // 4. Full Task/Conversation/Bot content parity across Desktop + Mobile + WebUI!
        let server_snap = world.server(TARGET_HOST).unwrap().snapshot()?;
        let server_msgs: Vec<ChatMessage> = serde_json::from_value(
            world
                .server(TARGET_HOST)
                .unwrap()
                .call(
                    "chat.messages.list",
                    json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
                )?
                .get("messages")
                .cloned()
                .unwrap_or_else(|| json!([])),
        )?;
        let final_desktop_msgs = list_thread_messages_desktop(world, MAIN_THREAD_ID)?;
        let final_mobile_msgs = list_thread_messages_mobile(world, MAIN_THREAD_ID)?;
        let final_web_msgs = list_thread_messages_web(world, &web_token, MAIN_THREAD_ID)?;
        assert_chat_messages_content_complete(&server_msgs, &final_desktop_msgs, "desktop/main")?;
        assert_chat_messages_content_complete(&server_msgs, &final_mobile_msgs, "mobile/main")?;
        assert_chat_messages_content_complete(&server_msgs, &final_web_msgs, "webui/main")?;

        // Verify full Desktop, Mobile, and WebUI snapshot convergence against `remote-a`!
        let desktop_merged = world.client_merged_snapshot()?;
        let mobile_merged = world.client_merged_snapshot_on(MOBILE_CLIENT)?;
        let no_conflicts = BTreeSet::new();
        assert_host_converged(TARGET_HOST, &server_snap, &desktop_merged, &no_conflicts)?;
        assert_host_converged(TARGET_HOST, &server_snap, &mobile_merged, &no_conflicts)?;

        let web_state = world.web_rpc(
            TARGET_HOST,
            &web_token,
            "app.state",
            json!({ "view": "mobile" }),
        )?;
        let web_snap: canban_types::Snapshot =
            serde_json::from_value(web_state["snapshot"].clone())
                .context("deserialize final WebUI snapshot")?;
        assert_webui_snapshot_converged(&server_snap, &web_snap, TARGET_HOST)?;
        ensure!(
            world.clients[PRIMARY_CLIENT].client().is_some()
                && world.clients[MOBILE_CLIENT].client().is_some(),
            "Desktop and Mobile clients must remain live and connected"
        );

        oracle.check_final_invariants(world)?;
        InvariantOracle::check_wire_dedup_invariants(world)?;
        world.hit("remote_host_reboot.phase3_orchestration_schedule_channel_parity_verified");

        Ok(finalize_digest(world))
    })
}
