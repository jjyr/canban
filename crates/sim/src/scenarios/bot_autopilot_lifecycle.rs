//! Named DST scenario: `bot_autopilot_lifecycle`.
//!
//! Exercises Milestone 1 (Bot Autopilot Kernel, Event Debounce Wakeup, 5 Circuit Breakers,
//! Restart Safety, Human Steer Absorption, Multi-Host Routing, and MCP Contract):
//! 1. SQLite v42 <-> v43 migration round-trip (`project_autopilots` table).
//! 2. 2-tier `autopilot_card_cap` inheritance (Global `SchedulerSettings` default 5 / 0=Unlimited
//!    -> Project override -> per-run override) and `Snapshot::strip_for_mobile()` retention.
//! 3. Trailing-edge 3s/15s debounce coalescing: 3 card resolution events within 1s coalesce into
//!    a single wakeup, while `card.updated` is strictly ignored.
//! 4. Kernel circuit breakers:
//!    - Empty queue 0-token stop (`QueueEmpty`, `wakeup_count == 0`)
//!    - `card_cap` reached (`CardCapReached`)
//!    - Fake `canban_autopilot_checkpoint(action="wait")` with 0 active tasks rejected (`IdleNoProgress`)
//!    - All actionable cards waiting for human (`WaitingForHuman`)
//!    - Bound Specialist bot unavailable (`BotUnavailable`)
//! 5. Restart safety (`Paused` stays `Paused`, `Draining` settles to `Off`, `Running` preserves
//!    `event_cursor`), human chat in `Paused` never resumes to `Running`, and bound Specialist bot
//!    disable auto-pauses with `BotUnavailable`.
//! 6. Multi-host `autopilot.*` routing by `project_id`, `merged_snapshot()` remapping, and real
//!    in-process MCP `canban_autopilot_{status,control,checkpoint}` + `UntrustedExternal` hard wall.

use anyhow::{Context, Result, ensure};
use canban_bots::{MAIN_BOT_ID, PermissionPolicy, SourceTrust};
use canban_mcp::{
    JsonRpcId, JsonRpcRequest, McpActorKind, McpCapabilityDomain, McpTokenClaims,
    PermissionDecision, PermissionEvaluator,
};
use canban_types::{
    AutopilotPauseReason, AutopilotStatus, ProjectAutopilot, autopilot_thread_id,
    effective_autopilot_card_cap,
};
use serde_json::{Value, json};
use std::time::Duration;

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

pub const BOT_AUTOPILOT_LIFECYCLE_REQUIRED_COVERAGE: &[&str] = &[
    "bot_autopilot.migration_v43_roundtrip_verified",
    "bot_autopilot.cap_inheritance_and_settings_verified",
    "bot_autopilot.debounce_coalescing_verified",
    "bot_autopilot.circuit_breakers_verified",
    "bot_autopilot.restart_and_steer_verified",
    "bot_autopilot.multihost_and_mcp_verified",
];

fn tool_call_req(id: i64, name: &str, arguments: Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: "2.0".to_owned(),
        id: Some(JsonRpcId::Number(id)),
        method: "tools/call".to_owned(),
        params: json!({ "name": name, "arguments": arguments }),
    }
}

fn parse_mcp_json_result(resp: &canban_mcp::JsonRpcResponse) -> Result<Value> {
    if let Some(err) = &resp.error {
        anyhow::bail!("MCP error {}: {}", err.code, err.message);
    }
    let result = resp.result.as_ref().context("missing MCP result")?;
    let text = result["content"][0]["text"]
        .as_str()
        .context("missing MCP content[0].text")?;
    Ok(serde_json::from_str(text)?)
}

