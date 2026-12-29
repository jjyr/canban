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

use anyhow::{Context, Result, anyhow, ensure};
use canban_bots::{MAIN_BOT_ID, PermissionPolicy, SourceTrust};
use canban_mcp::{
    JsonRpcId, JsonRpcRequest, McpActorKind, McpCapabilityDomain, McpTokenClaims,
    PermissionDecision, PermissionEvaluator,
};
use canban_types::{
    AUTOPILOT_GOAL_MAX_CHARS, AUTOPILOT_SUMMARY_MAX_CHARS, AutopilotPauseReason, AutopilotStatus,
    ProjectAutopilot, autopilot_thread_id, effective_autopilot_card_cap,
};
use serde_json::{Value, json};
use std::time::Duration;

use crate::{
    exec::SimGitRepo,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    webui_sim::WebUiSimSession,
    world::{PRIMARY_CLIENT, SimWorldConfig, run_with_world},
};

pub const BOT_AUTOPILOT_LIFECYCLE_REQUIRED_COVERAGE: &[&str] = &[
    "bot_autopilot.migration_v43_roundtrip_verified",
    "bot_autopilot.cap_inheritance_and_settings_verified",
    "bot_autopilot.debounce_coalescing_verified",
    "bot_autopilot.circuit_breakers_verified",
    "bot_autopilot.restart_and_steer_verified",
    "bot_autopilot.multihost_and_mcp_verified",
    "bot_autopilot.mcp_update_task_stage_move_verified",
    "bot_autopilot.mcp_trigger_workflow_mapping_verified",
    "bot_autopilot.local_only_sync_base_guard_verified",
    "bot_autopilot.early_workflow_failure_journals_and_wakes_verified",
];

const FACTORY_LOCAL_SYNC_BASE_YAML: &str = r#"schema: 12
id: factory-local-flow
name: Factory Local Flow
workspace:
  create_worktree: true
  sync_base: true
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  develop:
    event: card.column_entered
    match:
      column: develop
    start_at: build
  manual_build:
    event: manual
    start_at: build
steps:
  - id: build
    uses: agent
    with:
      bot: main
      instruction: Implement the task.
    next: __end
  - id: __end
    uses: complete
"#;

const FACTORY_BROKEN_WORKTREE_YAML: &str = r#"schema: 12
id: factory-broken-wt
name: Factory Broken Worktree
workspace:
  create_worktree: true
  sync_base: false
  base_branch: invalid..base-branch
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
on:
  develop:
    event: card.column_entered
    match:
      column: develop
    start_at: build
steps:
  - id: build
    uses: agent
    with:
      bot: main
      instruction: Implement the task.
    next: __end
  - id: __end
    uses: complete
