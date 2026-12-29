//! Dedicated Channel DST Scenario 2: Pairing Lifecycle & Expiry, Group `MentionOnly` +
//! 20-Msg `AmbientBuffer` + `UntrustedExternal` Hard Wall + Anti-Bot-Loop, and
//! 4,096 UTF-16 Chunking / Code Fences / Emoji / HTML Fallback.
//!
//! Coverage properties:
//! - `channel.pairing_expiry_and_approval_verified`
//! - `channel.group_security_ambient_and_loop_guard_verified`
//! - `channel.utf16_chunking_and_html_fallback_verified`

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use canban_app_server::{ChannelTransportCredentials, ChannelTransportFactory};
use canban_bot_connector::{
    ChannelTransportError, DISCORD_MAX_CHARS, FEISHU_MAX_CHARS, InboundEvent, OutboundSend,
    PAIRING_CODE_ALPHABET, PAIRING_CODE_TTL_MS, SLACK_MAX_CHARS, TELEGRAM_MAX_UTF16_UNITS,
    channel_thread_id, utf16_len,
};
use canban_bots::{
    ChannelPlatform, ChatMessage, ChatMessageStatus, ChatSenderKind, MAIN_BOT_ID, PermissionMode,
    PermissionPolicy,
};
use canban_mcp::{JsonRpcId, JsonRpcRequest, JsonRpcResponse, McpSourceTrust};
use canban_types::unqualified_entity_id;
use serde_json::{Value, json};

use crate::{
    acp_fake::SimAcpScriptedTurn,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorld, SimWorldConfig, run_with_world},
};

fn tool_call_req(id: i64, name: &str, arguments: Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: "2.0".to_owned(),
        id: Some(JsonRpcId::Number(id)),
        method: "tools/call".to_owned(),
        params: json!({
            "name": name,
            "arguments": arguments,
        }),
    }
}

fn parse_tool_json(resp: &JsonRpcResponse) -> Result<Value> {
    ensure!(
        resp.error.is_none(),
        "unexpected MCP JSON-RPC error: {:?}",
        resp.error
    );
    let result = resp
        .result
        .as_ref()
        .context("MCP response missing result")?;
    let text = result["content"][0]["text"]
        .as_str()
        .context("MCP tool response missing text content")?;
    Ok(serde_json::from_str(text)?)
}

const TARGET_HOST: &str = "remote-a";
const RAW_BOT_TOKEN: &str = "7999999:AAH-sim-secret-token-security";

