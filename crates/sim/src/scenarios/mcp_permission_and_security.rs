//! Named DST scenario: `mcp_permission_and_security`.
//!
//! Exercises the real `AppServer` MCP security boundary (`serve_mcp_stream_io`, `mcp_call_in_process`,
//! `McpSessionRegistry`, `canban_mcp::PermissionEvaluator`):
//! 1. `mcp.sock` isolation: non-`mcp.call` methods (`action.resolve`, `bot.update`) rejected on
//!    `mcp.sock`, while `mcp.call` is rejected on `app.sock`.
//! 2. Forged, expired (virtual clock advance), and revoked session tokens rejected with
//!    `ERR_UNAUTHORIZED`.
//! 3. `auto_approve` vs `require_approval` policy enforcement for `TrustedOwner` on `MAIN_BOT_ID`.
//! 4. `UntrustedExternal` hard wall: `Decision` and `Config` tools NEVER auto-execute
//!    even when `Bot`'s `PermissionPolicy` sets every domain to `auto_approve`.
//! 5. Retired MCP tools (`canban_read_memory`, `canban_update_memory`, `canban_route_to_bot`,
//!    `canban_propose_card`) and retired `bot.create` are rejected cleanly.
//! 6. `canban_remote_call` allowlist & local-target rejection.
//! 7. Untrusted approval resolution executes cleanly with zero double-prompt.
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{
    MAIN_BOT_ID, MAIN_THREAD_ID, PendingAction, PermissionMode, PermissionPolicy, SourceTrust,
};
use canban_mcp::{
    ERR_METHOD_NOT_FOUND, ERR_UNAUTHORIZED, JSONRPC_VERSION, JsonRpcId, JsonRpcRequest,
    McpActorKind, McpSourceTrust, McpTokenClaims,
};
use canban_types::unqualified_entity_id;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};

fn tool_call_req(id: i64, name: &str, arguments: Value) -> JsonRpcRequest {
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

fn parse_tool_json(resp: &canban_mcp::JsonRpcResponse) -> Result<Value> {
    if let Some(err) = &resp.error {
        anyhow::bail!("JSON-RPC error {}: {}", err.code, err.message);
    }
    let result = resp.result.as_ref().context("missing JSON-RPC result")?;
    let text = result["content"][0]["text"]
        .as_str()
        .context("missing MCP text content")?;
    Ok(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned())))
}

