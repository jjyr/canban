//! Named DST scenario: `mcp_permission_and_security`.
//!
//! Exercises the real `AppServer` MCP security boundary (`serve_mcp_stream_io`, `mcp_call_in_process`,
//! `McpSessionRegistry`, `canban_mcp::PermissionEvaluator`, `RoutingRules`):
//! 1. `mcp.sock` isolation: non-`mcp.call` methods (`action.resolve`, `bot.update`) rejected on
//!    `mcp.sock`, while `mcp.call` is rejected on `app.sock`.
//! 2. Forged, expired (virtual clock advance), and revoked session tokens rejected with
//!    `ERR_UNAUTHORIZED`.
//! 3. `auto_approve` vs `require_approval` policy enforcement for `TrustedOwner`.
//! 4. `UntrustedExternal` hard wall: `Memory`, `Decision`, and `Config` tools NEVER auto-execute
//!    even when the Bot's `PermissionPolicy` sets every domain to `auto_approve`.
//! 5. `canban_update_memory` cross-bot isolation (Specialist Bot A cannot overwrite Bot B's memory).
//! 6. `canban_remote_call` allowlist & local-target rejection.
//! 7. `canban_route_to_bot` `source_trust` taint propagation with zero double-prompt after approval.
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use canban_bots::{
    CHIEF_BOT_ID, CHIEF_THREAD_ID, PendingAction, PermissionMode, PermissionPolicy, SourceTrust,
};
use canban_mcp::{
    ERR_METHOD_NOT_FOUND, ERR_UNAUTHORIZED, JSONRPC_VERSION, JsonRpcId, JsonRpcRequest,
    McpActorKind, McpSourceTrust, McpTokenClaims,
};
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

