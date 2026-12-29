//! Named DST scenario: `workflow_queue_trigger`.
//!
//! Exercises Milestone 2 (Queueable Manual Workflow Trigger & Conversation -> Card Workflow
//! Promotion) end-to-end across:
//! 1. SQLite v41 <-> v42 migration round-trip (`queued_workflows` table).
//! 2. Manual workflow discovery (`Snapshot.manual_workflows`) retained across `strip_for_mobile()`.
//! 3. Card idle `workflow.trigger` -> immediate `workflow.start` + `WorkflowRun` started.
//! 4. Card busy/streaming `workflow.trigger` -> persisted `QueuedWorkflowTrigger` surviving host
//!    reboot, cancelable via `workflow.queue.cancel`, and atomic post-disarm kernel dispatch when
//!    an ACP turn completes (`ChatMessageStatus::Completed`) without lost dispatch or orphan rows.
//! 5. Project-bound Conversation `workflow.trigger` (idle) -> atomic Conversation -> Card
//!    promotion (inheriting project & recent conversation context + `RichEmbed` in source
//!    conversation) + `workflow.start` + `request_key` idempotency (zero duplicate Cards).
//! 6. Non-project/Global conversation & Bot thread rejection by `workflow.trigger` and hiding by
//!    `workflow_trigger_context_for_thread`.
//! 7. Multi-host routing & `SnapshotProjection` optimistic `WorkflowQueueCancel` + rollback.

use anyhow::{Context, Result, anyhow, ensure};
use canban_bots::{MAIN_BOT_ID, SourceTrust};
use canban_mcp::{JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpTokenClaims};
use canban_types::{
    QueuedWorkflowTrigger, WorkflowRevision, WorkflowRun, WorkflowSource, unqualified_entity_id,
};
use canban_ui::{
    presenter::submission::{InFlightMutationKind, SnapshotProjection},
    workflow_trigger::{
        format_step_summary, queued_workflow_for_thread, workflow_trigger_context_for_thread,
    },
};
use serde_json::json;
use std::time::Duration;

use crate::{
    exec::SimShellOutcome,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    webui_sim::WebUiSimSession,
    world::{SimWorldConfig, run_with_world},
};

pub const WORKFLOW_QUEUE_TRIGGER_REQUIRED_COVERAGE: &[&str] = &[
    "workflow_queue_trigger.migration_v42_roundtrip_verified",
    "workflow_queue_trigger.card_idle_start_verified",
    "workflow_queue_trigger.conversation_promote_and_idempotency_verified",
    "workflow_queue_trigger.non_project_and_bot_rejected",
    "workflow_queue_trigger.busy_queue_reboot_cancel_and_post_turn_drain_verified",
    "workflow_queue_trigger.multihost_and_ui_projection_verified",
    "workflow_queue_trigger.cross_project_workflow_id_scoping_verified",
];

const MANUAL_PIPELINE_PROJECT_B_YAML: &str = r#"schema: 16
id: manual-delivery
name: Delivery Pipeline Project B
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  deploy_b:
    event: manual
    start_at: script:check
steps:
  - id: script:check
    uses: script
    run: "sim-wf-check"
    next: __end
  - id: __end
    uses: complete
workspace:
  create_worktree: false
  sync_base: false
"#;

const MANUAL_PIPELINE_PROJECT_A_V2_YAML: &str = r#"schema: 16
id: manual-delivery
name: Delivery Pipeline Project A v2
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  manual:
    event: manual
    start_at: script:check
steps:
  - id: script:check
    uses: script
    run: "sim-wf-check"
    next: __end
  - id: __end
    uses: complete
workspace:
  create_worktree: false
  sync_base: false
"#;

fn mcp_tool_call_req(id: i64, name: &str, arguments: serde_json::Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Some(JsonRpcId::Number(id)),
        method: "tools/call".to_owned(),
        params: json!({
            "name": name,
            "arguments": arguments,
        }),
    }
}

fn parse_mcp_json_result(resp: &canban_mcp::JsonRpcResponse) -> Result<serde_json::Value> {
    if let Some(err) = &resp.error {
        anyhow::bail!("JSON-RPC error {}: {}", err.code, err.message);
    }
    let result = resp.result.as_ref().context("missing JSON-RPC result")?;
    if result["isError"].as_bool() == Some(true) {
        let msg = result["content"][0]["text"].as_str().unwrap_or("mcp error");
        anyhow::bail!("MCP tool error: {msg}");
    }
    let text = result["content"][0]["text"]
        .as_str()
        .context("missing MCP text content")?;
    Ok(serde_json::from_str(text).unwrap_or_else(|_| serde_json::Value::String(text.to_owned())))
}