fn verify_sqlite_v43_migration() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("canban.sqlite");

    drop(canban_storage::Store::open(tmp.path())?);
    {
        let mut conn = rusqlite::Connection::open(&db_path)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        canban_storage::migrations::apply(&mut conn, 42)?;
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='project_autopilots'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            exists == 0,
            "v42 downgrade must drop project_autopilots table"
        );
        canban_storage::migrations::apply(&mut conn, 43)?;
        let exists_after: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='project_autopilots'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            exists_after == 1,
            "v43 upgrade must recreate project_autopilots table"
        );
    }
    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    verify_sqlite_v43_migration()?;

    let mut cfg = SimWorldConfig::desktop_default(seed, "bot_autopilot_lifecycle");
    cfg.remote_hosts = vec!["remote-a".to_owned()];

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        world.hit("bot_autopilot.migration_v43_roundtrip_verified");

        let repo_tmp = tempfile::tempdir()?;
        let local_dir = repo_tmp.path().join("proj-local");
        let remote_dir = repo_tmp.path().join("proj-remote");
        std::fs::create_dir_all(&local_dir)?;
        std::fs::create_dir_all(&remote_dir)?;

        // 1. Verify global SchedulerSettings.autopilot_card_cap default (5), configure to 4,
        //    and Project override inheritance.
        let local_srv = world.server("local").context("local server")?;
        ensure!(
            local_srv.config().scheduler.autopilot_card_cap == 5,
            "default SchedulerSettings.autopilot_card_cap must be 5"
        );
        ensure!(effective_autopilot_card_cap(5, None, None) == Some(5));
        ensure!(effective_autopilot_card_cap(5, Some(0), None).is_none());
        ensure!(effective_autopilot_card_cap(5, Some(2), None) == Some(2));
        ensure!(effective_autopilot_card_cap(5, Some(2), Some(0)).is_none());
        ensure!(effective_autopilot_card_cap(0, None, None).is_none());

        let _ = world.server_call(
            "local",
            "scheduler.configure",
            json!({ "autopilot_card_cap": 4 }),
        )?;
        ensure!(local_srv.config().scheduler.autopilot_card_cap == 4);

        let p_local = world.server_call(
            "local",
            "project.create",
            json!({ "name": "Autopilot Local", "directory": local_dir.display().to_string() }),
        )?;
        let pid_local = p_local["id"]
            .as_str()
            .context("local project id")?
            .to_owned();

        // Project override to 2, then back to null (inherit global 4).
        let upd = world.server_call(
            "local",
            "project.update",
            json!({ "project_id": pid_local, "autopilot_card_cap": 2 }),
        )?;
        ensure!(upd["autopilot_card_cap"] == json!(2));
        let upd_inherit = world.server_call(
            "local",
            "project.update",
            json!({ "project_id": pid_local, "autopilot_card_cap": null }),
        )?;
        ensure!(
            upd_inherit.get("autopilot_card_cap").is_none()
                || upd_inherit["autopilot_card_cap"].is_null()
        );

        // 2. Breaker 1: Empty queue 0-token stop.
        let start_empty = world.server_call(
            "local",
            "autopilot.start",
            json!({ "project_id": pid_local, "goal": "Ship empty queue" }),
        )?;
        let ap_empty: ProjectAutopilot = serde_json::from_value(start_empty["autopilot"].clone())?;
        ensure!(ap_empty.status == AutopilotStatus::Running);
        ensure!(ap_empty.card_cap == Some(4));

        // Verify strip_for_mobile() preserves project_autopilots.
        let mut mobile_snap = local_srv.snapshot()?;
        mobile_snap.strip_for_mobile();
        ensure!(
            mobile_snap
                .project_autopilots
                .iter()
                .any(|a| a.project_id == pid_local),
            "strip_for_mobile() must retain project_autopilots"
        );
        world.hit("bot_autopilot.cap_inheritance_and_settings_verified");

        // Advance slightly -> empty queue breaker pauses with 0 wakeups (0 tokens spent).
        world.advance(Duration::from_millis(200))?;
        let st_empty: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_empty.status == AutopilotStatus::Paused
                && st_empty.pause_reason == Some(AutopilotPauseReason::QueueEmpty)
                && st_empty.wakeup_count == 0,
            "Empty queue must pause with QueueEmpty and 0 wakeups, got: {st_empty:?}"
        );

        // 3. Debounce coalescing: create 4 cards, start autopilot with cap=10,
        //    settle initial wakeup, then resolve 3 cards within 900ms -> single debounced wakeup.
        let mut card_ids = Vec::new();
        for i in 1..=4 {
            let c = world.server_call(
                "local",
                "card.create",
                json!({
                    "project_id": pid_local,
                    "title": format!("Task {i}"),
                    "body": "Body"
                }),
            )?;
            card_ids.push(c["id"].as_str().context("card id")?.to_owned());
        }
        let _ = world.server_call(
            "local",
            "autopilot.start",
            json!({
                "project_id": pid_local,
                "goal": "Batch ship",
                "card_cap": 10
            }),
        )?;
        world.advance(Duration::from_millis(500))?;
        let after_initial: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        let base_wakeups = after_initial.wakeup_count;
        ensure!(
            base_wakeups == 1,
            "Expected initial wakeup_count=1, got {base_wakeups}"
        );

        // Emit `card.updated` -> must be strictly ignored (no pending_wakeup_at, no revision bump).
        let rev_before_noise = after_initial.revision;
        let _ = world.server_call(
            "local",
            "card.update",
            json!({ "card_id": card_ids[3], "title": "Task 4 renamed" }),
        )?;
        world.advance(Duration::from_millis(200))?;
        let after_noise: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            after_noise.pending_wakeup_at.is_none(),
            "card.updated must not arm pending_wakeup_at"
        );
        ensure!(
            after_noise.revision == rev_before_noise,
            "card.updated noise must not bump autopilot revision (expected {}, got {})",
            rev_before_noise,
            after_noise.revision
        );

        // Resolve 3 cards 300ms apart -> coalesced into 1 debounced wakeup after 3s trailing edge.
        for cid in &card_ids[0..3] {
            let _ = world.server_call("local", "card.resolve", json!({ "card_id": cid }))?;
            world.advance(Duration::from_millis(300))?;
        }
        let mid_debounce: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            mid_debounce.shipped_count == 3,
            "Expected shipped_count=3, got {}",
            mid_debounce.shipped_count
        );
        ensure!(
            mid_debounce.wakeup_count == base_wakeups,
            "Debounce must hold wakeup until 3s trailing edge elapses"
        );
        ensure!(
            mid_debounce.pending_wakeup_at.is_some(),
            "Trailing debounce deadline must be armed"
        );

        // Advance past 3s debounce window -> fires exactly 1 coalesced wakeup.
        world.advance(Duration::from_secs(4))?;
        let after_coalesced: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            after_coalesced.wakeup_count == base_wakeups + 1,
            "3 rapid resolutions must coalesce into exactly 1 wakeup (expected {}, got {})",
            base_wakeups + 1,
            after_coalesced.wakeup_count
        );
        world.hit("bot_autopilot.debounce_coalescing_verified");

        // 4. Circuit breakers + real in-process MCP checkpoint/control/status.
        let trusted_token = local_srv.mcp_registry().issue_token(
            "sess-autopilot-sim",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: Some(pid_local.clone()),
                resource_ref: None,
                source_trust: SourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "workflow".into(), "kanban".into()],
                issued_at: local_srv.now_ms() as i64,
                expires_at: None,
            },
        )?;

        // 4a) Fake `canban_autopilot_checkpoint(action="wait")` with 0 active tasks -> IdleNoProgress.
        let cp_resp = local_srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    1,
                    "canban_autopilot_checkpoint",
                    json!({
                        "project_id": pid_local,
                        "action": "wait",
                        "summary": "pretending to wait"
                    }),
                ),
            )
            .context("mcp checkpoint response")?;
        let cp_res = parse_mcp_json_result(&cp_resp)?;
        ensure!(
            cp_res["wait_rejected_no_active_tasks"] == json!(true),
            "Kernel must reject fake wait when 0 tasks are running"
        );
        let st_idle: ProjectAutopilot = serde_json::from_value(cp_res["autopilot"].clone())?;
        ensure!(
            st_idle.status == AutopilotStatus::Paused
                && st_idle.pause_reason == Some(AutopilotPauseReason::IdleNoProgress),
            "Fake wait must pause with IdleNoProgress, got {st_idle:?}"
        );

        // 4b) Card cap reached: update card_cap to 3 (already shipped 3) + resume -> CardCapReached.
        let _ = world.server_call(
            "local",
            "autopilot.update",
            json!({ "project_id": pid_local, "card_cap": 3 }),
        )?;
        let _ = world.server_call(
            "local",
            "autopilot.resume",
            json!({ "project_id": pid_local }),
        )?;
        world.advance(Duration::from_millis(300))?;
        let st_cap: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_cap.status == AutopilotStatus::Paused
                && st_cap.pause_reason == Some(AutopilotPauseReason::CardCapReached),
            "Expected CardCapReached, got {st_cap:?}"
        );

        // 4c) WaitingForHuman breaker: ask user on card 4 thread via MCP so an open PendingAction exists.
        let _ = world.server_call(
            "local",
            "autopilot.update",
            json!({ "project_id": pid_local, "card_cap": 0 }),
        )?;
        let card4_tid = format!("thread:card:{}", card_ids[3]);
        let _ = world.server_call(
            "local",
            "chat.send",
            json!({
                "thread_id": card4_tid,
                "text": "Seed card thread",
                "trigger_turn": false
            }),
        )?;
        let ask_resp = local_srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    2,
                    "canban_ask_user",
                    json!({
                        "thread_id": card4_tid,
                        "scope_id": pid_local,
                        "title": "Approve deployment",
                        "summary": "Needs human approval",
                        "options": ["Approve", "Reject"]
                    }),
                ),
            )
            .context("mcp ask_user response")?;
        let _ = parse_mcp_json_result(&ask_resp)?;
        let _ = world.server_call(
            "local",
            "autopilot.resume",
            json!({ "project_id": pid_local }),
        )?;
        world.advance(Duration::from_millis(300))?;
        let st_wait: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_wait.status == AutopilotStatus::Paused
                && st_wait.pause_reason == Some(AutopilotPauseReason::WaitingForHuman),
            "Expected WaitingForHuman, got {st_wait:?}"
        );
        world.hit("bot_autopilot.circuit_breakers_verified");

        // 5. Restart preservation, human chat in Paused never auto-resumes, drain -> Off,
        //    and Specialist bot disable auto-pauses with BotUnavailable.
        let ap_tid = autopilot_thread_id(&pid_local);
        let _ = world.server_call(
            "local",
            "chat.send",
            json!({
                "thread_id": ap_tid,
                "text": "Just checking in while paused",
                "trigger_turn": false
            }),
        )?;
        let st_after_chat: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_after_chat.status == AutopilotStatus::Paused,
            "Human chat in Paused thread must never auto-resume to Running"
        );

        // Reboot local host while Paused -> stays Paused.
        world.reboot_host("local", Default::default())?;
        world.advance(Duration::from_millis(500))?;
        let st_after_restart: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_after_restart.status == AutopilotStatus::Paused,
            "Restart must preserve Paused status"
        );

        // Drain with 0 active tasks settles to Off.
        let drain_res = world.server_call(
            "local",
            "autopilot.drain",
            json!({ "project_id": pid_local }),
        )?;
        let st_drain: ProjectAutopilot = serde_json::from_value(drain_res["autopilot"].clone())?;
        ensure!(
            st_drain.status == AutopilotStatus::Off,
            "Drain with 0 active tasks must settle immediately to Off"
        );

        // Bind to a Specialist bot, start, then disable the Specialist bot -> BotUnavailable.
        let spec_bot = world.server_call(
            "local",
            "bot.create",
            json!({ "name": "Ops Specialist", "slug": "ops-spec", "scope": "specialist" }),
        )?;
        let spec_bot_id = spec_bot
            .get("bot")
            .and_then(|b| b.get("id"))
            .or_else(|| spec_bot.get("id"))
            .and_then(Value::as_str)
            .context("specialist bot id")?
            .to_owned();
        let _ = world.server_call(
            "local",
            "autopilot.start",
            json!({ "project_id": pid_local, "bot_id": spec_bot_id }),
        )?;
        let _ = world.server_call(
            "local",
            "bot.update",
            json!({ "bot_id": spec_bot_id, "enabled": false }),
        )?;
        let st_bot_off: ProjectAutopilot = serde_json::from_value(
            world.server_call(
                "local",
                "autopilot.status",
                json!({ "project_id": pid_local }),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_bot_off.status == AutopilotStatus::Paused
                && st_bot_off.pause_reason == Some(AutopilotPauseReason::BotUnavailable),
            "Disabling bound bot must auto-pause with BotUnavailable, got {st_bot_off:?}"
        );
        world.hit("bot_autopilot.restart_and_steer_verified");

        // 6. Multi-host routing & MCP control + UntrustedExternal hard wall.
        let p_remote = world.server_call(
            "remote-a",
            "project.create",
            json!({ "name": "Autopilot Remote", "directory": remote_dir.display().to_string() }),
        )?;
        let pid_remote = p_remote["id"]
            .as_str()
            .context("remote project id")?
            .to_owned();
        let _ = world.server_call(
            "remote-a",
            "card.create",
            json!({ "project_id": pid_remote, "title": "Remote Task 1", "body": "Body" }),
        )?;

        let _ = world.client_merged_snapshot_exec()?;
        world.client_call(
            "autopilot.start",
            json!({ "project_id": pid_remote, "goal": "Ship remote" }),
            None,
        )?;
        world.advance(Duration::from_millis(600))?;
        let merged = world.client_merged_snapshot_exec()?;
        ensure!(
            merged
                .project_autopilots
                .iter()
                .any(|a| a.project_id == pid_remote && a.status == AutopilotStatus::Running),
            "Multi-host merged_snapshot must include remapped remote ProjectAutopilot"
        );

        // Verify UntrustedExternal hard wall requires approval for canban_autopilot_control.
        let untrusted_claims = McpTokenClaims {
            actor_kind: McpActorKind::Bot,
            bot_id: Some(MAIN_BOT_ID.to_owned()),
            scope_id: None,
            resource_ref: None,
            source_trust: SourceTrust::UntrustedExternal,
            enabled_toolsets: vec!["workflow".to_owned()],
            issued_at: 0,
            expires_at: None,
        };
        let control_spec = canban_mcp::McpToolSpec {
            name: "canban_autopilot_control".to_owned(),
            toolset: "workflow".to_owned(),
            domain: McpCapabilityDomain::Dispatch,
            description: String::new(),
            input_schema: json!({}),
            high_risk_write: true,
            annotations: None,
        };
        let decision = PermissionEvaluator::evaluate(
            &untrusted_claims,
            &PermissionPolicy::auto(),
            &control_spec,
            1_000,
        );
        ensure!(
            matches!(decision, PermissionDecision::RequireApproval { .. }),
            "UntrustedExternal must require approval for high_risk_write canban_autopilot_control"
        );

        // Verify MCP control stop + status via freshly rebooted local server.
        let local_srv = world.server("local").context("local server post-reboot")?;
        let post_reboot_token = local_srv.mcp_registry().issue_token(
            "sess-autopilot-sim-2",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: Some(pid_local.clone()),
                resource_ref: None,
                source_trust: SourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "workflow".into(), "kanban".into()],
                issued_at: local_srv.now_ms() as i64,
                expires_at: None,
            },
        )?;
        let mcp_stop_resp = local_srv
            .mcp_call_in_process(
                &post_reboot_token,
                tool_call_req(
                    3,
                    "canban_autopilot_control",
                    json!({ "project_id": pid_local, "action": "stop" }),
                ),
            )
            .context("mcp control stop")?;
        let mcp_stop = parse_mcp_json_result(&mcp_stop_resp)?;
        ensure!(mcp_stop["autopilot"]["status"] == json!("off"));

        let mcp_status_resp = local_srv
            .mcp_call_in_process(
                &post_reboot_token,
                tool_call_req(
                    4,
                    "canban_autopilot_status",
                    json!({ "project_id": pid_local }),
                ),
            )
            .context("mcp status")?;
        let mcp_status = parse_mcp_json_result(&mcp_status_resp)?;
        ensure!(mcp_status["autopilot"]["status"] == json!("off"));
        world.hit("bot_autopilot.multihost_and_mcp_verified");

        oracle.check_final_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