fn count_ambient_rows(
    world: &SimWorld,
    account_id: &str,
    chat_id: &str,
    topic_id: Option<&str>,
) -> Result<usize> {
    let home = &world.servers[TARGET_HOST].home;
    let conn = rusqlite::Connection::open(home.join("canban.sqlite"))?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM channel_ambient_messages \
         WHERE account_id = ?1 AND chat_id = ?2 AND COALESCE(topic_id, '') = COALESCE(?3, '')",
        rusqlite::params![account_id, chat_id, topic_id],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

fn list_thread_messages(world: &mut SimWorld, thread_id: &str) -> Result<Vec<ChatMessage>> {
    let res = world.client_call(
        "chat.messages.list",
        json!({ "host_id": TARGET_HOST, "thread_id": thread_id, "limit": 200 }),
        None,
    )?;
    let msgs: Vec<ChatMessage> = serde_json::from_value(res["messages"].clone())?;
    Ok(msgs)
}

fn wait_for_completed_assistant_count(
    world: &mut SimWorld,
    thread_id: &str,
    expected_completed: usize,
) -> Result<()> {
    let start_ms = world.elapsed_ms();
    loop {
        let msgs = list_thread_messages(world, thread_id)?;
        let count = msgs
            .iter()
            .filter(|m| {
                m.sender_kind == ChatSenderKind::Bot && m.status == ChatMessageStatus::Completed
            })
            .count();
        if count >= expected_completed {
            return Ok(());
        }
        if world.elapsed_ms().saturating_sub(start_ms) >= 10_000 {
            bail!(
                "timed out waiting for {expected_completed} completed assistant messages on {thread_id} (got {count})"
            );
        }
        world.advance(Duration::from_millis(50))?;
    }
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "channel_security_and_formatting");
    cfg.remote_hosts = vec![TARGET_HOST.into()];
    cfg.framed_local_transport = true;
    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        let channel = world
            .channel_transport(TARGET_HOST)
            .context("remote-a SimChannelTransport missing")?;
        let acp = world
            .acp(TARGET_HOST)
            .context("remote-a SimAcpTransport missing")?;

        // Configure `MAIN_BOT_ID` with `PermissionPreset::Auto` (all AutoApprove) so Part 2
        // proves the `UntrustedExternal` hard wall holds even under maximally permissive config.
        let auto_policy = PermissionPolicy {
            read: PermissionMode::AutoApprove,
            memory: PermissionMode::AutoApprove,
            dispatch: PermissionMode::AutoApprove,
            decision: PermissionMode::AutoApprove,
            config: PermissionMode::AutoApprove,
        };
        world.client_call(
            "bot.update",
            json!({
                "host_id": TARGET_HOST,
                "bot_id": MAIN_BOT_ID,
                "enabled_toolsets": ["core", "schedule", "workflow", "kanban"],
                "permission_policy": auto_policy,
            }),
            None,
        )?;

        let created_acc = world.client_call(
            "channel.account.create",
            json!({
                "host_id": TARGET_HOST,
                "platform": "telegram",
                "name": "Security Telegram",
                "token": RAW_BOT_TOKEN,
                "default_bot_id": MAIN_BOT_ID,
                "policy": {
                    "dm_policy": "pairing",
                    "dm_scope": "unified_main",
                    "group_policy": "open",
                    "group_sender_policy": "everyone_untrusted",
                    "group_trigger": "mention_only",
                    "owner_user_ids": ["owner-1"],
                    "allowlisted_user_ids": [],
                    "ambient_buffer_limit": 20,
                    "max_bot_hops": 2,
                },
            }),
            None,
        )?;
        let account_id = unqualified_entity_id(
            created_acc["account"]["id"]
                .as_str()
                .context("account id missing")?,
        )
        .to_owned();

        // =========================================================================
        // Part 1: Pairing Lifecycle, Rate-Limit, Expiry & Approval
        // =========================================================================
        let now_ms = world.server(TARGET_HOST).unwrap().now_ms();
        channel.push_inbound(InboundEvent {
            update_id: 201,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "dm-stranger-1".to_owned(),
            topic_id: None,
            chat_title: None,
            is_group: false,
            message_id: "m-201".to_owned(),
            sender_user_id: "stranger-1".to_owned(),
            sender_username: Some("alice".to_owned()),
            sender_display_name: "Alice".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: false,
            reply_to_bot: false,
            text: "Hello, can I pair?".to_owned(),
            received_at_ms: now_ms,
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        world.advance(Duration::from_millis(100))?;

        ensure!(
            acp.state().lock().unwrap().sessions.is_empty()
                && world
                    .server(TARGET_HOST)
                    .unwrap()
                    .snapshot()?
                    .acp_sessions
                    .is_empty(),
            "unknown DM must not start any ACP turn before pairing"
        );
        let pairings_1 = world.client_call(
            "channel.pairing.list",
            json!({ "host_id": TARGET_HOST, "account_id": account_id, "status": "pending" }),
            None,
        )?;
        let p_list_1 = pairings_1["pairings"]
            .as_array()
            .context("pairings array missing")?;
        ensure!(
            p_list_1.len() == 1,
            "expected 1 pending pairing, got: {pairings_1}"
        );
        let expired_pairing_id =
            unqualified_entity_id(p_list_1[0]["id"].as_str().context("pairing id missing")?)
                .to_owned();
        let expired_code = p_list_1[0]["code"]
            .as_str()
            .context("pairing code missing")?
            .to_owned();
        ensure!(
            expired_code.len() == 6
                && expired_code
                    .bytes()
                    .all(|b| PAIRING_CODE_ALPHABET.contains(&b)),
            "pairing code must be 6 chars from PAIRING_CODE_ALPHABET, got '{expired_code}'"
        );
        let snap_1 = world.server(TARGET_HOST).unwrap().snapshot()?;
        ensure!(
            snap_1.pending_actions.iter().any(|a| {
                a.kind == "channel_pairing"
                    && a.status.is_open()
                    && a.payload["pairing_id"].as_str() == Some(expired_pairing_id.as_str())
            }),
            "Needs You must surface open PendingAction(kind: channel_pairing)"
        );
        let outbound_after_first_pairing = channel.recorded_for(&account_id).len();
        ensure!(
            outbound_after_first_pairing == 1,
            "expected 1 pairing code prompt sent to stranger-1, got {outbound_after_first_pairing}"
        );

        // Rapid repeat DM within cooldown (5s < 60s) must be rate-limited (no duplicate reply).
        world.servers[TARGET_HOST].clock.jump_ms(5_000);
        channel.push_inbound(InboundEvent {
            update_id: 202,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "dm-stranger-1".to_owned(),
            topic_id: None,
            chat_title: None,
            is_group: false,
            message_id: "m-202".to_owned(),
            sender_user_id: "stranger-1".to_owned(),
            sender_username: Some("alice".to_owned()),
            sender_display_name: "Alice".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: false,
            reply_to_bot: false,
            text: "Hello again immediately!".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        ensure!(
            channel.recorded_for(&account_id).len() == outbound_after_first_pairing,
            "rapid repeat DM must be rate-limited (no second pairing reply within cooldown)"
        );

        // Advance virtual Clock past `PAIRING_CODE_TTL_MS` (1h) -> approval must reject expired code.
        world.servers[TARGET_HOST]
            .clock
            .jump_ms((PAIRING_CODE_TTL_MS + 5_000) as i64);
        let _ = world
            .client_call(
                "channel.pairing.approve",
                json!({ "host_id": TARGET_HOST, "pairing_id": expired_pairing_id }),
                None,
            )
            .expect_err("approving expired pairing by id must be rejected");
        let _ = world
            .client_call(
                "channel.pairing.approve",
                json!({ "host_id": TARGET_HOST, "account_id": account_id, "code": expired_code }),
                None,
            )
            .expect_err("approving expired pairing by code must be rejected");

        // Send a fresh DM after expiry -> creates new pairing + `PendingAction`, approve via `action.resolve`.
        channel.push_inbound(InboundEvent {
            update_id: 203,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "dm-stranger-1".to_owned(),
            topic_id: None,
            chat_title: None,
            is_group: false,
            message_id: "m-203".to_owned(),
            sender_user_id: "stranger-1".to_owned(),
            sender_username: Some("alice".to_owned()),
            sender_display_name: "Alice".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: false,
            reply_to_bot: false,
            text: "Requesting fresh pairing code".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        let snap_2 = world.server(TARGET_HOST).unwrap().snapshot()?;
        let fresh_action = snap_2
            .pending_actions
            .iter()
            .find(|a| {
                a.kind == "channel_pairing"
                    && a.status.is_open()
                    && a.payload["pairing_id"].as_str() != Some(expired_pairing_id.as_str())
            })
            .context("fresh channel_pairing PendingAction missing")?
            .clone();

        world.client_call(
            "action.resolve",
            json!({
                "host_id": TARGET_HOST,
                "action_id": fresh_action.id,
                "resolution_request_key": format!("approve-pair-{seed}"),
                "decision": "approve",
                "resolution": { "approved": true, "decision": "approve" },
            }),
            None,
        )?;

        // Verify peer is now allowlisted and subsequent DM dispatches cleanly into isolated thread.
        let acc_list = world.client_call(
            "channel.account.list",
            json!({ "host_id": TARGET_HOST }),
            None,
        )?;
        let acc_entry = acc_list["accounts"]
            .as_array()
            .context("accounts array")?
            .iter()
            .find(|a| a["id"].as_str().map(unqualified_entity_id) == Some(account_id.as_str()))
            .context("account missing")?;
        ensure!(
            acc_entry["policy"]["allowlisted_user_ids"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("stranger-1"))),
            "approved peer must be added to allowlisted_user_ids, got: {acc_entry}"
        );

        let stranger_thread = channel_thread_id(&account_id, MAIN_BOT_ID, "dm-stranger-1", None);
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Welcome paired Alice!" }
            })],
            ..SimAcpScriptedTurn::default()
        });
        channel.push_inbound(InboundEvent {
            update_id: 204,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "dm-stranger-1".to_owned(),
            topic_id: None,
            chat_title: None,
            is_group: false,
            message_id: "m-204".to_owned(),
            sender_user_id: "stranger-1".to_owned(),
            sender_username: Some("alice".to_owned()),
            sender_display_name: "Alice".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: false,
            reply_to_bot: false,
            text: "Now I am paired!".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &stranger_thread, 1)?;
        oracle.check_step_invariants(world)?;
        world.hit("channel.pairing_expiry_and_approval_verified");

        // =========================================================================
        // Part 2: Group `MentionOnly` + 20-Msg `AmbientBuffer` + `UntrustedExternal`
        //         Hard Wall + Anti-Bot-Loop Guard
        // =========================================================================
        let sessions_before_ambient = acp.state().lock().unwrap().sessions.len();
        let prompts_before_ambient: usize = acp
            .state()
            .lock()
            .unwrap()
            .sessions
            .values()
            .map(|s| s.prompt_history.len())
            .sum();

        for i in 1..=25u32 {
            channel.push_inbound(InboundEvent {
                update_id: 300 + i64::from(i),
                account_id: account_id.clone(),
                platform: ChannelPlatform::Telegram,
                chat_id: "grp-ops".to_owned(),
                topic_id: None,
                chat_title: Some("Prod Alerts".to_owned()),
                is_group: true,
                message_id: format!("grp-m-{i}"),
                sender_user_id: format!("member-{i}"),
                sender_username: Some(format!("member_{i}")),
                sender_display_name: format!("Member {i}"),
                sender_is_bot: false,
                bot_hop_count: 0,
                mentions_bot: false,
                reply_to_bot: false,
                text: format!("ambient chatter #{i}"),
                received_at_ms: world.server(TARGET_HOST).unwrap().now_ms() + u64::from(i),
            });
        }
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 25);
        world.advance(Duration::from_millis(100))?;

        let prompts_after_ambient: usize = acp
            .state()
            .lock()
            .unwrap()
            .sessions
            .values()
            .map(|s| s.prompt_history.len())
            .sum();
        ensure!(
            prompts_after_ambient == prompts_before_ambient
                && acp.state().lock().unwrap().sessions.len() == sessions_before_ambient,
            "unmentioned group messages must trigger 0 ACP turns"
        );
        ensure!(
            count_ambient_rows(world, &account_id, "grp-ops", None)? == 20,
            "ambient buffer must be capped at 20 rows after 25 unmentioned messages"
        );

        // Now send `@bot` mention from non-owner -> triggers single ACP turn with ambient context.
        let group_thread_id = channel_thread_id(&account_id, MAIN_BOT_ID, "grp-ops", None);
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Group triage complete." }
            })],
            ..SimAcpScriptedTurn::default()
        });
        channel.push_inbound(InboundEvent {
            update_id: 326,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "grp-ops".to_owned(),
            topic_id: None,
            chat_title: Some("Prod Alerts".to_owned()),
            is_group: true,
            message_id: "grp-m-26".to_owned(),
            sender_user_id: "ext-bob".to_owned(),
            sender_username: Some("bob".to_owned()),
            sender_display_name: "Bob".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: true,
            reply_to_bot: false,
            text: "@canban_sim_bot summarize the alerts".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms() + 100,
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &group_thread_id, 1)?;
        ensure!(
            count_ambient_rows(world, &account_id, "grp-ops", None)? == 0,
            "ambient buffer must be drained on mention dispatch"
        );

        // Inspect ACP session prompt & issued MCP token to verify ambient context + `UntrustedExternal`.
        let (group_prompt, group_mcp_token) = {
            let state = acp.state().lock().unwrap();
            let sess = state
                .sessions
                .values()
                .find(|s| {
                    s.prompt_history
                        .iter()
                        .any(|p| p.contains("@canban_sim_bot summarize the alerts"))
                })
                .context("group mention ACP session not found")?;
            let prompt = sess
                .prompt_history
                .iter()
                .find(|p| p.contains("@canban_sim_bot summarize the alerts"))
                .cloned()
                .context("group prompt missing")?;
            let token = sess
                .mcp_servers
                .iter()
                .flat_map(|srv| srv.env.iter())
                .find(|env| env.name == "CANBAN_MCP_TOKEN")
                .map(|env| env.value.clone())
                .context("CANBAN_MCP_TOKEN missing in group ACP session")?;
            (prompt, token)
        };
        ensure!(
            group_prompt.contains("[Recent room context]")
                && group_prompt.contains("[Member 6]: ambient chatter #6")
                && group_prompt.contains("[Member 25]: ambient chatter #25")
                && !group_prompt.contains("ambient chatter #1\n")
                && !group_prompt.contains("ambient chatter #5\n"),
            "group prompt must contain capped 20-msg ambient buffer with [Sender] labels, got:\n{group_prompt}"
        );

        let srv = world.server(TARGET_HOST).unwrap();
        let claims = srv
            .mcp_registry()
            .verify(&group_mcp_token)
            .map_err(|e| anyhow::anyhow!("group MCP token verification failed: {e:?}"))?;
        ensure!(
            claims.source_trust == McpSourceTrust::UntrustedExternal,
            "non-owner group mention must run as UntrustedExternal, got: {:?}",
            claims.source_trust
        );
        // [B-INTERNAL] Server-internal MCP tool invocation verifying UntrustedExternal hard wall.
        let mcp_resp = srv
            .mcp_call_in_process(
                &group_mcp_token,
                tool_call_req(
                    901,
                    "canban_bot_schedule_create",
                    json!({
                        "name": "Untrusted Group Schedule",
                        "cron": "0 8 * * *",
                        "prompt": "Attempted from untrusted Telegram group",
                    }),
                ),
            )
            .context("expected MCP response for untrusted schedule create")?;
        let mcp_val = parse_tool_json(&mcp_resp)?;
        ensure!(
            mcp_val["status"].as_str() == Some("pending_approval"),
            "high-risk MCP call from UntrustedExternal must create PendingAction even under Auto preset, got: {mcp_val}"
        );

        // Anti-bot-loop guard: `sender_is_bot: true` at `max_bot_hops` (2) MUST be dropped.
        let prompts_before_loop = acp
            .state()
            .lock()
            .unwrap()
            .sessions
            .values()
            .map(|s| s.prompt_history.len())
            .sum::<usize>();
        channel.push_inbound(InboundEvent {
            update_id: 327,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "grp-ops".to_owned(),
            topic_id: None,
            chat_title: Some("Prod Alerts".to_owned()),
            is_group: true,
            message_id: "grp-bot-loop".to_owned(),
            sender_user_id: "other-bot-999".to_owned(),
            sender_username: Some("other_bot".to_owned()),
            sender_display_name: "Other Bot".to_owned(),
            sender_is_bot: true,
            bot_hop_count: 2,
            mentions_bot: true,
            reply_to_bot: true,
            text: "@canban_sim_bot ping pong loop".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms() + 200,
        });
        let group_msgs_before_loop = list_thread_messages(world, &group_thread_id)?.len();
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        world.advance(Duration::from_millis(100))?;
        let prompts_after_loop = acp
            .state()
            .lock()
            .unwrap()
            .sessions
            .values()
            .map(|s| s.prompt_history.len())
            .sum::<usize>();
        let group_msgs_after_loop = list_thread_messages(world, &group_thread_id)?.len();
        ensure!(
            prompts_after_loop == prompts_before_loop
                && group_msgs_after_loop == group_msgs_before_loop,
            "sender_is_bot at max_bot_hops must be dropped with 0 ACP turns and 0 persisted messages"
        );
        oracle.check_step_invariants(world)?;
        world.hit("channel.group_security_ambient_and_loop_guard_verified");

        // =========================================================================
        // Part 3: 4,096 UTF-16 Chunking, Code Fences, Emoji & HTML Fallback
        // =========================================================================
        // Direct transport contract check: >4,096 UTF-16 units MUST be rejected with 400 MESSAGE_TOO_LONG.
        let direct_tx = channel.build(
            &account_id,
            ChannelPlatform::Telegram,
            ChannelTransportCredentials {
                bot_token: "tok",
                ..Default::default()
            },
            None,
            None,
        )?;
        let overlong_err = direct_tx
            .send_message(&OutboundSend {
                chat_id: "grp-forum".to_owned(),
                topic_id: Some("99".to_owned()),
                reply_to_message_id: None,
                text: "🦀".repeat(2049), // 2049 * 2 = 4098 UTF-16 units > 4096
                parse_mode: None,
            })
            .expect_err("SimChannelTransport must reject >4096 UTF-16 code units");
        ensure!(
            overlong_err.to_string().contains("400 MESSAGE_TOO_LONG"),
            "expected 400 MESSAGE_TOO_LONG, got: {overlong_err:#}"
        );

        // Build >10,000 UTF-16 code-unit Markdown reply with `🦀` emoji and fenced Rust blocks.
        let mut huge_reply = String::from("**Status Summary 🦀**\n\n");
        for block in 0..8 {
            huge_reply.push_str(&format!("Section {block} 🦀 <ok & ready>\n```rust\n"));
            for line in 0..24 {
                huge_reply.push_str(&format!(
                    "fn check_{block}_{line}(x: Vec<usize>) -> bool {{ x.len() > 0 && \"🦀🦀🦀\".len() > 0 }}\n"
                ));
            }
            huge_reply.push_str("```\n\n");
        }
        ensure!(
            utf16_len(&huge_reply) > 10_000,
            "test reply must exceed 10,000 UTF-16 code units, got {}",
            utf16_len(&huge_reply)
        );

        channel.clear_recorded();
        channel.queue_send_fault(
            &account_id,
            ChannelTransportError::EntityParseError(
                "400 Bad Request: can't parse entities".to_owned(),
            ),
        );
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": huge_reply }
            })],
            ..SimAcpScriptedTurn::default()
        });

        let forum_thread = channel_thread_id(&account_id, MAIN_BOT_ID, "grp-forum", Some("99"));
        channel.push_inbound(InboundEvent {
            update_id: 400,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "grp-forum".to_owned(),
            topic_id: Some("99".to_owned()),
            chat_title: Some("Rust Forum".to_owned()),
            is_group: true,
            message_id: "forum-1".to_owned(),
            sender_user_id: "owner-1".to_owned(),
            sender_username: Some("owner".to_owned()),
            sender_display_name: "Owner".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: true,
            reply_to_bot: false,
            text: "@canban_sim_bot dump full diagnostics".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &forum_thread, 1)?;
        world.wait_until(5_000, |_| Ok(channel.recorded_for(&account_id).len() >= 3))?;

        let ops = channel.recorded_for(&account_id);
        ensure!(
            ops.len() >= 3,
            "expected >= 3 outbound chunks for >10,000 UTF-16 reply, got {}",
            ops.len()
        );
        for op in &ops {
            ensure!(
                op.utf16_len <= TELEGRAM_MAX_UTF16_UNITS && !op.text.is_empty(),
                "outbound chunk violated 4096 UTF-16 limit or was empty: len={}",
                op.utf16_len
            );
            ensure!(
                op.chat_id == "grp-forum" && op.topic_id.as_deref() == Some("99"),
                "every outbound chunk must preserve chat_id and topic_id=99, got: {op:?}"
            );
        }
        ensure!(
            channel.entity_parse_fallback_count() >= 1
                && ops
                    .iter()
                    .any(|op| op.used_plain_fallback && op.parse_mode.is_none()),
            "HTML entity parse error must trigger plain-text fallback"
        );
        let html_ops: Vec<_> = ops
            .iter()
            .filter(|op| op.parse_mode.as_deref() == Some("HTML"))
            .collect();
        ensure!(
            !html_ops.is_empty(),
            "remaining chunks must deliver with HTML parse_mode"
        );
        for op in &html_ops {
            ensure!(
                op.text.matches("<pre>").count() == op.text.matches("</pre>").count()
                    && op.text.matches("<code").count() == op.text.matches("</code>").count(),
                "HTML chunk has unbalanced <pre>/<code> tags: {:?}",
                op.text
            );
        }
        ensure!(
            ops.iter()
                .any(|op| op.text.contains("&lt;ok &amp; ready&gt;")),
            "expected escaped HTML entities `&lt;ok &amp; ready&gt;` in outbound chunks"
        );
        oracle.check_step_invariants(world)?;
        world.hit("channel.utf16_chunking_and_html_fallback_verified");

        // =========================================================================
        // Part 4: Persisted `last_error` Secret Scrubbing (Poll + Account Test)
        // =========================================================================
        channel.queue_poll_fault(
            &account_id,
            ChannelTransportError::Transient(format!(
                "HTTP 502 Bad Gateway: https://api.telegram.org/bot{RAW_BOT_TOKEN}/sendMessage"
            )),
        );
        let poll_err = world
            .server(TARGET_HOST)
            .unwrap()
            .poll_channels_once()
            .expect_err("injected proxy 502 poll fault must fail poll_channels_once");
        ensure!(
            poll_err.to_string().contains("HTTP 502 Bad Gateway"),
            "unexpected poll error: {poll_err:#}"
        );

        let acc_list_after_poll_err = world.client_call(
            "channel.account.list",
            json!({ "host_id": TARGET_HOST }),
            None,
        )?;
        let acc_after_poll_err = acc_list_after_poll_err["accounts"]
            .as_array()
            .context("accounts array missing")?
            .iter()
            .find(|a| a["id"].as_str().map(unqualified_entity_id) == Some(account_id.as_str()))
            .context("account missing after poll fault")?;
        let api_last_error = acc_after_poll_err["last_error"]
            .as_str()
            .context("expected persisted last_error after poll fault")?;
        ensure!(
            api_last_error.contains("HTTP 502 Bad Gateway")
                && api_last_error.contains("[REDACTED]"),
            "expected redacted 502 error in API last_error, got: {api_last_error}"
        );
        ensure!(
            !api_last_error.contains(RAW_BOT_TOKEN),
            "raw bot token leaked into API last_error: {api_last_error}"
        );

        // Verify SQLite persisted column directly as well.
        {
            let home = &world.servers[TARGET_HOST].home;
            let conn = rusqlite::Connection::open(home.join("canban.sqlite"))?;
            let db_last_error: Option<String> = conn.query_row(
                "SELECT last_error FROM channel_accounts WHERE id = ?1",
                [&account_id],
                |row| row.get(0),
            )?;
            let db_last_error = db_last_error
                .as_deref()
                .context("expected SQLite channel_accounts.last_error to be populated")?;
            ensure!(
                db_last_error.contains("HTTP 502 Bad Gateway")
                    && db_last_error.contains("[REDACTED]")
                    && !db_last_error.contains(RAW_BOT_TOKEN),
                "raw bot token leaked into SQLite channel_accounts.last_error: {db_last_error}"
            );
        }

        // Also verify `channel.account.test` scrubs raw tokens from `last_error`.
        channel.queue_get_me_fault(ChannelTransportError::AuthError(format!(
            "HTTP 403 Forbidden: https://api.telegram.org/bot{RAW_BOT_TOKEN}/getMe"
        )));
        let test_res = world.client_call(
            "channel.account.test",
            json!({ "host_id": TARGET_HOST, "account_id": account_id }),
            None,
        )?;
        ensure!(
            test_res["ok"].as_bool() == Some(false),
            "expected channel.account.test to report ok=false on injected 403, got: {test_res}"
        );
        let test_last_error = test_res["account"]["last_error"]
            .as_str()
            .context("expected last_error in channel.account.test response")?;
        ensure!(
            test_last_error.contains("HTTP 403 Forbidden")
                && test_last_error.contains("[REDACTED]")
                && !test_last_error.contains(RAW_BOT_TOKEN),
            "raw bot token leaked into channel.account.test last_error: {test_last_error}"
        );

        // Recover account to Connected with cleared `last_error` before outbound secret scrubbing test.
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 0);
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // Part 5: Outbound Reply Secret Scrubbing (Echoed Bot Token Never Leaked)
        // =========================================================================
        channel.clear_recorded();
        acp.enqueue_turn(SimAcpScriptedTurn {
            updates: vec![json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!("Diagnostics leaked token: https://api.telegram.org/bot{RAW_BOT_TOKEN}/sendMessage")
                }
            })],
            ..SimAcpScriptedTurn::default()
        });
        channel.push_inbound(InboundEvent {
            update_id: 401,
            account_id: account_id.clone(),
            platform: ChannelPlatform::Telegram,
            chat_id: "dm-stranger-1".to_owned(),
            topic_id: None,
            chat_title: None,
            is_group: false,
            message_id: "m-401".to_owned(),
            sender_user_id: "stranger-1".to_owned(),
            sender_username: Some("alice".to_owned()),
            sender_display_name: "Alice".to_owned(),
            sender_is_bot: false,
            bot_hop_count: 0,
            mentions_bot: false,
            reply_to_bot: false,
            text: "Echo diagnostics".to_owned(),
            received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
        });
        ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
        wait_for_completed_assistant_count(world, &stranger_thread, 2)?;
        world.wait_until(5_000, |_| Ok(!channel.recorded_for(&account_id).is_empty()))?;
        let scrubbed_ops = channel.recorded_for(&account_id);
        ensure!(
            !scrubbed_ops.is_empty(),
            "expected outbound reply for echoed-secret regression"
        );
        for op in &scrubbed_ops {
            ensure!(
                !op.text.contains(RAW_BOT_TOKEN),
                "outbound channel reply leaked raw bot token: {}",
                op.text
            );
            ensure!(
                op.text.contains("[REDACTED]"),
                "outbound channel reply must replace echoed secret with [REDACTED], got: {}",
                op.text
            );
        }
        oracle.check_step_invariants(world)?;

        // =========================================================================
        // Part 6: Non-Telegram Plain-Text Chunker Code-Fence Preservation
        //         (Discord <= 2000, Slack <= 3900, Feishu <= 3500)
        // =========================================================================
        let mut fenced_code_reply = String::from("Diagnostics report:\n\n```rust\n");
        for idx in 0..140 {
            fenced_code_reply.push_str(&format!(
                "fn verify_fence_line_{idx:03}(val: usize) -> usize {{ val.saturating_add({idx}) }}\n"
            ));
        }
        fenced_code_reply.push_str("```\n\nAll checks finished.");
        ensure!(
            fenced_code_reply.chars().count() > SLACK_MAX_CHARS * 2,
            "fenced_code_reply must exceed 2x SLACK_MAX_CHARS, got {} chars",
            fenced_code_reply.chars().count()
        );

        let platform_cases = [
            (
                ChannelPlatform::Discord,
                DISCORD_MAX_CHARS,
                json!({
                    "host_id": TARGET_HOST,
                    "platform": "discord",
                    "name": "Formatting Discord",
                    "token": "MTIzNDU2Nzg5.discord-formatting-token",
                    "default_bot_id": MAIN_BOT_ID,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "group_policy": "open",
                        "group_sender_policy": "everyone_untrusted",
                        "group_trigger": "mention_only",
                        "owner_user_ids": ["dc-fmt-owner"],
                    },
                }),
                "dc-fmt-chan",
                "dc-fmt-owner",
                501i64,
            ),
            (
                ChannelPlatform::Slack,
                SLACK_MAX_CHARS,
                json!({
                    "host_id": TARGET_HOST,
                    "platform": "slack",
                    "name": "Formatting Slack",
                    "bot_token": "xoxb-slack-formatting-token",
                    "app_token": "xapp-slack-formatting-app-token",
                    "default_bot_id": MAIN_BOT_ID,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "group_policy": "open",
                        "group_sender_policy": "everyone_untrusted",
                        "group_trigger": "mention_only",
                        "owner_user_ids": ["sl-fmt-owner"],
                    },
                }),
                "C-SL-FMT",
                "sl-fmt-owner",
                502i64,
            ),
            (
                ChannelPlatform::Feishu,
                FEISHU_MAX_CHARS,
                json!({
                    "host_id": TARGET_HOST,
                    "platform": "feishu",
                    "name": "Formatting Feishu",
                    "app_id": "cli_fmt_feishu_01",
                    "app_secret": "feishu-formatting-secret",
                    "default_bot_id": MAIN_BOT_ID,
                    "policy": {
                        "dm_policy": "pairing",
                        "dm_scope": "per_peer",
                        "group_policy": "open",
                        "group_sender_policy": "everyone_untrusted",
                        "group_trigger": "mention_only",
                        "owner_user_ids": ["fs-fmt-owner"],
                    },
                }),
                "oc_fs_fmt_01",
                "fs-fmt-owner",
                503i64,
            ),
        ];

        for (platform, max_chars, create_params, chat_id, owner_id, update_id) in platform_cases {
            let created = world.client_call("channel.account.create", create_params, None)?;
            let plat_account_id = unqualified_entity_id(
                created["account"]["id"]
                    .as_str()
                    .context("platform account id missing")?,
            )
            .to_owned();
            let plat_thread_id = channel_thread_id(&plat_account_id, MAIN_BOT_ID, chat_id, None);

            acp.enqueue_turn(SimAcpScriptedTurn {
                updates: vec![json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": fenced_code_reply.clone() }
                })],
                ..SimAcpScriptedTurn::default()
            });
            channel.push_inbound(InboundEvent {
                update_id,
                account_id: plat_account_id.clone(),
                platform,
                chat_id: chat_id.to_owned(),
                topic_id: None,
                chat_title: None,
                is_group: false,
                message_id: format!("fmt-msg-{update_id}"),
                sender_user_id: owner_id.to_owned(),
                sender_username: Some(owner_id.to_owned()),
                sender_display_name: owner_id.to_owned(),
                sender_is_bot: false,
                bot_hop_count: 0,
                mentions_bot: false,
                reply_to_bot: false,
                text: "Dump fenced diagnostics".to_owned(),
                received_at_ms: world.server(TARGET_HOST).unwrap().now_ms(),
            });
            ensure!(world.server(TARGET_HOST).unwrap().poll_channels_once()? == 1);
            wait_for_completed_assistant_count(world, &plat_thread_id, 1)?;
            world.wait_until(5_000, |_| {
                Ok(channel.recorded_for(&plat_account_id).len() >= 3)
            })?;

            let plat_ops = channel.recorded_for(&plat_account_id);
            ensure!(
                plat_ops.len() >= 3,
                "{platform:?}: expected >= 3 chunks for oversized fenced reply, got {}",
                plat_ops.len()
            );
            for (idx, op) in plat_ops.iter().enumerate() {
                let char_len = op.text.chars().count();
                ensure!(
                    char_len <= max_chars && !op.text.is_empty(),
                    "{platform:?} chunk {idx} violated max_chars ({max_chars}) or was empty: len={char_len}"
                );
                ensure!(
                    op.parse_mode.is_none(),
                    "{platform:?} chunk {idx} must use plain text (parse_mode=None), got {:?}",
                    op.parse_mode
                );
                let fence_lines: Vec<&str> = op
                    .text
                    .lines()
                    .map(str::trim)
                    .filter(|line| line.starts_with("```"))
                    .collect();
                ensure!(
                    fence_lines.len() >= 2 && fence_lines.len().is_multiple_of(2),
                    "{platform:?} chunk {idx} has unbalanced code fences ({} fence lines): {:?}",
                    fence_lines.len(),
                    op.text
                );
                if idx > 0 {
                    ensure!(
                        op.text.starts_with("```rust\n"),
                        "{platform:?} chunk {idx} must reopen ```rust fence cleanly, got prefix: {:?}",
                        op.text.chars().take(32).collect::<String>()
                    );
                }
                if idx + 1 < plat_ops.len() {
                    ensure!(
                        op.text.ends_with("\n```"),
                        "{platform:?} chunk {idx} must close open fence with \\n``` cleanly, got suffix: {:?}",
                        op.text
                            .chars()
                            .rev()
                            .take(32)
                            .collect::<String>()
                            .chars()
                            .rev()
                            .collect::<String>()
                    );
                }
            }
            oracle.check_step_invariants(world)?;
        }

        world.heal_and_quiesce(5_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