const MANUAL_PIPELINE_YAML: &str = r#"schema: 16
id: manual-delivery
name: Delivery Pipeline
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  manual:
    event: manual
    start_at: script:check
steps:
  - id: script:check
    uses: script
    run: "sim-wf-check"
    next: __end
  - id: __end
    uses: complete
workspace:
  create_worktree: false
  sync_base: false
"#;

fn verify_sqlite_v42_migration() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("canban.sqlite");

    drop(canban_storage::Store::open(tmp.path())?);
    {
        let mut conn = rusqlite::Connection::open(&db_path)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        canban_storage::migrations::apply(&mut conn, 41)?;
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='queued_workflows'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            exists == 0,
            "v41 downgrade must drop queued_workflows table"
        );
        canban_storage::migrations::apply(&mut conn, 42)?;
        let exists_after: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='queued_workflows'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            exists_after == 1,
            "v42 upgrade must recreate queued_workflows table"
        );
    }
    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    verify_sqlite_v42_migration()?;

    let mut cfg = SimWorldConfig::desktop_default(seed, "workflow_queue_trigger");
    cfg.remote_hosts = vec!["remote-a".to_owned()];

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        world.hit("workflow_queue_trigger.migration_v42_roundtrip_verified");

        // [B-SETUP] Register deterministic simulated shell script outcomes on both hosts.
        world
            .exec_runner("local")
            .context("local exec")?
            .set_script_default("script:check", SimShellOutcome::ok("ok\n"));
        world
            .exec_runner("remote-a")
            .context("remote-a exec")?
            .set_script_default("script:check", SimShellOutcome::ok("ok\n"));

        // 1. Seed local and remote projects + apply manual workflow YAML via real SimClient over
        //    framed Turmoil transport (zero network bypass).
        let repo_tmp = tempfile::tempdir()?;
        let local_repo = repo_tmp.path().join("local-repo");
        let remote_repo = repo_tmp.path().join("remote-repo");
        std::fs::create_dir_all(&local_repo)?;
        std::fs::create_dir_all(&remote_repo)?;

        let local_proj = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "Local Repo",
                "directory": local_repo.display().to_string(),
            }),
            None,
        )?["id"]
            .as_str()
            .context("local project id")?
            .to_owned();
        let _remote_proj_raw = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": "Remote Repo",
                "directory": remote_repo.display().to_string(),
            }),
            None,
        )?["id"]
            .as_str()
            .context("remote project id")?
            .to_owned();

        world.advance(Duration::from_millis(600))?;
        let merged_init = world.client_merged_snapshot_exec()?;
        let remote_proj = merged_init
            .projects
            .iter()
            .find(|p| p.name == "Remote Repo")
            .context("remote project visible in merged snapshot")?
            .id
            .clone();

        let local_wf_src = world.client_call(
            "workflow.sources",
            json!({ "project_id": local_proj }),
            Some(&local_proj),
        )?;
        world.client_call(
            "workflow.apply",
            json!({
                "project_id": local_proj,
                "revision": local_wf_src["revision"],
                "sources": [{
                    "filename": "manual-delivery.yaml",
                    "source": MANUAL_PIPELINE_YAML,
                }],
            }),
            Some(&local_proj),
        )?;
        let remote_wf_src = world.client_call(
            "workflow.sources",
            json!({ "project_id": remote_proj }),
            Some(&remote_proj),
        )?;
        world.client_call(
            "workflow.apply",
            json!({
                "project_id": remote_proj,
                "revision": remote_wf_src["revision"],
                "sources": [{
                    "filename": "manual-delivery.yaml",
                    "source": MANUAL_PIPELINE_YAML,
                }],
            }),
            Some(&remote_proj),
        )?;

        // Mount a real WebUI session on local-server under simulated WAN RTT and confirm
        // `manual_workflows` hydrates over WebSocket.
        let mut web = WebUiSimSession::new(world, "local-server", seed ^ 0x7F11, 150, 150)?;
        let local_proj_for_web = local_proj.clone();
        web.pump_until(world, 6_000, true, |sess, _| {
            let snap = sess.merged_snapshot();
            Ok(snap.manual_workflows.iter().any(|m| {
                m.project_id == local_proj_for_web
                    && m.workflow_id == "manual-delivery"
                    && m.entry == "manual"
            }))
        })?;

        // Verify Snapshot.manual_workflows is populated and preserved across strip_for_mobile().
        // [B-ORACLE] Read authoritative local server snapshot for strip_for_mobile check.
        let snap_after_apply = world.server("local").context("local")?.snapshot()?;
        ensure!(
            snap_after_apply.manual_workflows.iter().any(|m| {
                m.project_id == local_proj
                    && m.workflow_id == "manual-delivery"
                    && m.entry == "manual"
                    && !m.step_summary.is_empty()
            }),
            "Snapshot.manual_workflows must expose enabled manual entries"
        );
        let mut mobile_snap = snap_after_apply.clone();
        mobile_snap.strip_for_mobile();
        ensure!(
            !mobile_snap.manual_workflows.is_empty(),
            "strip_for_mobile must preserve manual_workflows for Mobile WebUI"
        );

        // 2. Card idle workflow.trigger -> immediately starts WorkflowRun via real SimClient.
        let card1_id = world.client_call(
            "card.create",
            json!({
                "project_id": local_proj,
                "title": "Idle Card Trigger",
                "body": "Run manual delivery immediately",
            }),
            Some(&local_proj),
        )?["id"]
            .as_str()
            .context("card1 id")?
            .to_owned();
        let card1_tid = format!("thread:card:{card1_id}");
        let start_res = world.client_call(
            "workflow.trigger",
            json!({
                "thread_id": card1_tid,
                "workflow_id": "manual-delivery",
                "entry": "manual",
                "request_key": format!("wft-card1-{seed}"),
            }),
            Some(&local_proj),
        )?;
        ensure!(start_res["status"] == "started" && start_res["promoted"] == false);
        let run1: WorkflowRun = serde_json::from_value(start_res["run"].clone())?;
        ensure!(run1.card_id.as_deref() == Some(card1_id.as_str()));
        world.hit("workflow_queue_trigger.card_idle_start_verified");

        // 3. Project-bound Conversation workflow.trigger (idle) -> atomic Conversation -> Card
        //    promotion + workflow.start + request_key idempotency (zero duplicate Cards).
        let conv_res = world.client_call(
            "chat.thread.create",
            json!({
                "scope_id": local_proj,
                "title": "Design Queueable Workflows",
            }),
            Some(&local_proj),
        )?;
        let conv_tid = conv_res["thread"]["id"]
            .as_str()
            .context("conv thread id")?
            .to_owned();

        let promote_req = json!({
            "thread_id": conv_tid,
            "workflow_id": "manual-delivery",
            "entry": "manual",
            "request_key": format!("wft-conv-promote-{seed}"),
        });
        let promote_res =
            world.client_call("workflow.trigger", promote_req.clone(), Some(&local_proj))?;
        ensure!(promote_res["status"] == "started" && promote_res["promoted"] == true);
        let promoted_card_id = promote_res["card_id"]
            .as_str()
            .context("promoted card_id")?
            .to_owned();
        let promoted_card_tid = promote_res["card_thread_id"]
            .as_str()
            .context("promoted card_thread_id")?
            .to_owned();
        ensure!(promoted_card_tid == format!("thread:card:{promoted_card_id}"));

        // Retry with identical request_key -> MUST return same Card without creating a duplicate.
        let promote_dup = world.client_call("workflow.trigger", promote_req, Some(&local_proj))?;
        ensure!(
            promote_dup["card_id"].as_str() == Some(promoted_card_id.as_str()),
            "request_key retry must not create duplicate Card"
        );
        // [B-ORACLE] Confirm authoritative server holds exactly 1 promoted Card.
        let snap_after_promote = world.server("local").context("local")?.snapshot()?;
        let matching_cards = snap_after_promote
            .cards
            .iter()
            .filter(|c| c.title == "Design Queueable Workflows")
            .count();
        ensure!(
            matching_cards == 1,
            "expected exactly 1 promoted Card, got {matching_cards}"
        );
        world.hit("workflow_queue_trigger.conversation_promote_and_idempotency_verified");

        // 4. Non-project / Global conversation & Bot thread MUST be rejected and hidden in UI.
        let global_conv = world.client_call(
            "chat.thread.create",
            json!({ "title": "General Scratchpad" }),
            Some(&local_proj),
        )?;
        let global_conv_tid = global_conv["thread"]["id"]
            .as_str()
            .context("global conv id")?
            .to_owned();
        ensure!(
            world
                .client_call(
                    "workflow.trigger",
                    json!({
                        "thread_id": global_conv_tid,
                        "workflow_id": "manual-delivery",
                        "entry": "manual",
                    }),
                    Some(&local_proj),
                )
                .is_err(),
            "non-project conversation must reject workflow.trigger"
        );
        ensure!(
            world
                .client_call(
                    "workflow.trigger",
                    json!({
                        "thread_id": "thread:bot:main",
                        "workflow_id": "manual-delivery",
                        "entry": "manual",
                    }),
                    Some(&local_proj),
                )
                .is_err(),
            "bot thread must reject workflow.trigger"
        );
        // [B-ORACLE] Read local snapshot to verify UI guard predicates.
        let snap_guard = world.server("local").context("local")?.snapshot()?;
        ensure!(
            workflow_trigger_context_for_thread(&snap_guard, &global_conv_tid).is_none(),
            "non-project conversation must not expose [Workflow] trigger in UI"
        );
        ensure!(
            workflow_trigger_context_for_thread(&snap_guard, "thread:bot:main").is_none(),
            "bot thread must not expose [Workflow] trigger in UI"
        );
        world.hit("workflow_queue_trigger.non_project_and_bot_rejected");

        // 5. Busy Card queuing, reboot persistence, cancel, and post-turn atomic kernel drain!
        //    Create a Card on remote-a via real SimClient, start a slow ACP turn so the thread is
        //    busy, queue a workflow, verify it persists in Snapshot.queued_workflows, cancel it,
        //    re-queue it, let the ACP turn complete, and verify the kernel atomically dispatches
        //    workflow.start!
        let card2_id = world.client_call(
            "card.create",
            json!({
                "project_id": remote_proj,
                "title": "Busy Card Queue",
                "body": "Queue workflow while streaming",
            }),
            Some(&remote_proj),
        )?["id"]
            .as_str()
            .context("card2 id")?
            .to_owned();
        let card2_raw_id = unqualified_entity_id(&card2_id).to_owned();
        let card2_client_tid = format!("thread:card:{card2_id}");
        let card2_server_tid = format!("thread:card:{card2_raw_id}");

        // [B-SETUP] Hold ACP turn in flight on remote-a via slow simulated response.
        world
            .acp("remote-a")
            .context("remote-a acp")?
            .set_handshake_delay_ms(1200);
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": card2_client_tid,
                "text": "Investigate module before running pipeline",
                "request_key": format!("chat-busy-1-{seed}"),
            }),
            Some(&remote_proj),
        )?;

        // Immediately queue workflow while turn is active over real SimClient.
        let q_res = world.client_call(
            "workflow.trigger",
            json!({
                "thread_id": card2_client_tid,
                "workflow_id": "manual-delivery",
                "entry": "manual",
                "request_key": format!("wft-busy-q1-{seed}"),
            }),
            Some(&remote_proj),
        )?;
        ensure!(
            q_res["status"] == "queued",
            "busy card thread must queue workflow, got {q_res}"
        );
        let qw: QueuedWorkflowTrigger = serde_json::from_value(q_res["queued"].clone())?;
        ensure!(
            unqualified_entity_id(&qw.thread_id) == card2_server_tid
                && qw.workflow_id == "manual-delivery"
        );

        // Verify cancel clears it immediately over real SimClient.
        let cancel_res = world.client_call(
            "workflow.queue.cancel",
            json!({ "thread_id": card2_client_tid }),
            Some(&remote_proj),
        )?;
        ensure!(cancel_res["cancelled"] == true);
        // [B-ORACLE] Confirm remote-a authoritative snapshot cleared queued workflow.
        let snap_cancelled = world.server("remote-a").context("remote-a")?.snapshot()?;
        ensure!(queued_workflow_for_thread(&snap_cancelled, &card2_server_tid).is_none());

        // Re-queue while still streaming so post-turn drain fires automatically upon completion!
        let q_res2 = world.client_call(
            "workflow.trigger",
            json!({
                "thread_id": card2_client_tid,
                "workflow_id": "manual-delivery",
                "entry": "manual",
                "request_key": format!("wft-busy-q2-{seed}"),
            }),
            Some(&remote_proj),
        )?;
        ensure!(q_res2["status"] == "queued");

        // Advance simulation clock so the ACP turn finishes and post-disarm drain executes!
        world.advance(Duration::from_millis(2400))?;
        // [B-ORACLE] Confirm remote-a drained the queued workflow and completed the WorkflowRun.
        let snap_after_turn = world.server("remote-a").context("remote-a")?.snapshot()?;
        ensure!(
            queued_workflow_for_thread(&snap_after_turn, &card2_server_tid).is_none(),
            "queued workflow must be atomically consumed when turn completes"
        );
        ensure!(
            snap_after_turn.workflow_runs.iter().any(|r| {
                r.card_id.as_deref() == Some(card2_raw_id.as_str())
                    && r.workflow_id == "manual-delivery"
                    && r.state == "completed"
            }),
            "post-turn kernel drain must start AND wake scripts to complete WorkflowRun"
        );

        // Also test reboot persistence on a queued workflow (reboot while streaming -> survives reboot).
        let card3_id = world.client_call(
            "card.create",
            json!({
                "project_id": remote_proj,
                "title": "Reboot Queue Survival",
                "body": "Queued workflow survives host reboot",
            }),
            Some(&remote_proj),
        )?["id"]
            .as_str()
            .context("card3 id")?
            .to_owned();
        let card3_raw_id = unqualified_entity_id(&card3_id).to_owned();
        let card3_client_tid = format!("thread:card:{card3_id}");
        let card3_server_tid = format!("thread:card:{card3_raw_id}");
        // [B-SETUP] Hold ACP turn in flight across remote-a reboot.
        world
            .acp("remote-a")
            .context("remote-a acp")?
            .set_handshake_delay_ms(5000);
        let _ = world.client_call(
            "chat.send",
            json!({
                "thread_id": card3_client_tid,
                "text": "Long running turn",
                "request_key": format!("chat-busy-reboot-{seed}"),
            }),
            Some(&remote_proj),
        )?;
        let q_reboot = world.client_call(
            "workflow.trigger",
            json!({
                "thread_id": card3_client_tid,
                "workflow_id": "manual-delivery",
                "entry": "manual",
                "request_key": format!("wft-reboot-q-{seed}"),
            }),
            Some(&remote_proj),
        )?;
        ensure!(q_reboot["status"] == "queued");
        world.reboot_host("remote-a", Default::default())?;
        world.advance(Duration::from_millis(1200))?;
        // [B-ORACLE] Confirm persisted queued workflow survived remote-a reboot.
        let snap_post_reboot = world.server("remote-a").context("remote-a")?.snapshot()?;
        ensure!(
            queued_workflow_for_thread(&snap_post_reboot, &card3_server_tid).is_some(),
            "persisted queued workflow must survive host reboot"
        );
        world.hit("workflow_queue_trigger.busy_queue_reboot_cancel_and_post_turn_drain_verified");

        // 6. Multi-host routing & UI projection + optimistic WorkflowQueueCancel rollback.
        let merged = world.client_merged_snapshot_exec()?;
        let remote_card3_tid = merged
            .queued_workflows
            .iter()
            .find(|q| q.workflow_id == "manual-delivery")
            .context("remote queued workflow visible in merged snapshot")?
            .thread_id
            .clone();
        ensure!(format_step_summary(&["develop".into(), "review".into()]) == "develop → review");

        let mut proj = SnapshotProjection::default();
        let tr = proj.begin_in_flight(
            &merged,
            remote_card3_tid.clone(),
            InFlightMutationKind::WorkflowQueueCancel,
        );
        ensure!(
            tr.projected
                .as_ref()
                .context("projected")?
                .queued_workflows
                .iter()
                .all(|q| q.thread_id != remote_card3_tid),
            "t=0ms optimistic cancel must hide queued workflow immediately"
        );
        let rolled_back = proj.finish_in_flight(tr.op_id);
        ensure!(
            rolled_back
                .projected
                .as_ref()
                .context("rolled_back")?
                .queued_workflows
                .iter()
                .any(|q| q.thread_id == remote_card3_tid),
            "failed optimistic cancel must roll back cleanly"
        );

        // Cancel via routed client call and verify convergence!
        world.client_call(
            "workflow.queue.cancel",
            json!({ "thread_id": remote_card3_tid }),
            None,
        )?;
        world.advance(Duration::from_millis(800))?;
        let merged_after_cancel = world.client_merged_snapshot_exec()?;
        ensure!(
            merged_after_cancel
                .queued_workflows
                .iter()
                .all(|q| q.thread_id != remote_card3_tid),
            "routed workflow.queue.cancel must converge across hosts"
        );
        world.hit("workflow_queue_trigger.multihost_and_ui_projection_verified");

        // 7. PROD_BUG-4 regression: two projects on the same host sharing the same `workflow_id`
        //    ("manual-delivery") with distinct manual entries ("manual" vs "deploy_b") and
        //    different revisions must resolve strictly within the target `project_id` for both
        //    `workflow.trigger` and MCP `canban_trigger_workflow`.
        let local_repo_b = repo_tmp.path().join("local-repo-b");
        std::fs::create_dir_all(&local_repo_b)?;
        let local_proj_b = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "Local Repo B",
                "directory": local_repo_b.display().to_string(),
            }),
            None,
        )?["id"]
            .as_str()
            .context("local project B id")?
            .to_owned();

        // Bump Project A's "manual-delivery" to revision 2 first, then seed Project B at
        // revision 3 so Project A's revision (2) < Project B's revision (3):
        // - Unscoped `WorkflowRevision` lookup on Project A picks Project B (rev 3) and fails.
        // - Unscoped `WorkflowSource` lookup on Project B picks Project A's source (first row)
        //   and fails to match Project B's `"deploy_b"` entry (both in `workflow.trigger` and
        //   MCP `canban_trigger_workflow` entry inference).
        let local_wf_src_v2 = world.client_call(
            "workflow.sources",
            json!({ "project_id": local_proj }),
            Some(&local_proj),
        )?;
        world.client_call(
            "workflow.apply",
            json!({
                "project_id": local_proj,
                "revision": local_wf_src_v2["revision"],
                "sources": [{
                    "filename": "manual-delivery.yaml",
                    "source": MANUAL_PIPELINE_PROJECT_A_V2_YAML,
                }],
            }),
            Some(&local_proj),
        )?;

        // [B-SETUP] Seed Project B's "manual-delivery" workflow (distinct entry "deploy_b",
        // revision 3) directly in storage to simulate imported/migrated projects that share the
        // same `workflow_id` on one host.
        {
            let doc_b = canban_workflow_engine::source::parse(MANUAL_PIPELINE_PROJECT_B_YAML)?;
            let def_b = doc_b.compile()?;
            let rev_b_id = format!("{local_proj_b}:manual-delivery:3");
            let now_ms = world.now_ms();
            let mut store = canban_storage::Store::open(&world.servers["local-server"].home)?;
            store.write_topic("application", |db| {
                db.save(&WorkflowRevision {
                    host_id: String::new(),
                    source_yaml: Some(MANUAL_PIPELINE_PROJECT_B_YAML.to_owned()),
                    id: rev_b_id.clone(),
                    project_id: local_proj_b.clone(),
                    workflow_id: def_b.id.clone(),
                    revision: 3,
                    definition: def_b.clone(),
                    created_at: now_ms,
                })?;
                db.save(&WorkflowSource {
                    host_id: String::new(),
                    id: format!("{local_proj_b}:manual-delivery.yaml"),
                    project_id: local_proj_b.clone(),
                    filename: "manual-delivery.yaml".to_owned(),
                    workflow_id: def_b.id.clone(),
                    revision: 3,
                    hash: "sim-proj-b-hash".to_owned(),
                    revision_id: rev_b_id,
                    enabled: doc_b.enabled,
                    columns: doc_b.columns.clone(),
                    rules: doc_b.on,
                })?;
                Ok(())
            })?;
        }

        let card_b1_id = world.client_call(
            "card.create",
            json!({
                "project_id": local_proj_b,
                "title": "Project B Explicit Trigger",
                "body": "Must resolve Project B deploy_b entry",
            }),
            Some(&local_proj_b),
        )?["id"]
            .as_str()
            .context("card_b1 id")?
            .to_owned();
        let card_b1_tid = format!("thread:card:{card_b1_id}");

        // Project A's entry ("manual") MUST be rejected on Project B's card.
        ensure!(
            world
                .client_call(
                    "workflow.trigger",
                    json!({
                        "thread_id": card_b1_tid,
                        "workflow_id": "manual-delivery",
                        "entry": "manual",
                    }),
                    Some(&local_proj_b),
                )
                .is_err(),
            "Project A's manual entry must not be accepted on Project B's card"
        );

        // Project B's entry ("deploy_b") MUST succeed on Project B's card via workflow.trigger.
        let trig_b1 = world.client_call(
            "workflow.trigger",
            json!({
                "thread_id": card_b1_tid,
                "workflow_id": "manual-delivery",
                "entry": "deploy_b",
                "request_key": format!("wft-proj-b-explicit-{seed}"),
            }),
            Some(&local_proj_b),
        )?;
        ensure!(
            trig_b1["status"] == "started" && trig_b1["card_id"] == card_b1_id,
            "workflow.trigger must resolve Project B's workflow_id + entry, got {trig_b1}"
        );
        let run_b1: WorkflowRun = serde_json::from_value(trig_b1["run"].clone())?;
        ensure!(
            run_b1.project_id == local_proj_b && run_b1.workflow_id == "manual-delivery",
            "WorkflowRun must belong to Project B"
        );

        // MCP `canban_trigger_workflow` without explicit `entry` MUST infer "deploy_b" for
        // Project B's card and "manual" for Project A's card, strictly scoped by project_id.
        let card_b2_id = world.client_call(
            "card.create",
            json!({
                "project_id": local_proj_b,
                "title": "Project B MCP Inferred Trigger",
                "body": "Must infer deploy_b via MCP",
            }),
            Some(&local_proj_b),
        )?["id"]
            .as_str()
            .context("card_b2 id")?
            .to_owned();
        let card_a2_id = world.client_call(
            "card.create",
            json!({
                "project_id": local_proj,
                "title": "Project A MCP Inferred Trigger",
                "body": "Must infer manual via MCP",
            }),
            Some(&local_proj),
        )?["id"]
            .as_str()
            .context("card_a2 id")?
            .to_owned();

        // [B-INTERNAL] Direct MCP server boundary check via `mcp_call_in_process`.
        let local_srv = world.server("local").context("local server")?;
        let mcp_token = local_srv.mcp_registry().issue_token(
            "sess-wft-scoping-sim",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: SourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "workflow".into(), "kanban".into()],
                issued_at: local_srv.now_ms() as i64,
                expires_at: None,
            },
        )?;
        let mcp_b_resp = local_srv
            .mcp_call_in_process(
                &mcp_token,
                mcp_tool_call_req(
                    101,
                    "canban_trigger_workflow",
                    json!({
                        "workflow_id": "manual-delivery",
                        "task_id": card_b2_id,
                    }),
                ),
            )
            .context("mcp canban_trigger_workflow on Project B")?;
        let mcp_b = parse_mcp_json_result(&mcp_b_resp)?;
        ensure!(
            mcp_b["status"] == "started" && mcp_b["card_id"] == card_b2_id,
            "MCP canban_trigger_workflow must infer Project B's entry strictly by project_id, got {mcp_b}"
        );
        let mcp_a_resp = local_srv
            .mcp_call_in_process(
                &mcp_token,
                mcp_tool_call_req(
                    102,
                    "canban_trigger_workflow",
                    json!({
                        "workflow_id": "manual-delivery",
                        "task_id": card_a2_id,
                    }),
                ),
            )
            .context("mcp canban_trigger_workflow on Project A")?;
        let mcp_a = parse_mcp_json_result(&mcp_a_resp)?;
        ensure!(
            mcp_a["status"] == "started" && mcp_a["card_id"] == card_a2_id,
            "MCP canban_trigger_workflow must infer Project A's entry strictly by project_id, got {mcp_a}"
        );
        world.hit("workflow_queue_trigger.cross_project_workflow_id_scoping_verified");
        world.advance(Duration::from_millis(800))?;

        let _ = world.sample_remote_transport_wire_stats();
        let transport_stats = world.wire_transport_totals();
        ensure!(
            transport_stats.total_frames > 0,
            "workflow_queue_trigger must exercise real framed Turmoil wire transport (got 0 frames)"
        );
        world
            .wire_dedup_audit()
            .assert_all_clean()
            .map_err(|msg| anyhow!("workflow_queue_trigger WireDedupAudit violation: {msg}"))?;

        oracle.check_final_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
