//! Named DST scenario: `multihost_chief_aggregation`.
//!
//! Exercises multi-host `* Chief` topology (`local` Primary + `remote-a` + `remote-b`):
//! 1. Single-Primary-Host convergence (demoting remotes -> `chief_conflict == false`, zero
//!    double-aggregation of remote entities inside Primary Host snapshot).
//! 2. Cross-host proposal & approval/dispatch routed through `MultiHostClient`.
//! 3. Host disconnect (`host_offline == true` on remote `PendingAction`) & reconnect idempotency.
//! 4. Split-brain `* Chief` detection (`has_chief_conflict() == true` / `merged.chief_conflict == true`)
//!    and clean resolution via demotion.
//! 5. Live `* Chief` machine migration:
//!    - Online migration (`migrate_chief_async("local", "remote-a", false)`) preserving `BotMemory`
//!      and `ChatMessages` and demoting `"local"`.
//!    - Offline failover (`migrate_chief_async("remote-a", "remote-b", true)`) while `remote-a` is
//!      partitioned, followed by reconnect split-brain detection and resolution.
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{CHIEF_BOT_ID, CHIEF_THREAD_ID};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, McpActorKind, McpSourceTrust, McpTokenClaims,
};
use serde_json::{Value, json};

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "multihost_chief_aggregation");
    cfg.remote_hosts = vec!["remote-a".into(), "remote-b".into()];
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Wait for all 3 hosts (local + remote-a + remote-b) to connect.
        world.heal_and_quiesce(15_000)?;

        // 1. Initially all 3 hosts boot with local Chief enabled -> split-brain MUST be detected!
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged.chief_conflict && w.client().has_chief_conflict())
        })?;
        world.hit("multihost_chief.initial_split_brain_detected");

        // Demote `remote-a` and `remote-b` to designate `"local"` as sole Primary Host.
        for remote in ["remote-a", "remote-b"] {
            world.server_call(
                remote,
                "host.set_primary",
                json!({ "host_id": "local-server", "force": true }),
            )?;
        }
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(!merged.chief_conflict && !w.client().has_chief_conflict())
        })?;
        world.hit("multihost_chief.single_primary_converged");
        oracle.check_step_invariants(world)?;

        // 2. Cross-host approval & dispatch on `remote-a`.
        let dir_a = world.project_dir("mh-proj-a")?;
        let proj_a = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Remote A Repo", "directory": dir_a }),
            None,
        )?;
        let pid_a_qual = proj_a["id"].as_str().context("proj_a id")?.to_owned();
        let pid_a_raw = canban_types::unqualified_entity_id(&pid_a_qual).to_owned();

        // Confirm Primary Host's own snapshot does NOT re-embed remote-a's project (zero double-aggregation).
        let local_snap = world.server("local-server").unwrap().snapshot()?;
        ensure!(
            !local_snap.projects.iter().any(|p| p.id == pid_a_raw),
            "Primary Host snapshot must never re-embed remote host projects"
        );

        // Create an explicit project-scoped Bot on remote-a (remote-a's Main bot is demoted/disabled).
        let proj_a_bot = world.server_call(
            "remote-a",
            "bot.create",
            json!({
                "name": "Remote A Bot",
                "scope": "project",
                "scope_id": pid_a_raw,
            }),
        )?;
        let proj_a_bot_id = proj_a_bot["bot"]["id"]
            .as_str()
            .context("remote-a project bot missing")?
            .to_owned();
        world.server_call(
            "remote-a",
            "bot.update",
            json!({
                "bot_id": proj_a_bot_id,
                "permission_mode": "auto",
            }),
        )?;

        let srv_a = world.server("remote-a").unwrap();
        let tok_a = srv_a.mcp_registry().issue_token(
            "sess-remote-a",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(proj_a_bot_id),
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

        // 3. Host disconnect (`host_offline == true`) & reconnect idempotency on `remote-b`.
        // Create an enabled Custom Bot on remote-b with `auto` permission preset (remote-b's Main bot is demoted/disabled).
        let remote_b_bot = world.server_call(
            "remote-b",
            "bot.create",
            json!({
                "name": "Remote B Ops",
                "slug": "remote-b-ops",
                "scope": "specialist",
                "permission_mode": "auto",
                "enabled_toolsets": ["core"],
            }),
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

        // 4. Online live `* Chief` machine migration (`local` -> `remote-a`, `force: false`).
        let chief_mem = format!("CHIEF-PORTABLE-MEMORY-{seed}");
        world.server_call(
            "local-server",
            "bot.memory.update",
            json!({ "bot_id": CHIEF_BOT_ID, "content": chief_mem }),
        )?;
        world.server_call(
            "local-server",
            "chat.send",
            json!({
                "thread_id": CHIEF_THREAD_ID,
                "client_request_key": format!("chief-pre-migrate-{seed}"),
                "text": format!("Portable Chief message seed={seed}"),
                "trigger_turn": false,
            }),
        )?;

        let report_online = world.client_run_on("ui-client", 15_000, |c| async move {
            c.migrate_chief_async("local", "remote-a", false).await
        })?;
        ensure!(
            report_online.source_exported && report_online.source_demoted && !report_online.forced,
            "unexpected online migration report: {report_online:?}"
        );

        // Verify `remote-a` now has active `* Chief` with migrated BotMemory & ChatMessage, and
        // `"local"` is demoted with zero split-brain conflict.
        let remote_a_mem = world.server_call(
            "remote-a",
            "bot.memory.get",
            json!({ "bot_id": CHIEF_BOT_ID }),
        )?;
        ensure!(
            remote_a_mem["memory"]["content"].as_str() == Some(chief_mem.as_str()),
            "Chief BotMemory did not migrate to remote-a: {remote_a_mem}"
        );
        let remote_a_msgs = world.server_call(
            "remote-a",
            "chat.messages.list",
            json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
        )?;
        ensure!(
            serde_json::to_string(&remote_a_msgs)?
                .contains(&format!("Portable Chief message seed={seed}")),
            "Chief ChatMessages did not migrate to remote-a"
        );
        let local_chief_after =
            world.server_call("local-server", "bot.get", json!({ "bot_id": CHIEF_BOT_ID }))?;
        ensure!(
            local_chief_after["bot"]["enabled"].as_bool() == Some(false),
            "local Chief should be disabled after migration to remote-a"
        );
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(!merged.chief_conflict && !w.client().has_chief_conflict())
        })?;
        world.hit("multihost_chief.online_migration_verified");

        // 5. Offline `force: true` failover (`remote-a` -> `remote-b`) while `remote-a` is crashed,
        //    followed by reconnect split-brain detection & one-click demotion.
        world.crash_server("remote-a")?;
        world.advance(Duration::from_millis(500))?;
        world.wait_until(15_000, |w| {
            Ok(w.client_host_summaries()
                .iter()
                .any(|s| s.id == "remote-a" && s.is_offline()))
        })?;

        let report_force = world.client_run_on("ui-client", 15_000, |c| async move {
            c.migrate_chief_async("remote-a", "remote-b", true).await
        })?;
        ensure!(
            report_force.forced && !report_force.source_exported && !report_force.source_demoted,
            "unexpected force failover report: {report_force:?}"
        );
        let remote_b_chief =
            world.server_call("remote-b", "bot.get", json!({ "bot_id": CHIEF_BOT_ID }))?;
        ensure!(
            remote_b_chief["bot"]["enabled"].as_bool() == Some(true),
            "remote-b Chief must be enabled after force failover"
        );
        world.hit("multihost_chief.force_failover_verified");

        // Bounce `remote-a` back online -> split-brain (`remote-a` + `remote-b` both active) MUST surface!
        world.bounce_server("remote-a")?;
        world.heal_and_quiesce(20_000)?;
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(merged.chief_conflict && w.client().has_chief_conflict())
        })?;
        world.hit("multihost_chief.reconnect_split_brain_detected");

        // Resolve split-brain by demoting `remote-a` to point at `remote-b`.
        world.server_call(
            "remote-a",
            "host.set_primary",
            json!({ "host_id": "remote-b", "force": true }),
        )?;
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            Ok(!merged.chief_conflict && !w.client().has_chief_conflict())
        })?;
        world.hit("multihost_chief.split_brain_resolved");

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