"#;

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

        let _ = world.client_call(
            "scheduler.configure",
            json!({ "host_id": "local", "autopilot_card_cap": 4 }),
            None,
        )?;
        ensure!(local_srv.config().scheduler.autopilot_card_cap == 4);

        let p_local = world.client_call(
            "project.create",
            json!({ "host_id": "local", "name": "Autopilot Local", "directory": local_dir.display().to_string() }),
            None,
        )?;
        let pid_local = p_local["id"]
            .as_str()
            .context("local project id")?
            .to_owned();

        // Project override to 2, then back to null (inherit global 4).
        let upd = world.client_call(
            "project.update",
            json!({ "project_id": pid_local, "autopilot_card_cap": 2 }),
            Some(&pid_local),
        )?;
        ensure!(upd["autopilot_card_cap"] == json!(2));
        let upd_inherit = world.client_call(
            "project.update",
            json!({ "project_id": pid_local, "autopilot_card_cap": null }),
            Some(&pid_local),
        )?;
        ensure!(
            upd_inherit.get("autopilot_card_cap").is_none()
                || upd_inherit["autopilot_card_cap"].is_null()
        );

        // 2. Breaker 1: Empty queue 0-token stop + word-boundary ellipsis truncation on overlong
        //    `goal` and `pause_summary` (never mid-word hard slice without trailing `…`).
        let overlong_goal = format!(
            "{}supercalifragilistic trailing words",
            "ship deterministic queue items cleanly ".repeat(7)
        );
        ensure!(
            overlong_goal.chars().count() > AUTOPILOT_GOAL_MAX_CHARS,
            "test overlong_goal must exceed AUTOPILOT_GOAL_MAX_CHARS"
        );
        let start_empty = world.client_call(
            "autopilot.start",
            json!({ "project_id": pid_local, "goal": overlong_goal }),
            Some(&pid_local),
        )?;
        let ap_empty: ProjectAutopilot = serde_json::from_value(start_empty["autopilot"].clone())?;
        ensure!(ap_empty.status == AutopilotStatus::Running);
        ensure!(ap_empty.card_cap == Some(4));
        let sanitized_goal = ap_empty
            .goal
            .as_deref()
            .context("expected sanitized goal on autopilot.start")?;
        ensure!(
            sanitized_goal.chars().count() <= AUTOPILOT_GOAL_MAX_CHARS
                && sanitized_goal.ends_with("cleanly…")
                && !sanitized_goal.contains("superc"),
            "overlong goal must truncate cleanly on word boundary with '…' within {AUTOPILOT_GOAL_MAX_CHARS} chars, got ({} chars): {sanitized_goal:?}",
            sanitized_goal.chars().count()
        );

        let unbroken_goal = format!(
            "https://example.com/{}",
            "x".repeat(AUTOPILOT_GOAL_MAX_CHARS)
        );
        let upd_unbroken = world.client_call(
            "autopilot.update",
            json!({ "project_id": pid_local, "goal": unbroken_goal }),
            Some(&pid_local),
        )?;
        let ap_unbroken: ProjectAutopilot =
            serde_json::from_value(upd_unbroken["autopilot"].clone())?;
        let sanitized_unbroken = ap_unbroken
            .goal
            .as_deref()
            .context("expected sanitized unbroken goal")?;
        ensure!(
            sanitized_unbroken.chars().count() == AUTOPILOT_GOAL_MAX_CHARS
                && sanitized_unbroken.ends_with('…'),
            "unbroken overlong goal must fallback cleanly to exact budget with '…', got ({} chars): {sanitized_unbroken:?}",
            sanitized_unbroken.chars().count()
        );

        let overlong_summary = format!(
            "{}now awaiting unsplitboundarytoken trailing details",
            "paused after verifying queue state ".repeat(4)
        );
        ensure!(
            overlong_summary.chars().count() > AUTOPILOT_SUMMARY_MAX_CHARS,
            "test overlong_summary must exceed AUTOPILOT_SUMMARY_MAX_CHARS"
        );
        let pause_trunc = world.client_call(
            "autopilot.pause",
            json!({ "project_id": pid_local, "summary": overlong_summary }),
            Some(&pid_local),
        )?;
        let ap_pause_trunc: ProjectAutopilot =
            serde_json::from_value(pause_trunc["autopilot"].clone())?;
        let sanitized_summary = ap_pause_trunc
            .pause_summary
            .as_deref()
            .context("expected sanitized pause_summary on autopilot.pause")?;
        ensure!(
            sanitized_summary.chars().count() <= AUTOPILOT_SUMMARY_MAX_CHARS
                && sanitized_summary.ends_with("awaiting…")
                && !sanitized_summary.contains("unspli"),
            "overlong pause_summary must truncate cleanly on word boundary with '…' within {AUTOPILOT_SUMMARY_MAX_CHARS} chars, got ({} chars): {sanitized_summary:?}",
            sanitized_summary.chars().count()
        );

        // Restart cleanly with short goal to exercise empty queue 0-token breaker.
        let _ = world.client_call(
            "autopilot.start",
            json!({ "project_id": pid_local, "goal": "Ship empty queue" }),
            Some(&pid_local),
        )?;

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
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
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
            let c = world.client_call(
                "card.create",
                json!({
                    "project_id": pid_local,
                    "title": format!("Task {i}"),
                    "body": "Body"
                }),
                Some(&pid_local),
            )?;
            card_ids.push(c["id"].as_str().context("card id")?.to_owned());
        }
        let _ = world.client_call(
            "autopilot.start",
            json!({
                "project_id": pid_local,
                "goal": "Batch ship",
                "card_cap": 10
            }),
            Some(&pid_local),
        )?;
        world.advance(Duration::from_millis(500))?;
        let after_initial: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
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
        let _ = world.client_call(
            "card.update",
            json!({ "card_id": card_ids[3], "title": "Task 4 renamed" }),
            Some(&pid_local),
        )?;
        world.advance(Duration::from_millis(200))?;
        let after_noise: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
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
            let _ =
                world.client_call("card.resolve", json!({ "card_id": cid }), Some(&pid_local))?;
            world.advance(Duration::from_millis(300))?;
        }
        let mid_debounce: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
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
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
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
        let _ = world.client_call(
            "autopilot.update",
            json!({ "project_id": pid_local, "card_cap": 3 }),
            Some(&pid_local),
        )?;
        let _ = world.client_call(
            "autopilot.resume",
            json!({ "project_id": pid_local }),
            Some(&pid_local),
        )?;
        world.advance(Duration::from_millis(300))?;
        let st_cap: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_cap.status == AutopilotStatus::Paused
                && st_cap.pause_reason == Some(AutopilotPauseReason::CardCapReached),
            "Expected CardCapReached, got {st_cap:?}"
        );

        // 4c) WaitingForHuman breaker: ask user on card 4 thread via MCP so an open PendingAction exists.
        let _ = world.client_call(
            "autopilot.update",
            json!({ "project_id": pid_local, "card_cap": 0 }),
            Some(&pid_local),
        )?;
        let card4_tid = format!("thread:card:{}", card_ids[3]);
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": card4_tid,
                "text": "Seed card thread",
                "trigger_turn": false
            }),
            Some(&pid_local),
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
        let _ = world.client_call(
            "autopilot.resume",
            json!({ "project_id": pid_local }),
            Some(&pid_local),
        )?;
        world.advance(Duration::from_millis(300))?;
        let st_wait: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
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
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": ap_tid,
                "text": "Just checking in while paused",
                "trigger_turn": false
            }),
            Some(&pid_local),
        )?;
        let st_after_chat: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_after_chat.status == AutopilotStatus::Paused,
            "Human chat in Paused thread must never auto-resume to Running"
        );

        // Reboot local host while Paused -> stays Paused.
        world.reboot_host("local", Default::default())?;
        world.heal_and_quiesce(5_000)?;
        let st_after_restart: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_after_restart.status == AutopilotStatus::Paused,
            "Restart must preserve Paused status"
        );

        // Drain with 0 active tasks settles to Off.
        let drain_res = world.client_call(
            "autopilot.drain",
            json!({ "project_id": pid_local }),
            Some(&pid_local),
        )?;
        let st_drain: ProjectAutopilot = serde_json::from_value(drain_res["autopilot"].clone())?;
        ensure!(
            st_drain.status == AutopilotStatus::Off,
            "Drain with 0 active tasks must settle immediately to Off"
        );

        // Create a fresh actionable card so autopilot stays Running (not WaitingForHuman)
        // across framed transport latency while disabling the bound Specialist bot.
        let _ = world.client_call(
            "card.create",
            json!({
                "project_id": pid_local,
                "title": "Task 5 (Specialist Bot Disable)",
                "body": "Body"
            }),
            Some(&pid_local),
        )?;

        // Bind to a Specialist bot, start, then disable the Specialist bot -> BotUnavailable.
        let spec_bot = world.client_call(
            "bot.create",
            json!({ "host_id": "local", "name": "Ops Specialist", "slug": "ops-spec", "scope": "specialist" }),
            Some(&pid_local),
        )?;
        let spec_bot_id = spec_bot
            .get("bot")
            .and_then(|b| b.get("id"))
            .or_else(|| spec_bot.get("id"))
            .and_then(Value::as_str)
            .context("specialist bot id")?
            .to_owned();
        let _ = world.client_call(
            "autopilot.start",
            json!({ "project_id": pid_local, "bot_id": spec_bot_id }),
            Some(&pid_local),
        )?;
        let _ = world.client_call(
            "bot.update",
            json!({ "host_id": "local", "bot_id": spec_bot_id, "enabled": false }),
            Some(&pid_local),
        )?;
        let st_bot_off: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            st_bot_off.status == AutopilotStatus::Paused
                && st_bot_off.pause_reason == Some(AutopilotPauseReason::BotUnavailable),
            "Disabling bound bot must auto-pause with BotUnavailable, got {st_bot_off:?}"
        );
        world.hit("bot_autopilot.restart_and_steer_verified");

        // 6. Multi-host 1-RTT WAN fast-path, thread_id ownership routing, WebUI hydration & MCP control.
        let mut web = WebUiSimSession::new(world, "local-server", seed ^ 0xA070, 150, 150)?;
        web.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;

        let p_remote = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Autopilot Remote", "directory": remote_dir.display().to_string() }),
            None,
        )?;
        let pid_remote = p_remote["id"]
            .as_str()
            .context("remote project id")?
            .to_owned();
        let _ = world.client_call(
            "card.create",
            json!({ "project_id": pid_remote, "title": "Remote Task 1", "body": "Body" }),
            Some(&pid_remote),
        )?;

        world.heal_and_quiesce(15_000)?;

        // Inject 3,000ms virtual WAN RTT on PRIMARY_CLIENT <-> remote-a and verify ALL 6
        // `autopilot.*` RPCs complete in 1 RTT (< 2 RTTs) plus immediate `autopilot.thread_id`
        // ownership routing with mismatched `active_project_id = Some(&pid_local)`.
        let one_way_ms = 1_500u64;
        let rtt_ms = one_way_ms * 2;
        let min_single_rtt_ms = rtt_ms.saturating_sub(50);
        let max_single_rtt_ms = rtt_ms + one_way_ms;
        world.set_link_latency(
            PRIMARY_CLIENT,
            "remote-a",
            Duration::from_millis(one_way_ms),
        );

        let t0 = world.now_ms();
        let remote_start = world.client_call(
            "autopilot.start",
            json!({ "project_id": pid_remote, "goal": "Ship remote" }),
            Some(&pid_local),
        )?;
        let start_elapsed = world.now_ms().saturating_sub(t0);
        ensure!(
            start_elapsed >= min_single_rtt_ms && start_elapsed < max_single_rtt_ms,
            "autopilot.start on remote-a took {start_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms for rtt={rtt_ms}ms)"
        );
        let remote_ap_tid = remote_start["autopilot"]["thread_id"]
            .as_str()
            .context("remote autopilot.start missing autopilot.thread_id")?
            .to_owned();

        // Immediate follow-up `chat.messages.list` for `remote_ap_tid` with mismatched
        // `active_project_id = Some(&pid_local)` and NO `host_id` must route to `remote-a`
        // via `entity_ownership.claim_entity_id(...)` in 1 RTT.
        let t_tid = world.now_ms();
        let remote_tid_msgs = world.client_call(
            "chat.messages.list",
            json!({ "thread_id": remote_ap_tid, "limit": 20 }),
            Some(&pid_local),
        )?;
        let tid_elapsed = world.now_ms().saturating_sub(t_tid);
        ensure!(
            remote_tid_msgs["messages"].is_array(),
            "immediate chat.messages.list for remote autopilot.thread_id missing messages: {remote_tid_msgs}"
        );
        ensure!(
            tid_elapsed >= min_single_rtt_ms && tid_elapsed < max_single_rtt_ms,
            "immediate chat.messages.list for remote autopilot.thread_id took {tid_elapsed}ms (expected 1 RTT on remote-a in {min_single_rtt_ms}..{max_single_rtt_ms}ms; misrouted to local if < {min_single_rtt_ms}ms)"
        );

        let t_upd = world.now_ms();
        let _ = world.client_call(
            "autopilot.update",
            json!({ "project_id": pid_remote, "goal": "Ship remote v2" }),
            Some(&pid_local),
        )?;
        let upd_elapsed = world.now_ms().saturating_sub(t_upd);
        ensure!(
            upd_elapsed >= min_single_rtt_ms && upd_elapsed < max_single_rtt_ms,
            "autopilot.update on remote-a took {upd_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        let t_pause = world.now_ms();
        let _ = world.client_call(
            "autopilot.pause",
            json!({ "project_id": pid_remote, "summary": "WAN fastpath pause" }),
            Some(&pid_local),
        )?;
        let pause_elapsed = world.now_ms().saturating_sub(t_pause);
        ensure!(
            pause_elapsed >= min_single_rtt_ms && pause_elapsed < max_single_rtt_ms,
            "autopilot.pause on remote-a took {pause_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        let t_resume = world.now_ms();
        let _ = world.client_call(
            "autopilot.resume",
            json!({ "project_id": pid_remote }),
            Some(&pid_local),
        )?;
        let resume_elapsed = world.now_ms().saturating_sub(t_resume);
        ensure!(
            resume_elapsed >= min_single_rtt_ms && resume_elapsed < max_single_rtt_ms,
            "autopilot.resume on remote-a took {resume_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        let t_drain = world.now_ms();
        let _ = world.client_call(
            "autopilot.drain",
            json!({ "project_id": pid_remote }),
            Some(&pid_local),
        )?;
        let drain_elapsed = world.now_ms().saturating_sub(t_drain);
        ensure!(
            drain_elapsed >= min_single_rtt_ms && drain_elapsed < max_single_rtt_ms,
            "autopilot.drain on remote-a took {drain_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        let t_stop = world.now_ms();
        let _ = world.client_call(
            "autopilot.stop",
            json!({ "project_id": pid_remote }),
            Some(&pid_local),
        )?;
        let stop_elapsed = world.now_ms().saturating_sub(t_stop);
        ensure!(
            stop_elapsed >= min_single_rtt_ms && stop_elapsed < max_single_rtt_ms,
            "autopilot.stop on remote-a took {stop_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        // Restart remote autopilot so merged_snapshot verifies Running state.
        let t_restart = world.now_ms();
        let _ = world.client_call(
            "autopilot.start",
            json!({ "project_id": pid_remote, "goal": "Ship remote" }),
            Some(&pid_local),
        )?;
        let restart_elapsed = world.now_ms().saturating_sub(t_restart);
        ensure!(
            restart_elapsed >= min_single_rtt_ms && restart_elapsed < max_single_rtt_ms,
            "autopilot.start (restart) on remote-a took {restart_elapsed}ms (expected 1 RTT in {min_single_rtt_ms}..{max_single_rtt_ms}ms)"
        );

        world.set_link_latency(PRIMARY_CLIENT, "remote-a", Duration::from_millis(2));
        world.heal_and_quiesce(15_000)?;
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

        // 7. Regression coverage for live Autopilot Software Factory blockers:
        //    (a) Local-only repo (no Git remote) with `sync_base: true` worktree prep succeeds.
        //    (b) `canban_update_task(stage="develop")` routes through `card.move`, emits
        //        `card.stage_changed`, and starts the workflow.
        //    (c) `canban_trigger_workflow` auto-maps `task_id` -> `thread:card:<task_id>` and
        //        supports both explicit `entry` and single-manual-entry inference.
        //    (d) Early card-bound worktree-prep / agent-dispatch failure during active Autopilot
        //        journals `workflow.failed`, clears `active_card_ids`, increments
        //        `consecutive_failures`, and wakes Autopilot instead of wedging.
        let local_exec = world
            .exec_runner("local")
            .context("local SimExec unavailable")?;

        let factory_dir = world.project_dir(&format!("autopilot-factory-{seed}"))?;
        let mut local_only_repo = SimGitRepo::default();
        local_only_repo.remotes.clear();
        local_exec.register_git_repo(&factory_dir, local_only_repo);

        let p_factory = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "Autopilot Factory Local-Only",
                "directory": factory_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_factory = p_factory["id"]
            .as_str()
            .context("factory project id")?
            .to_owned();

        let factory_sources = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_factory }),
            Some(&pid_factory),
        )?;
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid_factory,
                "revision": factory_sources["revision"],
                "sources": [{
                    "filename": "factory-local-flow.yaml",
                    "source": FACTORY_LOCAL_SYNC_BASE_YAML,
                }],
            }),
            Some(&pid_factory),
        )?;

        let factory_token = local_srv.mcp_registry().issue_token(
            "sess-autopilot-factory",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: Some(pid_factory.clone()),
                resource_ref: None,
                source_trust: SourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "workflow".into(), "kanban".into()],
                issued_at: local_srv.now_ms() as i64,
                expires_at: None,
            },
        )?;

        // (a) + (b): Dispatch Backlog -> Develop strictly via MCP `canban_update_task(stage="develop")`
        // on a local-only repo with `sync_base: true`.
        let card_a = world.client_call(
            "card.create",
            json!({
                "project_id": pid_factory,
                "title": "Build 2048",
                "body": "Initial spec"
            }),
            Some(&pid_factory),
        )?;
        let card_a_id = card_a["id"].as_str().context("card_a id")?.to_owned();
        let upd_move_resp = local_srv
            .mcp_call_in_process(
                &factory_token,
                tool_call_req(
                    5,
                    "canban_update_task",
                    json!({
                        "task_id": card_a_id,
                        "title": "Build 2048 Core",
                        "stage": "develop"
                    }),
                ),
            )
            .context("mcp update_task with title+stage")?;
        let upd_move = parse_mcp_json_result(&upd_move_resp)?;
        ensure!(
            upd_move["stage"] == json!("develop") && upd_move["revision"] == json!(3),
            "canban_update_task(title+stage) must update title (rev 2) and move stage (rev 3), got: {upd_move}"
        );

        // Stage-only `canban_update_task` (no title/body) must also move cleanly.
        let card_b = world.client_call(
            "card.create",
            json!({
                "project_id": pid_factory,
                "title": "Stage-only move",
                "body": "Body"
            }),
            Some(&pid_factory),
        )?;
        let card_b_id = card_b["id"].as_str().context("card_b id")?.to_owned();
        let stage_only_resp = local_srv
            .mcp_call_in_process(
                &factory_token,
                tool_call_req(
                    6,
                    "canban_update_task",
                    json!({
                        "task_id": card_b_id,
                        "stage": "develop"
                    }),
                ),
            )
            .context("mcp update_task stage-only")?;
        let stage_only = parse_mcp_json_result(&stage_only_resp)?;
        ensure!(
            stage_only["stage"] == json!("develop"),
            "canban_update_task(stage) must move stage, got: {stage_only}"
        );

        world.advance(Duration::from_millis(800))?;
        let snap_factory = local_srv.snapshot()?;
        let card_a_after = snap_factory
            .cards
            .iter()
            .find(|c| c.id == card_a_id)
            .context("card_a missing from snapshot")?;
        ensure!(
            card_a_after.title == "Build 2048 Core" && card_a_after.stage == "develop",
            "card_a must have updated title and develop stage, got title={} stage={}",
            card_a_after.title,
            card_a_after.stage
        );
        ensure!(
            card_a_after
                .worktree
                .as_deref()
                .is_some_and(|wt| !wt.is_empty()),
            "local-only repo with sync_base: true must prepare worktree cleanly"
        );
        let run_a = snap_factory
            .workflow_runs
            .iter()
            .find(|r| r.card_id.as_deref() == Some(card_a_id.as_str()))
            .context("canban_update_task(stage=develop) must start workflow run")?;
        ensure!(
            run_a.state != "failed",
            "local-only sync_base: true workflow run must not fail, got state={} error={:?}",
            run_a.state,
            run_a.error
        );
        let card_a_timeline = world.client_call(
            "timeline.list",
            json!({ "card_id": card_a_id }),
            Some(&pid_factory),
        )?;
        let has_stage_changed = card_a_timeline["events"]
            .as_array()
            .is_some_and(|evs| evs.iter().any(|e| e["kind"] == json!("card.stage_changed")));
        ensure!(
            has_stage_changed,
            "canban_update_task(stage=develop) must emit card.stage_changed event"
        );
        world.hit("bot_autopilot.mcp_update_task_stage_move_verified");
        world.hit("bot_autopilot.local_only_sync_base_guard_verified");

        // (c): `canban_trigger_workflow` auto-maps `task_id` -> `thread:card:<task_id>` with
        // explicit `entry` AND inferred single manual `entry`.
        let card_c = world.client_call(
            "card.create",
            json!({
                "project_id": pid_factory,
                "title": "Manual Trigger Explicit",
                "body": "Body"
            }),
            Some(&pid_factory),
        )?;
        let card_c_id = card_c["id"].as_str().context("card_c id")?.to_owned();
        let trig_explicit_resp = local_srv
            .mcp_call_in_process(
                &factory_token,
                tool_call_req(
                    7,
                    "canban_trigger_workflow",
                    json!({
                        "workflow_id": "factory-local-flow",
                        "task_id": card_c_id,
                        "entry": "manual_build"
                    }),
                ),
            )
            .context("mcp trigger_workflow explicit entry")?;
        let trig_explicit = parse_mcp_json_result(&trig_explicit_resp)?;
        ensure!(
            trig_explicit["status"] == json!("started")
                && trig_explicit["card_thread_id"] == json!(format!("thread:card:{card_c_id}")),
            "canban_trigger_workflow(task_id, entry) must start run on card thread, got: {trig_explicit}"
        );

        let card_d = world.client_call(
            "card.create",
            json!({
                "project_id": pid_factory,
                "title": "Manual Trigger Inferred",
                "body": "Body"
            }),
            Some(&pid_factory),
        )?;
        let card_d_id = card_d["id"].as_str().context("card_d id")?.to_owned();
        let trig_inferred_resp = local_srv
            .mcp_call_in_process(
                &factory_token,
                tool_call_req(
                    8,
                    "canban_trigger_workflow",
                    json!({
                        "workflow_id": "factory-local-flow",
                        "task_id": card_d_id
                    }),
                ),
            )
            .context("mcp trigger_workflow inferred entry")?;
        let trig_inferred = parse_mcp_json_result(&trig_inferred_resp)?;
        ensure!(
            trig_inferred["status"] == json!("started")
                && trig_inferred["card_thread_id"] == json!(format!("thread:card:{card_d_id}")),
            "canban_trigger_workflow(task_id) must infer single manual entry, got: {trig_inferred}"
        );
        world.hit("bot_autopilot.mcp_trigger_workflow_mapping_verified");

        // (d): Early worktree-prep failure during active Autopilot journals `workflow.failed`,
        // clears `active_card_ids`, increments `consecutive_failures`, and wakes Autopilot
        // instead of permanently wedging.
        let fail_dir = world.project_dir(&format!("autopilot-fail-{seed}"))?;
        let mut fail_repo = SimGitRepo::default();
        fail_repo.remotes.clear();
        local_exec.register_git_repo(&fail_dir, fail_repo);

        let p_fail = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "Autopilot Early Failure",
                "directory": fail_dir,
                "target_branch": "main",
            }),
            None,
        )?;
        let pid_fail = p_fail["id"].as_str().context("fail project id")?.to_owned();
        let fail_sources = world.client_call(
            "workflow.sources",
            json!({ "project_id": pid_fail }),
            Some(&pid_fail),
        )?;
        let _ = world.client_call(
            "workflow.apply",
            json!({
                "project_id": pid_fail,
                "revision": fail_sources["revision"],
                "sources": [{
                    "filename": "factory-broken-wt.yaml",
                    "source": FACTORY_BROKEN_WORKTREE_YAML,
                }],
            }),
            Some(&pid_fail),
        )?;

        let card_f = world.client_call(
            "card.create",
            json!({
                "project_id": pid_fail,
                "title": "Failing Worktree Task",
                "body": "Triggers early worktree prep failure"
            }),
            Some(&pid_fail),
        )?;
        let card_f_id = card_f["id"].as_str().context("card_f id")?.to_owned();

        let _ = world.client_call(
            "autopilot.start",
            json!({ "project_id": pid_fail, "goal": "Verify early workflow.failed recovery" }),
            Some(&pid_fail),
        )?;
        world.advance(Duration::from_millis(500))?;
        let ap_before_fail: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_fail }),
                Some(&pid_fail),
            )?["autopilot"]
                .clone(),
        )?;
        let wakeups_before_fail = ap_before_fail.wakeup_count;

        let fail_token = local_srv.mcp_registry().issue_token(
            "sess-autopilot-fail",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: Some(pid_fail.clone()),
                resource_ref: None,
                source_trust: SourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "workflow".into(), "kanban".into()],
                issued_at: local_srv.now_ms() as i64,
                expires_at: None,
            },
        )?;
        let _ = parse_mcp_json_result(
            &local_srv
                .mcp_call_in_process(
                    &fail_token,
                    tool_call_req(
                        9,
                        "canban_update_task",
                        json!({
                            "task_id": card_f_id,
                            "stage": "develop"
                        }),
                    ),
                )
                .context("move card_f to develop")?,
        )?;

        world.advance(Duration::from_millis(500))?;
        // [B-ORACLE] Read authoritative server event journal for workflow.failed verification.
        let journal =
            world.server_call("local", "event.list", json!({ "after": 0, "limit": 500 }))?;
        let has_wf_failed = journal["events"].as_array().is_some_and(|evs| {
            evs.iter().any(|row| {
                row["kind"] == json!("workflow.failed") && row["card_id"] == json!(card_f_id)
            })
        });
        ensure!(
            has_wf_failed,
            "Early card-bound worktree prep failure must journal workflow.failed event"
        );

        let ap_after_fail: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_fail }),
                Some(&pid_fail),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            ap_after_fail.active_card_ids.is_empty(),
            "active_card_ids must clear after early workflow failure, got: {:?}",
            ap_after_fail.active_card_ids
        );
        ensure!(
            ap_after_fail.consecutive_failures >= 1,
            "consecutive_failures must increment on early workflow.failed, got: {}",
            ap_after_fail.consecutive_failures
        );
        ensure!(
            ap_after_fail.pending_wakeup_at.is_some(),
            "pending_wakeup_at must be armed after early workflow.failed instead of staying null"
        );

        // Advance past 3s debounce -> Autopilot wakes cleanly instead of wedging.
        world.advance(Duration::from_secs(4))?;
        let ap_after_wake: ProjectAutopilot = serde_json::from_value(
            world.client_call(
                "autopilot.status",
                json!({ "project_id": pid_fail }),
                Some(&pid_fail),
            )?["autopilot"]
                .clone(),
        )?;
        ensure!(
            ap_after_wake.wakeup_count > wakeups_before_fail,
            "Autopilot must wake after debounced workflow.failed (before={}, after={})",
            wakeups_before_fail,
            ap_after_wake.wakeup_count
        );
        world.hit("bot_autopilot.early_workflow_failure_journals_and_wakes_verified");

        // Verify mounted WebUI hydrated `project_autopilots` over live WebSocket push.
        let pid_fail_for_web = pid_fail.clone();
        web.pump_until(world, 6_000, true, |sess, _| {
            let snap = sess.merged_snapshot();
            Ok(snap
                .project_autopilots
                .iter()
                .any(|a| a.project_id == pid_fail_for_web && a.wakeup_count > wakeups_before_fail))
        })?;

        world.advance(Duration::from_millis(800))?;
        let _ = world.sample_remote_transport_wire_stats();
        let transport_stats = world.wire_transport_totals();
        ensure!(
            transport_stats.total_frames > 0,
            "bot_autopilot_lifecycle must exercise real framed Turmoil wire transport (got 0 frames)"
        );
        world
            .wire_dedup_audit()
            .assert_all_clean()
            .map_err(|msg| anyhow!("bot_autopilot_lifecycle WireDedupAudit violation: {msg}"))?;
        oracle.check_final_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