pub fn run(seed: u64) -> Result<u64> {
    let cfg = SimWorldConfig::desktop_default(seed, "mcp_permission_and_security");
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // Create two specialist bots: Bot A (maximally permissive policy) and Bot B (target).
        let permissive_policy = PermissionPolicy {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::AutoApprove,
            dispatch: PermissionMode::AutoApprove,
            decision: PermissionMode::AutoApprove,
            config: PermissionMode::AutoApprove,
        };
        let bot_a_res = world.server_call(
            "local-server",
            "bot.create",
            json!({
                "name": "Alpha Specialist",
                "slug": "alpha-spec",
                "scope": "specialist",
                "enabled_toolsets": ["core", "bot_routing", "workflow", "kanban", "cross_host"],
                "permission_policy": permissive_policy,
            }),
        )?;
        let bot_a_id = bot_a_res["bot"]["id"]
            .as_str()
            .context("bot_a id missing")?
            .to_owned();

        let conservative_policy = PermissionPolicy {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::RequireApproval,
            dispatch: PermissionMode::RequireApproval,
            decision: PermissionMode::RequireApproval,
            config: PermissionMode::RequireApproval,
        };
        let bot_b_res = world.server_call(
            "local-server",
            "bot.create",
            json!({
                "name": "Beta Specialist",
                "slug": "beta-spec",
                "scope": "specialist",
                "enabled_toolsets": ["core", "bot_routing", "workflow", "kanban"],
                "permission_policy": conservative_policy,
            }),
        )?;
        let bot_b_id = bot_b_res["bot"]["id"]
            .as_str()
            .context("bot_b id missing")?
            .to_owned();

        // 1. `app.sock` MUST reject `mcp.call`.
        let app_sock_err = world
            .server_call("local-server", "mcp.call", json!({}))
            .expect_err("app.sock must reject mcp.call");
        ensure!(
            app_sock_err.to_string().contains("mcp.sock"),
            "expected mcp.sock rejection error on app.sock, got: {app_sock_err:#}"
        );

        // 2. `mcp.sock` stream isolation via real `AppServer::serve_mcp_stream_io` over duplex.
        let srv = world.server("local-server").unwrap();
        let now_ms = srv.now_ms() as i64;
        let trusted_a_token = srv.mcp_registry().issue_token(
            "sess-trusted-a",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(bot_a_id.clone()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec![
                    "core".into(),
                    "bot_routing".into(),
                    "workflow".into(),
                    "kanban".into(),
                    "cross_host".into(),
                ],
                issued_at: now_ms,
                expires_at: now_ms + 60_000,
            },
        )?;

        let srv_for_io = Arc::clone(&srv);
        let tok_for_io = trusted_a_token.clone();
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
        let forged_resp = srv
            .mcp_call_in_process(
                "forged-token-000",
                tool_call_req(1, "canban_read_memory", json!({})),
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
                bot_id: Some(bot_a_id.clone()),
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
                tool_call_req(2, "canban_read_memory", json!({})),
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
                bot_id: Some(bot_a_id.clone()),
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
                tool_call_req(3, "canban_read_memory", json!({})),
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

        // 4. `auto_approve` vs `require_approval` for `TrustedOwner`.
        let auto_mem = srv
            .mcp_call_in_process(
                &trusted_a_token,
                tool_call_req(
                    4,
                    "canban_update_memory",
                    json!({ "content": "Alpha trusted memory v1" }),
                ),
            )
            .context("expected response for auto_approve memory")?;
        let auto_mem_val = parse_tool_json(&auto_mem)?;
        ensure!(
            auto_mem_val["content"].as_str() == Some("Alpha trusted memory v1"),
            "auto_approve memory update must execute immediately, got: {auto_mem_val}"
        );

        let trusted_b_token = srv.mcp_registry().issue_token(
            "sess-trusted-b",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(bot_b_id.clone()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into()],
                issued_at: srv.now_ms() as i64,
                expires_at: srv.now_ms() as i64 + 60_000,
            },
        )?;
        let req_app_mem = srv
            .mcp_call_in_process(
                &trusted_b_token,
                tool_call_req(
                    5,
                    "canban_update_memory",
                    json!({ "content": "Beta requires approval" }),
                ),
            )
            .context("expected response for require_approval memory")?;
        let req_app_val = parse_tool_json(&req_app_mem)?;
        ensure!(
            req_app_val["status"].as_str() == Some("pending_approval"),
            "conservative bot memory update must require approval, got: {req_app_val}"
        );
        let mem_action_id = req_app_val["action_id"]
            .as_str()
            .context("missing action_id")?
            .to_owned();

        // Approve the pending memory update and verify it executes cleanly.
        let resolved_mem = world.server_call(
            "local-server",
            "action.resolve",
            json!({
                "action_id": mem_action_id,
                "resolution_request_key": format!("approve-beta-mem-{seed}"),
                "decision": "approve",
            }),
        )?;
        ensure!(
            resolved_mem["side_effect"]["executed"].as_bool() == Some(true),
            "expected approved memory update to execute, got: {resolved_mem}"
        );
        let beta_mem = world.server_call(
            "local-server",
            "bot.memory.get",
            json!({ "bot_id": bot_b_id }),
        )?;
        ensure!(
            beta_mem["memory"]["content"].as_str() == Some("Beta requires approval"),
            "beta memory should be updated after approval, got: {beta_mem}"
        );
        world.hit("mcp.auto_vs_require_approval_verified");

        // 5. `UntrustedExternal` hard wall: even on Bot A (all `auto_approve`), Memory, Decision,
        //    and Config tools MUST NOT auto-execute.
        let untrusted_a_token = srv.mcp_registry().issue_token(
            "sess-untrusted-a",
            McpTokenClaims {
                actor_kind: McpActorKind::Bot,
                bot_id: Some(bot_a_id.clone()),
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::UntrustedExternal,
                enabled_toolsets: vec![
                    "core".into(),
                    "bot_routing".into(),
                    "workflow".into(),
                    "kanban".into(),
                ],
                issued_at: srv.now_ms() as i64,
                expires_at: srv.now_ms() as i64 + 60_000,
            },
        )?;
        for (req_id, tool_name, args) in [
            (
                10,
                "canban_update_memory",
                json!({ "content": "INJECTED UNTRUSTED MEMORY" }),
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
                .mcp_call_in_process(&untrusted_a_token, tool_call_req(req_id, tool_name, args))
                .with_context(|| format!("expected response for untrusted {tool_name}"))?;
            let val = parse_tool_json(&resp)?;
            ensure!(
                val["status"].as_str() == Some("pending_approval"),
                "UNTRUSTED HARD WALL FAILED for {tool_name}: expected pending_approval, got: {val}"
            );
        }
        // Confirm Alpha's memory was NOT overwritten by the untrusted call.
        let alpha_mem_check = world.server_call(
            "local-server",
            "bot.memory.get",
            json!({ "bot_id": bot_a_id }),
        )?;
        ensure!(
            alpha_mem_check["memory"]["content"].as_str() == Some("Alpha trusted memory v1"),
            "UntrustedExternal must not mutate BotMemory without approval"
        );
        world.hit("mcp.untrusted_hard_wall_verified");

        // 6. `canban_update_memory` cross-bot block (Bot A cannot update Bot B's memory).
        let cross_bot_resp = srv
            .mcp_call_in_process(
                &trusted_a_token,
                tool_call_req(
                    20,
                    "canban_update_memory",
                    json!({ "bot_id": bot_b_id, "content": "hijacked-by-alpha" }),
                ),
            )
            .context("expected response for cross-bot memory update")?;
        ensure!(
            cross_bot_resp
                .result
                .as_ref()
                .and_then(|r| r["isError"].as_bool())
                == Some(true)
                || cross_bot_resp.error.is_some(),
            "cross-bot canban_update_memory must be rejected, got: {cross_bot_resp:?}"
        );
        world.hit("mcp.cross_bot_memory_blocked");

        // 7. `canban_remote_call` allowlist & local-target block.
        let remote_local_resp = srv
            .mcp_call_in_process(
                &trusted_a_token,
                tool_call_req(
                    21,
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
                &trusted_a_token,
                tool_call_req(
                    22,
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

        // 8. `canban_route_to_bot` taint propagation & NO double-prompt after approval.
        let route_resp = srv
            .mcp_call_in_process(
                &untrusted_a_token,
                tool_call_req(
                    30,
                    "canban_route_to_bot",
                    json!({
                        "target": "chief",
                        "message": "External PR summary routed to Chief",
                    }),
                ),
            )
            .context("expected response for untrusted route_to_bot")?;
        let route_val = parse_tool_json(&route_resp)?;
        ensure!(
            route_val["status"].as_str() == Some("pending_approval"),
            "untrusted route_to_bot must require human approval, got: {route_val}"
        );
        let route_action_id = route_val["action_id"]
            .as_str()
            .context("missing route action_id")?
            .to_owned();

        let open_before: Vec<PendingAction> = serde_json::from_value(
            world.server_call(
                "local-server",
                "action.list",
                json!({ "status": "open", "limit": 100 }),
            )?["actions"]
                .clone(),
        )?;
        let route_act = open_before
            .iter()
            .find(|a| a.id == route_action_id)
            .context("route action missing from open actions")?;
        ensure!(
            route_act.source_trust == SourceTrust::UntrustedExternal,
            "route action must carry UntrustedExternal trust"
        );

        let approve_route = world.server_call(
            "local-server",
            "action.resolve",
            json!({
                "action_id": route_action_id,
                "resolution_request_key": format!("approve-route-{seed}"),
                "decision": "approve",
            }),
        )?;
        // Must execute directly without creating a second `bot_route` approval prompt!
        let open_after: Vec<PendingAction> = serde_json::from_value(
            world.server_call(
                "local-server",
                "action.list",
                json!({ "status": "open", "limit": 100 }),
            )?["actions"]
                .clone(),
        )?;
        ensure!(
            !open_after.iter().any(|a| a.kind == "bot_route"),
            "approving untrusted route_to_bot must NOT double-prompt with a second bot_route action! open={open_after:?}"
        );
        // Verify Chief's thread received the routed message AND propagated_trust is UntrustedExternal.
        let chief_msgs = world.server_call(
            "local-server",
            "chat.messages.list",
            json!({ "thread_id": CHIEF_THREAD_ID, "limit": 50 }),
        )?;
        ensure!(
            chief_msgs["messages"].as_array().is_some_and(|arr| arr
                .iter()
                .any(|m| m["parts"][0]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("External PR summary routed to Chief")))),
            "expected routed message in Chief thread, approve_route={approve_route}"
        );
        let propagated_str = approve_route["side_effect"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        ensure!(
            propagated_str.contains("untrusted_external")
                || approve_route["side_effect"]["delivery"]["propagated_trust"].as_str()
                    == Some("untrusted_external"),
            "expected propagated_trust == untrusted_external, got: {approve_route}"
        );
        world.hit("mcp.route_taint_propagation_no_double_prompt");

        // Ensure CHIEF_BOT_ID is still intact and healthy.
        let chief_get =
            world.server_call("local-server", "bot.get", json!({ "bot_id": CHIEF_BOT_ID }))?;
        ensure!(chief_get["bot"]["id"].as_str() == Some(CHIEF_BOT_ID));

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