const TARGET_HOST: &str = "remote-a";

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "mcp_permission_and_security");
    cfg.remote_hosts = vec![TARGET_HOST.into()];
    cfg.framed_local_transport = true;
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Verify unified custom `bot.create` (`builtin: false`) succeeds, `scope: "project"` is
        // rejected, and `main` (`builtin: true`) cannot be deleted or disabled.
        let created_custom = world.client_call(
            "bot.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "Security Custom Bot",
                "scope": "specialist",
            }),
            None,
        )?;
        ensure!(
            created_custom["bot"]["builtin"].as_bool() == Some(false),
            "custom bot must have builtin=false: {created_custom}"
        );
        let custom_bot_id = created_custom["bot"]["id"]
            .as_str()
            .context("custom bot id")?
            .to_owned();
        let retired_project = world
            .client_call(
                "bot.create",
                json!({
                    "host_id": TARGET_HOST,
                    "name": "Retired Project Bot",
                    "scope": "project",
                }),
                None,
            )
            .expect_err("bot.create with scope=project must be rejected");
        ensure!(
            retired_project.to_string().contains("retired"),
            "unexpected project bot.create error: {retired_project:#}"
        );
        let _ = world
            .client_call(
                "bot.delete",
                json!({ "host_id": TARGET_HOST, "bot_id": MAIN_BOT_ID }),
                None,
            )
            .expect_err("bot.delete on built-in main must be rejected");
        let _ = world
            .client_call(
                "bot.update",
                json!({ "host_id": TARGET_HOST, "bot_id": MAIN_BOT_ID, "enabled": false }),
                None,
            )
            .expect_err("disabling built-in main must be rejected");
        world.client_call(
            "bot.delete",
            json!({ "host_id": TARGET_HOST, "bot_id": custom_bot_id }),
            None,
        )?;

        let permissive_policy = PermissionPolicy {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::AutoApprove,
            dispatch: PermissionMode::AutoApprove,
            decision: PermissionMode::AutoApprove,
            config: PermissionMode::AutoApprove,
        };
        let conservative_policy = PermissionPolicy {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::RequireApproval,
            dispatch: PermissionMode::RequireApproval,
            decision: PermissionMode::RequireApproval,
            config: PermissionMode::RequireApproval,
        };
        world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": MAIN_BOT_ID,
                "enabled_toolsets": ["core", "schedule", "workflow", "kanban", "cross_host"],
                "permission_policy": permissive_policy,
            }),
            None,
        )?;

        // 1. `app.sock` / remote RPC transport MUST reject `mcp.call`.
        let app_sock_err = world
            .client_call("mcp.call", json!({ "host_id": TARGET_HOST }), None)
            .expect_err("app.sock must reject mcp.call");
        ensure!(
            app_sock_err.to_string().contains("mcp.sock"),
            "expected mcp.sock rejection error on app.sock, got: {app_sock_err:#}"
        );

        // 2. `mcp.sock` stream isolation via real `AppServer::serve_mcp_stream_io` over duplex.
        let srv = world.server(TARGET_HOST).unwrap();
        let now_ms = srv.now_ms() as i64;
        let trusted_token = srv.mcp_registry().issue_token(
            "sess-trusted-main",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec![
                    "core".into(),
                    "schedule".into(),
                    "workflow".into(),
                    "kanban".into(),
                    "cross_host".into(),
                ],
                issued_at: now_ms,
                expires_at: now_ms + 60_000,
            },
        )?;

        let srv_for_io = Arc::clone(&srv);
        let tok_for_io = trusted_token.clone();
        let io_check = world.client_exec(10_000, move |_| async move {
            let (client_io, server_io) = tokio::io::duplex(8192);
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let server_task = tokio::spawn(srv_for_io.serve_mcp_stream_io(server_io, stop_rx));

            let (r, mut w) = tokio::io::split(client_io);
            let mut reader = BufReader::new(r);
            let mut line = String::new();

            // 2a. Non-mcp.call RPCs must be rejected on mcp.sock.
            for forbidden in ["action.resolve", "bot.update", "workflow.apply"] {
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": forbidden,
                    "params": {},
                });
                w.write_all(format!("{req}\n").as_bytes()).await?;
                w.flush().await?;
                line.clear();
                reader.read_line(&mut line).await?;
                let reply: Value = serde_json::from_str(&line)?;
                ensure!(
                    reply["error"]["code"].as_i64() == Some(ERR_METHOD_NOT_FOUND),
                    "mcp.sock must reject '{forbidden}' with ERR_METHOD_NOT_FOUND, got: {reply}"
                );
            }

            // 2b. Missing token on mcp.call rejected.
            let no_tok = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "mcp.call",
                "params": {
                    "token": "",
                    "request": { "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }
                }
            });
            w.write_all(format!("{no_tok}\n").as_bytes()).await?;
            w.flush().await?;
            line.clear();
            reader.read_line(&mut line).await?;
            let reply_no_tok: Value = serde_json::from_str(&line)?;
            ensure!(
                reply_no_tok["error"]["code"].as_i64() == Some(ERR_UNAUTHORIZED),
                "mcp.sock must reject missing token, got: {reply_no_tok}"
            );

            // 2c. Valid token on mcp.call succeeds over mcp.sock.
            let valid_req = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "mcp.call",
                "params": {
                    "token": tok_for_io,
                    "request": { "jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {} }
                }
            });
            w.write_all(format!("{valid_req}\n").as_bytes()).await?;
            w.flush().await?;
            line.clear();
            reader.read_line(&mut line).await?;
            let reply_ok: Value = serde_json::from_str(&line)?;
            ensure!(
                reply_ok["result"]["result"]["tools"]
                    .as_array()
                    .is_some_and(|t| !t.is_empty()),
                "expected valid tools/list response over mcp.sock, got: {reply_ok}"
            );

            let _ = stop_tx.send(true);
            drop(w);
            let _ = server_task.await;
            Ok(json!({ "ok": true }))
        })?;
        ensure!(io_check["ok"].as_bool() == Some(true));
        world.hit("mcp.sock_isolation_verified");

        // 3. Forged, expired, and revoked tokens rejected.
        // [B-INTERNAL] Direct MCP server boundary check via `mcp_call_in_process`.
        let forged_resp = srv
            .mcp_call_in_process(
                "forged-token-000",
                tool_call_req(1, "canban_list_needs_you", json!({})),
            )
            .context("expected response for forged token")?;
        ensure!(
            forged_resp
                .error
                .as_ref()
                .is_some_and(|e| e.code == ERR_UNAUTHORIZED),
            "forged token must fail with ERR_UNAUTHORIZED, got: {forged_resp:?}"
        );

        let short_lived = srv.mcp_registry().issue_token(
            "sess-short",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into()],
                issued_at: now_ms,
                expires_at: now_ms + 500,
            },
        )?;
        world.advance(Duration::from_millis(800))?;
        let expired_resp = srv
            .mcp_call_in_process(
                &short_lived,
                tool_call_req(2, "canban_list_needs_you", json!({})),
            )
            .context("expected response for expired token")?;
        ensure!(
            expired_resp
                .error
                .as_ref()
                .is_some_and(|e| e.code == ERR_UNAUTHORIZED),
            "expired token must fail with ERR_UNAUTHORIZED, got: {expired_resp:?}"
        );

        let revokable = srv.mcp_registry().issue_token(
            "sess-revoke-me",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into()],
                issued_at: srv.now_ms() as i64,
                expires_at: srv.now_ms() as i64 + 60_000,
            },
        )?;
        ensure!(srv.mcp_registry().revoke_session("sess-revoke-me") == 1);
        let revoked_resp = srv
            .mcp_call_in_process(
                &revokable,
                tool_call_req(3, "canban_list_needs_you", json!({})),
            )
            .context("expected response for revoked token")?;
        ensure!(
            revoked_resp
                .error
                .as_ref()
                .is_some_and(|e| e.code == ERR_UNAUTHORIZED),
            "revoked token must fail with ERR_UNAUTHORIZED, got: {revoked_resp:?}"
        );
        world.hit("mcp.token_forged_expired_revoked_rejected");

        // 4. `auto_approve` vs `require_approval` for `TrustedOwner` on `MAIN_BOT_ID`.
        let auto_post = srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    4,
                    "canban_post_message",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "text": "Trusted auto-approved post v1",
                    }),
                ),
            )
            .context("expected response for auto_approve post")?;
        let auto_post_val = parse_tool_json(&auto_post)?;
        ensure!(
            auto_post_val["id"].as_str().is_some(),
            "auto_approve post must execute immediately, got: {auto_post_val}"
        );

        // Switch `MAIN_BOT_ID` to conservative policy (`require_approval` for Dispatch/Config).
        world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": MAIN_BOT_ID,
                "permission_policy": conservative_policy,
            }),
            None,
        )?;
        // [B-INTERNAL] Server-internal MCP call testing require_approval gate.
        let req_app_post = srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    5,
                    "canban_post_message",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "text": "Conservative post requiring approval",
                    }),
                ),
            )
            .context("expected response for require_approval post")?;
        let req_app_val = parse_tool_json(&req_app_post)?;
        ensure!(
            req_app_val["status"].as_str() == Some("pending_approval"),
            "conservative bot post must require approval, got: {req_app_val}"
        );
        let post_action_id = req_app_val["action_id"]
            .as_str()
            .context("missing action_id")?
            .to_owned();

        // Approve the pending post and verify it executes cleanly.
        let resolved_post = world.client_call(
            "action.resolve",
            json!({
                "host_id": TARGET_HOST,
                "action_id": post_action_id,
                "resolution_request_key": format!("approve-main-post-{seed}"),
                "decision": "approve",
            }),
            None,
        )?;
        ensure!(
            resolved_post["side_effect"]["executed"].as_bool() == Some(true),
            "expected approved post to execute, got: {resolved_post}"
        );
        let main_msgs_after = world.client_call(
            "chat.messages.list",
            json!({ "host_id": TARGET_HOST, "thread_id": MAIN_THREAD_ID, "limit": 50 }),
            None,
        )?;
        ensure!(
            serde_json::to_string(&main_msgs_after)?
                .contains("Conservative post requiring approval"),
            "approved post message should appear in MAIN_THREAD_ID"
        );
        world.hit("mcp.auto_vs_require_approval_verified");

        // 5. `UntrustedExternal` hard wall: even when `MAIN_BOT_ID` has all `auto_approve`,
        //    Decision and Config tools MUST NOT auto-execute.
        world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": MAIN_BOT_ID,
                "permission_policy": permissive_policy,
            }),
            None,
        )?;
        let untrusted_token = srv.mcp_registry().issue_token(
            "sess-untrusted-main",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(MAIN_BOT_ID.to_owned()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::UntrustedExternal,
                enabled_toolsets: vec![
                    "core".into(),
                    "schedule".into(),
                    "workflow".into(),
                    "kanban".into(),
                ],
                issued_at: srv.now_ms() as i64,
                expires_at: srv.now_ms() as i64 + 60_000,
            },
        )?;
        let mut untrusted_sched_action_id = None;
        for (req_id, tool_name, args) in [
            (
                10,
                "canban_bot_schedule_create",
                json!({
                    "name": "Untrusted Schedule Attempt",
                    "cron": "0 9 * * *",
                    "prompt": "Untrusted schedule prompt",
                }),
            ),
            (
                11,
                "canban_approve_gate",
                json!({ "card_id": "nonexistent-card" }),
            ),
            (
                12,
                "canban_workflow_apply",
                json!({ "yaml": "schema: 14\nid: evil\n" }),
            ),
        ] {
            let resp = srv
                .mcp_call_in_process(&untrusted_token, tool_call_req(req_id, tool_name, args))
                .with_context(|| format!("expected response for untrusted {tool_name}"))?;
            let val = parse_tool_json(&resp)?;
            ensure!(
                val["status"].as_str() == Some("pending_approval"),
                "UNTRUSTED HARD WALL FAILED for {tool_name}: expected pending_approval, got: {val}"
            );
            if tool_name == "canban_bot_schedule_create" {
                untrusted_sched_action_id = val["action_id"].as_str().map(str::to_owned);
            }
        }
        // Confirm the untrusted schedule was NOT created without approval.
        let scheds_before =
            world.client_call("bot.schedule.list", json!({ "host_id": TARGET_HOST }), None)?;
        ensure!(
            scheds_before["schedules"]
                .as_array()
                .is_some_and(Vec::is_empty),
            "UntrustedExternal must not create schedules without approval, got: {scheds_before}"
        );
        world.hit("mcp.untrusted_hard_wall_verified");

        // 6. Retired MCP tools (`canban_read_memory`, `canban_update_memory`,
        //    `canban_route_to_bot`, `canban_propose_card`) must be rejected.
        for (req_id, retired_tool) in [
            (20, "canban_read_memory"),
            (21, "canban_update_memory"),
            (22, "canban_route_to_bot"),
            (23, "canban_propose_card"),
        ] {
            let resp = srv
                .mcp_call_in_process(
                    &trusted_token,
                    tool_call_req(req_id, retired_tool, json!({})),
                )
                .with_context(|| format!("expected response for retired tool {retired_tool}"))?;
            ensure!(
                resp.error.is_some()
                    || resp.result.as_ref().and_then(|r| r["isError"].as_bool()) == Some(true),
                "retired MCP tool '{retired_tool}' must be rejected, got: {resp:?}"
            );
        }
        world.hit("mcp.cross_bot_memory_blocked");

        // 7. `canban_remote_call` allowlist & local-target block.
        let remote_local_resp = srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    24,
                    "canban_remote_call",
                    json!({ "host_id": "local", "method": "card.list", "params": {} }),
                ),
            )
            .context("expected response for remote_call local")?;
        ensure!(
            remote_local_resp
                .result
                .as_ref()
                .and_then(|r| r["isError"].as_bool())
                == Some(true)
                || remote_local_resp.error.is_some(),
            "canban_remote_call targeting local must be rejected, got: {remote_local_resp:?}"
        );

        let remote_disallowed_resp = srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    25,
                    "canban_remote_call",
                    json!({ "host_id": "remote-a", "method": "bot.delete", "params": {} }),
                ),
            )
            .context("expected response for remote_call disallowed method")?;
        let disallowed_text = remote_disallowed_resp
            .error
            .as_ref()
            .map(|e| e.message.as_str())
            .or_else(|| {
                remote_disallowed_resp
                    .result
                    .as_ref()
                    .and_then(|r| r["content"][0]["text"].as_str())
            })
            .unwrap_or("");
        ensure!(
            disallowed_text.contains("not permitted"),
            "canban_remote_call must reject non-allowlisted method, got: {remote_disallowed_resp:?}"
        );
        world.hit("mcp.remote_call_allowlist_verified");

        // 8. Approving an UntrustedExternal PendingAction executes cleanly with zero double-prompt.
        let sched_action_id =
            untrusted_sched_action_id.context("missing untrusted schedule approval action_id")?;
        let open_before: Vec<PendingAction> = serde_json::from_value(
            world.client_call(
                "action.list",
                json!({ "host_id": TARGET_HOST, "status": "open", "limit": 100 }),
                None,
            )?["actions"]
                .clone(),
        )?;
        let sched_act = open_before
            .iter()
            .find(|a| unqualified_entity_id(&a.id) == unqualified_entity_id(&sched_action_id))
            .context("untrusted schedule action missing from open actions")?;
        ensure!(
            sched_act.source_trust == SourceTrust::UntrustedExternal,
            "untrusted approval action must carry UntrustedExternal trust"
        );
        let open_count_before = open_before.len();

        let approve_sched = world.client_call(
            "action.resolve",
            json!({
                "host_id": TARGET_HOST,
                "action_id": sched_action_id,
                "resolution_request_key": format!("approve-untrusted-sched-{seed}"),
                "decision": "approve",
            }),
            None,
        )?;
        ensure!(
            approve_sched["side_effect"]["executed"].as_bool() == Some(true),
            "expected approved untrusted schedule create to execute, got: {approve_sched}"
        );
        let open_after: Vec<PendingAction> = serde_json::from_value(
            world.client_call(
                "action.list",
                json!({ "host_id": TARGET_HOST, "status": "open", "limit": 100 }),
                None,
            )?["actions"]
                .clone(),
        )?;
        ensure!(
            open_after.len() == open_count_before - 1,
            "approving untrusted action must NOT double-prompt (before={open_count_before}, after={})",
            open_after.len()
        );
        let scheds_after =
            world.client_call("bot.schedule.list", json!({ "host_id": TARGET_HOST }), None)?;
        ensure!(
            scheds_after["schedules"]
                .as_array()
                .is_some_and(|arr| arr.len() == 1),
            "approved schedule must be created cleanly, got: {scheds_after}"
        );
        world.hit("mcp.route_taint_propagation_no_double_prompt");

        // Ensure MAIN_BOT_ID is still intact and healthy.
        let main_get = world.client_call(
            "bot.get",
            json!({ "host_id": TARGET_HOST, "bot_id": MAIN_BOT_ID }),
            None,
        )?;
        ensure!(main_get["bot"]["id"].as_str().map(unqualified_entity_id) == Some(MAIN_BOT_ID));

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
