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
    MAIN_BOT_ID, MAIN_THREAD_ID, PendingAction, PermissionMode, PermissionPolicy, ResourceRef,
    SourceTrust,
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
                expires_at: None,
            },
        )?;

        let srv_for_io = Arc::clone(&srv);
        let tok_for_io = trusted_token.clone();
        let io_check = world.client_exec(10_000, move |_| async move {
            // [B-INTERNAL] Simulated local `mcp.sock` byte stream driving real
            // `AppServer::serve_mcp_stream_io` isolation.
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

            // 2c. Valid token on mcp.call succeeds over mcp.sock and returns ToolAnnotations.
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
            let listed_tools = reply_ok["result"]["result"]["tools"]
                .as_array()
                .context("expected valid tools/list response over mcp.sock")?;
            ensure!(
                !listed_tools.is_empty(),
                "expected non-empty tools/list response over mcp.sock, got: {reply_ok}"
            );
            let find_tool = |name: &str| {
                listed_tools
                    .iter()
                    .find(|t| t["name"].as_str() == Some(name))
                    .cloned()
            };
            ensure!(
                find_tool("canban_deliver_card").is_none(),
                "retired canban_deliver_card must not appear in tools/list"
            );
            for (tool_name, expected_ro, expected_destructive) in [
                ("canban_list_tasks", true, false),
                ("canban_get_task", true, false),
                ("canban_ask_user", false, false),
                ("canban_report_outcome", false, false),
                ("canban_batch_report", false, false),
                ("canban_create_task", false, false),
                ("canban_update_task", false, false),
                ("canban_bot_schedule_create", false, true),
            ] {
                let desc = find_tool(tool_name)
                    .with_context(|| format!("expected tool '{tool_name}' in tools/list"))?;
                ensure!(
                    desc["annotations"]["readOnlyHint"].as_bool() == Some(expected_ro)
                        && desc["annotations"]["destructiveHint"].as_bool()
                            == Some(expected_destructive),
                    "unexpected annotations on {tool_name}: {}",
                    desc["annotations"]
                );
            }

            let report_outcome_desc = find_tool("canban_report_outcome")
                .context("expected canban_report_outcome in tools/list")?;
            let outcome_enum: Vec<&str> =
                report_outcome_desc["inputSchema"]["properties"]["outcome"]["enum"]
                    .as_array()
                    .context("canban_report_outcome must document outcome enum values")?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
            ensure!(
                outcome_enum == vec!["working", "completed", "backlog", "blocked", "failed"],
                "unexpected canban_report_outcome outcome enum: {outcome_enum:?}"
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
                expires_at: Some(now_ms + 500),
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
                expires_at: None,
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

        // 4b. Under conservative policy (`Dispatch`/`Decision`/`Config` = RequireApproval),
        //     `canban_ask_user` and `canban_report_outcome` MUST NOT require meta-approval.
        let ask_user_resp = srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    6,
                    "canban_ask_user",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "title": "Confirm deployment window",
                        "body": "Proceed now?",
                    }),
                ),
            )
            .context("expected response for conservative canban_ask_user")?;
        let ask_user_val = parse_tool_json(&ask_user_resp)?;
        ensure!(
            ask_user_val.get("status").and_then(Value::as_str) != Some("pending_approval")
                && ask_user_val["action"]["kind"].as_str() == Some("bot_ask"),
            "canban_ask_user must execute directly without meta-approval under conservative policy, got: {ask_user_val}"
        );

        let report_outcome_resp = srv
            .mcp_call_in_process(
                &trusted_token,
                tool_call_req(
                    7,
                    "canban_report_outcome",
                    json!({
                        "task_id": "nonexistent-task",
                        "outcome": "completed",
                        "summary": "Verified no approval gate on report_outcome",
                    }),
                ),
            )
            .context("expected response for conservative canban_report_outcome")?;
        let report_is_pending_approval = report_outcome_resp
            .result
            .as_ref()
            .and_then(|r| r["content"][0]["text"].as_str())
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .is_some_and(|v| v.get("status").and_then(Value::as_str) == Some("pending_approval"));
        ensure!(
            !report_is_pending_approval,
            "canban_report_outcome must not require approval under conservative policy, got: {report_outcome_resp:?}"
        );

        // 4c. Bot-less `TrustedOwner` session (`bot_id: None`) uses `PermissionPolicy::balanced()`:
        //     auto-approves `canban_create_task`, `canban_list_tasks`, `canban_get_task`,
        //     and `canban_update_task` (with `task_id`), while still requiring approval for
        //     `Decision` (`canban_approve_gate`) and `Config` (`canban_bot_schedule_create`).
        let botless_token = srv.mcp_registry().issue_token(
            "sess-botless-balanced",
            McpTokenClaims {
                actor_kind: McpActorKind::CardAgent,
                bot_id: None,
                scope_id: None,
                resource_ref: None,
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec![
                    "core".into(),
                    "schedule".into(),
                    "workflow".into(),
                    "kanban".into(),
                ],
                issued_at: srv.now_ms() as i64,
                expires_at: None,
            },
        )?;
        let create_task_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(
                    30,
                    "canban_create_task",
                    json!({
                        "title": "Botless Balanced Task",
                        "body": "Created without approval gate under balanced_default.",
                    }),
                ),
            )
            .context("expected response for bot-less canban_create_task")?;
        let create_task_val = parse_tool_json(&create_task_resp)?;
        ensure!(
            create_task_val.get("status").and_then(Value::as_str) != Some("pending_approval"),
            "bot-less canban_create_task must auto-approve, got: {create_task_val}"
        );
        let created_task_id = create_task_val["id"]
            .as_str()
            .context("created task id missing")?
            .to_owned();

        let list_tasks_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(31, "canban_list_tasks", json!({})),
            )
            .context("expected response for canban_list_tasks")?;
        let list_tasks_val = parse_tool_json(&list_tasks_resp)?;
        ensure!(
            serde_json::to_string(&list_tasks_val)?.contains(&created_task_id),
            "canban_list_tasks must return created task {created_task_id}, got: {list_tasks_val}"
        );

        let get_task_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(32, "canban_get_task", json!({ "task_id": created_task_id })),
            )
            .context("expected response for canban_get_task")?;
        let get_task_val = parse_tool_json(&get_task_resp)?;
        ensure!(
            get_task_val["card"]["id"].as_str() == Some(created_task_id.as_str())
                || get_task_val["id"].as_str() == Some(created_task_id.as_str()),
            "canban_get_task with task_id must return task {created_task_id}, got: {get_task_val}"
        );

        let update_task_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(
                    33,
                    "canban_update_task",
                    json!({
                        "task_id": created_task_id,
                        "title": "Botless Balanced Task Updated",
                    }),
                ),
            )
            .context("expected response for bot-less canban_update_task")?;
        let update_task_val = parse_tool_json(&update_task_resp)?;
        ensure!(
            update_task_val.get("status").and_then(Value::as_str) != Some("pending_approval"),
            "bot-less canban_update_task must auto-approve, got: {update_task_val}"
        );

        // TrustedOwner (balanced/auto) canban_resolve_task -> canban_reopen_task -> canban_archive_task
        // must all auto-execute without approval prompts.
        let resolve_task_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(
                    3301,
                    "canban_resolve_task",
                    json!({
                        "task_id": created_task_id,
                        "reason": "Completed via MCP",
                    }),
                ),
            )
            .context("expected response for canban_resolve_task")?;
        let resolve_task_val = parse_tool_json(&resolve_task_resp)?;
        ensure!(
            resolve_task_val.get("status").and_then(Value::as_str) != Some("pending_approval"),
            "TrustedOwner canban_resolve_task must auto-approve, got: {resolve_task_val}"
        );
        let resolved_card = srv
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == created_task_id)
            .context("resolved card missing from snapshot")?;
        ensure!(
            resolved_card
                .resolution
                .as_ref()
                .is_some_and(|r| r.kind == "agent"),
            "canban_resolve_task must attribute resolution to agent, got: {:?}",
            resolved_card.resolution
        );

        let reopen_task_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(
                    3302,
                    "canban_reopen_task",
                    json!({ "task_id": created_task_id }),
                ),
            )
            .context("expected response for canban_reopen_task")?;
        let reopen_task_val = parse_tool_json(&reopen_task_resp)?;
        ensure!(
            reopen_task_val.get("status").and_then(Value::as_str) != Some("pending_approval"),
            "TrustedOwner canban_reopen_task must auto-approve, got: {reopen_task_val}"
        );
        let reopened_card = srv
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == created_task_id)
            .context("reopened card missing from snapshot")?;
        ensure!(
            reopened_card.resolution.is_none(),
            "canban_reopen_task must clear resolution, got: {:?}",
            reopened_card.resolution
        );

        let archive_task_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(
                    3303,
                    "canban_archive_task",
                    json!({ "task_id": created_task_id }),
                ),
            )
            .context("expected response for canban_archive_task")?;
        let archive_task_val = parse_tool_json(&archive_task_resp)?;
        ensure!(
            archive_task_val.get("status").and_then(Value::as_str) != Some("pending_approval"),
            "TrustedOwner canban_archive_task must auto-approve, got: {archive_task_val}"
        );
        ensure!(
            archive_task_val["archived"].as_bool() == Some(true),
            "canban_archive_task must archive card cleanly, got: {archive_task_val}"
        );
        world.hit("mcp.task_resolve_reopen_archive_verified");

        let botless_decision_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(
                    34,
                    "canban_approve_gate",
                    json!({ "task_id": created_task_id }),
                ),
            )
            .context("expected response for bot-less canban_approve_gate")?;
        let botless_decision_val = parse_tool_json(&botless_decision_resp)?;
        ensure!(
            botless_decision_val["status"].as_str() == Some("pending_approval"),
            "bot-less Decision tool must still require approval, got: {botless_decision_val}"
        );

        let botless_config_resp = srv
            .mcp_call_in_process(
                &botless_token,
                tool_call_req(
                    35,
                    "canban_bot_schedule_create",
                    json!({
                        "name": "Botless Schedule Attempt",
                        "cron": "0 10 * * *",
                        "prompt": "Should require approval",
                    }),
                ),
            )
            .context("expected response for bot-less canban_bot_schedule_create")?;
        let botless_config_val = parse_tool_json(&botless_config_resp)?;
        ensure!(
            botless_config_val["status"].as_str() == Some("pending_approval"),
            "bot-less Config tool must still require approval, got: {botless_config_val}"
        );

        // 4d. Bot-less `UntrustedExternal` session (`bot_id: None`) MUST fail-closed to
        //     `PermissionPolicy::strict()`, requiring approval for Dispatch tools
        //     (`canban_create_task`, `canban_update_task`) instead of auto-approving them.
        let botless_untrusted_token = srv.mcp_registry().issue_token(
            "sess-botless-untrusted",
            McpTokenClaims {
                actor_kind: McpActorKind::CardAgent,
                bot_id: None,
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
                expires_at: None,
            },
        )?;
        let untrusted_create_task_resp = srv
            .mcp_call_in_process(
                &botless_untrusted_token,
                tool_call_req(
                    36,
                    "canban_create_task",
                    json!({
                        "title": "Untrusted Botless Task",
                        "body": "Must require approval under strict fallback.",
                    }),
                ),
            )
            .context("expected response for bot-less untrusted canban_create_task")?;
        let untrusted_create_task_val = parse_tool_json(&untrusted_create_task_resp)?;
        ensure!(
            untrusted_create_task_val["status"].as_str() == Some("pending_approval"),
            "bot-less UntrustedExternal canban_create_task must require approval, got: {untrusted_create_task_val}"
        );

        let untrusted_update_task_resp = srv
            .mcp_call_in_process(
                &botless_untrusted_token,
                tool_call_req(
                    37,
                    "canban_update_task",
                    json!({
                        "task_id": created_task_id,
                        "title": "Untrusted Botless Update Attempt",
                    }),
                ),
            )
            .context("expected response for bot-less untrusted canban_update_task")?;
        let untrusted_update_task_val = parse_tool_json(&untrusted_update_task_resp)?;
        ensure!(
            untrusted_update_task_val["status"].as_str() == Some("pending_approval"),
            "bot-less UntrustedExternal canban_update_task must require approval, got: {untrusted_update_task_val}"
        );

        // 4e. Schema-compliant `canban_report_outcome` on a card-scoped token:
        //     `{ outcome, summary }` with NO `state`, NO `request_key`, and omitted `task_id`
        //     must succeed (`accepted: true`) and record `blocked`, `backlog`, and `completed`
        //     transitions accurately, while preserving legacy `state`/`message`/`request_key` aliases.
        let outcome_repo_dir = world
            .project_dir("mcp-outcome-project")
            .context("create deterministic repo dir for outcome test")?;
        let outcome_proj = world.client_call(
            "project.create",
            json!({
                "host_id": TARGET_HOST,
                "name": "MCP Outcome Project",
                "directory": outcome_repo_dir,
            }),
            None,
        )?;
        let qualified_outcome_pid = outcome_proj["id"]
            .as_str()
            .context("outcome project id")?
            .to_owned();
        let outcome_pid = canban_types::unqualified_entity_id(&qualified_outcome_pid).to_owned();
        let stages = outcome_proj["workflow"]["stages"]
            .as_array()
            .context("outcome project workflow stages")?;
        let backlog_stage = stages
            .first()
            .and_then(|s| s["id"].as_str())
            .unwrap_or("backlog")
            .to_owned();
        let active_stage = stages
            .get(1)
            .and_then(|s| s["id"].as_str())
            .unwrap_or("develop")
            .to_owned();
        let outcome_card = world.client_call(
            "card.create",
            json!({
                "project_id": qualified_outcome_pid,
                "title": "Schema-Compliant Report Outcome Card",
                "body": "Exercises canban_report_outcome schema-to-RPC mapping.",
            }),
            Some(&qualified_outcome_pid),
        )?;
        let qualified_outcome_card_id = outcome_card["id"]
            .as_str()
            .context("outcome card id")?
            .to_owned();
        let outcome_card_id =
            canban_types::unqualified_entity_id(&qualified_outcome_card_id).to_owned();
        let outcome_card_number = outcome_card["number"]
            .as_u64()
            .context("outcome card number")?;
        let outcome_card_rev = outcome_card["revision"]
            .as_u64()
            .context("outcome card revision")?;
        if outcome_card["stage"].as_str() != Some(active_stage.as_str()) {
            let _ = world.client_call(
                "card.move",
                json!({
                    "card_id": qualified_outcome_card_id,
                    "stage": active_stage,
                    "revision": outcome_card_rev,
                }),
                Some(&qualified_outcome_pid),
            )?;
        }

        let card_scoped_token = srv.mcp_registry().issue_token(
            "sess-card-scoped-outcome",
            McpTokenClaims {
                actor_kind: McpActorKind::CardAgent,
                bot_id: None,
                scope_id: Some(outcome_pid.clone()),
                resource_ref: Some(ResourceRef::new(
                    "card",
                    outcome_card_id.clone(),
                    Some(outcome_pid.clone()),
                )),
                source_trust: McpSourceTrust::TrustedOwner,
                enabled_toolsets: vec!["core".into(), "workflow".into(), "kanban".into()],
                issued_at: srv.now_ms() as i64,
                expires_at: None,
            },
        )?;

        // 4e-1: `outcome: "blocked"` with omitted `task_id`, no `state`, no `request_key`.
        let blocked_resp = srv
            .mcp_call_in_process(
                &card_scoped_token,
                tool_call_req(
                    3801,
                    "canban_report_outcome",
                    json!({
                        "outcome": "blocked",
                        "summary": "Blocked awaiting API clarification",
                    }),
                ),
            )
            .context("expected response for schema-compliant blocked canban_report_outcome")?;
        let blocked_val = parse_tool_json(&blocked_resp)?;
        ensure!(
            blocked_val["accepted"].as_bool() == Some(true)
                && blocked_val["recorded_state"].as_str() == Some("blocked")
                && blocked_val["card_id"].as_str() == Some(outcome_card_id.as_str()),
            "schema-compliant blocked canban_report_outcome must succeed, got: {blocked_val}"
        );
        let card_after_blocked = srv
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == outcome_card_id)
            .context("outcome card missing after blocked report")?;
        ensure!(
            card_after_blocked.attention.is_some(),
            "blocked outcome must set card attention, got: {:?}",
            card_after_blocked.attention
        );

        // 4e-2: `outcome: "backlog"` with omitted `task_id`, no `state`, no `request_key`.
        let backlog_resp = srv
            .mcp_call_in_process(
                &card_scoped_token,
                tool_call_req(
                    3802,
                    "canban_report_outcome",
                    json!({
                        "outcome": "backlog",
                        "summary": "Returning to backlog pending dependency",
                    }),
                ),
            )
            .context("expected response for schema-compliant backlog canban_report_outcome")?;
        let backlog_val = parse_tool_json(&backlog_resp)?;
        ensure!(
            backlog_val["accepted"].as_bool() == Some(true)
                && backlog_val["recorded_state"].as_str() == Some("backlog")
                && backlog_val["card_id"].as_str() == Some(outcome_card_id.as_str()),
            "schema-compliant backlog canban_report_outcome must succeed, got: {backlog_val}"
        );
        let card_after_backlog = srv
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == outcome_card_id)
            .context("outcome card missing after backlog report")?;
        ensure!(
            card_after_backlog.stage == backlog_stage && card_after_backlog.attention.is_none(),
            "backlog outcome must return card to '{backlog_stage}' and clear attention, got stage='{}', attention={:?}",
            card_after_backlog.stage,
            card_after_backlog.attention
        );

        // 4e-3: `outcome: "completed"` with numeric string `task_id` (`"1"`), no `state`, no `request_key`.
        let completed_resp = srv
            .mcp_call_in_process(
                &card_scoped_token,
                tool_call_req(
                    3803,
                    "canban_report_outcome",
                    json!({
                        "task_id": outcome_card_number.to_string(),
                        "outcome": "completed",
                        "summary": "Completed task cleanly via schema fields",
                    }),
                ),
            )
            .context("expected response for schema-compliant completed canban_report_outcome")?;
        let completed_val = parse_tool_json(&completed_resp)?;
        ensure!(
            completed_val["accepted"].as_bool() == Some(true)
                && completed_val["recorded_state"].as_str() == Some("completed")
                && completed_val["card_id"].as_str() == Some(outcome_card_id.as_str()),
            "schema-compliant completed canban_report_outcome with numeric task_id must succeed, got: {completed_val}"
        );

        // 4e-4: Legacy `execution.report` aliases (`state`, `message`, `request_key`, `card_id`) + idempotent replay.
        let legacy_key = format!("legacy-mcp-report-{seed}");
        let legacy_args = json!({
            "card_id": outcome_card_id,
            "state": "working",
            "message": "Legacy alias heartbeat",
            "request_key": legacy_key,
        });
        let legacy_first = parse_tool_json(
            &srv.mcp_call_in_process(
                &card_scoped_token,
                tool_call_req(3804, "canban_report_outcome", legacy_args.clone()),
            )
            .context("expected response for legacy canban_report_outcome")?,
        )?;
        ensure!(
            legacy_first["accepted"].as_bool() == Some(true)
                && legacy_first["duplicate"].as_bool() == Some(false)
                && legacy_first["recorded_state"].as_str() == Some("working"),
            "legacy canban_report_outcome must succeed, got: {legacy_first}"
        );
        let legacy_replay = parse_tool_json(
            &srv.mcp_call_in_process(
                &card_scoped_token,
                tool_call_req(3805, "canban_report_outcome", legacy_args),
            )
            .context("expected response for idempotent replay of canban_report_outcome")?,
        )?;
        ensure!(
            legacy_replay["accepted"].as_bool() == Some(true)
                && legacy_replay["duplicate"].as_bool() == Some(true),
            "replayed request_key must be idempotent duplicate, got: {legacy_replay}"
        );
        world.hit("mcp.report_outcome_schema_verified");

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
                expires_at: None,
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
                json!({ "task_id": "nonexistent-card" }),
            ),
            (
                12,
                "canban_workflow_apply",
                json!({ "yaml": "schema: 14\nid: evil\n" }),
            ),
            (
                13,
                "canban_report_outcome",
                json!({ "task_id": "nonexistent-card", "outcome": "completed" }),
            ),
            (
                14,
                "canban_batch_report",
                json!({ "batch_id": "nonexistent-batch", "outcome": "completed" }),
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
        // UntrustedExternal hard wall must also block high_risk_write resolve & archive tools.
        let untrusted_resolve = srv
            .mcp_call_in_process(
                &untrusted_token,
                tool_call_req(
                    3304,
                    "canban_resolve_task",
                    json!({ "task_id": created_task_id }),
                ),
            )
            .context("expected response for untrusted canban_resolve_task")?;
        let untrusted_resolve_val = parse_tool_json(&untrusted_resolve)?;
        ensure!(
            untrusted_resolve_val["status"].as_str() == Some("pending_approval"),
            "UntrustedExternal canban_resolve_task must hit hard wall, got: {untrusted_resolve_val}"
        );
        let untrusted_archive = srv
            .mcp_call_in_process(
                &untrusted_token,
                tool_call_req(
                    3305,
                    "canban_archive_task",
                    json!({ "task_id": created_task_id }),
                ),
            )
            .context("expected response for untrusted canban_archive_task")?;
        let untrusted_archive_val = parse_tool_json(&untrusted_archive)?;
        ensure!(
            untrusted_archive_val["status"].as_str() == Some("pending_approval"),
            "UntrustedExternal canban_archive_task must hit hard wall, got: {untrusted_archive_val}"
        );
        world.hit("mcp.untrusted_hard_wall_verified");

        // 6. Retired MCP tools (`canban_read_memory`, `canban_update_memory`,
        //    `canban_route_to_bot`, `canban_propose_card`, `canban_deliver_card`) must be rejected.
        for (req_id, retired_tool) in [
            (20, "canban_read_memory"),
            (21, "canban_update_memory"),
            (22, "canban_route_to_bot"),
            (23, "canban_propose_card"),
            (26, "canban_deliver_card"),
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
        ensure!(
            sched_act.title == "Create schedule",
            "on_approval_required must set human-readable PendingAction.title ('Create schedule'), got: {:?}",
            sched_act.title
        );
        let main_msgs_for_card = world.client_call(
            "chat.messages.list",
            json!({ "host_id": TARGET_HOST, "thread_id": MAIN_THREAD_ID, "limit": 50 }),
            None,
        )?;
        let sched_card = main_msgs_for_card["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|m| m["parts"].as_array().into_iter().flatten())
            .find(|part| {
                part["type"].as_str() == Some("action_card")
                    && part["action_id"].as_str().map(unqualified_entity_id)
                        == Some(unqualified_entity_id(&sched_action_id))
            })
            .context("missing ActionCard for untrusted schedule approval")?;
        ensure!(
            sched_card["title"].as_str() == Some("Create schedule"),
            "ActionCard.title must be 'Create schedule', got: {sched_card}"
        );
        let sched_card_body = sched_card["body"].as_str().unwrap_or("");
        ensure!(
            sched_card_body.is_empty() && !sched_card_body.contains("policy requires approval"),
            "ActionCard.body must be empty and never leak internal policy text, got: {sched_card_body:?}"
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
